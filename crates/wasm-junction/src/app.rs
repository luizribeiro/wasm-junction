use std::any::Any;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::fmt::{self, Display};
use std::panic::Location;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

use semver::Version;

#[cfg(feature = "wasi")]
use crate::__engine::WASI_HTTP_PROVIDER_NAME;
use crate::__engine::{
    CompiledComponent, Engine, EngineEvent, ImportDispatcher, ImportTarget, InvocationContext,
    WASI_PROVIDER_NAME,
};
use crate::component::ComponentParts;
use crate::middleware::{CallTarget, ErasedMiddleware};
use crate::provider::{ProvidedKind, Provider};
use crate::{
    BoxFuture, Call, CallContext, CallError, Caller, Component, EngineError, Event, Extensions,
    HostBound, InvocationId, Middleware, Provided, Resource, Val, Vals, WasiSettings,
};

mod lifecycle;

/// An application assembled from host providers, middleware, and WebAssembly components.
#[derive(Clone)]
pub struct App(pub(crate) Arc<AppInner>);

impl fmt::Debug for App {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("App");
        match self.0.components.try_lock() {
            Ok(components) => {
                debug.field("components", &components.keys().collect::<Vec<_>>());
            }
            Err(TryLockError::Poisoned(poisoned)) => {
                let components = poisoned.into_inner();
                debug.field("components", &components.keys().collect::<Vec<_>>());
            }
            Err(TryLockError::WouldBlock) => {
                debug.field("components", &"<locked>");
            }
        }
        debug
            .field("max_call_depth", &self.0.max_call_depth)
            .finish_non_exhaustive()
    }
}

pub(crate) struct AppInner {
    engine: Arc<dyn Engine>,
    providers: HashMap<&'static str, Arc<dyn Provider>>,
    engine_interfaces: Vec<&'static str>,
    wasi_provider: bool,
    #[allow(dead_code, reason = "export dispatch runs the middleware chain")]
    middleware: Arc<[Arc<dyn ErasedMiddleware>]>,
    max_call_depth: usize,
    components: Mutex<BTreeMap<String, LoadedComponent>>,
    settings: Mutex<BTreeMap<String, Extensions>>,
    handle_counts: Mutex<HashMap<(String, &'static str), usize>>,
    unloaded: Mutex<BTreeMap<String, Vec<Arc<str>>>>,
    next_invocation: AtomicU64,
}

#[derive(Clone)]
struct LoadedComponent {
    name: Arc<str>,
    identity: Arc<()>,
    generation: Arc<Generation>,
    links: HashMap<String, String>,
    component_links: HashMap<String, ComponentLink>,
    provider_links: LinkTable,
}

#[derive(Clone)]
struct ComponentLink {
    name: Arc<str>,
    identity: Arc<()>,
}

#[derive(Clone)]
struct Generation {
    imports: Vec<Arc<str>>,
    exports: Vec<Arc<str>>,
    compiled: Arc<dyn CompiledComponent>,
}

struct PendingComponent {
    bytes: Arc<[u8]>,
    name: String,
    imports: Vec<String>,
    exports: Vec<String>,
}

#[derive(Clone)]
struct ProspectiveComponent {
    imports: Vec<String>,
    exports: Vec<String>,
    links: HashMap<String, String>,
    component_links: HashMap<String, ComponentLink>,
    provider_links: LinkTable,
}

struct ResolutionProblems {
    missing: Vec<String>,
    ambiguous: Vec<ResolutionIssue>,
}

struct LinksMut<'a> {
    legacy: &'a mut HashMap<String, String>,
    components: &'a mut HashMap<String, ComponentLink>,
    providers: &'a mut LinkTable,
}

impl LinksMut<'_> {
    fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.legacy.retain(|interface, _| keep(interface));
        self.components.retain(|interface, _| keep(interface));
        self.providers
            .providers
            .retain(|interface, _| keep(interface));
    }
}

#[derive(Clone, Copy)]
enum LinkReplacement<'a> {
    Provider(&'a LinkTable),
    Component(&'a HashMap<String, ComponentLink>),
}

struct ClaimedLinks<'a> {
    provider_links: &'a LinkTable,
    legacy_links: &'a HashMap<String, String>,
    component_links: &'a HashMap<String, ComponentLink>,
    additions: HashMap<String, ComponentLink>,
}

impl ClaimedLinks<'_> {
    fn conflicts_with(&self, import: &str) -> bool {
        self.provider_links.serves(import).is_some()
            || self
                .legacy_links
                .keys()
                .chain(self.component_links.keys())
                .chain(self.additions.keys())
                .any(|linked| interfaces_compatible(import, linked))
    }
}
impl LoadedComponent {
    fn export_name(&self, interface: &str) -> Option<Arc<str>> {
        self.generation
            .exports
            .iter()
            .find(|export| interfaces_compatible(interface, export))
            .cloned()
    }

    fn exports_interface(&self, interface: &str) -> bool {
        self.export_name(interface).is_some()
    }
}

impl PendingComponent {
    fn prospective(&self) -> ProspectiveComponent {
        ProspectiveComponent {
            imports: self.imports.clone(),
            exports: self.exports.clone(),
            links: HashMap::new(),
            component_links: HashMap::new(),
            provider_links: LinkTable::default(),
        }
    }
}

impl App {
    /// Starts configuring an application.
    #[must_use]
    pub fn builder() -> AppBuilder {
        AppBuilder::default()
    }

    fn engine_provides(&self, requested: &str) -> bool {
        self.0
            .engine_interfaces
            .iter()
            .any(|provided| interfaces_compatible(requested, provided))
    }

    #[cfg(feature = "wasi")]
    fn engine_link_provides(&self, caller: &str, requested: &str) -> bool {
        self.lock_components().get(caller).is_some_and(|component| {
            component
                .provider_links
                .serves(requested)
                .is_some_and(|(_, provider)| matches!(provider, LinkedProvider::Engine { .. }))
        })
    }

    /// Configures one component with a setting selected by its concrete type.
    ///
    /// The setting may be configured before or after the component is loaded. Reconfiguring the
    /// same type replaces its value for the component's next invocation. Configuration never
    /// fails or checks whether an engine provider understands the setting.
    ///
    /// [`WasiSettings`] satisfies this method's generic bound and takes effect when a WASI provider
    /// is registered. Prefer [`App::configure_wasi`] when the application should validate that
    /// registration immediately.
    ///
    /// ```
    /// # use wasm_junction::App;
    /// # fn configure(app: &App) {
    /// #[derive(Clone)]
    /// struct NotesSettings { notebook: String }
    ///
    /// app.configure(
    ///     "summarizer",
    ///     NotesSettings { notebook: "research".into() },
    /// );
    /// # }
    /// ```
    pub fn configure<T>(&self, name: impl Into<String>, setting: T)
    where
        T: Any + HostBound,
    {
        lock_or_recover(&self.0.settings)
            .entry(name.into())
            .or_default()
            .insert(setting);
    }

    /// Configures a component's WebAssembly System Interface capabilities.
    ///
    /// The setting may be configured before or after the component is loaded. Reconfiguring it
    /// replaces the value for the component's next invocation.
    ///
    /// # Errors
    ///
    /// Returns [`LookupError::ProviderNotRegistered`] when neither the application nor an already
    /// loaded component registered [`wasi::provider`](crate::wasi::provider) or, when enabled,
    /// [`wasi::http::provider`](crate::wasi::http::provider). Registering only the outgoing HTTP
    /// provider is sufficient because its network policy also uses [`WasiSettings`]. Configure a
    /// component after loading it when the provider was registered through [`Load::link`].
    pub fn configure_wasi(
        &self,
        name: impl Into<String>,
        setting: WasiSettings,
    ) -> Result<(), LookupError> {
        let name = name.into();
        #[cfg(feature = "wasi")]
        let linked = self.lock_components().get(&name).is_some_and(|component| {
            component
                .provider_links
                .has_engine_provider(WASI_PROVIDER_NAME)
                || component
                    .provider_links
                    .has_engine_provider(WASI_HTTP_PROVIDER_NAME)
        });
        #[cfg(not(feature = "wasi"))]
        let linked = false;
        if !self.0.wasi_provider && !linked {
            return Err(LookupError::ProviderNotRegistered {
                provider: WASI_PROVIDER_NAME,
            });
        }
        self.configure(name, setting);
        Ok(())
    }

    /// Starts configuring a named component for loading.
    ///
    /// Await the returned [`Load`] to compile and load the component.
    ///
    /// # Errors
    ///
    /// - [`LifecycleError::DuplicateName`] when `name` is already loaded.
    /// - [`LifecycleError::MissingImports`] when an import has no provider.
    /// - [`LifecycleError::LinkConflict`] when multiple links serve one import.
    /// - [`LifecycleError::ResourceExports`] when an export defines a guest resource.
    /// - [`LifecycleError::UnsupportedLink`] when the selected engine cannot serve a link.
    /// - [`LifecycleError::WouldMakeAmbiguous`] when the component adds a second provider for an
    ///   existing import.
    /// - [`LifecycleError::Compile`] when the engine cannot compile the component.
    pub fn load(&self, name: impl Into<String>, component: Component) -> Load<'_> {
        Load {
            app: self,
            name: name.into(),
            component,
            links: Vec::new(),
            component_links: Vec::new(),
        }
    }

    async fn load_inner(
        &self,
        name: String,
        component: Component,
        links: Vec<Provided>,
        targets: Vec<Loaded>,
    ) -> Result<Loaded, LifecycleError> {
        let ComponentParts {
            bytes,
            imports,
            exports,
            resource_exports,
        } = component.into_parts();
        let resource_exports = sorted_resource_exports(resource_exports);
        if !resource_exports.is_empty() {
            return Err(LifecycleError::ResourceExports(resource_exports));
        }
        let provider_links = linked_providers(links, &*self.0.engine, &imports)?;
        self.check_load(
            &name,
            &imports,
            &exports,
            &provider_links,
            &targets,
            &self.lock_components(),
        )?;
        let compiled = self
            .0
            .engine
            .compile(bytes)
            .await
            .map_err(LifecycleError::Compile)?;
        let mut components = self.lock_components();
        let component_links = self.check_load(
            &name,
            &imports,
            &exports,
            &provider_links,
            &targets,
            &components,
        )?;
        lock_or_recover(&self.0.unloaded).remove(&name);
        let event = Event::Load {
            component: Arc::from(name.clone()),
            exports: exports.iter().cloned().map(Arc::from).collect(),
        };
        let identity = Arc::new(());
        let loaded = Loaded {
            app: self.clone(),
            name: Arc::from(name.clone()),
            identity: identity.clone(),
        };
        components.insert(
            name.clone(),
            LoadedComponent {
                name: Arc::from(name),
                identity,
                generation: Arc::new(Generation {
                    imports: imports.into_iter().map(Arc::from).collect(),
                    exports: exports.into_iter().map(Arc::from).collect(),
                    compiled,
                }),
                links: HashMap::new(),
                component_links,
                provider_links,
            },
        );
        drop(components);
        self.emit(&event);
        Ok(loaded)
    }

    /// Compiles and loads a set of components as one atomic operation.
    /// Imports may resolve to any component in the set, regardless of iteration order.
    ///
    /// # Errors
    ///
    /// No component is loaded when this method returns an error.
    ///
    /// - [`LifecycleError::DuplicateName`] when a name is repeated in the batch or already loaded.
    /// - [`LifecycleError::MissingImports`] when an import has no provider after considering the
    ///   complete batch.
    /// - [`LifecycleError::ResourceExports`] when an export defines a guest resource.
    /// - [`LifecycleError::WouldMakeAmbiguous`] when the batch adds multiple providers for an
    ///   import.
    /// - [`LifecycleError::Compile`] when the engine cannot compile a component.
    pub async fn load_all<N>(
        &self,
        components: impl IntoIterator<Item = (N, Component)>,
    ) -> Result<(), LifecycleError>
    where
        N: Into<String>,
    {
        let mut pending = Vec::new();
        for (name, component) in components {
            let ComponentParts {
                bytes,
                imports,
                exports,
                resource_exports,
            } = component.into_parts();
            let resource_exports = sorted_resource_exports(resource_exports);
            if !resource_exports.is_empty() {
                return Err(LifecycleError::ResourceExports(resource_exports));
            }
            pending.push(PendingComponent {
                bytes,
                name: name.into(),
                imports,
                exports,
            });
        }
        self.validate_batch(&pending, &self.lock_components())?;
        let mut compiled = Vec::with_capacity(pending.len());
        for component in &pending {
            compiled.push(
                self.0
                    .engine
                    .compile(component.bytes.clone())
                    .await
                    .map_err(LifecycleError::Compile)?,
            );
        }
        let mut loaded = self.lock_components();
        self.validate_batch(&pending, &loaded)?;
        let mut events = Vec::with_capacity(pending.len());
        for (component, compiled) in pending.into_iter().zip(compiled) {
            lock_or_recover(&self.0.unloaded).remove(&component.name);
            events.push(Event::Load {
                component: Arc::from(component.name.clone()),
                exports: component.exports.iter().cloned().map(Arc::from).collect(),
            });
            loaded.insert(
                component.name.clone(),
                LoadedComponent {
                    name: Arc::from(component.name),
                    identity: Arc::new(()),
                    generation: Arc::new(Generation {
                        imports: component.imports.into_iter().map(Arc::from).collect(),
                        exports: component.exports.into_iter().map(Arc::from).collect(),
                        compiled,
                    }),
                    links: HashMap::new(),
                    component_links: HashMap::new(),
                    provider_links: LinkTable::default(),
                },
            );
        }
        drop(loaded);
        for event in events {
            self.emit(&event);
        }
        Ok(())
    }

    fn validate_batch(
        &self,
        pending: &[PendingComponent],
        loaded: &BTreeMap<String, LoadedComponent>,
    ) -> Result<(), LifecycleError> {
        let mut names = HashSet::new();
        for component in pending {
            if loaded.contains_key(&component.name) || !names.insert(component.name.as_str()) {
                return Err(LifecycleError::DuplicateName(component.name.clone()));
            }
        }
        let mut prospective = prospective_components(loaded);
        let mut required = HashSet::new();
        for component in pending {
            required.insert(component.name.clone());
            prospective.insert(component.name.clone(), component.prospective());
        }
        let problems = self.resolve_prospective(&prospective, &required);
        load_resolution_result(problems.missing, problems.ambiguous)
    }

    fn check_load(
        &self,
        name: &str,
        imports: &[String],
        exports: &[String],
        provider_links: &LinkTable,
        targets: &[Loaded],
        components: &BTreeMap<String, LoadedComponent>,
    ) -> Result<HashMap<String, ComponentLink>, LifecycleError> {
        if components.contains_key(name) {
            return Err(LifecycleError::DuplicateName(name.to_owned()));
        }
        let component_links = self.linked_components(
            name,
            None,
            imports,
            ClaimedLinks {
                provider_links,
                legacy_links: &HashMap::new(),
                component_links: &HashMap::new(),
                additions: HashMap::new(),
            },
            targets,
            components,
        )?;
        let mut prospective = prospective_components(components);
        prospective.insert(
            name.to_owned(),
            ProspectiveComponent {
                imports: imports.to_vec(),
                exports: exports.to_vec(),
                links: HashMap::new(),
                component_links: component_links.clone(),
                provider_links: provider_links.clone(),
            },
        );
        let required = HashSet::from([name.to_owned()]);
        let problems = self.resolve_prospective(&prospective, &required);
        load_resolution_result(problems.missing, problems.ambiguous)?;
        Ok(component_links)
    }

    fn linked_components(
        &self,
        consumer: &str,
        identity: Option<&Arc<()>>,
        imports: &[String],
        mut claimed: ClaimedLinks<'_>,
        targets: &[Loaded],
        components: &BTreeMap<String, LoadedComponent>,
    ) -> Result<HashMap<String, ComponentLink>, LifecycleError> {
        for target in targets {
            if !Arc::ptr_eq(&self.0, &target.app.0) {
                return Err(LifecycleError::ForeignApp {
                    component: target.name().to_owned(),
                });
            }
            if identity.is_some_and(|identity| Arc::ptr_eq(identity, &target.identity))
                || identity.is_none() && target.name() == consumer
            {
                return Err(LifecycleError::SelfLink);
            }
            let component = components
                .get(target.name())
                .filter(|component| Arc::ptr_eq(&component.identity, &target.identity))
                .ok_or(LifecycleError::Unloaded)?;
            for import in imports
                .iter()
                .filter(|import| component.exports_interface(import))
            {
                if claimed.conflicts_with(import) {
                    return Err(LifecycleError::LinkConflict {
                        interface: import.clone(),
                    });
                }
                claimed.additions.insert(
                    import.clone(),
                    ComponentLink {
                        name: component.name.clone(),
                        identity: component.identity.clone(),
                    },
                );
            }
        }
        Ok(claimed.additions)
    }

    fn resolve_prospective(
        &self,
        components: &BTreeMap<String, ProspectiveComponent>,
        required: &HashSet<String>,
    ) -> ResolutionProblems {
        let mut missing = Vec::new();
        let mut ambiguous = Vec::new();
        for (consumer, component) in components {
            for import in &component.imports {
                let linked = component.provider_links.serves(import).is_some();
                let component_link = component
                    .component_links
                    .iter()
                    .find(|(linked, _)| interfaces_compatible(import, linked));
                let candidates = if linked || self.engine_provides(import) {
                    vec![Candidate::Host]
                } else if let Some((_, target)) = component_link {
                    vec![Candidate::Component(target.name.to_string())]
                } else {
                    prospective_candidates(&self.0.providers, components, consumer, import)
                };
                match candidates.len() {
                    0 if required.contains(consumer) => missing.push(import.clone()),
                    0 | 1 => {}
                    _ => ambiguous.push(ResolutionIssue::ambiguous(
                        consumer.clone(),
                        import.clone(),
                        candidates,
                    )),
                }
            }
        }
        missing.sort();
        missing.dedup();
        ambiguous.sort_by(|left, right| {
            (&left.component, &left.interface).cmp(&(&right.component, &right.interface))
        });
        ambiguous.dedup();
        ResolutionProblems { missing, ambiguous }
    }

    /// Returns a generated handle for one component interface.
    ///
    /// # Errors
    ///
    /// - [`LookupError::UnknownComponent`] when `name` is not loaded.
    /// - [`LookupError::MissingExport`] when the component does not export `I`.
    pub fn get<I: InterfaceHandle>(&self, name: &str) -> Result<I, LookupError> {
        let components = self.lock_components();
        let component = components
            .get(name)
            .ok_or_else(|| LookupError::UnknownComponent(name.to_owned()))?;
        if !component.exports_interface(I::INTERFACE) {
            return Err(LookupError::MissingExport {
                component: name.to_owned(),
                interface: I::INTERFACE.to_owned(),
            });
        }
        Ok(I::from_app(self.clone(), component.name.clone()))
    }

    /// Returns generated handles for every component exporting `I`.
    #[must_use]
    pub fn all<I: InterfaceHandle>(&self) -> Vec<(Loaded, I)> {
        self.lock_components()
            .iter()
            .filter(|(_, component)| component.exports_interface(I::INTERFACE))
            .map(|(_, component)| {
                (
                    Loaded {
                        app: self.clone(),
                        name: component.name.clone(),
                        identity: component.identity.clone(),
                    },
                    I::from_app(self.clone(), component.name.clone()),
                )
            })
            .collect()
    }

    /// Reports whether a named component exports `I`.
    #[must_use]
    pub fn has<I: InterfaceHandle>(&self, name: &str) -> bool {
        self.lock_components()
            .get(name)
            .is_some_and(|component| component.exports_interface(I::INTERFACE))
    }

    /// Directs one component import to a named component provider.
    ///
    /// Reloading the consumer retains the link while its replacement still imports a compatible
    /// interface, and discards the link when that import is removed.
    ///
    /// # Errors
    ///
    /// - [`LookupError::UnknownComponent`] when either `consumer` or `provider` is not loaded.
    /// - [`LookupError::MissingExport`] when `provider` does not export a compatible `interface`.
    pub fn link(
        &self,
        consumer: &str,
        interface: impl Into<String>,
        provider: &str,
    ) -> Result<(), LookupError> {
        let interface = interface.into();
        let mut components = self.lock_components();
        let target = components
            .get(provider)
            .ok_or_else(|| LookupError::UnknownComponent(provider.to_owned()))?;
        if !target.exports_interface(&interface) {
            return Err(LookupError::MissingExport {
                component: provider.to_owned(),
                interface,
            });
        }
        components
            .get_mut(consumer)
            .ok_or_else(|| LookupError::UnknownComponent(consumer.to_owned()))?
            .links
            .insert(interface, provider.to_owned());
        Ok(())
    }

    fn relink_loaded(
        &self,
        name: &str,
        identity: &Arc<()>,
        provided: Provided,
    ) -> Result<(), LifecycleError> {
        let mut components = self.lock_components();
        let component = components
            .get(name)
            .filter(|component| Arc::ptr_eq(&component.identity, identity))
            .ok_or(LifecycleError::Unloaded)?;
        let imports = component
            .generation
            .imports
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let replacement = linked_providers(vec![provided], &*self.0.engine, &imports)?;
        let interfaces = sorted_link_interfaces(replacement.providers.keys().copied());
        let mut prospective = prospective_components(&components);
        let next = prospective.get_mut(name).ok_or(LifecycleError::Unloaded)?;
        apply_replacement(
            links_mut(
                &mut next.links,
                &mut next.component_links,
                &mut next.provider_links,
            ),
            LinkReplacement::Provider(&replacement),
        );
        let problems = self.resolve_prospective(&prospective, &HashSet::from([name.to_owned()]));
        load_resolution_result(problems.missing, problems.ambiguous)?;
        let component = components.get_mut(name).ok_or(LifecycleError::Unloaded)?;
        apply_replacement(
            links_mut(
                &mut component.links,
                &mut component.component_links,
                &mut component.provider_links,
            ),
            LinkReplacement::Provider(&replacement),
        );
        drop(components);
        self.emit(&Event::Relink {
            component: Arc::from(name),
            interfaces,
        });
        Ok(())
    }

    fn relink_component_loaded(
        &self,
        name: &str,
        identity: &Arc<()>,
        target: &Loaded,
    ) -> Result<(), LifecycleError> {
        let mut components = self.lock_components();
        let component = components
            .get(name)
            .filter(|component| Arc::ptr_eq(&component.identity, identity))
            .ok_or(LifecycleError::Unloaded)?;
        let imports = component
            .generation
            .imports
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let replacement = self.linked_components(
            name,
            Some(identity),
            &imports,
            ClaimedLinks {
                provider_links: &LinkTable::default(),
                legacy_links: &HashMap::new(),
                component_links: &HashMap::new(),
                additions: HashMap::new(),
            },
            std::slice::from_ref(target),
            &components,
        )?;
        if replacement.is_empty() {
            return Err(LifecycleError::NoMatchingImports {
                component: target.name().to_owned(),
            });
        }
        let interfaces = sorted_link_interfaces(replacement.keys().map(String::as_str));
        let mut prospective = prospective_components(&components);
        let next = prospective.get_mut(name).ok_or(LifecycleError::Unloaded)?;
        apply_replacement(
            links_mut(
                &mut next.links,
                &mut next.component_links,
                &mut next.provider_links,
            ),
            LinkReplacement::Component(&replacement),
        );
        let problems = self.resolve_prospective(&prospective, &HashSet::from([name.to_owned()]));
        load_resolution_result(problems.missing, problems.ambiguous)?;
        let component = components.get_mut(name).ok_or(LifecycleError::Unloaded)?;
        apply_replacement(
            links_mut(
                &mut component.links,
                &mut component.component_links,
                &mut component.provider_links,
            ),
            LinkReplacement::Component(&replacement),
        );
        drop(components);
        self.emit(&Event::Relink {
            component: Arc::from(name),
            interfaces,
        });
        Ok(())
    }

    /// Returns every loaded component import with missing or ambiguous providers.
    #[must_use]
    pub fn check(&self) -> Vec<ResolutionIssue> {
        let imports = self
            .lock_components()
            .iter()
            .flat_map(|(name, component)| {
                component
                    .generation
                    .imports
                    .iter()
                    .map(|interface| (name.clone(), interface.clone()))
            })
            .collect::<Vec<_>>();
        let mut issues = imports
            .into_iter()
            .filter_map(|(component, interface)| {
                #[cfg(feature = "wasi")]
                let linked = self.engine_link_provides(&component, &interface);
                #[cfg(not(feature = "wasi"))]
                let linked = false;
                if self.engine_provides(&interface) || linked {
                    return None;
                }
                match self.resolve_import(&component, &interface) {
                    Ok(_) => None,
                    Err(ResolveError::Missing) => {
                        Some(ResolutionIssue::missing(component, interface.to_string()))
                    }
                    Err(ResolveError::Ambiguous { candidates }) => Some(
                        ResolutionIssue::ambiguous(component, interface.to_string(), candidates),
                    ),
                    Err(
                        ResolveError::MissingLinkedExport { .. }
                        | ResolveError::ComponentUnloaded(_),
                    ) => Some(ResolutionIssue::missing(component, interface.to_string())),
                }
            })
            .collect::<Vec<_>>();
        issues.sort_by(|left, right| {
            (&left.component, &left.interface).cmp(&(&right.component, &right.interface))
        });
        issues
    }

    /// Calls an exported function through the application dispatcher.
    ///
    /// # Errors
    ///
    /// Returns [`CallError`] if the component or export is unavailable, middleware refuses the call,
    /// or the engine reports a failure.
    pub async fn call(
        &self,
        component: &str,
        interface: &str,
        function: impl Into<Arc<str>>,
        args: Vals,
    ) -> Result<Vals, CallError> {
        self.call_with_context(
            component,
            None,
            interface,
            function.into(),
            args,
            InvocationContext::default(),
        )
        .await
    }

    async fn call_with_context(
        &self,
        component: &str,
        identity: Option<&Arc<()>>,
        interface: &str,
        function: Arc<str>,
        args: Vals,
        context: InvocationContext,
    ) -> Result<Vals, CallError> {
        self.check_call_depth(&context)?;
        let context = context.with_invocation_id(self.next_invocation_id()?);
        let (compiled, component_name, interface) = {
            let components = self.lock_components();
            let loaded = components
                .get(component)
                .ok_or_else(|| self.component_unavailable(component))?;
            if identity.is_some_and(|identity| !Arc::ptr_eq(&loaded.identity, identity)) {
                return Err(CallError::unavailable(format!(
                    "component `{component}` was unloaded"
                )));
            }
            let resolved = loaded.export_name(interface).ok_or_else(|| {
                CallError::unavailable(format!(
                    "component `{component}` does not export `{interface}`"
                ))
            })?;
            (
                loaded.generation.compiled.clone(),
                loaded.name.clone(),
                resolved,
            )
        };
        let context = context.with_settings(self.settings_for(&component_name));
        let call = call_for_invocation(
            &context,
            Call::new(
                Caller::Host,
                component_name.clone(),
                interface,
                function,
                args,
            ),
        );
        let invocation = context.invocation_id();
        self.dispatch(
            Arc::new(ComponentTarget {
                compiled,
                imports: Arc::new(self.clone()),
                context,
                component: component_name.clone(),
                component_boundary: false,
            }),
            call,
            invocation,
        )
        .await
    }

    async fn call_import(
        &self,
        context: InvocationContext,
        caller: Arc<str>,
        interface: Arc<str>,
        function: Arc<str>,
        args: Vals,
    ) -> Result<Vals, CallError> {
        let context = self.ensure_invocation_id(context)?;
        let (destination, resolved_interface, target, invocation): (_, _, Arc<dyn CallTarget>, _) =
            match self.resolve_import(&caller, &interface) {
                Ok(ResolvedImport::Host {
                    interface,
                    provider,
                }) => (
                    Arc::from("host"),
                    Arc::from(interface),
                    Arc::new(HostTarget {
                        provider,
                        context: context.clone(),
                    }),
                    None,
                ),
                Ok(ResolvedImport::Component {
                    name,
                    interface,
                    compiled,
                }) => {
                    let context = context
                        .descend()
                        .with_settings(self.settings_for(&name))
                        .with_invocation_id(self.next_invocation_id()?);
                    self.check_call_depth(&context)?;
                    let invocation = context.invocation_id();
                    (
                        name.clone(),
                        interface,
                        Arc::new(ComponentTarget {
                            compiled,
                            imports: Arc::new(self.clone()),
                            context,
                            component: name,
                            component_boundary: true,
                        }),
                        invocation,
                    )
                }
                Err(error) => return Err(resolution_call_error(&interface, error)),
            };
        let call = call_for_invocation(
            &context,
            Call::new(
                Caller::Component(caller),
                destination,
                resolved_interface,
                function,
                args,
            ),
        );
        self.dispatch(target, call, invocation).await
    }

    async fn call_engine_import(
        &self,
        context: InvocationContext,
        caller: Arc<str>,
        interface: Arc<str>,
        function: Arc<str>,
        args: Vals,
        target: Arc<dyn ImportTarget>,
    ) -> Result<Vals, CallError> {
        #[cfg(feature = "wasi")]
        let linked = self.engine_link_provides(&caller, &interface);
        #[cfg(not(feature = "wasi"))]
        let linked = false;
        if !self.engine_provides(&interface) && !linked {
            return Err(CallError::unavailable(format!(
                "no provider for `{interface}`"
            )));
        }
        let context = self.ensure_invocation_id(context)?;
        let call = call_for_invocation(
            &context,
            Call::new(Caller::Component(caller), "host", interface, function, args),
        );
        self.dispatch(Arc::new(EngineTarget { target, context }), call, None)
            .await
    }

    fn drop_host_resource(&self, cx: &CallContext, resource: Resource) -> Result<(), CallError> {
        let caller = match cx.caller() {
            Caller::Component(caller) => caller.as_ref(),
            Caller::Host => "host",
        };
        let provider = match self.resolve_import(caller, resource.interface()) {
            Ok(ResolvedImport::Host { provider, .. }) => provider,
            Ok(ResolvedImport::Component { name, .. }) => {
                return Err(CallError::unavailable(format!(
                    "component `{name}` cannot own host resource interface `{}`",
                    resource.interface()
                )));
            }
            Err(error) => return Err(resolution_call_error(resource.interface(), error)),
        };
        self.emit_resource_drop(
            cx.invocation_id()
                .ok_or_else(|| CallError::trap("resource drop has no invocation id"))?,
            &resource,
        );
        provider.drop_resource(cx, resource)
    }

    fn emit_resource_drop(&self, invocation: InvocationId, resource: &Resource) {
        self.emit(&Event::ResourceDrop {
            invocation,
            interface: Arc::from(resource.interface()),
            resource: Arc::from(resource.name()),
            id: resource.id(),
        });
    }

    async fn dispatch(
        &self,
        target: Arc<dyn CallTarget>,
        call: Call,
        invocation: Option<InvocationId>,
    ) -> Result<Vals, CallError> {
        if let Some(invocation) = invocation {
            self.emit(&Event::InvocationStart {
                invocation,
                component: call.callee.clone(),
            });
        }
        let result = crate::Next::new(self.0.middleware.clone(), target)
            .run(call.clone())
            .await;
        if let Some(invocation) = invocation {
            self.emit(&Event::InvocationEnd {
                invocation,
                component: call.callee,
            });
        }
        result
    }

    fn check_call_depth(&self, context: &InvocationContext) -> Result<(), CallError> {
        if context.call_depth() > self.0.max_call_depth {
            Err(CallError::refused(format!(
                "maximum call depth of {} exceeded",
                self.0.max_call_depth
            )))
        } else {
            Ok(())
        }
    }

    fn settings_for(&self, component: &str) -> Extensions {
        lock_or_recover(&self.0.settings)
            .get(component)
            .cloned()
            .unwrap_or_default()
    }

    fn ensure_invocation_id(
        &self,
        context: InvocationContext,
    ) -> Result<InvocationContext, CallError> {
        if context.invocation_id().is_some() {
            Ok(context)
        } else {
            Ok(context.with_invocation_id(self.next_invocation_id()?))
        }
    }

    fn next_invocation_id(&self) -> Result<InvocationId, CallError> {
        self.0
            .next_invocation
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .map(InvocationId::__from_counter)
            .map_err(|_| CallError::trap("invocation id space is exhausted"))
    }

    fn emit(&self, event: &Event) {
        for middleware in self.0.middleware.iter() {
            middleware.event(event);
        }
    }

    fn resolve_import(
        &self,
        caller: &str,
        requested: &str,
    ) -> Result<ResolvedImport, ResolveError> {
        let components = self.lock_components();
        if let Some((interface, LinkedProvider::Host(provider))) = components
            .get(caller)
            .and_then(|component| component.provider_links.serves(requested))
        {
            return Ok(ResolvedImport::Host {
                interface,
                provider: provider.clone(),
            });
        }
        if let Some((linked_interface, target)) = components.get(caller).and_then(|component| {
            component
                .component_links
                .iter()
                .find(|(linked, _)| interfaces_compatible(requested, linked))
        }) {
            let component = components
                .get(target.name.as_ref())
                .filter(|component| Arc::ptr_eq(&component.identity, &target.identity))
                .ok_or_else(|| ResolveError::ComponentUnloaded(target.name.to_string()))?;
            return Ok(ResolvedImport::Component {
                name: component.name.clone(),
                interface: component.export_name(linked_interface).ok_or_else(|| {
                    ResolveError::MissingLinkedExport {
                        component: target.name.to_string(),
                        interface: linked_interface.clone(),
                    }
                })?,
                compiled: component.generation.compiled.clone(),
            });
        }
        if let Some(provider_name) = components
            .get(caller)
            .and_then(|component| component.links.get(requested))
        {
            let component = components
                .get(provider_name)
                .ok_or_else(|| ResolveError::ComponentUnloaded(provider_name.clone()))?;
            return Ok(ResolvedImport::Component {
                name: component.name.clone(),
                interface: component.export_name(requested).ok_or_else(|| {
                    ResolveError::MissingLinkedExport {
                        component: provider_name.clone(),
                        interface: requested.to_owned(),
                    }
                })?,
                compiled: component.generation.compiled.clone(),
            });
        }
        let hosts = self
            .0
            .providers
            .iter()
            .filter(|(provided, _)| interfaces_compatible(requested, provided))
            .map(|(interface, provider)| ResolvedImport::Host {
                interface,
                provider: provider.clone(),
            });
        let component_candidates = components
            .values()
            .filter(|component| component.name.as_ref() != caller)
            .filter_map(|component| {
                Some(ResolvedImport::Component {
                    name: component.name.clone(),
                    interface: component.export_name(requested)?,
                    compiled: component.generation.compiled.clone(),
                })
            })
            .collect::<Vec<_>>();
        let mut matches = hosts.chain(component_candidates).collect::<Vec<_>>();
        match matches.len() {
            0 => {
                let unloaded = lock_or_recover(&self.0.unloaded);
                let mut exporters = unloaded.iter().filter(|(name, exports)| {
                    name.as_str() != caller
                        && exports
                            .iter()
                            .any(|export| interfaces_compatible(requested, export))
                });
                let Some((name, _)) = exporters.next() else {
                    return Err(ResolveError::Missing);
                };
                if exporters.next().is_some() {
                    Err(ResolveError::Missing)
                } else {
                    Err(ResolveError::ComponentUnloaded(name.clone()))
                }
            }
            1 => Ok(matches.remove(0)),
            _ => Err(ResolveError::Ambiguous {
                candidates: matches.iter().map(ResolvedImport::candidate).collect(),
            }),
        }
    }

    fn lock_components(&self) -> MutexGuard<'_, BTreeMap<String, LoadedComponent>> {
        match self.0.components.lock() {
            Ok(components) => components,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn component_unavailable(&self, name: &str) -> CallError {
        if lock_or_recover(&self.0.unloaded).contains_key(name) {
            CallError::unavailable(format!("component `{name}` was unloaded"))
        } else {
            CallError::unavailable(format!("component `{name}` is not loaded"))
        }
    }
}

enum ResolveError {
    Missing,
    Ambiguous {
        candidates: Vec<Candidate>,
    },
    MissingLinkedExport {
        component: String,
        interface: String,
    },
    ComponentUnloaded(String),
}

enum ResolvedImport {
    Host {
        interface: &'static str,
        provider: Arc<dyn Provider>,
    },
    Component {
        name: Arc<str>,
        interface: Arc<str>,
        compiled: Arc<dyn CompiledComponent>,
    },
}

fn resolution_call_error(interface: &str, error: ResolveError) -> CallError {
    match error {
        ResolveError::Missing => CallError::unavailable(format!("no provider for `{interface}`")),
        ResolveError::Ambiguous { candidates } => CallError::refused(format!(
            "more than one provider for `{interface}`: {}",
            display_candidates(&candidates)
        )),
        ResolveError::MissingLinkedExport {
            component,
            interface,
        } => CallError::unavailable(format!(
            "linked component `{component}` no longer exports `{interface}`"
        )),
        ResolveError::ComponentUnloaded(component) => {
            CallError::unavailable(format!("component `{component}` was unloaded"))
        }
    }
}

impl ResolvedImport {
    fn candidate(&self) -> Candidate {
        match self {
            Self::Host { .. } => Candidate::Host,
            Self::Component { name, .. } => Candidate::Component(name.to_string()),
        }
    }
}

impl ImportDispatcher for App {
    fn call(
        &self,
        context: InvocationContext,
        caller: Arc<str>,
        interface: Arc<str>,
        function: Arc<str>,
        args: Vals,
    ) -> BoxFuture<'_, Result<Vals, CallError>> {
        Box::pin(self.call_import(context, caller, interface, function, args))
    }

    fn call_engine(
        &self,
        context: InvocationContext,
        caller: Arc<str>,
        interface: Arc<str>,
        function: Arc<str>,
        args: Vals,
        target: Arc<dyn ImportTarget>,
    ) -> BoxFuture<'_, Result<Vals, CallError>> {
        Box::pin(self.call_engine_import(context, caller, interface, function, args, target))
    }

    fn drop_resource(
        &self,
        context: InvocationContext,
        caller: Arc<str>,
        resource: Resource,
    ) -> BoxFuture<'_, Result<(), CallError>> {
        Box::pin(async move {
            let context = self.ensure_invocation_id(context)?;
            let context = CallContext::new(Caller::Component(caller), context);
            self.drop_host_resource(&context, resource)
        })
    }

    fn emit(&self, event: EngineEvent) {
        match event {
            EngineEvent::ResourceDrop {
                invocation,
                resource,
            } => self.emit_resource_drop(invocation, &resource),
            EngineEvent::ChannelOpen {
                invocation,
                stream,
                direction,
            } => App::emit(
                self,
                &Event::ChannelOpen {
                    invocation,
                    stream,
                    direction,
                },
            ),
            EngineEvent::ChannelClose {
                invocation,
                stream,
                direction,
            } => App::emit(
                self,
                &Event::ChannelClose {
                    invocation,
                    stream,
                    direction,
                },
            ),
        }
    }
}

struct HostTarget {
    provider: Arc<dyn Provider>,
    context: InvocationContext,
}

impl CallTarget for HostTarget {
    fn call(&self, call: Call) -> BoxFuture<'static, Result<Vals, CallError>> {
        let provider = self.provider.clone();
        let invocation = self.context.with_extensions(call.extensions().clone());
        Box::pin(async move {
            let context = CallContext::new(call.caller.clone(), invocation);
            provider.call(&context, call).await
        })
    }
}

struct ComponentTarget {
    compiled: Arc<dyn CompiledComponent>,
    imports: Arc<dyn ImportDispatcher>,
    context: InvocationContext,
    component: Arc<str>,
    component_boundary: bool,
}

struct EngineTarget {
    target: Arc<dyn ImportTarget>,
    context: InvocationContext,
}

impl CallTarget for EngineTarget {
    fn call(&self, call: Call) -> BoxFuture<'static, Result<Vals, CallError>> {
        self.target.call(
            self.context.with_extensions(call.extensions().clone()),
            call.args,
        )
    }
}

impl CallTarget for ComponentTarget {
    fn call(&self, call: Call) -> BoxFuture<'static, Result<Vals, CallError>> {
        let compiled = self.compiled.clone();
        let imports = self.imports.clone();
        let context = self.context.with_extensions(call.extensions().clone());
        let component = self.component.clone();
        let component_boundary = self.component_boundary;
        Box::pin(async move {
            if component_boundary && !values_are_plain(&call.args) {
                return Err(CallError::refused(
                    "only plain values can cross between components",
                ));
            }
            let mut result = compiled
                .call(
                    imports,
                    context,
                    component,
                    call.interface,
                    call.function,
                    call.args,
                )
                .await?;
            if component_boundary && !values_are_plain(&result) {
                return Err(CallError::refused(
                    "only plain values can cross between components",
                ));
            }
            pin_streams(&mut result, &compiled)?;
            Ok(result)
        })
    }
}

fn pin_streams(values: &mut [Val], compiled: &Arc<dyn CompiledComponent>) -> Result<(), CallError> {
    for value in values {
        match value {
            Val::Stream(stream) => stream.pin_generation(compiled.clone())?,
            Val::List(values) | Val::Tuple(values) => pin_streams(values, compiled)?,
            Val::Record(fields) => {
                for (_, value) in fields {
                    pin_streams(std::slice::from_mut(value), compiled)?;
                }
            }
            Val::Variant { value, .. } | Val::Option(value) => {
                if let Some(value) = value {
                    pin_streams(std::slice::from_mut(value), compiled)?;
                }
            }
            Val::Result(result) => {
                if let Some(value) = result
                    .as_mut()
                    .map_or_else(|error| error.as_deref_mut(), |ok| ok.as_deref_mut())
                {
                    pin_streams(std::slice::from_mut(value), compiled)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn values_are_plain(values: &[Val]) -> bool {
    values.iter().all(|value| match value {
        Val::List(values) | Val::Tuple(values) => values_are_plain(values),
        Val::Record(fields) => fields
            .iter()
            .all(|(_, value)| values_are_plain(std::slice::from_ref(value))),
        Val::Variant { value, .. } | Val::Option(value) => value
            .as_deref()
            .is_none_or(|value| values_are_plain(std::slice::from_ref(value))),
        Val::Result(result) => result
            .as_ref()
            .map_or_else(|error| error.as_deref(), |ok| ok.as_deref())
            .is_none_or(|value| values_are_plain(std::slice::from_ref(value))),
        Val::Bool(_)
        | Val::S8(_)
        | Val::U8(_)
        | Val::S16(_)
        | Val::U16(_)
        | Val::S32(_)
        | Val::U32(_)
        | Val::S64(_)
        | Val::U64(_)
        | Val::F32(_)
        | Val::F64(_)
        | Val::Char(_)
        | Val::String(_)
        | Val::Bytes(_)
        | Val::Enum(_)
        | Val::Flags(_) => true,
        _ => false,
    })
}

fn call_for_invocation(context: &InvocationContext, mut call: Call) -> Call {
    if let Some(invocation) = context.invocation_id() {
        call.set_invocation_id(invocation);
    }
    *call.extensions_mut() = context.extensions().clone();
    call
}

/// Shared state and dispatch behavior wrapped by generated interface handles.
#[doc(hidden)]
#[derive(Clone)]
pub struct Handle {
    _lease: Arc<HandleLease>,
    app: App,
    component: Arc<str>,
    context: InvocationContext,
}

impl fmt::Debug for Handle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Handle")
            .field("component", &self.component)
            .field("context", &self.context)
            .finish_non_exhaustive()
    }
}

impl Handle {
    /// Creates the backing state for a generated interface handle.
    #[doc(hidden)]
    #[must_use]
    pub fn new(app: App, component: Arc<str>, interface: &'static str) -> Self {
        let key = (component.to_string(), interface);
        *lock_or_recover(&app.0.handle_counts)
            .entry(key.clone())
            .or_default() += 1;
        Self {
            _lease: Arc::new(HandleLease {
                app: app.0.clone(),
                key,
            }),
            app,
            component,
            context: InvocationContext::default(),
        }
    }

    /// Returns a copy with one value attached to its calls.
    #[doc(hidden)]
    #[must_use]
    pub fn with<T: Any + HostBound>(&self, value: T) -> Self {
        let mut extensions = self.context.extensions().clone();
        extensions.insert(value);
        Self {
            context: self.context.with_extensions(extensions),
            ..self.clone()
        }
    }

    /// Returns a copy that continues the invocation represented by `context`.
    #[doc(hidden)]
    #[must_use]
    pub fn within(&self, context: &CallContext) -> Self {
        Self {
            context: context.invocation().descend(),
            ..self.clone()
        }
    }

    /// Calls an exported function with the state carried by this handle.
    #[doc(hidden)]
    pub async fn call(
        &self,
        interface: &str,
        function: &'static str,
        args: Vals,
    ) -> Result<Vals, CallError> {
        self.app
            .call_with_context(
                &self.component,
                None,
                interface,
                Arc::from(function),
                args,
                self.context.clone(),
            )
            .await
    }
}

struct HandleLease {
    app: Arc<AppInner>,
    key: (String, &'static str),
}

impl Drop for HandleLease {
    fn drop(&mut self) {
        let mut counts = lock_or_recover(&self.app.handle_counts);
        if let Some(count) = counts.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.key);
            }
        }
    }
}

fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(value) => value,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// An awaitable component load with its host interface links.
#[must_use = "a component is not loaded until this builder is awaited"]
pub struct Load<'a> {
    app: &'a App,
    name: String,
    component: Component,
    links: Vec<Provided>,
    component_links: Vec<Loaded>,
}

impl Load<'_> {
    /// Links a provider to this component.
    ///
    /// A linked host provider currently takes precedence over an implicit guest provider for the
    /// same interface.
    pub fn link(mut self, provided: impl Into<Provided>) -> Self {
        self.links.push(provided.into());
        self
    }

    /// Links imports to the compatible exports of `component`.
    pub fn link_component(mut self, component: &Loaded) -> Self {
        self.component_links.push(component.clone());
        self
    }

    /// Applies a reusable load transformation.
    pub fn apply(self, transform: impl FnOnce(Self) -> Self) -> Self {
        transform(self)
    }
}

impl<'a> IntoFuture for Load<'a> {
    type Output = Result<Loaded, LifecycleError>;
    type IntoFuture = BoxFuture<'a, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(
            self.app
                .load_inner(self.name, self.component, self.links, self.component_links),
        )
    }
}

/// A cheap, cloneable handle to one loaded component identity.
///
/// The handle follows reloads and does not unload the component when dropped.
#[derive(Clone)]
pub struct Loaded {
    app: App,
    name: Arc<str>,
    identity: Arc<()>,
}

impl Loaded {
    /// Returns the application name assigned when this component was loaded.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns a generated handle for one exported interface.
    /// Typed handles currently identify their component by its application name.
    ///
    /// # Errors
    ///
    /// Returns [`LookupError::Unloaded`] after this component identity is unloaded, or
    /// [`LookupError::MissingExport`] when it does not export `I`.
    pub fn get<I: InterfaceHandle>(&self) -> Result<I, LookupError> {
        let components = self.app.lock_components();
        let component = components
            .get(self.name())
            .filter(|component| Arc::ptr_eq(&component.identity, &self.identity))
            .ok_or(LookupError::Unloaded)?;
        if !component.exports_interface(I::INTERFACE) {
            return Err(LookupError::MissingExport {
                component: self.name().to_owned(),
                interface: I::INTERFACE.to_owned(),
            });
        }
        Ok(I::from_app(self.app.clone(), component.name.clone()))
    }

    /// Calls an exported function without generated bindings.
    ///
    /// # Errors
    ///
    /// Returns [`CallError`] when the component was unloaded, the export is unavailable,
    /// middleware refuses the call, or the engine reports a failure.
    pub async fn call(
        &self,
        interface: &str,
        function: impl Into<Arc<str>>,
        args: Vals,
    ) -> Result<Vals, CallError> {
        self.app
            .call_with_context(
                self.name(),
                Some(&self.identity),
                interface,
                function.into(),
                args,
                InvocationContext::default(),
            )
            .await
    }

    /// Starts replacing this component while preserving its existing links.
    pub fn reload(&self, component: Component) -> Reload {
        Reload {
            app: self.app.clone(),
            name: self.name.clone(),
            identity: self.identity.clone(),
            component,
            links: Vec::new(),
            component_links: Vec::new(),
            force: false,
        }
    }

    /// Starts unloading this component.
    pub fn unload(&self) -> Unload {
        Unload {
            app: self.app.clone(),
            name: self.name.clone(),
            identity: self.identity.clone(),
            force: false,
        }
    }

    /// Replaces the link serving the provider's interfaces.
    ///
    /// Each import call resolves its link when it is made. A later import call within the same
    /// running guest call can therefore observe this replacement.
    ///
    /// # Errors
    ///
    /// Returns [`LifecycleError::Unloaded`] after this component identity is unloaded,
    /// [`LifecycleError::MissingImports`] if the replacement leaves an import unsatisfied, or
    /// [`LifecycleError::UnsupportedLink`] when the selected engine cannot serve the provider.
    pub fn relink(&self, provided: impl Into<Provided>) -> Result<(), LifecycleError> {
        self.app
            .relink_loaded(self.name(), &self.identity, provided.into())
    }

    /// Replaces compatible links with links to `component`.
    ///
    /// Each import call resolves its link when it is made. A later import call within the same
    /// running guest call can therefore observe this replacement.
    ///
    /// # Errors
    ///
    /// Returns [`LifecycleError::Unloaded`] when either component identity was unloaded,
    /// [`LifecycleError::ForeignApp`] when `component` belongs to another application,
    /// [`LifecycleError::SelfLink`] when both handles name the same component,
    /// [`LifecycleError::NoMatchingImports`] when `component` exports none of this component's
    /// imports, or [`LifecycleError::MissingImports`] if the replacement leaves an import
    /// unsatisfied.
    pub fn relink_component(&self, component: &Loaded) -> Result<(), LifecycleError> {
        self.app
            .relink_component_loaded(self.name(), &self.identity, component)
    }
}

impl fmt::Debug for Loaded {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Loaded")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// An awaitable replacement of one loaded component.
#[must_use = "a component is not reloaded until this builder is awaited"]
pub struct Reload {
    app: App,
    name: Arc<str>,
    identity: Arc<()>,
    component: Component,
    links: Vec<Provided>,
    component_links: Vec<Loaded>,
    force: bool,
}

impl Reload {
    /// Adds a provider link needed by the replacement component.
    pub fn link(mut self, provided: impl Into<Provided>) -> Self {
        self.links.push(provided.into());
        self
    }

    /// Links replacement imports to compatible exports of `component`.
    pub fn link_component(mut self, component: &Loaded) -> Self {
        self.component_links.push(component.clone());
        self
    }

    /// Allows a replacement that removes exports used by dependents.
    pub const fn force(mut self) -> Self {
        self.force = true;
        self
    }
}

impl IntoFuture for Reload {
    type Output = Result<(), LifecycleError>;
    type IntoFuture = BoxFuture<'static, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            self.app
                .reload_loaded(
                    self.name.to_string(),
                    self.identity,
                    self.component,
                    self.links,
                    self.component_links,
                    self.force,
                )
                .await
        })
    }
}

impl fmt::Debug for Reload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Reload")
            .field("name", &self.name)
            .field("link_count", &self.links.len())
            .field("component_link_count", &self.component_links.len())
            .field("force", &self.force)
            .finish_non_exhaustive()
    }
}

/// An awaitable removal of one loaded component.
#[must_use = "a component is not unloaded until this builder is awaited"]
pub struct Unload {
    app: App,
    name: Arc<str>,
    identity: Arc<()>,
    force: bool,
}

impl Unload {
    /// Allows removal while components or typed handles still depend on this component.
    pub const fn force(mut self) -> Self {
        self.force = true;
        self
    }
}

impl IntoFuture for Unload {
    type Output = Result<(), LifecycleError>;
    type IntoFuture = BoxFuture<'static, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            self.app
                .unload_loaded(&self.name, &self.identity, self.force)
                .await
        })
    }
}

impl fmt::Debug for Unload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Unload")
            .field("name", &self.name)
            .field("force", &self.force)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for Load<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Load")
            .field("name", &self.name)
            .field("link_count", &self.links.len())
            .field("component_link_count", &self.component_links.len())
            .finish_non_exhaustive()
    }
}

/// The construction contract implemented by each generated interface handle.
pub trait InterfaceHandle: Sized {
    /// The fully qualified WIT interface name.
    const INTERFACE: &'static str;

    /// Creates a handle that routes calls to `component` through `app`.
    fn from_app(app: App, component: Arc<str>) -> Self;
}

/// A failure to load, reload, or unload a component.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LifecycleError {
    /// The component identity named by a [`Loaded`] handle was unloaded.
    Unloaded,
    /// A component handle belongs to another application.
    ForeignApp {
        /// The component named by the foreign handle.
        component: String,
    },
    /// A component cannot link one of its imports to itself.
    SelfLink,
    /// A target component exports none of the consumer's imported interfaces.
    NoMatchingImports {
        /// The target component that could not serve an import.
        component: String,
    },
    /// No component is loaded under the requested name.
    UnknownComponent(String),
    /// Another component is already loaded under this name.
    DuplicateName(String),
    /// The same component name appeared more than once in a reload batch.
    DuplicateTarget(String),
    /// Exported interfaces define resources, which cannot yet be routed between components.
    ResourceExports(Vec<String>),
    /// One or more imported interfaces have no provider.
    MissingImports(Vec<String>),
    /// More than one link serves the same imported interface.
    LinkConflict {
        /// The imported interface served by multiple links.
        interface: String,
    },
    /// The selected engine cannot serve a linked provider.
    UnsupportedLink {
        /// The stable name of the provider the engine cannot serve.
        provider: &'static str,
    },
    /// The operation would leave one or more component imports ambiguous.
    WouldMakeAmbiguous {
        /// Imports whose resolution would be ambiguous.
        issues: Vec<ResolutionIssue>,
    },
    /// A reload or unload would remove exports used by components or live handles.
    InUse {
        /// The component that could not be removed.
        component: String,
        /// Human-readable descriptions of each dependent.
        dependents: Vec<String>,
    },
    /// The selected engine could not compile the component.
    Compile(EngineError),
}

impl Display for LifecycleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unloaded => formatter.write_str("component was unloaded"),
            Self::ForeignApp { component } => write!(
                formatter,
                "component `{component}` belongs to a different application"
            ),
            Self::SelfLink => formatter.write_str("a component cannot link to itself"),
            Self::NoMatchingImports { component } => write!(
                formatter,
                "component `{component}` exports none of the consumer's imports"
            ),
            Self::UnknownComponent(name) => write!(formatter, "component `{name}` is not loaded"),
            Self::DuplicateName(name) => write!(formatter, "component `{name}` is already loaded"),
            Self::DuplicateTarget(name) => write!(
                formatter,
                "component `{name}` appears more than once in reload_all"
            ),
            Self::ResourceExports(interfaces) => write!(
                formatter,
                "component exports unsupported resources in: {}",
                interfaces.join(", ")
            ),
            Self::MissingImports(interfaces) => {
                write!(formatter, "missing imports: {}", interfaces.join(", "))
            }
            Self::LinkConflict { interface } => {
                write!(formatter, "more than one link serves import `{interface}`")
            }
            Self::UnsupportedLink { provider } => {
                write!(
                    formatter,
                    "selected engine cannot serve linked provider `{provider}`"
                )
            }
            Self::WouldMakeAmbiguous { issues } => write!(
                formatter,
                "operation would make imports ambiguous: {}",
                issues
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
            Self::InUse {
                component,
                dependents,
            } => write!(
                formatter,
                "component `{component}` is in use; dependents: {}",
                dependents.join(", ")
            ),
            Self::Compile(error) => write!(formatter, "component compilation failed: {error}"),
        }
    }
}

impl Error for LifecycleError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Compile(error) => Some(error),
            Self::Unloaded
            | Self::ForeignApp { .. }
            | Self::SelfLink
            | Self::NoMatchingImports { .. }
            | Self::UnknownComponent(_)
            | Self::DuplicateName(_)
            | Self::DuplicateTarget(_)
            | Self::ResourceExports(_)
            | Self::MissingImports(_)
            | Self::LinkConflict { .. }
            | Self::UnsupportedLink { .. }
            | Self::WouldMakeAmbiguous { .. }
            | Self::InUse { .. } => None,
        }
    }
}

fn sorted_resource_exports(mut interfaces: Vec<String>) -> Vec<String> {
    interfaces.sort();
    interfaces.dedup();
    interfaces
}

/// A failure to find a component, export, or registered engine provider.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LookupError {
    /// The component identity named by a [`Loaded`] handle was unloaded.
    Unloaded,
    /// No component is loaded under this name.
    UnknownComponent(String),
    /// The named component does not export the requested interface.
    MissingExport {
        /// The application component name.
        component: String,
        /// The requested interface.
        interface: String,
    },
    /// A built-in setting was configured without its engine provider.
    ProviderNotRegistered {
        /// The provider required by the setting.
        provider: &'static str,
    },
}

impl Display for LookupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unloaded => formatter.write_str("component was unloaded"),
            Self::UnknownComponent(name) => write!(formatter, "component `{name}` is not loaded"),
            Self::MissingExport {
                component,
                interface,
            } => write!(
                formatter,
                "component `{component}` does not export `{interface}`"
            ),
            Self::ProviderNotRegistered { provider } => {
                write!(
                    formatter,
                    "{provider} settings require the {provider} provider to be registered"
                )
            }
        }
    }
}

impl Error for LookupError {}

/// A provider considered while resolving a component import.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Candidate {
    /// A provider registered by the host application.
    Host,
    /// A loaded component with the given application name.
    Component(String),
}

/// The reason a component import cannot resolve uniquely.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IssueKind {
    /// No provider exports a compatible interface.
    Missing,
    /// More than one provider exports a compatible interface.
    Ambiguous {
        /// Providers that could receive the import.
        candidates: Vec<Candidate>,
    },
}

/// One component import that cannot resolve uniquely.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolutionIssue {
    /// The component containing the import.
    pub component: String,
    /// The imported interface.
    pub interface: String,
    /// The import's resolution failure.
    pub kind: IssueKind,
}

impl ResolutionIssue {
    fn missing(component: String, interface: String) -> Self {
        Self {
            component,
            interface,
            kind: IssueKind::Missing,
        }
    }

    fn ambiguous(component: String, interface: String, mut candidates: Vec<Candidate>) -> Self {
        candidates.sort();
        Self {
            component,
            interface,
            kind: IssueKind::Ambiguous { candidates },
        }
    }
}

impl Display for ResolutionIssue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            IssueKind::Missing => write!(
                formatter,
                "component `{}` has no provider for `{}`",
                self.component, self.interface
            ),
            IssueKind::Ambiguous { candidates } => write!(
                formatter,
                "component `{}` import `{}` is ambiguous: {}",
                self.component,
                self.interface,
                display_candidates(candidates)
            ),
        }
    }
}

fn display_candidates(candidates: &[Candidate]) -> String {
    candidates
        .iter()
        .map(|candidate| match candidate {
            Candidate::Host => String::from("`host`"),
            Candidate::Component(name) => format!("`{name}`"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

struct ProviderRegistration {
    provided: Provided,
    location: &'static Location<'static>,
}

/// Incrementally configures an [`App`].
#[derive(Default)]
pub struct AppBuilder {
    engine: Option<Arc<dyn Engine>>,
    providers: Vec<ProviderRegistration>,
    middleware: Vec<Arc<dyn ErasedMiddleware>>,
    max_call_depth: Option<usize>,
}

impl fmt::Debug for AppBuilder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AppBuilder")
            .field(
                "providers",
                &self
                    .providers
                    .iter()
                    .map(|registration| &registration.provided)
                    .collect::<Vec<_>>(),
            )
            .field("middleware_count", &self.middleware.len())
            .field("max_call_depth", &self.max_call_depth)
            .finish_non_exhaustive()
    }
}

impl AppBuilder {
    /// Selects the engine used to compile subsequently loaded components.
    ///
    /// This method is not part of the public API and may change in any release.
    #[doc(hidden)]
    #[must_use]
    pub fn engine(mut self, engine: impl Engine + 'static) -> Self {
        self.engine = Some(Arc::new(engine));
        self
    }

    /// Registers one host interface provider.
    #[track_caller]
    #[must_use]
    pub fn provide(mut self, provided: Provided) -> Self {
        self.providers.push(ProviderRegistration {
            provided,
            location: Location::caller(),
        });
        self
    }

    /// Appends middleware; the first registered middleware runs outermost.
    #[must_use]
    pub fn middleware(mut self, middleware: impl Middleware + 'static) -> Self {
        self.middleware.push(Arc::new(middleware));
        self
    }

    /// Sets the maximum number of nested component-to-component calls.
    #[must_use]
    pub fn max_call_depth(mut self, depth: usize) -> Self {
        self.max_call_depth = Some(depth);
        self
    }

    /// Applies a reusable builder transformation.
    #[must_use]
    pub fn apply(self, transform: impl FnOnce(Self) -> Self) -> Self {
        transform(self)
    }

    /// Validates the configuration and creates an application.
    ///
    /// # Errors
    ///
    /// Returns [`BuildError`] if no engine is available or an interface has multiple providers.
    pub fn build(self) -> Result<App, BuildError> {
        self.build_with(default_engine)
    }

    fn build_with(
        self,
        default: impl FnOnce() -> Result<Arc<dyn Engine>, BuildError>,
    ) -> Result<App, BuildError> {
        let engine = self.engine.map_or_else(default, Ok)?;
        let mut providers = HashMap::new();
        #[cfg_attr(not(feature = "wasi"), allow(unused_mut))]
        let mut engine_interfaces = Vec::new();
        #[cfg_attr(not(feature = "wasi"), allow(unused_mut))]
        let mut wasi_provider = false;
        let mut locations = HashMap::new();
        for registration in self.providers {
            let interfaces = registration
                .provided
                .interfaces(&*engine)
                .map_err(|provider| BuildError::UnsupportedEngineProvider { provider })?;
            for &interface in interfaces {
                register_location(&mut locations, interface, registration.location)?;
            }
            #[cfg(feature = "wasi")]
            if registration.provided.is_engine() {
                engine_interfaces.extend_from_slice(interfaces);
            }
            match registration.provided.into_kind() {
                ProvidedKind::Interface {
                    interface,
                    provider,
                } => {
                    providers.insert(interface, provider);
                }
                #[cfg(feature = "wasi")]
                ProvidedKind::Engine(name) => {
                    wasi_provider |= matches!(name, WASI_PROVIDER_NAME | WASI_HTTP_PROVIDER_NAME);
                }
            }
        }
        Ok(App(Arc::new(AppInner {
            engine,
            providers,
            engine_interfaces,
            wasi_provider,
            middleware: self.middleware.into(),
            max_call_depth: self.max_call_depth.unwrap_or(64),
            components: Mutex::new(BTreeMap::new()),
            settings: Mutex::new(BTreeMap::new()),
            handle_counts: Mutex::new(HashMap::new()),
            unloaded: Mutex::new(BTreeMap::new()),
            next_invocation: AtomicU64::new(InvocationId::__first_counter()),
        })))
    }
}

/// A configuration error found while building an [`App`].
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildError {
    /// No engine was selected and this target has no enabled default.
    MissingEngine,
    /// The target's default engine could not be initialized.
    DefaultEngine(EngineError),
    /// The selected engine does not implement a registered built-in provider.
    UnsupportedEngineProvider {
        /// The provider requested by the application.
        provider: &'static str,
    },
    /// More than one provider was registered for an interface.
    DuplicateProvider {
        /// The duplicated interface.
        interface: &'static str,
        /// The first registration site.
        first: &'static Location<'static>,
        /// The second registration site.
        second: &'static Location<'static>,
    },
}

impl Display for BuildError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingEngine => write!(
                formatter,
                "no default engine is available for target `{}`; call `.engine(…)`",
                env!("WASM_JUNCTION_TARGET")
            ),
            Self::DefaultEngine(error) => write!(formatter, "default engine failed: {error}"),
            Self::UnsupportedEngineProvider { provider } => {
                write!(formatter, "selected engine does not provide {provider} yet")
            }
            Self::DuplicateProvider {
                interface,
                first,
                second,
            } => write!(
                formatter,
                "provider for `{interface}` registered at {first} and again at {second}"
            ),
        }
    }
}

impl Error for BuildError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::DefaultEngine(error) => Some(error),
            Self::MissingEngine
            | Self::UnsupportedEngineProvider { .. }
            | Self::DuplicateProvider { .. } => None,
        }
    }
}

fn register_location(
    locations: &mut HashMap<&'static str, &'static Location<'static>>,
    interface: &'static str,
    location: &'static Location<'static>,
) -> Result<(), BuildError> {
    if let Some(first) = locations.insert(interface, location) {
        Err(BuildError::DuplicateProvider {
            interface,
            first,
            second: location,
        })
    } else {
        Ok(())
    }
}

#[cfg(all(feature = "wasmtime", not(target_family = "wasm")))]
fn default_engine() -> Result<Arc<dyn Engine>, BuildError> {
    wasm_junction_wasmtime::WasmtimeEngine::new()
        .map(|engine| Arc::new(engine) as Arc<dyn Engine>)
        .map_err(|error| BuildError::DefaultEngine(EngineError::new(error.to_string())))
}

#[cfg(all(feature = "jco", target_family = "wasm", target_os = "unknown"))]
fn default_engine() -> Result<Arc<dyn Engine>, BuildError> {
    Ok(Arc::new(wasm_junction_jco::JcoEngine::new()))
}

#[cfg(not(any(
    all(feature = "wasmtime", not(target_family = "wasm")),
    all(feature = "jco", target_family = "wasm", target_os = "unknown")
)))]
fn default_engine() -> Result<Arc<dyn Engine>, BuildError> {
    Err(BuildError::MissingEngine)
}

fn interfaces_compatible(requested: &str, provided: &str) -> bool {
    if requested == provided {
        return true;
    }
    let (Some((requested_name, requested_version)), Some((provided_name, provided_version))) =
        (requested.rsplit_once('@'), provided.rsplit_once('@'))
    else {
        return false;
    };
    if requested_name != provided_name {
        return false;
    }
    let (Ok(requested), Ok(provided)) = (
        Version::parse(requested_version),
        Version::parse(provided_version),
    ) else {
        return false;
    };
    if requested.major == provided.major
        && requested.minor == provided.minor
        && requested.patch == provided.patch
        && requested.pre == provided.pre
    {
        return true;
    }
    if !requested.pre.is_empty() || !provided.pre.is_empty() {
        return false;
    }
    requested.major == provided.major
        && if requested.major == 0 {
            requested.minor != 0 && requested.minor == provided.minor
        } else {
            true
        }
}

fn resolution_candidates_excluding(
    providers: &HashMap<&'static str, Arc<dyn Provider>>,
    components: &BTreeMap<String, LoadedComponent>,
    requested: &str,
    excluded: Option<&str>,
) -> Vec<Candidate> {
    providers
        .keys()
        .filter(|provided| interfaces_compatible(requested, provided))
        .map(|_| Candidate::Host)
        .chain(
            components
                .values()
                .filter(|component| excluded.is_none_or(|name| component.name.as_ref() != name))
                .filter(|component| component.exports_interface(requested))
                .map(|component| Candidate::Component(component.name.to_string())),
        )
        .collect()
}

fn prospective_components(
    components: &BTreeMap<String, LoadedComponent>,
) -> BTreeMap<String, ProspectiveComponent> {
    components
        .iter()
        .map(|(name, component)| {
            (
                name.clone(),
                ProspectiveComponent {
                    imports: component
                        .generation
                        .imports
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                    exports: component
                        .generation
                        .exports
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                    links: component.links.clone(),
                    component_links: component.component_links.clone(),
                    provider_links: component.provider_links.clone(),
                },
            )
        })
        .collect()
}

fn component_links_serve(links: &HashMap<String, ComponentLink>, requested: &str) -> bool {
    links
        .keys()
        .any(|interface| interfaces_compatible(requested, interface))
}

fn links_mut<'a>(
    legacy: &'a mut HashMap<String, String>,
    components: &'a mut HashMap<String, ComponentLink>,
    providers: &'a mut LinkTable,
) -> LinksMut<'a> {
    LinksMut {
        legacy,
        components,
        providers,
    }
}

fn apply_replacement(mut links: LinksMut<'_>, replacement: LinkReplacement<'_>) {
    match replacement {
        LinkReplacement::Provider(replacement) => {
            links.retain(|interface| replacement.serves(interface).is_none());
            links
                .providers
                .providers
                .extend(replacement.providers.clone());
        }
        LinkReplacement::Component(replacement) => {
            links.retain(|interface| !component_links_serve(replacement, interface));
            links.components.extend(replacement.clone());
        }
    }
}

fn sorted_link_interfaces<'a>(interfaces: impl Iterator<Item = &'a str>) -> Vec<Arc<str>> {
    let mut interfaces = interfaces.map(Arc::from).collect::<Vec<_>>();
    interfaces.sort();
    interfaces
}
fn prospective_candidates(
    providers: &HashMap<&'static str, Arc<dyn Provider>>,
    components: &BTreeMap<String, ProspectiveComponent>,
    consumer: &str,
    requested: &str,
) -> Vec<Candidate> {
    if components
        .get(consumer)
        .is_some_and(|component| component.provider_links.serves(requested).is_some())
    {
        return vec![Candidate::Host];
    }
    if let Some(target) = components.get(consumer).and_then(|component| {
        component
            .component_links
            .iter()
            .find(|(linked, _)| interfaces_compatible(requested, linked))
            .map(|(_, target)| target)
    }) {
        return vec![Candidate::Component(target.name.to_string())];
    }
    if let Some(provider) = components
        .get(consumer)
        .and_then(|component| component.links.get(requested))
    {
        return components
            .get(provider)
            .filter(|component| {
                component
                    .exports
                    .iter()
                    .any(|export| interfaces_compatible(requested, export))
            })
            .map_or_else(Vec::new, |_| vec![Candidate::Component(provider.clone())]);
    }
    providers
        .keys()
        .filter(|provided| interfaces_compatible(requested, provided))
        .map(|_| Candidate::Host)
        .chain(
            components
                .iter()
                .filter(|(name, _)| name.as_str() != consumer)
                .filter(|(_, component)| {
                    component
                        .exports
                        .iter()
                        .any(|export| interfaces_compatible(requested, export))
                })
                .map(|(name, _)| Candidate::Component(name.clone())),
        )
        .collect()
}

#[derive(Clone)]
enum LinkedProvider {
    Host(Arc<dyn Provider>),
    #[cfg(feature = "wasi")]
    Engine {
        provider: &'static str,
    },
}

#[derive(Clone, Default)]
struct LinkTable {
    providers: HashMap<&'static str, LinkedProvider>,
}

impl LinkTable {
    fn serves(&self, requested: &str) -> Option<(&'static str, &LinkedProvider)> {
        self.providers
            .iter()
            .find(|(provided, _)| interfaces_compatible(requested, provided))
            .map(|(&interface, provider)| (interface, provider))
    }

    fn merged(&self, additions: &Self, imports: &[String]) -> Result<Self, LifecycleError> {
        let mut merged = self.clone();
        for (&interface, provider) in &additions.providers {
            register_link(&merged, imports, &[interface])?;
            merged.providers.insert(interface, provider.clone());
        }
        Ok(merged)
    }

    #[cfg(feature = "wasi")]
    fn has_engine_provider(&self, requested: &str) -> bool {
        self.providers.values().any(
            |provider| matches!(provider, LinkedProvider::Engine { provider } if *provider == requested),
        )
    }
}

#[cfg(feature = "wasi")]
fn provided_entries(
    kind: ProvidedKind,
    interfaces: &[&'static str],
) -> Vec<(&'static str, LinkedProvider)> {
    match kind {
        ProvidedKind::Interface {
            interface,
            provider,
        } => vec![(interface, LinkedProvider::Host(provider))],
        #[cfg(feature = "wasi")]
        ProvidedKind::Engine(provider) => interfaces
            .iter()
            .map(|&interface| (interface, LinkedProvider::Engine { provider }))
            .collect(),
    }
}

#[cfg(not(feature = "wasi"))]
fn provided_entries(
    kind: ProvidedKind,
    _interfaces: &[&'static str],
) -> Vec<(&'static str, LinkedProvider)> {
    let ProvidedKind::Interface {
        interface,
        provider,
    } = kind;
    vec![(interface, LinkedProvider::Host(provider))]
}

fn linked_providers(
    links: Vec<Provided>,
    engine: &dyn Engine,
    imports: &[String],
) -> Result<LinkTable, LifecycleError> {
    let mut linked = LinkTable::default();
    for provided in links {
        let interfaces = provided
            .interfaces(engine)
            .map_err(|provider| LifecycleError::UnsupportedLink { provider })?
            .to_vec();
        register_link(&linked, imports, &interfaces)?;
        for (interface, provider) in provided_entries(provided.into_kind(), &interfaces) {
            linked.providers.insert(interface, provider);
        }
    }
    Ok(linked)
}

fn register_link(
    linked: &LinkTable,
    imports: &[String],
    interfaces: &[&str],
) -> Result<(), LifecycleError> {
    if let Some(import) = imports.iter().find(|import| {
        linked.serves(import).is_some()
            && interfaces
                .iter()
                .any(|interface| interfaces_compatible(import, interface))
    }) {
        return Err(LifecycleError::LinkConflict {
            interface: import.clone(),
        });
    }
    if let Some(interface) = interfaces
        .iter()
        .find(|interface| linked.serves(interface).is_some())
    {
        return Err(LifecycleError::LinkConflict {
            interface: (*interface).to_owned(),
        });
    }
    Ok(())
}

fn load_resolution_result(
    mut missing: Vec<String>,
    mut issues: Vec<ResolutionIssue>,
) -> Result<(), LifecycleError> {
    missing.sort();
    missing.dedup();
    issues.sort_by(|left, right| {
        (&left.component, &left.interface).cmp(&(&right.component, &right.interface))
    });
    issues.dedup();
    if !missing.is_empty() {
        Err(LifecycleError::MissingImports(missing))
    } else if !issues.is_empty() {
        Err(LifecycleError::WouldMakeAmbiguous { issues })
    } else {
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::future::Future;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use super::*;

    struct ExplicitEngine;

    struct ExplicitProvider;

    impl Provider for ExplicitProvider {
        fn call<'a>(
            &'a self,
            _cx: &'a CallContext,
            _call: Call,
        ) -> BoxFuture<'a, Result<Vals, CallError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    struct StreamGeneration;

    impl CompiledComponent for StreamGeneration {
        fn call(
            &self,
            _imports: Arc<dyn ImportDispatcher>,
            _context: InvocationContext,
            _component: Arc<str>,
            _interface: Arc<str>,
            _function: Arc<str>,
            _args: Vals,
        ) -> BoxFuture<'_, Result<Vals, CallError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    #[cfg(feature = "wasi")]
    struct EchoTarget;

    #[cfg(feature = "wasi")]
    impl ImportTarget for EchoTarget {
        fn call(
            &self,
            _context: InvocationContext,
            args: Vals,
        ) -> BoxFuture<'static, Result<Vals, CallError>> {
            Box::pin(async move { Ok(args) })
        }
    }

    #[cfg(feature = "wasi")]
    struct RewriteEngineImport;

    struct RecordEvents(Arc<Mutex<Vec<Event>>>);

    impl Middleware for RecordEvents {
        async fn call(&self, call: Call, next: crate::Next) -> Result<Vals, CallError> {
            next.run(call).await
        }

        fn event(&self, event: &Event) {
            self.0.lock().unwrap().push(event.clone());
        }
    }

    #[cfg(feature = "wasi")]
    impl Middleware for RewriteEngineImport {
        async fn call(&self, mut call: Call, next: crate::Next) -> Result<Vals, CallError> {
            assert_eq!(call.caller, Caller::Component(Arc::from("guest")));
            assert_eq!(call.interface.as_ref(), "system:settings/config@1.0.0");
            assert_eq!(call.function.as_ref(), "read");
            call.args = vec!["rewritten".into()];
            next.run(call).await
        }
    }

    impl Engine for ExplicitEngine {
        #[cfg(feature = "wasi")]
        fn provider_interfaces(&self, provider: &str) -> Option<&'static [&'static str]> {
            (provider == "settings").then_some(&["system:settings/config@1.0.0"])
        }

        fn compile(
            &self,
            _bytes: Arc<[u8]>,
        ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
            Box::pin(async { Err(EngineError::new("unused engine")) })
        }
    }

    #[test]
    fn app_debug_reports_component_names() {
        let app = App::builder().engine(ExplicitEngine).build().unwrap();
        lock_or_recover(&app.0.components).insert(
            "greeter".into(),
            LoadedComponent {
                name: Arc::from("greeter"),
                identity: Arc::new(()),
                generation: Arc::new(Generation {
                    imports: Vec::new(),
                    exports: Vec::new(),
                    compiled: Arc::new(StreamGeneration),
                }),
                links: HashMap::new(),
                component_links: HashMap::new(),
                provider_links: LinkTable::default(),
            },
        );

        assert!(format!("{app:?}").contains("greeter"));
    }

    #[test]
    fn app_debug_does_not_block_on_the_components_lock() {
        let app = App::builder().engine(ExplicitEngine).build().unwrap();
        let _components = lock_or_recover(&app.0.components);

        assert!(format!("{app:?}").contains("<locked>"));
    }

    #[test]
    fn handle_debug_reports_component_name() {
        let app = App::builder().engine(ExplicitEngine).build().unwrap();
        let handle = Handle::new(app, Arc::from("greeter"), "example:greet/greeter@1.0.0");
        assert!(format!("{handle:?}").contains("greeter"));
    }

    #[test]
    fn builder_debug_reports_provider_interface() {
        let builder = App::builder().provide(crate::provider::provided(
            "example:greet/greeter@1.0.0",
            ExplicitProvider,
        ));
        assert!(format!("{builder:?}").contains("example:greet/greeter@1.0.0"));
    }

    #[test]
    fn component_provider_precedes_the_app_fallback() {
        const INTERFACE: &str = "example:greet/greeter@1.0.0";
        let app = App::builder()
            .engine(ExplicitEngine)
            .provide(crate::provider::provided(INTERFACE, ExplicitProvider))
            .build()
            .unwrap();
        let linked: Arc<dyn Provider> = Arc::new(ExplicitProvider);
        lock_or_recover(&app.0.components).insert(
            "greeter".into(),
            LoadedComponent {
                name: Arc::from("greeter"),
                identity: Arc::new(()),
                generation: Arc::new(Generation {
                    imports: vec![Arc::from(INTERFACE)],
                    exports: Vec::new(),
                    compiled: Arc::new(StreamGeneration),
                }),
                links: HashMap::new(),
                component_links: HashMap::new(),
                provider_links: LinkTable {
                    providers: HashMap::from([(INTERFACE, LinkedProvider::Host(linked.clone()))]),
                },
            },
        );

        let Ok(ResolvedImport::Host { provider, .. }) = app.resolve_import("greeter", INTERFACE)
        else {
            panic!("expected the linked host provider");
        };
        assert!(Arc::ptr_eq(&provider, &linked));
    }

    #[test]
    #[cfg(feature = "wasi")]
    fn engine_provider_link_satisfies_resolution_check() {
        const INTERFACE: &str = "system:settings/config@1.0.0";
        let app = App::builder().engine(ExplicitEngine).build().unwrap();
        lock_or_recover(&app.0.components).insert(
            "guest".into(),
            LoadedComponent {
                name: Arc::from("guest"),
                identity: Arc::new(()),
                generation: Arc::new(Generation {
                    imports: vec![Arc::from(INTERFACE)],
                    exports: Vec::new(),
                    compiled: Arc::new(StreamGeneration),
                }),
                links: HashMap::new(),
                component_links: HashMap::new(),
                provider_links: LinkTable {
                    providers: HashMap::from([(
                        INTERFACE,
                        LinkedProvider::Engine {
                            provider: "settings",
                        },
                    )]),
                },
            },
        );

        assert!(app.check().is_empty());
    }

    #[test]
    fn explicit_engine_skips_the_default_factory() {
        let default_calls = Cell::new(0);
        App::builder()
            .engine(ExplicitEngine)
            .build_with(|| {
                default_calls.set(default_calls.get() + 1);
                Err(BuildError::MissingEngine)
            })
            .unwrap();

        assert_eq!(default_calls.get(), 0);
    }

    #[test]
    #[cfg(feature = "wasi")]
    fn duplicate_engine_providers_name_both_registration_sites() {
        let first = Provided::engine("settings");
        let first_line = line!() + 1;
        let builder = App::builder().engine(ExplicitEngine).provide(first);
        let second = Provided::engine("settings");
        let second_line = line!() + 1;
        let error = builder.provide(second).build().err().unwrap();
        let text = error.to_string();
        assert!(text.contains("system:settings/config@1.0.0"));
        assert!(text.contains(&format!("{}:{first_line}", file!())));
        assert!(text.contains(&format!("{}:{second_line}", file!())));
    }

    #[test]
    #[cfg(feature = "wasi")]
    fn unsupported_engine_provider_fails_during_build() {
        let error = App::builder()
            .engine(ExplicitEngine)
            .provide(Provided::engine(crate::__engine::WASI_PROVIDER_NAME))
            .build()
            .err()
            .unwrap();

        assert_eq!(
            error,
            BuildError::UnsupportedEngineProvider {
                provider: crate::__engine::WASI_PROVIDER_NAME,
            }
        );
        assert_eq!(
            error.to_string(),
            "selected engine does not provide WASI yet"
        );
    }

    #[test]
    fn handle_clones_share_one_live_interface_lease() {
        let app = App::builder().engine(ExplicitEngine).build().unwrap();
        let handle = Handle::new(app.clone(), Arc::from("journal"), "example:journal/notes");
        let clone = handle.clone();
        let key = ("journal".to_owned(), "example:journal/notes");
        assert_eq!(app.0.handle_counts.lock().unwrap().get(&key), Some(&1));

        drop(handle);
        assert_eq!(app.0.handle_counts.lock().unwrap().get(&key), Some(&1));
        drop(clone);
        assert!(!app.0.handle_counts.lock().unwrap().contains_key(&key));
    }

    #[test]
    #[cfg(feature = "wasi")]
    fn engine_import_targets_run_through_middleware() {
        const INTERFACE: &str = "system:settings/config@1.0.0";
        let app = App::builder()
            .engine(ExplicitEngine)
            .middleware(RewriteEngineImport)
            .build()
            .unwrap();
        lock_or_recover(&app.0.components).insert(
            "guest".into(),
            LoadedComponent {
                name: Arc::from("guest"),
                identity: Arc::new(()),
                generation: Arc::new(Generation {
                    imports: vec![Arc::from(INTERFACE)],
                    exports: Vec::new(),
                    compiled: Arc::new(StreamGeneration),
                }),
                links: HashMap::new(),
                component_links: HashMap::new(),
                provider_links: LinkTable {
                    providers: HashMap::from([(
                        INTERFACE,
                        LinkedProvider::Engine {
                            provider: "settings",
                        },
                    )]),
                },
            },
        );
        let values = ready(app.call_engine(
            InvocationContext::default(),
            Arc::from("guest"),
            Arc::from(INTERFACE),
            Arc::from("read"),
            vec!["original".into()],
            Arc::new(EchoTarget),
        ))
        .unwrap();

        assert_eq!(values, [crate::Val::from("rewritten")]);
    }

    #[test]
    fn engine_channel_events_reach_middleware() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let app = App::builder()
            .engine(ExplicitEngine)
            .middleware(RecordEvents(events.clone()))
            .build()
            .unwrap();

        let invocation = InvocationId::__from_counter(9);
        ImportDispatcher::emit(
            &app,
            EngineEvent::ChannelOpen {
                invocation,
                stream: 7,
                direction: crate::ChannelDirection::HostToGuest,
            },
        );
        ImportDispatcher::emit(
            &app,
            EngineEvent::ChannelClose {
                invocation,
                stream: 7,
                direction: crate::ChannelDirection::HostToGuest,
            },
        );

        assert_eq!(
            *events.lock().unwrap(),
            [
                Event::ChannelOpen {
                    invocation,
                    stream: 7,
                    direction: crate::ChannelDirection::HostToGuest,
                },
                Event::ChannelClose {
                    invocation,
                    stream: 7,
                    direction: crate::ChannelDirection::HostToGuest,
                },
            ]
        );
    }

    #[test]
    fn returned_stream_pins_its_component_generation() {
        let generation: Arc<dyn CompiledComponent> = Arc::new(StreamGeneration);
        let weak = Arc::downgrade(&generation);
        let mut values = vec![crate::Val::Option(Some(Box::new(crate::Val::from(
            crate::OutputStream::from_bytes(b"generation"),
        ))))];
        pin_streams(&mut values, &generation).unwrap();
        drop(generation);
        assert!(weak.upgrade().is_some());

        drop(values);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn a_different_generation_cannot_repin_a_stream() {
        let first: Arc<dyn CompiledComponent> = Arc::new(StreamGeneration);
        let second: Arc<dyn CompiledComponent> = Arc::new(StreamGeneration);
        let mut values = vec![crate::Val::from(crate::OutputStream::from_bytes(
            b"generation",
        ))];
        pin_streams(&mut values, &first).unwrap();

        let error = pin_streams(&mut values, &second).unwrap_err();
        assert_eq!(error.kind(), crate::CallErrorKind::Refused);
        assert_eq!(
            error.to_string(),
            "stream belongs to another component generation"
        );
    }

    #[test]
    fn routed_streams_are_refused_before_the_engine_call() {
        let app = App::builder().engine(ExplicitEngine).build().unwrap();
        let target = ComponentTarget {
            compiled: Arc::new(StreamGeneration),
            imports: Arc::new(app),
            context: InvocationContext::default(),
            component: Arc::from("destination"),
            component_boundary: true,
        };
        let call = Call::new(
            Caller::Component(Arc::from("source")),
            "destination",
            "example:streams/probe@0.1.0",
            "accept",
            vec![crate::Val::from(crate::OutputStream::from_bytes(b"routed"))],
        );

        let error = ready(target.call(call)).unwrap_err();
        assert_eq!(error.kind(), crate::CallErrorKind::Refused);
        assert_eq!(
            error.to_string(),
            "only plain values can cross between components"
        );
    }

    fn ready<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("future unexpectedly suspended"),
        }
    }

    #[test]
    fn interface_compatibility_follows_semver_tracks() {
        let compatible = [
            ("a:b/c", "a:b/c"),
            ("a:b/c@1.2.3", "a:b/c@1.8.0"),
            ("a:b/c@0.4.1", "a:b/c@0.4.9"),
            ("a:b/c@1.2.3+abc", "a:b/c@1.8.0+def"),
            ("a:b/c@0.0.1+abc", "a:b/c@0.0.1+def"),
            ("a:b/c@1.2.3-rc.1+abc", "a:b/c@1.2.3-rc.1+def"),
        ];
        let incompatible = [
            ("a:b/c", "a:b/d"),
            ("a:b/c", "a:b/c@1.0.0"),
            ("a:b/c@1.0.0", "a:b/c@2.0.0"),
            ("a:b/c@0.4.0", "a:b/c@0.5.0"),
            ("a:b/c@0.0.1", "a:b/c@0.0.2"),
            ("a:b/c@1.2.3-rc.1", "a:b/c@1.2.3-rc.2"),
            ("a:b/c@bad", "a:b/c@worse"),
        ];
        for (left, right) in compatible {
            assert!(interfaces_compatible(left, right));
            assert!(interfaces_compatible(right, left));
        }
        for (left, right) in incompatible {
            assert!(!interfaces_compatible(left, right));
            assert!(!interfaces_compatible(right, left));
        }
    }

    #[test]
    fn resolution_issue_display_names_candidates() {
        let issue = ResolutionIssue {
            component: "writer".into(),
            interface: "example:translate/translator@0.1.0".into(),
            kind: IssueKind::Ambiguous {
                candidates: vec![
                    Candidate::Component("deepl".into()),
                    Candidate::Component("google".into()),
                ],
            },
        };
        assert_eq!(
            issue.to_string(),
            "component `writer` import `example:translate/translator@0.1.0` is ambiguous: `deepl`, `google`"
        );
    }

    #[test]
    fn ambiguous_load_display_separates_resolution_issues() {
        let issue = |component: &str| ResolutionIssue {
            component: component.into(),
            interface: "example:translate/translator@0.1.0".into(),
            kind: IssueKind::Ambiguous {
                candidates: vec![
                    Candidate::Component("deepl".into()),
                    Candidate::Component("google".into()),
                ],
            },
        };
        let writer = issue("writer");
        assert_eq!(
            LifecycleError::WouldMakeAmbiguous {
                issues: vec![writer.clone()]
            }
            .to_string(),
            "operation would make imports ambiguous: component `writer` import `example:translate/translator@0.1.0` is ambiguous: `deepl`, `google`"
        );
        assert_eq!(
            LifecycleError::WouldMakeAmbiguous {
                issues: vec![writer, issue("reviewer")]
            }
            .to_string(),
            "operation would make imports ambiguous: component `writer` import `example:translate/translator@0.1.0` is ambiguous: `deepl`, `google`; component `reviewer` import `example:translate/translator@0.1.0` is ambiguous: `deepl`, `google`"
        );
    }

    #[test]
    fn nested_values_are_plain() {
        let values = vec![Val::Record(vec![(
            String::from("items"),
            Val::List(vec![Val::Option(Some(Box::new(Val::U32(3))))]),
        )])];

        assert!(values_are_plain(&values));
    }
}
