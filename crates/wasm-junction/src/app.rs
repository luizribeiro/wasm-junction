use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::fmt::{self, Display};
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, TryLockError};
use std::task::{Context, Poll};

use crate::__engine::{
    CompiledComponent, Engine, EngineEvent, ImportDispatcher, ImportTarget, InvocationContext,
    Liveness, WasiHttpSettings, WasiSettings,
};
use crate::__engine::{EngineCall, EngineTargetCall};
use wasm_junction_core::CleanupPanics;

use crate::component::ComponentParts;
use crate::middleware::{CallTarget, ErasedMiddleware};
#[cfg(feature = "wasi")]
use crate::provider::EngineSettings;
use crate::provider::{HostProvider, ProvidedKind, Provider};
use crate::{
    AppEngine, BoxFuture, Call, CallContext, CallError, Caller, Component, EngineError, Event,
    EventLink, HostBound, InvocationId, InvocationOutcome, LinkTarget, Middleware, Provided,
    Resource, Response, Signature, Val, Vals, interfaces_compatible,
};

mod host_values;
mod issuers;
mod lifecycle;
mod nested;

pub use host_values::HostValues;
use issuers::{Delivery, InFlight, IssuerCheck, record_issuer};

use nested::{find_leaf, try_for_each_leaf_mut};

static HOST: LazyLock<Arc<str>> = LazyLock::new(|| Arc::from("host"));
static DEFAULT_WASI: LazyLock<Arc<WasiSettings>> =
    LazyLock::new(|| Arc::new(WasiSettings::default()));
static DEFAULT_HTTP: LazyLock<Arc<WasiHttpSettings>> = LazyLock::new(Arc::default);

/// An application assembled from middleware and WebAssembly components.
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
    middleware: Arc<[Arc<dyn ErasedMiddleware>]>,
    max_call_depth: usize,
    components: Mutex<BTreeMap<String, LoadedComponent>>,
    handle_counts: Mutex<HashMap<(IdentityKey, &'static str), usize>>,
    lifecycle_events: LifecycleEvents,
    next_invocation: AtomicU64,
}

struct LifecycleEvents {
    next_ticket: AtomicU64,
    state: Mutex<LifecycleEventState>,
}

#[derive(Default)]
struct LifecycleEventState {
    next_delivery: u64,
    draining: bool,
    pending: BTreeMap<u64, PendingLifecycleEvent>,
}

struct LifecycleEventDelivery<'a> {
    events: &'a LifecycleEvents,
    ticket: u64,
}

#[derive(Clone)]
struct IdentityKey(Arc<()>);

impl IdentityKey {
    fn matches(&self, identity: &Arc<()>) -> bool {
        Arc::ptr_eq(&self.0, identity)
    }
}

impl PartialEq for IdentityKey {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for IdentityKey {}

impl Hash for IdentityKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::ptr::hash(Arc::as_ptr(&self.0), state);
    }
}

#[derive(Clone)]
struct LoadedComponent {
    name: Arc<str>,
    identity: Arc<()>,
    generation: Arc<Generation>,
    links: LinkTable,
}

#[derive(Clone)]
struct ComponentLink {
    name: Arc<str>,
    identity: Arc<()>,
    validated_generation: Arc<()>,
}

#[derive(Clone)]
struct Generation {
    validation_identity: Arc<()>,
    imports: Vec<Arc<str>>,
    exports: Vec<Arc<str>>,
    compiled: Arc<dyn CompiledComponent>,
}

struct PendingLifecycleEvent {
    ticket: u64,
    event: Event,
    retired: RetiredLifecycleValues,
}

#[derive(Default)]
struct RetiredLifecycleValues {
    links: Option<LinkTable>,
    generation: Option<Arc<Generation>>,
}

#[derive(Clone)]
struct LinkedImports {
    imports: Vec<String>,
    links: LinkTable,
}

struct ClaimedLinks<'a> {
    links: &'a LinkTable,
    additions: LinkTable,
}

struct ProspectiveExports(HashMap<String, Vec<String>>);

#[derive(Clone, Copy)]
struct ComponentTargets<'a> {
    handles: &'a [Loaded],
    components: &'a BTreeMap<String, LoadedComponent>,
    prospective: Option<&'a ProspectiveExports>,
}

impl ClaimedLinks<'_> {
    fn conflicts_with(&self, import: &str) -> bool {
        self.links.serves(import).is_some() || self.additions.serves(import).is_some()
    }
}

impl ProspectiveExports {
    fn exports_interface(&self, component: &LoadedComponent, interface: &str) -> bool {
        self.0.get(component.name.as_ref()).map_or_else(
            || component.exports_interface(interface),
            |exports| {
                exports
                    .iter()
                    .any(|export| interfaces_compatible(interface, export))
            },
        )
    }

    fn get(&self, component: &str) -> Option<&[String]> {
        self.0.get(component).map(Vec::as_slice)
    }
}

impl ComponentTargets<'_> {
    fn exports_interface(&self, component: &LoadedComponent, interface: &str) -> bool {
        self.prospective.map_or_else(
            || component.exports_interface(interface),
            |prospective| prospective.exports_interface(component, interface),
        )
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

    /// Checks that this component can serve a typed handle of `interface`: it exports a
    /// compatible release of it with every function in `expected`, in a compatible shape.
    fn serves_handle(&self, interface: &str, expected: &[Signature]) -> Result<(), LookupError> {
        let export = self
            .export_name(interface)
            .ok_or_else(|| LookupError::MissingExport {
                component: self.name.to_string(),
                interface: interface.to_owned(),
            })?;
        let compiled = &self.generation.compiled;
        match expected.iter().find(|expected| {
            compiled
                .export_signature(&export, expected.function())
                .is_none_or(|provided| !expected.matches(&provided, interfaces_compatible))
        }) {
            Some(missing) => Err(LookupError::MissingFunction {
                component: self.name.to_string(),
                interface: interface.to_owned(),
                function: missing.function().to_owned(),
            }),
            None => Ok(()),
        }
    }
}

impl App {
    /// Starts configuring an application.
    #[must_use]
    pub fn builder() -> AppBuilder {
        AppBuilder::default()
    }

    /// Starts an explicit, per-component load.
    ///
    /// Nothing is linked by default. Add host providers with [`Load::link`] and loaded component
    /// exports with [`Load::link_component`], then await the builder for a [`Loaded`] handle.
    /// Every import must have exactly one link, and middleware observes calls across every link.
    ///
    /// ```
    /// # #[cfg(feature = "wasi")]
    /// use wasm_junction::{App, Component, LifecycleError, Loaded, wasi};
    ///
    /// # #[cfg(feature = "wasi")]
    /// # async fn load(app: &App, component: Component) -> Result<Loaded, LifecycleError> {
    /// app.load("plugin", component)
    ///     .link(wasi::provider().env("MODE", "preview"))
    ///     .await
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// - [`LifecycleError::DuplicateName`] when `name` is already loaded.
    /// - [`LifecycleError::MissingImports`] when an import has no link.
    /// - [`LifecycleError::LinkConflict`] when multiple links serve one import.
    /// - [`LifecycleError::Unloaded`] when a linked component was unloaded.
    /// - [`LifecycleError::ForeignApp`] when a linked component belongs to another application.
    /// - [`LifecycleError::SelfLink`] when the component links to itself.
    /// - [`LifecycleError::ResourceExports`] when an export defines a guest resource.
    /// - [`LifecycleError::UnsupportedLink`] when the selected engine cannot serve a link.
    /// - [`LifecycleError::SignatureMismatch`] when a linked function's WIT differs.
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

    #[cfg_attr(
        target_family = "wasm",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "component generations use Arc so in-flight calls can retain them on every engine"
        )
    )]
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
        let links = linked_providers(links, &*self.0.engine, &imports)?;
        self.check_load(&name, &imports, &links, &targets, &self.lock_components())?;
        let compiled = self
            .0
            .engine
            .compile(bytes)
            .await
            .map_err(LifecycleError::Compile)?;
        let mut components = self.lock_components();
        let links = self.check_load(&name, &imports, &links, &targets, &components)?;
        validate_link_signatures(&*compiled, &links, &components)?;
        let event = Event::Load {
            component: Arc::from(name.clone()),
            exports: exports.iter().cloned().map(Arc::from).collect(),
            links: links.event_links(imports.iter().map(String::as_str)),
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
                    validation_identity: Arc::new(()),
                    imports: imports.into_iter().map(Arc::from).collect(),
                    exports: exports.into_iter().map(Arc::from).collect(),
                    compiled,
                }),
                links,
            },
        );
        let ticket = self.next_lifecycle_event();
        drop(components);
        self.emit_lifecycle([PendingLifecycleEvent::new(ticket, event)]);
        Ok(loaded)
    }

    fn check_load(
        &self,
        name: &str,
        imports: &[String],
        links: &LinkTable,
        targets: &[Loaded],
        components: &BTreeMap<String, LoadedComponent>,
    ) -> Result<LinkTable, LifecycleError> {
        if name == HOST.as_ref() || components.contains_key(name) {
            return Err(LifecycleError::DuplicateName(name.to_owned()));
        }
        let additions = self.linked_components(
            name,
            None,
            imports,
            ClaimedLinks {
                links,
                additions: LinkTable::default(),
            },
            targets,
            components,
        )?;
        let mut links = links.clone();
        links.entries.extend(additions.entries);
        validate_linked_imports(imports, &links)?;
        Ok(links)
    }

    fn linked_components(
        &self,
        consumer: &str,
        identity: Option<&Arc<()>>,
        imports: &[String],
        claimed: ClaimedLinks<'_>,
        targets: &[Loaded],
        components: &BTreeMap<String, LoadedComponent>,
    ) -> Result<LinkTable, LifecycleError> {
        self.linked_components_with(
            consumer,
            identity,
            imports,
            claimed,
            ComponentTargets {
                handles: targets,
                components,
                prospective: None,
            },
        )
    }

    fn linked_components_with(
        &self,
        consumer: &str,
        identity: Option<&Arc<()>>,
        imports: &[String],
        mut claimed: ClaimedLinks<'_>,
        targets: ComponentTargets<'_>,
    ) -> Result<LinkTable, LifecycleError> {
        for target in targets.handles {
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
            let component = targets
                .components
                .get(target.name())
                .filter(|component| Arc::ptr_eq(&component.identity, &target.identity))
                .ok_or(LifecycleError::Unloaded)?;
            for import in imports
                .iter()
                .filter(|import| targets.exports_interface(component, import))
            {
                if claimed.conflicts_with(import) {
                    return Err(LifecycleError::LinkConflict {
                        interface: import.clone(),
                    });
                }
                claimed.additions.entries.insert(
                    import.clone(),
                    LinkedProvider::Component(ComponentLink {
                        name: component.name.clone(),
                        identity: component.identity.clone(),
                        validated_generation: component.generation.validation_identity.clone(),
                    }),
                );
            }
        }
        Ok(claimed.additions)
    }

    /// Returns generated handles for every component exporting `I`.
    ///
    /// Like [`Loaded::get`], this leaves out a component that exports a compatible release of
    /// `I` but lacks one of the functions `I` declares, or exports it in an incompatible shape.
    #[must_use]
    pub fn all<I: InterfaceHandle>(&self) -> Vec<(Loaded, I)> {
        let expected = I::__signatures();
        self.lock_components()
            .values()
            .filter(|component| component.serves_handle(I::INTERFACE, &expected).is_ok())
            .map(|component| {
                let loaded = Loaded {
                    app: self.clone(),
                    name: component.name.clone(),
                    identity: component.identity.clone(),
                };
                let handle = Handle::for_loaded(self.clone(), component, I::INTERFACE);
                (loaded, I::from_loaded(handle))
            })
            .collect()
    }

    fn relink_loaded(
        &self,
        name: &str,
        identity: &Arc<()>,
        provided: Provided,
    ) -> Result<(), LifecycleError> {
        let components = self.lock_components();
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
        let provider_interface = provided
            .interfaces(&*self.0.engine)
            .map_err(|provider| LifecycleError::UnsupportedLink { provider })?
            .first()
            .copied()
            .unwrap_or("host provider")
            .to_owned();
        let target = provided.event_target();
        let replacement = linked_providers(vec![provided], &*self.0.engine, &imports)?;
        if !imports
            .iter()
            .any(|import| replacement.serves(import).is_some())
        {
            return Err(LifecycleError::NoMatchingImports {
                component: provider_interface,
            });
        }
        let interfaces = sorted_link_interfaces(replacement.entries.keys().map(String::as_str));
        let mut next = linked_imports_from(component);
        next.links.replace_with(&replacement);
        validate_linked_imports(&next.imports, &next.links)?;
        validate_link_signatures(&*component.generation.compiled, &next.links, &components)?;
        self.publish_relink(components, name, next.links, interfaces, target)
    }

    fn relink_component_loaded(
        &self,
        name: &str,
        identity: &Arc<()>,
        target: &Loaded,
    ) -> Result<(), LifecycleError> {
        let components = self.lock_components();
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
                links: &LinkTable::default(),
                additions: LinkTable::default(),
            },
            std::slice::from_ref(target),
            &components,
        )?;
        if replacement.entries.is_empty() {
            return Err(LifecycleError::NoMatchingImports {
                component: target.name().to_owned(),
            });
        }
        let interfaces = sorted_link_interfaces(replacement.entries.keys().map(String::as_str));
        let event_target = LinkTarget::Component {
            component: target.name.clone(),
        };
        let mut next = linked_imports_from(component);
        next.links.replace_with(&replacement);
        validate_linked_imports(&next.imports, &next.links)?;
        validate_link_signatures(&*component.generation.compiled, &next.links, &components)?;
        self.publish_relink(components, name, next.links, interfaces, event_target)
    }

    fn publish_relink(
        &self,
        mut components: MutexGuard<'_, BTreeMap<String, LoadedComponent>>,
        name: &str,
        links: LinkTable,
        interfaces: Vec<Arc<str>>,
        target: LinkTarget,
    ) -> Result<(), LifecycleError> {
        let component = components.get_mut(name).ok_or(LifecycleError::Unloaded)?;
        let retired = std::mem::replace(&mut component.links, links);
        let ticket = self.next_lifecycle_event();
        drop(components);
        self.emit_lifecycle([PendingLifecycleEvent::retiring(
            ticket,
            Event::Relink {
                component: Arc::from(name),
                interfaces,
                target,
            },
            retired,
            None,
        )]);
        Ok(())
    }

    /// Calls a component export as the invocation `context` names, which
    /// [`Self::new_invocation`] makes.
    #[cfg_attr(
        target_family = "wasm",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "call targets use the engine-neutral Arc contract while browser calls stay on one thread"
        )
    )]
    async fn call_with_context(
        &self,
        component: &str,
        binding: ExportBinding<'_>,
        interface: &str,
        function: Arc<str>,
        args: Vals,
        context: InvocationContext,
    ) -> Result<Vals, CallError> {
        let in_flight = InFlight::new(
            self.clone(),
            CallContext::new(Caller::Host, context.clone()),
            &args,
        );
        let export = self
            .check_call_depth(&context)
            .and_then(|()| self.export_to_call(component, binding, interface, &function));
        let (imports, settings, signature) = match export {
            Ok(export) => export,
            Err(error) => return in_flight.settle(Err(error)),
        };
        let component_name = imports.component.clone();
        let context = settings.apply(&context);
        let call = call_for_invocation(
            &context,
            Call::new(Caller::Host, component_name.clone(), signature, args),
        );
        let invocation = context.invocation_id();
        let liveness = context.liveness().clone();
        let target = ComponentTarget::new(imports, context, false)
            .delivering_to(in_flight.delivery().clone());
        self.dispatch_settled(
            Arc::new(target),
            call,
            liveness,
            invocation,
            Some(in_flight),
        )
        .await
    }

    /// Looks up the loaded version of `component` that a host call to `function` runs on, with
    /// the function's signature.
    fn export_to_call(
        &self,
        component: &str,
        binding: ExportBinding<'_>,
        interface: &str,
        function: &str,
    ) -> Result<(GenerationImports, LinkSettings, Arc<Signature>), CallError> {
        let components = self.lock_components();
        let loaded = components
            .get(component)
            .filter(|loaded| binding.matches(&loaded.identity))
            .ok_or_else(|| {
                CallError::unavailable(format!("component `{component}` was unloaded"))
            })?;
        let resolved = loaded.export_name(interface).ok_or_else(|| {
            CallError::unavailable(format!(
                "component `{component}` does not export `{interface}`"
            ))
        })?;
        let signature = loaded
            .generation
            .compiled
            .export_signature(&resolved, function)
            .ok_or_else(|| {
                if binding.expected_signature().is_some() {
                    CallError::unavailable(format!(
                        "component `{component}` no longer exports function `{resolved}.{function}`"
                    ))
                } else {
                    CallError::refused(format!("unknown component export `{resolved}.{function}`"))
                }
            })?;
        if binding.expected_signature().is_some_and(|expected| {
            !Arc::ptr_eq(expected, &signature)
                && expected
                    .mismatch(&signature, interfaces_compatible)
                    .is_some()
        }) {
            return Err(CallError::unavailable(format!(
                "function `{resolved}.{function}` changed signature after reload"
            )));
        }
        Ok((
            GenerationImports::new(self, loaded),
            LinkSettings::of(loaded),
            signature,
        ))
    }

    #[cfg_attr(
        target_family = "wasm",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "import targets use the engine-neutral Arc contract while browser calls stay on one thread"
        )
    )]
    async fn call_import(
        &self,
        caller: &GenerationImports,
        context: InvocationContext,
        interface: Arc<str>,
        function: Arc<str>,
        args: Vals,
    ) -> Result<Vals, CallError> {
        let context = self.ensure_invocation_id(context)?;
        let cx = CallContext::new(Caller::Component(caller.component.clone()), context.clone());
        let in_flight = InFlight::new(self.clone(), cx, &args);
        let result = self
            .route_import(
                caller,
                context,
                interface,
                function,
                args,
                in_flight.delivery(),
            )
            .await;
        in_flight.settle(result)
    }

    #[cfg_attr(
        target_family = "wasm",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "import targets use the engine-neutral Arc contract while browser calls stay on one thread"
        )
    )]
    async fn route_import(
        &self,
        caller: &GenerationImports,
        context: InvocationContext,
        interface: Arc<str>,
        function: Arc<str>,
        args: Vals,
        delivery: &Delivery,
    ) -> Result<Vals, CallError> {
        let (destination, signature, target, invocation): (_, _, Arc<dyn CallTarget>, _) =
            match self.resolve_call_import(caller, &interface, &function)? {
                (
                    ResolvedImport::Host {
                        provider,
                        signatures,
                    },
                    expected,
                ) => (
                    HOST.clone(),
                    signatures
                        .iter()
                        .find(|signature| signature.function() == function.as_ref())
                        .cloned()
                        .or(expected)
                        .ok_or_else(|| missing_signature(&interface, &function))?,
                    Arc::new(HostTarget {
                        check: IssuerCheck {
                            app: self.clone(),
                            host: provider,
                            caller: Caller::Component(caller.component.clone()),
                            invocation: context.clone(),
                        },
                        delivery: delivery.clone(),
                        context: context.clone(),
                    }),
                    None,
                ),
                (
                    ResolvedImport::Component {
                        callee,
                        interface,
                        settings,
                        generation_changed,
                    },
                    expected,
                ) => {
                    let name = callee.component.clone();
                    let expected =
                        expected.ok_or_else(|| missing_signature(&interface, &function))?;
                    let context = settings
                        .apply(&context.descend())
                        .with_invocation_id(self.next_invocation_id()?);
                    self.check_call_depth(&context)?;
                    let invocation = context
                        .invocation_id()
                        .map(|invocation| (invocation, context.liveness().clone()));
                    let provided = callee
                        .compiled
                        .export_signature(&interface, &function)
                        .ok_or_else(|| linked_function_unavailable(&name, &interface, &function))?;
                    if generation_changed
                        && expected
                            .mismatch(&provided, interfaces_compatible)
                            .is_some()
                    {
                        return Err(linked_function_unavailable(&name, &interface, &function));
                    }
                    (
                        name,
                        provided,
                        Arc::new(ComponentTarget::new(callee, context, true)),
                        invocation,
                    )
                }
            };
        let call = call_for_invocation(
            &context,
            Call::new(
                Caller::Component(caller.component.clone()),
                destination,
                signature,
                args,
            ),
        );
        let (liveness, invocation) = match invocation {
            Some((invocation, liveness)) => (liveness, Some(invocation)),
            None => (context.liveness().child(), None),
        };
        self.dispatch(target, call, liveness, invocation).await
    }

    #[cfg_attr(
        target_family = "wasm",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "engine import targets use Arc on native and remain single-threaded in browsers"
        )
    )]
    async fn call_engine_import(
        &self,
        call: EngineCall,
        caller: &GenerationImports,
    ) -> Result<Vals, CallError> {
        let (context, _caller, interface, function, args, facts, target) = call.into_parts();
        self.validate_engine_import(caller, &interface)
            .map_err(|error| resolution_call_error(&interface, error))?;
        let context = self.ensure_invocation_id(context)?;
        let signature = caller
            .compiled
            .import_signature(&interface, &function)
            .ok_or_else(|| missing_signature(&interface, &function))?;
        let call = call_for_invocation(
            &context,
            Call::new(
                Caller::Component(caller.component.clone()),
                HOST.clone(),
                signature,
                args,
            )
            .with_engine_facts(facts),
        );
        let liveness = context.liveness().child();
        self.dispatch(
            Arc::new(EngineTarget { target, context }),
            call,
            liveness,
            None,
        )
        .await
    }

    fn validate_engine_import(
        &self,
        caller: &GenerationImports,
        interface: &str,
    ) -> Result<(), ResolveError> {
        let components = self.lock_components();
        match linked_provider(&components, caller, interface)? {
            #[cfg(feature = "wasi")]
            (_, LinkedProvider::Engine { .. }) => Ok(()),
            _ => Err(ResolveError::Missing),
        }
    }

    fn drop_host_resource(&self, cx: &CallContext, resource: Resource) -> Result<(), CallError> {
        let provider = HostProvider::issuer_of(&resource).ok_or_else(|| unissued(&resource))?;
        self.drop_at(cx, &provider, resource)
    }

    fn drop_at(
        &self,
        cx: &CallContext,
        provider: &Arc<dyn Provider>,
        resource: Resource,
    ) -> Result<(), CallError> {
        self.emit_resource_drop(
            cx.invocation_id()
                .ok_or_else(|| CallError::trap("resource drop has no invocation id"))?,
            &resource,
        );
        provider.drop_resource(cx, resource)
    }

    /// Drops owned handles that never reached a provider, at their issuers, and adds any drop
    /// that fails to `error`.
    fn release_resources(
        &self,
        cx: &CallContext,
        resources: Vec<Resource>,
        error: CallError,
    ) -> CallError {
        let mut panics = CleanupPanics::default();
        let error = self
            .drop_stranded(cx, resources, &mut panics)
            .into_iter()
            .fold(error, CallError::with_cleanup_error);
        panics.finish();
        error
    }

    /// Drops owned handles at their issuers when there is no error left to report a failed drop
    /// in; middleware still sees each drop attempted.
    fn drop_unreported(&self, cx: &CallContext, resources: Vec<Resource>) {
        let mut panics = CleanupPanics::default();
        drop(self.drop_stranded(cx, resources, &mut panics));
        panics.finish();
    }

    /// Drops owned handles that never reached a provider, at their issuers, and returns the drops
    /// that failed. A drop that panics leaves the others to run.
    fn drop_stranded(
        &self,
        cx: &CallContext,
        resources: Vec<Resource>,
        panics: &mut CleanupPanics,
    ) -> Vec<CallError> {
        resources
            .into_iter()
            .filter_map(|resource| {
                let provider = HostProvider::issuer_of(&resource)?;
                panics.run(|| self.drop_at(cx, &provider, resource))?.err()
            })
            .collect()
    }

    fn emit_engine_event(&self, event: EngineEvent) {
        match event {
            EngineEvent::ResourceDrop {
                invocation,
                resource,
            } => self.emit_resource_drop(invocation, &resource),
            EngineEvent::ChannelOpen {
                invocation,
                stream,
                direction,
            } => self.emit(&Event::ChannelOpen {
                invocation,
                stream,
                direction,
            }),
            EngineEvent::ChannelClose {
                invocation,
                stream,
                direction,
            } => self.emit(&Event::ChannelClose {
                invocation,
                stream,
                direction,
            }),
        }
    }

    fn emit_resource_drop(&self, invocation: InvocationId, resource: &Resource) {
        self.emit(&Event::ResourceDrop {
            invocation,
            interface: Arc::from(resource.interface()),
            resource: Arc::from(resource.name()),
            id: resource.id(),
        });
    }

    /// Runs `call` through the middleware chain to `target`.
    ///
    /// Dropping the returned future before it finishes cancels `liveness`, which every call made
    /// on behalf of this one descends from.
    fn dispatch(
        &self,
        target: Arc<dyn CallTarget>,
        call: Call,
        liveness: Liveness,
        invocation: Option<InvocationId>,
    ) -> Dispatched {
        self.dispatch_settled(target, call, liveness, invocation, None)
    }

    /// Runs `call` through the middleware chain to `target`, and settles the handles `in_flight`
    /// tracks before the invocation ends, so middleware sees their drops within it.
    fn dispatch_settled(
        &self,
        target: Arc<dyn CallTarget>,
        call: Call,
        liveness: Liveness,
        invocation: Option<InvocationId>,
        in_flight: Option<InFlight>,
    ) -> Dispatched {
        let invocation = invocation.map(|invocation| {
            let component = call.shared_callee();
            self.emit(&Event::InvocationStart {
                invocation,
                component: component.clone(),
            });
            (invocation, component)
        });
        let running =
            crate::Next::new(self.0.middleware.clone(), target, liveness.clone()).run(call);
        let running = match in_flight {
            Some(in_flight) => Box::pin(async move { in_flight.settle(running.await) }),
            None => running,
        };
        Dispatched {
            app: self.clone(),
            running: Some(running),
            liveness,
            invocation,
        }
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

    fn new_invocation(&self, context: &InvocationContext) -> Result<InvocationContext, CallError> {
        Ok(context.with_invocation_id(self.next_invocation_id()?))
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

    /// Delivers `event` to every middleware even when a hook panics, keeping the first panic.
    fn emit_catching(&self, event: &Event, panics: &mut CleanupPanics) {
        for middleware in self.0.middleware.iter() {
            panics.run(|| middleware.event(event));
        }
    }

    fn next_lifecycle_event(&self) -> u64 {
        self.0
            .lifecycle_events
            .next_ticket
            .fetch_add(1, Ordering::Relaxed)
    }

    fn emit_lifecycle(&self, events: impl IntoIterator<Item = PendingLifecycleEvent>) {
        let should_drain = {
            let mut state = lock_or_recover(&self.0.lifecycle_events.state);
            for event in events {
                state.pending.insert(event.ticket, event);
            }
            let next = state.next_delivery;
            if state.draining || !state.pending.contains_key(&next) {
                false
            } else {
                state.draining = true;
                true
            }
        };
        if should_drain {
            self.drain_lifecycle_events();
        }
    }

    fn drain_lifecycle_events(&self) {
        let mut panics = CleanupPanics::default();
        loop {
            let pending = {
                let mut state = lock_or_recover(&self.0.lifecycle_events.state);
                let next = state.next_delivery;
                let pending = state.pending.remove(&next);
                if pending.is_none() {
                    state.draining = false;
                }
                pending
            };
            let Some(mut pending) = pending else {
                break;
            };
            let delivery = LifecycleEventDelivery {
                events: &self.0.lifecycle_events,
                ticket: pending.ticket,
            };
            drop_retired(&mut pending.retired, &mut panics);
            self.emit_catching(&pending.event, &mut panics);
            drop(delivery);
        }
        panics.finish();
    }

    fn resolve_call_import(
        &self,
        caller: &GenerationImports,
        requested: &str,
        function: &str,
    ) -> Result<(ResolvedImport, Option<Arc<Signature>>), CallError> {
        let components = self.lock_components();
        let expected = caller.compiled.import_signature(requested, function);
        let resolved = Self::resolve_import_from(&components, caller, requested)
            .map_err(|error| resolution_call_error(requested, error))?;
        Ok((resolved, expected))
    }

    fn resolve_import_from(
        components: &BTreeMap<String, LoadedComponent>,
        caller: &GenerationImports,
        requested: &str,
    ) -> Result<ResolvedImport, ResolveError> {
        let (linked_interface, provider) = linked_provider(components, caller, requested)?;
        match provider {
            LinkedProvider::Host {
                provider,
                signatures,
            } => Ok(ResolvedImport::Host {
                provider: provider.clone(),
                signatures: signatures.clone(),
            }),
            LinkedProvider::Component(target) => {
                let component = components
                    .get(target.name.as_ref())
                    .filter(|component| Arc::ptr_eq(&component.identity, &target.identity))
                    .ok_or_else(|| ResolveError::ComponentUnloaded(target.name.to_string()))?;
                Ok(ResolvedImport::Component {
                    interface: component.export_name(linked_interface).ok_or_else(|| {
                        ResolveError::MissingLinkedExport {
                            component: target.name.to_string(),
                            interface: linked_interface.to_owned(),
                        }
                    })?,
                    callee: GenerationImports::new(&caller.app, component),
                    settings: LinkSettings::of(component),
                    generation_changed: !Arc::ptr_eq(
                        &component.generation.validation_identity,
                        &target.validated_generation,
                    ),
                })
            }
            #[cfg(feature = "wasi")]
            LinkedProvider::Engine { .. } => Err(ResolveError::Missing),
        }
    }

    fn lock_components(&self) -> MutexGuard<'_, BTreeMap<String, LoadedComponent>> {
        match self.0.components.lock() {
            Ok(components) => components,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// A call on its way through the middleware chain, which reports how it ended exactly once.
///
/// Finishing reports the call's own outcome. Dropping it first cancels its liveness, then drops
/// the rest of the chain, so calls nested inside end before it, and reports a cancellation. A
/// panic during that cleanup is resumed once the cleanup is complete, unless the call was dropped
/// by an unwind already in progress, which then carries on with its own panic.
/// Polling it again after it finished is a contract violation: debug builds panic, and release
/// builds stay pending and report nothing.
struct Dispatched {
    app: App,
    liveness: Liveness,
    invocation: Option<(InvocationId, Arc<str>)>,
    running: Option<BoxFuture<'static, Result<Response, CallError>>>,
}

impl Dispatched {
    fn take_end(&mut self, outcome: InvocationOutcome) -> Option<Event> {
        let (invocation, component) = self.invocation.take()?;
        Some(Event::InvocationEnd {
            invocation,
            component,
            outcome,
        })
    }
}

impl Future for Dispatched {
    type Output = Result<Vals, CallError>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        debug_assert!(
            self.running.is_some(),
            "a dispatched call was polled after it finished"
        );
        let Some(running) = self.running.as_mut() else {
            return Poll::Pending;
        };
        let result = std::task::ready!(running.as_mut().poll(context))
            .and_then(|response| Ok(response.into_checked_values()?));
        self.running = None;
        let outcome = if result.is_err() && self.liveness.is_cancelled() {
            InvocationOutcome::Cancelled
        } else {
            InvocationOutcome::of(&result)
        };
        if let Some(end) = self.take_end(outcome) {
            self.app.emit(&end);
        }
        Poll::Ready(result)
    }
}

impl Drop for Dispatched {
    fn drop(&mut self) {
        let Some(running) = self.running.take() else {
            return;
        };
        self.liveness.cancel();
        let mut panics = CleanupPanics::default();
        panics.run(|| drop(running));
        if let Some(end) = self.take_end(InvocationOutcome::Cancelled) {
            self.app.emit_catching(&end, &mut panics);
        }
        panics.finish();
    }
}

enum ResolveError {
    Missing,
    CallerUnloaded(String),
    ImportPruned(String),
    MissingLinkedExport {
        component: String,
        interface: String,
    },
    ComponentUnloaded(String),
}

fn linked_provider<'a>(
    components: &'a BTreeMap<String, LoadedComponent>,
    caller: &GenerationImports,
    requested: &str,
) -> Result<(&'a str, &'a LinkedProvider), ResolveError> {
    let component = components
        .get(caller.component.as_ref())
        .filter(|component| Arc::ptr_eq(&component.identity, &caller.identity))
        .ok_or_else(|| ResolveError::CallerUnloaded(caller.component.to_string()))?;
    component.links.serves(requested).ok_or_else(|| {
        if Arc::ptr_eq(
            &component.generation.validation_identity,
            &caller.generation,
        ) {
            ResolveError::Missing
        } else {
            ResolveError::ImportPruned(caller.component.to_string())
        }
    })
}

enum ResolvedImport {
    Host {
        provider: HostProvider,
        signatures: Arc<[Arc<Signature>]>,
    },
    Component {
        callee: GenerationImports,
        interface: Arc<str>,
        settings: LinkSettings,
        generation_changed: bool,
    },
}

#[derive(Clone, Copy)]
enum ExportBinding<'a> {
    Loaded(&'a Arc<()>),
    Handle(&'a Arc<()>, Option<&'a Arc<Signature>>),
}

impl<'a> ExportBinding<'a> {
    fn matches(self, identity: &Arc<()>) -> bool {
        match self {
            Self::Loaded(expected) | Self::Handle(expected, _) => Arc::ptr_eq(expected, identity),
        }
    }

    const fn expected_signature(self) -> Option<&'a Arc<Signature>> {
        match self {
            Self::Loaded(_) => None,
            Self::Handle(_, signature) => signature,
        }
    }
}

fn resolution_call_error(interface: &str, error: ResolveError) -> CallError {
    match error {
        ResolveError::Missing => CallError::unavailable(format!("no provider for `{interface}`")),
        ResolveError::CallerUnloaded(component) => CallError::unavailable(format!(
            "import `{interface}` of component `{component}` is unavailable because the component was unloaded"
        )),
        ResolveError::ImportPruned(component) => CallError::unavailable(format!(
            "import `{interface}` of component `{component}` is unavailable because it was reloaded without `{interface}`"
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

fn unissued(resource: &Resource) -> CallError {
    CallError::unavailable(format!(
        "resource `{}/{}#{}` was not issued by a linked provider",
        resource.interface(),
        resource.name(),
        resource.id()
    ))
}

fn missing_signature(interface: &str, function: &str) -> CallError {
    CallError::unavailable(format!(
        "missing function signature `{interface}.{function}`"
    ))
}

fn linked_function_unavailable(component: &str, interface: &str, function: &str) -> CallError {
    CallError::unavailable(format!(
        "linked component `{component}` no longer provides `{interface}.{function}`"
    ))
}

struct GenerationImports {
    app: App,
    component: Arc<str>,
    identity: Arc<()>,
    generation: Arc<()>,
    compiled: Arc<dyn CompiledComponent>,
}

impl GenerationImports {
    fn new(app: &App, component: &LoadedComponent) -> Self {
        Self {
            app: app.clone(),
            component: component.name.clone(),
            identity: component.identity.clone(),
            generation: component.generation.validation_identity.clone(),
            compiled: component.generation.compiled.clone(),
        }
    }
}

impl ImportDispatcher for GenerationImports {
    fn call(
        &self,
        context: InvocationContext,
        _caller: Arc<str>,
        interface: Arc<str>,
        function: Arc<str>,
        args: Vals,
    ) -> BoxFuture<'_, Result<Vals, CallError>> {
        Box::pin(
            self.app
                .call_import(self, context, interface, function, args),
        )
    }

    fn call_engine(&self, call: EngineCall) -> BoxFuture<'_, Result<Vals, CallError>> {
        Box::pin(self.app.call_engine_import(call, self))
    }

    fn drop_resource(
        &self,
        context: InvocationContext,
        _caller: Arc<str>,
        resource: Resource,
    ) -> Result<(), CallError> {
        let context = self.app.ensure_invocation_id(context)?;
        let context = CallContext::new(Caller::Component(self.component.clone()), context);
        self.app.drop_host_resource(&context, resource)
    }

    fn emit(&self, event: EngineEvent) {
        self.app.emit_engine_event(event);
    }
}

struct HostTarget {
    check: IssuerCheck,
    delivery: Delivery,
    context: InvocationContext,
}

impl CallTarget for HostTarget {
    fn call(&self, mut call: Call) -> BoxFuture<'static, Result<Response, CallError>> {
        let check = self.check.clone();
        let delivery = self.delivery.clone();
        let invocation = self.context.with_extensions(call.extensions().clone());
        Box::pin(async move {
            let signature = call.shared_signature();
            check.refuse_foreign(call.interface(), call.raw_args())?;
            check.check_streams(
                signature.interface(),
                call.raw_args_mut(),
                signature.params().iter().map(|(_, ty)| ty),
            );
            delivery.mark();
            let context = CallContext::new(call.caller().clone(), invocation);
            let mut response = check.host.get().call(&context, call).await?;
            record_issuer(
                response.values_mut(),
                signature.result(),
                check.host.issuer(),
            );
            delivery.record_returned(response.values_mut());
            Ok(response)
        })
    }
}

/// A component a call is on its way to.
///
/// The call is pinned to a version when the chain reaches this target and it looks the component
/// up, just before instantiating it, not when the call started. A call parked in middleware across
/// a reload therefore runs the new version, and one parked across an unload never instantiates
/// the component it no longer has. The WASI settings captured when the call started stay with it
/// unless its version changed: a reload's links belong to the version it installs, so the call
/// then takes both from that version.
struct ComponentTarget {
    app: App,
    component: Arc<str>,
    identity: Arc<()>,
    dispatched_generation: Arc<()>,
    context: InvocationContext,
    component_boundary: bool,
    delivery: Option<Delivery>,
}

impl ComponentTarget {
    /// Starts a call towards `callee`, keeping only its identity and version so that a parked
    /// call does not keep that version alive.
    fn new(
        callee: GenerationImports,
        context: InvocationContext,
        component_boundary: bool,
    ) -> Self {
        Self {
            app: callee.app,
            component: callee.component,
            identity: callee.identity,
            dispatched_generation: callee.generation,
            context,
            component_boundary,
            delivery: None,
        }
    }

    /// Records in `delivery` when the call reaches the component and the handles it returns.
    fn delivering_to(mut self, delivery: Delivery) -> Self {
        self.delivery = Some(delivery);
        self
    }

    /// Looks up the version `call` runs on, refusing a call that version can no longer serve.
    fn reached(&self, call: &Call) -> Result<Reached, CallError> {
        let context = self.context.with_extensions(call.extensions().clone());
        let components = self.app.lock_components();
        let loaded = components
            .get(self.component.as_ref())
            .filter(|loaded| Arc::ptr_eq(&loaded.identity, &self.identity))
            .ok_or_else(|| {
                CallError::unavailable(format!("component `{}` was unloaded", self.component))
            })?;
        let current = GenerationImports::new(&self.app, loaded);
        if Arc::ptr_eq(&current.generation, &self.dispatched_generation) {
            return Ok(Reached {
                interface: call.signature().interface_arc(),
                imports: current,
                context,
            });
        }
        let no_longer_exported = || {
            CallError::unavailable(format!(
                "component `{}` no longer exports function `{}.{}`",
                self.component,
                call.interface(),
                call.function()
            ))
        };
        let interface = loaded
            .export_name(call.interface())
            .ok_or_else(no_longer_exported)?;
        let provided = current
            .compiled
            .export_signature(&interface, call.function())
            .ok_or_else(no_longer_exported)?;
        if call
            .signature()
            .mismatch(&provided, interfaces_compatible)
            .is_some()
        {
            return Err(CallError::unavailable(format!(
                "function `{interface}.{}` changed signature after reload",
                call.function()
            )));
        }
        Ok(Reached {
            imports: current,
            interface,
            context: LinkSettings::of(loaded).apply(&context),
        })
    }
}

/// The version a call reached, the name that version exports the call's interface under, and
/// the context to run the call in.
struct Reached {
    imports: GenerationImports,
    interface: Arc<str>,
    context: InvocationContext,
}

struct EngineTarget {
    target: Arc<dyn ImportTarget>,
    context: InvocationContext,
}

impl CallTarget for EngineTarget {
    fn call(&self, call: Call) -> BoxFuture<'static, Result<Response, CallError>> {
        let context = self.context.with_extensions(call.extensions().clone());
        let signature = call.shared_signature();
        let (args, facts) = call.into_engine_parts();
        let Some(facts) = facts else {
            return Box::pin(async {
                Err(CallError::refused(
                    "engine call was rebuilt without its host facts",
                ))
            });
        };
        let result = self
            .target
            .call(EngineTargetCall::new(context, args, facts));
        Box::pin(async move { Ok(Response::new(signature, result.await?)) })
    }
}

impl CallTarget for ComponentTarget {
    #[cfg_attr(
        target_family = "wasm",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "import dispatchers use the engine-neutral Arc contract while browser calls stay on one thread"
        )
    )]
    fn call(&self, call: Call) -> BoxFuture<'static, Result<Response, CallError>> {
        let component = self.component.clone();
        let component_boundary = self.component_boundary;
        if component_boundary && !values_are_plain(call.raw_args()) {
            return Box::pin(async {
                Err(CallError::refused(
                    "only plain values can cross between components",
                ))
            });
        }
        let reached = self.reached(&call);
        let delivery = self.delivery.clone();
        Box::pin(async move {
            let Reached {
                imports,
                interface,
                context,
            } = reached?;
            let compiled = imports.compiled.clone();
            let signature = call.shared_signature();
            let (_, function, args) = call.into_target_parts();
            if let Some(delivery) = &delivery {
                delivery.mark();
            }
            let mut result = compiled
                .call(
                    Arc::new(imports),
                    context,
                    component,
                    interface,
                    function,
                    args,
                )
                .await?;
            if let Some(delivery) = &delivery {
                delivery.record_returned(&result);
            }
            if component_boundary && !values_are_plain(&result) {
                return Err(CallError::refused(
                    "only plain values can cross between components",
                ));
            }
            pin_streams(&mut result, &compiled)?;
            Ok(Response::new(signature, result))
        })
    }
}

fn pin_streams(values: &mut [Val], compiled: &Arc<dyn CompiledComponent>) -> Result<(), CallError> {
    try_for_each_leaf_mut(values, &mut |value| match value {
        Val::Stream(stream) => stream.pin_generation(compiled.clone()),
        _ => Ok(()),
    })
}

fn values_are_plain(values: &[Val]) -> bool {
    find_leaf(values, &|value| {
        !matches!(
            value,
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
                | Val::Flags(_)
        )
    })
    .is_none()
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
    identity: Arc<()>,
    signatures: Arc<[Arc<Signature>]>,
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
    #[cfg_attr(
        target_family = "wasm",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "generated handles share one lease through Arc on both native and browser engines"
        )
    )]
    fn for_loaded(app: App, component: &LoadedComponent, interface: &'static str) -> Self {
        let signatures = component
            .generation
            .compiled
            .export_signatures()
            .into_iter()
            .filter(|signature| interfaces_compatible(interface, signature.interface()))
            .collect();
        let key = (IdentityKey(component.identity.clone()), interface);
        *lock_or_recover(&app.0.handle_counts)
            .entry(key.clone())
            .or_default() += 1;
        Self {
            _lease: Arc::new(HandleLease {
                app: app.0.clone(),
                key,
            }),
            app,
            component: component.name.clone(),
            identity: component.identity.clone(),
            signatures,
            context: InvocationContext::default(),
        }
    }

    /// Returns a copy with one value attached to its calls.
    #[doc(hidden)]
    #[must_use]
    pub fn with<T: Any + Clone + HostBound>(&self, value: T) -> Self {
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
        self.call_as(self.new_invocation()?, interface, function, args)
            .await
    }

    fn new_invocation(&self) -> Result<InvocationContext, CallError> {
        self.app.new_invocation(&self.context)
    }

    async fn call_as(
        &self,
        context: InvocationContext,
        interface: &str,
        function: &'static str,
        args: Vals,
    ) -> Result<Vals, CallError> {
        let expected = self
            .signatures
            .iter()
            .find(|signature| signature.function() == function);
        self.app
            .call_with_context(
                &self.component,
                ExportBinding::Handle(&self.identity, expected),
                interface,
                Arc::from(function),
                args,
                context,
            )
            .await
    }
}

struct HandleLease {
    app: Arc<AppInner>,
    key: (IdentityKey, &'static str),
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

impl PendingLifecycleEvent {
    fn new(ticket: u64, event: Event) -> Self {
        Self {
            ticket,
            event,
            retired: RetiredLifecycleValues::default(),
        }
    }

    fn retiring(
        ticket: u64,
        event: Event,
        links: LinkTable,
        generation: Option<Arc<Generation>>,
    ) -> Self {
        Self {
            ticket,
            event,
            retired: RetiredLifecycleValues {
                links: Some(links),
                generation,
            },
        }
    }
}

impl Drop for LifecycleEventDelivery<'_> {
    fn drop(&mut self) {
        let mut state = lock_or_recover(&self.events.state);
        state.next_delivery = self.ticket.wrapping_add(1);
    }
}

fn drop_retired(retired: &mut RetiredLifecycleValues, panics: &mut CleanupPanics) {
    if let Some(links) = retired.links.take() {
        panics.run(|| drop(links));
    }
    if let Some(generation) = retired.generation.take() {
        panics.run(|| drop(generation));
    }
}

/// An awaitable component load with its explicit links.
///
/// Use this builder to make one component's host and component capabilities visible at its load
/// site. Awaiting it checks every import and returns a [`Loaded`] handle.
#[must_use = "a component is not loaded until this builder is awaited"]
pub struct Load<'a> {
    app: &'a App,
    name: String,
    component: Component,
    links: Vec<Provided>,
    component_links: Vec<Loaded>,
}

impl Load<'_> {
    /// Links a host provider only to this component's compatible imports.
    ///
    /// Link a clone separately to share a provider with another component. Overlapping links are
    /// reported as [`LifecycleError::LinkConflict`] when the load is awaited.
    pub fn link(mut self, provided: impl Into<Provided>) -> Self {
        self.links.push(provided.into());
        self
    }

    /// Links imports to the compatible exports of an already [`Loaded`] component.
    ///
    /// Use this when one component imports an interface exported by another. The target must be
    /// loaded first. Calls resolve the target at call time, follow target reloads, and pass through
    /// middleware.
    ///
    /// ```
    /// # use wasm_junction::{App, Component, LifecycleError, Loaded};
    /// # async fn load_writer(
    /// #     app: &App,
    /// #     component: Component,
    /// #     translator: &Loaded,
    /// # ) -> Result<Loaded, LifecycleError> {
    /// app.load("writer", component)
    ///     .link_component(translator)
    ///     .await
    /// # }
    /// ```
    ///
    pub fn link_component(mut self, component: &Loaded) -> Self {
        self.component_links.push(component.clone());
        self
    }

    /// Packages a reusable bundle of provider or component links as a plain function.
    /// Prefer `apply` when the same setup is reused at several load sites.
    ///
    /// ```
    /// use wasm_junction::{CallContext, CallError, Load};
    ///
    /// wasm_junction::bindgen!({ path: "tests/fixtures/app-journal/wit" });
    ///
    /// #[derive(Clone, Copy)]
    /// struct Journal;
    ///
    /// impl notes::Host for Journal {
    ///     fn read(&self, _cx: &CallContext, name: String) -> Result<String, CallError> {
    ///         Ok(format!("contents of {name}"))
    ///     }
    /// }
    ///
    /// impl clock::Host for Journal {
    ///     fn now(&self, _cx: &CallContext) -> Result<u64, CallError> {
    ///         Ok(1_700_000_000)
    ///     }
    /// }
    ///
    /// fn journal_links(load: Load<'_>) -> Load<'_> {
    ///     load.link(notes::provider(Journal)).link(clock::provider(Journal))
    /// }
    ///
    /// # fn prepare(app: &wasm_junction::App, component: wasm_junction::Component) {
    /// let pending = app.load("summarizer", component).apply(journal_links);
    /// # let _ = pending;
    /// # }
    /// ```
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
/// Use it for export lookup, untyped calls, link changes, reloads, and explicit unloads. It follows
/// reloads but does not keep the component in use; dropping it is inert. After an unload,
/// [`Loaded::get`] returns [`LookupError::Unloaded`], relinking and awaited reloads or unloads return
/// [`LifecycleError::Unloaded`], and [`Loaded::call`] returns a [`CallError`] whose kind is
/// [`CallErrorKind::Unavailable`](crate::CallErrorKind::Unavailable).
///
/// ```no_run
/// use wasm_junction::{App, CallContext, CallError, Component};
///
/// wasm_junction::bindgen!({ path: "tests/fixtures/app-journal/wit" });
///
/// struct Host;
///
/// impl notes::Host for Host {
///     fn read(&self, _cx: &CallContext, name: String) -> Result<String, CallError> {
///         Ok(name)
///     }
/// }
///
/// impl clock::Host for Host {
///     fn now(&self, _cx: &CallContext) -> Result<u64, CallError> {
///         Ok(0)
///     }
/// }
///
/// # async fn lifecycle(component: Component, replacement: Component) -> Result<(), Box<dyn std::error::Error>> {
/// let app = App::builder().build()?;
/// let loaded = app
///     .load("summarizer", component)
///     .link(notes::provider(Host))
///     .link(clock::provider(Host))
///     .await?;
/// let summaries = loaded.get::<summaries::Summaries>()?;
/// let _summary = summaries.summarize("today").await?;
/// loaded.relink(notes::provider(Host))?;
/// loaded.reload(replacement).await?;
/// loaded.unload().await?;
/// # Ok(())
/// # }
/// ```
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

    fn current<'a>(
        &self,
        components: &'a BTreeMap<String, LoadedComponent>,
    ) -> Result<&'a LoadedComponent, LookupError> {
        components
            .get(self.name())
            .filter(|component| Arc::ptr_eq(&component.identity, &self.identity))
            .ok_or(LookupError::Unloaded)
    }

    /// Returns a generated handle for calling one exported interface.
    ///
    /// The component may export any compatible release of `I`, as long as it exports every
    /// function `I` declares with a compatible signature. A component built against an older
    /// release of `I` that lacks a function added since is refused here, rather than on the
    /// first call to that function.
    ///
    /// The typed handle follows reloads and, while alive, counts as a dependent that can prevent a
    /// breaking reload or unload. Every function in the handled interface counts as used.
    ///
    /// # Errors
    ///
    /// Returns [`LookupError::Unloaded`] after this component identity is unloaded,
    /// [`LookupError::MissingExport`] when it does not export `I`, or
    /// [`LookupError::MissingFunction`] when it lacks one of the functions `I` declares.
    pub fn get<I: InterfaceHandle>(&self) -> Result<I, LookupError> {
        let components = self.app.lock_components();
        let component = self.current(&components)?;
        component.serves_handle(I::INTERFACE, &I::__signatures())?;
        let handle = Handle::for_loaded(self.app.clone(), component, I::INTERFACE);
        Ok(I::from_loaded(handle))
    }

    #[cfg_attr(
        target_family = "wasm",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "import dispatchers use the engine-neutral Arc contract while browser calls stay on one thread"
        )
    )]
    pub(crate) fn import_dispatcher(&self) -> Result<Arc<dyn ImportDispatcher>, LookupError> {
        let components = self.app.lock_components();
        let component = self.current(&components)?;
        Ok(Arc::new(GenerationImports::new(&self.app, component)))
    }

    /// Calls an exported function without generated bindings.
    ///
    /// An owned resource handle in `args` belongs to the call. If the call fails or is dropped
    /// before it reaches the component, for example because middleware answered without calling
    /// `next`, the handle is dropped at its issuer.
    ///
    /// # Errors
    ///
    /// Returns [`CallError`] when the export is unavailable, middleware refuses the call, or the
    /// engine reports a failure. After unload, its kind is
    /// [`CallErrorKind::Unavailable`](crate::CallErrorKind::Unavailable).
    pub async fn call(
        &self,
        interface: &str,
        function: impl Into<Arc<str>>,
        args: Vals,
    ) -> Result<Vals, CallError> {
        self.app
            .call_with_context(
                self.name(),
                ExportBinding::Loaded(&self.identity),
                interface,
                function.into(),
                args,
                self.app.new_invocation(&InvocationContext::default())?,
            )
            .await
    }

    /// Starts a hot replacement while preserving links for compatible imports.
    ///
    /// Add links to the returned [`Reload`] when the replacement introduces imports. A call is
    /// pinned to a generation when it reaches this component, so calls already running inside it
    /// finish on the old generation, while calls still in middleware, such as one parked for
    /// consent, run the replacement with its WASI settings, or fail
    /// [`CallErrorKind::Unavailable`](crate::CallErrorKind::Unavailable) when a forced replacement
    /// no longer exports what they call. A call takes the replacement's WASI settings only because
    /// its version changed while it waited; a [`relink`](Self::relink) alone never changes the
    /// WASI settings of a call already under way.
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

    /// Starts explicitly unloading this component.
    ///
    /// Await the returned [`Unload`] to remove it. Dropping either this handle or the builder does
    /// not unload anything. Calls already running inside the component finish on its code; calls
    /// still in middleware fail [`CallErrorKind::Unavailable`](crate::CallErrorKind::Unavailable)
    /// when they reach it, without instantiating it.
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
    /// A generated host-provider replacement applies to the next matching import call. Each host
    /// import resolves its link when it is made, so a later import within an already running guest
    /// call can observe it. WASI settings are instead captured when a call into the component
    /// starts, so relinking a WASI provider affects the next call into the component. Middleware
    /// continues to observe every call through either replacement.
    /// Relinking cancels nothing: an import already in middleware keeps the link it resolved, so
    /// to revoke access at once, keep the revocation in middleware state that a parked call checks
    /// again when it is released.
    /// Resource handles stay with the provider that issued them: methods on an older handle fail
    /// [`CallErrorKind::Unavailable`](crate::CallErrorKind::Unavailable), and its drop still
    /// reaches that provider, even after a reload or unload.
    ///
    /// ```
    /// # use wasm_junction::{CallContext, CallError, LifecycleError, Loaded};
    /// # wasm_junction::bindgen!({
    /// #     path: "tests/fixtures/app-journal/wit",
    /// #     interfaces: ["example:journal/notes@0.1.0"]
    /// # });
    /// # struct Notes;
    /// # impl notes::Host for Notes {
    /// #     fn read(&self, _cx: &CallContext, name: String) -> Result<String, CallError> {
    /// #         Ok(name)
    /// #     }
    /// # }
    /// # fn replace_notes(plugin: &Loaded) -> Result<(), LifecycleError> {
    /// plugin.relink(notes::provider(Notes))
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`LifecycleError::Unloaded`] after this component identity is unloaded,
    /// [`LifecycleError::NoMatchingImports`] when the provider serves no current import,
    /// [`LifecycleError::SignatureMismatch`] when a generated provider's WIT differs,
    /// [`LifecycleError::MissingImports`] if the replacement leaves an import unsatisfied, or
    /// [`LifecycleError::UnsupportedLink`] when the selected engine cannot serve the provider.
    pub fn relink(&self, provided: impl Into<Provided>) -> Result<(), LifecycleError> {
        self.app
            .relink_loaded(self.name(), &self.identity, provided.into())
    }

    /// Replaces compatible links with links to `component`.
    ///
    /// The replacement applies to the next imported call. Each imported call resolves its link
    /// when it is made, so a later import within an already running guest call can observe it,
    /// while an import already in middleware keeps the link it resolved. That import still runs
    /// whichever generation `component` has when it reaches it. Middleware continues to observe
    /// every call through the replacement.
    ///
    /// ```
    /// # use wasm_junction::{LifecycleError, Loaded};
    /// # fn switch_translation(writer: &Loaded, google: &Loaded) -> Result<(), LifecycleError> {
    /// writer.relink_component(google)
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`LifecycleError::Unloaded`] when either component identity was unloaded,
    /// [`LifecycleError::ForeignApp`] when `component` belongs to another application,
    /// [`LifecycleError::SelfLink`] when both handles name the same component,
    /// [`LifecycleError::NoMatchingImports`] when `component` exports none of this component's
    /// imports, [`LifecycleError::SignatureMismatch`] when a linked function's WIT differs, or
    /// [`LifecycleError::MissingImports`] if the replacement leaves an import unsatisfied.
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

/// An awaitable hot replacement of one loaded component.
///
/// Obtain this from [`Loaded::reload`]. Compatible existing links carry over; add links for new
/// imports before awaiting it. Use [`Reload::force`] only when dependents may become unavailable.
///
/// ```
/// # use wasm_junction::{Component, LifecycleError, Loaded};
/// # async fn replace(loaded: &Loaded, replacement: Component) -> Result<(), LifecycleError> {
/// loaded.reload(replacement).await
/// # }
/// ```
///
/// # Errors
///
/// Awaiting returns [`LifecycleError::Unloaded`] if this identity was unloaded;
/// [`LifecycleError::MissingImports`], [`LifecycleError::LinkConflict`], or
/// [`LifecycleError::UnsupportedLink`] for invalid replacement links;
/// [`LifecycleError::ForeignApp`] or [`LifecycleError::SelfLink`] for invalid component links;
/// [`LifecycleError::SignatureMismatch`] when a linked function's WIT differs;
/// [`LifecycleError::ResourceExports`] for unsupported guest resources;
/// [`LifecycleError::InUse`] for a breaking replacement with dependents; or
/// [`LifecycleError::Compile`] when the engine cannot compile the replacement.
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
    /// Adds a host provider link needed by a new replacement import.
    pub fn link(mut self, provided: impl Into<Provided>) -> Self {
        self.links.push(provided.into());
        self
    }

    /// Links new replacement imports to compatible exports of `component`.
    ///
    /// Use this when the replacement adds an import served by an already loaded component.
    ///
    /// ```
    /// # use wasm_junction::{Component, LifecycleError, Loaded};
    /// # async fn replace_writer(
    /// #     writer: &Loaded,
    /// #     replacement: Component,
    /// #     translator: &Loaded,
    /// # ) -> Result<(), LifecycleError> {
    /// writer
    ///     .reload(replacement)
    ///     .link_component(translator)
    ///     .await
    /// # }
    /// ```
    pub fn link_component(mut self, component: &Loaded) -> Self {
        self.component_links.push(component.clone());
        self
    }

    /// Allows a replacement that removes exports used by dependents.
    ///
    /// Later calls from those dependents fail with
    /// [`CallErrorKind::Unavailable`](crate::CallErrorKind::Unavailable).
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

/// An awaitable explicit removal of one loaded component.
///
/// Obtain this from [`Loaded::unload`]. Awaiting it refuses removal while component links or live
/// typed handles depend on the component unless [`Unload::force`] is selected.
///
/// ```
/// # use wasm_junction::{LifecycleError, Loaded};
/// # async fn remove(loaded: &Loaded) -> Result<(), LifecycleError> {
/// loaded.unload().await
/// # }
/// ```
///
/// # Errors
///
/// Awaiting returns [`LifecycleError::Unloaded`] if this identity was already unloaded, or
/// [`LifecycleError::InUse`] while component links or live typed handles depend on it.
#[must_use = "a component is not unloaded until this builder is awaited"]
pub struct Unload {
    app: App,
    name: Arc<str>,
    identity: Arc<()>,
    force: bool,
}

impl Unload {
    /// Allows removal while components or typed handles still depend on this component.
    ///
    /// Their later calls fail with
    /// [`CallErrorKind::Unavailable`](crate::CallErrorKind::Unavailable).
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

    /// Wraps call state bound to one loaded component identity.
    #[doc(hidden)]
    #[must_use]
    fn from_loaded(handle: Handle) -> Self;

    /// Returns the signature of each function the handle calls, which [`Loaded::get`] requires
    /// the component to export.
    #[doc(hidden)]
    #[must_use]
    fn __signatures() -> Vec<Signature> {
        Vec::new()
    }
}

/// A failure to load, relink, reload, or unload a component.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LifecycleError {
    /// A step used a [`Loaded`] handle, or linked to one, whose component was unloaded.
    Unloaded,
    /// A component link names a [`Loaded`] handle from another [`App`].
    ForeignApp {
        /// The name of the component behind the foreign handle.
        component: String,
    },
    /// A component link names the component being loaded, reloaded or relinked.
    SelfLink,
    /// [`Loaded::relink`] or [`Loaded::relink_component`] was given a replacement that serves
    /// none of the component's imports.
    NoMatchingImports {
        /// The component name, or a host provider's first interface, that matched no import.
        component: String,
    },
    /// [`App::load`] was given a name another component is loaded under. Holds that name.
    DuplicateName(String),
    /// [`App::reload_all`] was given the same component more than once. Holds its name.
    DuplicateTarget(String),
    /// A load or reload was given a component whose exported interfaces define resources, which
    /// can't yet be routed between components. Holds the names of those interfaces.
    ResourceExports(Vec<String>),
    /// A load, reload or relink would leave imported interfaces without a link. Holds their
    /// names, sorted. Link an interface the host doesn't serve with [`Provided::unavailable`].
    MissingImports(Vec<String>),
    /// More than one link of a load, reload or relink serves the same imported interface.
    LinkConflict {
        /// The imported interface served by multiple links.
        interface: String,
    },
    /// The selected engine cannot serve a linked provider. The usual cause is a WASI link in the
    /// browser, where the jco engine provides no WASI.
    UnsupportedLink {
        /// The provider's stable name, such as `"WASI"` or `"WASI HTTP"`.
        provider: &'static str,
    },
    /// A linked host provider or component declares a function differently from the import it
    /// serves.
    SignatureMismatch {
        /// The imported interface.
        interface: String,
        /// The imported function.
        function: String,
        /// The first differing parameter, or `result`.
        parameter: String,
        /// The component's expected shape.
        expected: String,
        /// The provider's declared shape.
        provided: String,
    },
    /// A reload would remove exports, or an unload the component, while component links or live
    /// typed handles depend on it. [`Reload::force`] and [`Unload::force`] skip this check.
    InUse {
        /// The component that could not be removed.
        component: String,
        /// Human-readable descriptions of each dependent.
        dependents: Vec<String>,
    },
    /// The selected engine could not compile the component at a load or reload. Holds the
    /// engine's error.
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
                "replacement component or provider `{component}` serves none of the consumer's imports"
            ),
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
            Self::SignatureMismatch {
                interface,
                function,
                parameter,
                expected,
                provided,
            } => write!(
                formatter,
                "link signature mismatch for `{interface}.{function}` at `{parameter}`: expected {expected}, provided {provided}"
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
            | Self::DuplicateName(_)
            | Self::DuplicateTarget(_)
            | Self::ResourceExports(_)
            | Self::MissingImports(_)
            | Self::LinkConflict { .. }
            | Self::UnsupportedLink { .. }
            | Self::SignatureMismatch { .. }
            | Self::InUse { .. } => None,
        }
    }
}

fn sorted_resource_exports(mut interfaces: Vec<String>) -> Vec<String> {
    interfaces.sort();
    interfaces.dedup();
    interfaces
}

/// A failure to get an export through a [`Loaded`] handle.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LookupError {
    /// The component identity named by a [`Loaded`] handle was unloaded.
    Unloaded,
    /// The named component does not export the requested interface.
    MissingExport {
        /// The application component name.
        component: String,
        /// The requested interface.
        interface: String,
    },
    /// The named component exports a compatible release of the requested interface, but not a
    /// function the typed handle declares, or not with a compatible signature.
    MissingFunction {
        /// The application component name.
        component: String,
        /// The requested interface.
        interface: String,
        /// The function the component lacks.
        function: String,
    },
}

impl Display for LookupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unloaded => formatter.write_str("component was unloaded"),
            Self::MissingExport {
                component,
                interface,
            } => write!(
                formatter,
                "component `{component}` does not export `{interface}`"
            ),
            Self::MissingFunction {
                component,
                interface,
                function,
            } => write!(
                formatter,
                "component `{component}` does not export `{interface}.{function}` with a compatible signature"
            ),
        }
    }
}

impl Error for LookupError {}

/// Incrementally configures an [`App`].
#[derive(Default)]
pub struct AppBuilder {
    engine: Option<Arc<dyn Engine>>,
    middleware: Vec<Arc<dyn ErasedMiddleware>>,
    max_call_depth: Option<usize>,
}

impl fmt::Debug for AppBuilder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AppBuilder")
            .field("middleware_count", &self.middleware.len())
            .field("max_call_depth", &self.max_call_depth)
            .finish_non_exhaustive()
    }
}

impl AppBuilder {
    /// Runs the application's components on `engine` instead of the target's default.
    ///
    /// Only needed to change an engine's settings: without it, [`build`](Self::build) uses
    /// Wasmtime natively and jco in the browser, each with its defaults. If you call it more than
    /// once, the last engine wins.
    ///
    /// ```
    /// use wasm_junction::App;
    ///
    /// # #[cfg(all(feature = "wasmtime", not(target_family = "wasm")))]
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// use wasm_junction::wasmtime::WasmtimeEngine;
    ///
    /// let app = App::builder().engine(WasmtimeEngine::new()?).build()?;
    /// # let _ = app;
    /// # Ok(())
    /// # }
    /// # #[cfg(not(all(feature = "wasmtime", not(target_family = "wasm"))))]
    /// # fn main() {}
    /// ```
    #[must_use]
    pub fn engine(mut self, engine: impl AppEngine) -> Self {
        self.engine = Some(engine.into_engine());
        self
    }

    /// Runs the application's components on any engine, for engine and conformance tests.
    ///
    /// This method is not part of the public API and may change in any release.
    #[doc(hidden)]
    #[must_use]
    pub fn __custom_engine(mut self, engine: impl Engine + 'static) -> Self {
        self.engine = Some(Arc::new(engine));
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

    /// Packages reusable middleware setup as a plain function.
    /// Prefer `apply` when the same setup is reused at several application build sites.
    ///
    /// ```
    /// use wasm_junction::{App, AppBuilder, Call, CallError, Middleware, Next, Response};
    ///
    /// struct Trace;
    ///
    /// impl Middleware for Trace {
    ///     async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
    ///         println!("{call}");
    ///         next.run(call).await
    ///     }
    /// }
    ///
    /// fn with_observability(builder: AppBuilder) -> AppBuilder {
    ///     builder.middleware(Trace)
    /// }
    ///
    /// let builder = App::builder().apply(with_observability);
    /// # let _ = builder;
    /// ```
    #[must_use]
    pub fn apply(self, transform: impl FnOnce(Self) -> Self) -> Self {
        transform(self)
    }

    /// Validates the configuration and creates an application.
    ///
    /// # Errors
    ///
    /// Returns [`BuildError`] if no engine is available.
    pub fn build(self) -> Result<App, BuildError> {
        self.build_with(default_engine)
    }

    #[cfg_attr(
        target_family = "wasm",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "apps use Arc for cheap native and browser handles while browser state stays on one thread"
        )
    )]
    fn build_with(
        self,
        default: impl FnOnce() -> Result<Arc<dyn Engine>, BuildError>,
    ) -> Result<App, BuildError> {
        let engine = self.engine.map_or_else(default, Ok)?;
        Ok(App(Arc::new(AppInner {
            engine,
            middleware: self.middleware.into(),
            max_call_depth: self.max_call_depth.unwrap_or(64),
            components: Mutex::new(BTreeMap::new()),
            handle_counts: Mutex::new(HashMap::new()),
            lifecycle_events: LifecycleEvents {
                next_ticket: AtomicU64::new(0),
                state: Mutex::new(LifecycleEventState::default()),
            },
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
        }
    }
}

impl Error for BuildError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::DefaultEngine(error) => Some(error),
            Self::MissingEngine => None,
        }
    }
}

#[cfg(all(feature = "wasmtime", not(target_family = "wasm")))]
fn default_engine() -> Result<Arc<dyn Engine>, BuildError> {
    wasm_junction_wasmtime::WasmtimeEngine::new()
        .map(|engine| Arc::new(engine) as Arc<dyn Engine>)
        .map_err(BuildError::DefaultEngine)
}

#[cfg(all(feature = "jco", target_family = "wasm", target_os = "unknown"))]
#[allow(
    clippy::arc_with_non_send_sync,
    reason = "the engine-neutral builder stores its single-threaded browser engine behind Arc"
)]
#[allow(
    clippy::unnecessary_wraps,
    reason = "the default-engine contract also supports fallible native engines"
)]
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

fn linked_imports(
    components: &BTreeMap<String, LoadedComponent>,
) -> BTreeMap<String, LinkedImports> {
    components
        .iter()
        .map(|(name, component)| (name.clone(), linked_imports_from(component)))
        .collect()
}

fn linked_imports_from(component: &LoadedComponent) -> LinkedImports {
    LinkedImports {
        imports: component
            .generation
            .imports
            .iter()
            .map(ToString::to_string)
            .collect(),
        links: component.links.clone(),
    }
}

fn validate_linked_imports(imports: &[String], links: &LinkTable) -> Result<(), LifecycleError> {
    let missing = imports
        .iter()
        .filter(|import| links.serves(import).is_none())
        .cloned()
        .collect();
    missing_imports_result(missing)
}

fn missing_imports_result(mut missing: Vec<String>) -> Result<(), LifecycleError> {
    missing.sort();
    missing.dedup();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(LifecycleError::MissingImports(missing))
    }
}

fn sorted_link_interfaces<'a>(interfaces: impl Iterator<Item = &'a str>) -> Vec<Arc<str>> {
    let mut interfaces = interfaces.map(Arc::from).collect::<Vec<_>>();
    interfaces.sort();
    interfaces
}
#[derive(Clone)]
enum LinkedProvider {
    Host {
        provider: HostProvider,
        signatures: Arc<[Arc<Signature>]>,
    },
    Component(ComponentLink),
    #[cfg(feature = "wasi")]
    Engine {
        provider: &'static str,
    },
}

#[derive(Clone, Default)]
struct LinkTable {
    entries: HashMap<String, LinkedProvider>,
    wasi: Option<Arc<WasiSettings>>,
    http: Option<Arc<WasiHttpSettings>>,
}

/// The built-in link settings that an invocation entering a component runs with.
#[derive(Clone)]
struct LinkSettings {
    wasi: Arc<WasiSettings>,
    http: Arc<WasiHttpSettings>,
}

impl LinkSettings {
    fn of(component: &LoadedComponent) -> Self {
        component.links.settings()
    }

    fn apply(self, context: &InvocationContext) -> InvocationContext {
        context.with_wasi(self.wasi).with_http(self.http)
    }
}

impl LinkTable {
    fn serves(&self, requested: &str) -> Option<(&str, &LinkedProvider)> {
        self.entries
            .get_key_value(requested)
            .or_else(|| {
                self.entries
                    .iter()
                    .find(|(provided, _)| interfaces_compatible(requested, provided))
            })
            .map(|(interface, provider)| (interface.as_str(), provider))
    }

    fn merged(&self, additions: &Self) -> Self {
        let mut merged = self.clone();
        merged.replace_with(additions);
        merged
    }

    fn replace_with(&mut self, replacement: &Self) {
        self.entries
            .retain(|interface, _| replacement.serves(interface).is_none());
        self.entries.extend(replacement.entries.clone());
        if replacement.wasi.is_some() {
            self.wasi.clone_from(&replacement.wasi);
        }
        if replacement.http.is_some() {
            self.http.clone_from(&replacement.http);
        }
    }

    #[cfg(feature = "wasi")]
    fn apply(&mut self, settings: EngineSettings) {
        match settings {
            EngineSettings::Wasi(wasi) => self.wasi = Some(Arc::new(wasi)),
            #[cfg(feature = "wasi-http")]
            EngineSettings::Http(http) => self.http = Some(Arc::new(http)),
        }
    }

    fn settings(&self) -> LinkSettings {
        LinkSettings {
            wasi: self.wasi.clone().unwrap_or_else(|| DEFAULT_WASI.clone()),
            http: self.http.clone().unwrap_or_else(|| DEFAULT_HTTP.clone()),
        }
    }

    fn event_links<'a>(&self, imports: impl Iterator<Item = &'a str>) -> Vec<EventLink> {
        let mut links = imports
            .filter_map(|import| {
                self.serves(import)
                    .map(|(_, provider)| EventLink::new(import, provider.event_target()))
            })
            .collect::<Vec<_>>();
        links.sort();
        links
    }
}

impl LinkedProvider {
    fn event_target(&self) -> LinkTarget {
        match self {
            Self::Host { .. } => LinkTarget::Host,
            Self::Component(component) => LinkTarget::Component {
                component: component.name.clone(),
            },
            #[cfg(feature = "wasi")]
            Self::Engine { provider } => LinkTarget::BuiltIn {
                provider: Arc::from(*provider),
            },
        }
    }
}

#[cfg(feature = "wasi")]
fn provided_entries(
    kind: ProvidedKind,
    interfaces: &[&'static str],
) -> (Vec<(String, LinkedProvider)>, Option<EngineSettings>) {
    match kind {
        ProvidedKind::Interface {
            interface,
            provider,
            signatures,
        } => (
            vec![(
                interface.to_owned(),
                LinkedProvider::Host {
                    provider,
                    signatures,
                },
            )],
            None,
        ),
        #[cfg(feature = "wasi")]
        ProvidedKind::Engine { name, settings } => (
            interfaces
                .iter()
                .map(|&interface| {
                    (
                        interface.to_owned(),
                        LinkedProvider::Engine { provider: name },
                    )
                })
                .collect(),
            Some(settings),
        ),
    }
}

#[cfg(not(feature = "wasi"))]
fn provided_entries(
    kind: ProvidedKind,
    _interfaces: &[&'static str],
) -> (Vec<(String, LinkedProvider)>, Option<Arc<WasiSettings>>) {
    let ProvidedKind::Interface {
        interface,
        provider,
        signatures,
    } = kind;
    (
        vec![(
            interface.to_owned(),
            LinkedProvider::Host {
                provider,
                signatures,
            },
        )],
        None,
    )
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
        let (entries, settings) = provided_entries(provided.into_kind(), &interfaces);
        #[cfg(feature = "wasi")]
        if let Some(settings) = settings {
            linked.apply(settings);
        }
        #[cfg(not(feature = "wasi"))]
        debug_assert!(settings.is_none());
        for (interface, provider) in entries {
            linked.entries.insert(interface, provider);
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

fn validate_provider_signatures(
    compiled: &dyn CompiledComponent,
    links: &LinkTable,
) -> Result<(), LifecycleError> {
    for expected in compiled.import_signatures() {
        let Some((_, LinkedProvider::Host { signatures, .. })) = links.serves(expected.interface())
        else {
            continue;
        };
        if signatures.is_empty() {
            continue;
        }
        let Some(provided) = signatures
            .iter()
            .find(|signature| signature.function() == expected.function())
        else {
            return signature_mismatch(&expected, "function", "present", "missing");
        };
        if let Some(mismatch) = expected.mismatch(provided, interfaces_compatible) {
            return provider_signature_mismatch(&expected, provided, mismatch);
        }
    }
    Ok(())
}

fn validate_link_signatures(
    compiled: &dyn CompiledComponent,
    links: &LinkTable,
    components: &BTreeMap<String, LoadedComponent>,
) -> Result<(), LifecycleError> {
    validate_link_signatures_with(compiled, links, |link, interface, function| {
        let component = components
            .get(link.name.as_ref())
            .filter(|component| Arc::ptr_eq(&component.identity, &link.identity))?;
        let interface = component.export_name(interface)?;
        component
            .generation
            .compiled
            .export_signature(&interface, function)
    })
}

fn validate_link_signatures_with(
    compiled: &dyn CompiledComponent,
    links: &LinkTable,
    mut export_signature: impl FnMut(&ComponentLink, &str, &str) -> Option<Arc<Signature>>,
) -> Result<(), LifecycleError> {
    validate_provider_signatures(compiled, links)?;
    for expected in compiled.import_signatures() {
        let Some((interface, LinkedProvider::Component(link))) = links.serves(expected.interface())
        else {
            continue;
        };
        let Some(provided) = export_signature(link, interface, expected.function()) else {
            return signature_mismatch(&expected, "function", "present", "missing");
        };
        if let Some(mismatch) = expected.mismatch(&provided, interfaces_compatible) {
            return provider_signature_mismatch(&expected, &provided, mismatch);
        }
    }
    Ok(())
}

fn provider_signature_mismatch<T>(
    expected: &Signature,
    provided: &Signature,
    mismatch: wasm_junction_core::SignatureMismatch,
) -> Result<T, LifecycleError> {
    use wasm_junction_core::SignatureMismatch;

    match mismatch {
        SignatureMismatch::Interface => signature_mismatch(
            expected,
            "interface",
            expected.interface(),
            provided.interface(),
        ),
        SignatureMismatch::Function => signature_mismatch(
            expected,
            "function",
            expected.function(),
            provided.function(),
        ),
        SignatureMismatch::FunctionMode => signature_mismatch(
            expected,
            "function mode",
            if expected.is_async() { "async" } else { "sync" },
            if provided.is_async() { "async" } else { "sync" },
        ),
        SignatureMismatch::ParameterCount => signature_mismatch(
            expected,
            "parameters",
            expected.params().len().to_string(),
            provided.params().len().to_string(),
        ),
        SignatureMismatch::Parameter(index) => {
            let (expected_name, expected_ty) = &expected.params()[index];
            let (provided_name, provided_ty) = &provided.params()[index];
            signature_mismatch(
                expected,
                expected_name.as_ref(),
                format!("{expected_name}: {expected_ty}"),
                format!("{provided_name}: {provided_ty}"),
            )
        }
        SignatureMismatch::Result => signature_mismatch(
            expected,
            "result",
            expected
                .result()
                .map_or_else(|| "none".to_owned(), ToString::to_string),
            provided
                .result()
                .map_or_else(|| "none".to_owned(), ToString::to_string),
        ),
    }
}

fn signature_mismatch<T>(
    signature: &Signature,
    parameter: impl Into<String>,
    expected: impl Into<String>,
    provided: impl Into<String>,
) -> Result<T, LifecycleError> {
    Err(LifecycleError::SignatureMismatch {
        interface: signature.interface().to_owned(),
        function: signature.function().to_owned(),
        parameter: parameter.into(),
        expected: expected.into(),
        provided: provided.into(),
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::future::Future;
    use std::sync::{Arc, Barrier, Mutex};
    use std::task::{Context, Poll, Waker};

    use super::*;

    struct ExplicitEngine;

    struct StreamGeneration;

    impl CompiledComponent for StreamGeneration {
        fn export_signatures(&self) -> Vec<Arc<Signature>> {
            Vec::new()
        }

        fn import_signature(&self, interface: &str, function: &str) -> Option<Arc<Signature>> {
            (interface == "system:settings/config@1.0.0" && function == "read").then(|| {
                Arc::new(Signature::new(
                    interface,
                    function,
                    false,
                    [(Arc::from("value"), crate::ValType::String)],
                    Some(crate::ValType::String),
                ))
            })
        }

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
        fn call(&self, call: EngineTargetCall) -> BoxFuture<'static, Result<Vals, CallError>> {
            let (_context, args, _facts) = call.into_parts();
            Box::pin(async move { Ok(args) })
        }
    }

    #[cfg(feature = "wasi")]
    struct RewriteEngineImport;

    struct RecordEvents(Arc<Mutex<Vec<Event>>>);

    struct ReturnReroutedValue;

    struct RerouteCall;

    struct SignatureComponent(Arc<Signature>);

    struct SignatureProvider;

    impl Middleware for RecordEvents {
        async fn call(&self, call: Call, next: crate::Next) -> Result<Response, CallError> {
            next.run(call).await
        }

        fn event(&self, event: &Event) {
            self.0.lock().unwrap().push(event.clone());
        }
    }

    impl Middleware for RerouteCall {
        async fn call(&self, mut call: Call, next: crate::Next) -> Result<Response, CallError> {
            call.reroute(routing_signature("rerouted", crate::ValType::U32))?;
            next.run(call).await
        }
    }

    impl CallTarget for ReturnReroutedValue {
        fn call(&self, call: Call) -> BoxFuture<'static, Result<Response, CallError>> {
            assert_eq!(call.function(), "rerouted");
            let response = call.respond_with(Some(crate::Val::U32(7)));
            Box::pin(async { Ok(response?) })
        }
    }

    impl CompiledComponent for SignatureComponent {
        fn import_signatures(&self) -> Vec<Arc<Signature>> {
            vec![self.0.clone()]
        }

        fn import_signature(&self, interface: &str, function: &str) -> Option<Arc<Signature>> {
            (self.0.interface() == interface && self.0.function() == function)
                .then(|| self.0.clone())
        }

        fn export_signatures(&self) -> Vec<Arc<Signature>> {
            Vec::new()
        }

        fn export_signature(&self, interface: &str, function: &str) -> Option<Arc<Signature>> {
            self.import_signature(interface, function)
        }

        fn call(
            &self,
            _imports: Arc<dyn ImportDispatcher>,
            _context: InvocationContext,
            _component: Arc<str>,
            _interface: Arc<str>,
            _function: Arc<str>,
            _args: Vals,
        ) -> BoxFuture<'_, Result<Vals, CallError>> {
            Box::pin(async { unreachable!() })
        }
    }

    impl Provider for SignatureProvider {
        fn call<'a>(
            &'a self,
            _cx: &'a CallContext,
            _call: Call,
        ) -> BoxFuture<'a, Result<Response, CallError>> {
            Box::pin(async { unreachable!() })
        }
    }

    #[cfg(feature = "wasi")]
    impl Middleware for RewriteEngineImport {
        async fn call(&self, mut call: Call, next: crate::Next) -> Result<Response, CallError> {
            assert_eq!(call.caller(), &Caller::Component(Arc::from("guest")));
            assert_eq!(call.interface(), "system:settings/config@1.0.0");
            assert_eq!(call.function(), "read");
            call.args_mut().set("value", "rewritten")?;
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
        let app = App::builder()
            .__custom_engine(ExplicitEngine)
            .build()
            .unwrap();
        lock_or_recover(&app.0.components).insert(
            "greeter".into(),
            LoadedComponent {
                name: Arc::from("greeter"),
                identity: Arc::new(()),
                generation: Arc::new(Generation {
                    validation_identity: Arc::new(()),
                    imports: Vec::new(),
                    exports: Vec::new(),
                    compiled: Arc::new(StreamGeneration),
                }),
                links: LinkTable::default(),
            },
        );

        assert!(format!("{app:?}").contains("greeter"));
    }

    #[test]
    fn app_debug_does_not_block_on_the_components_lock() {
        let app = App::builder()
            .__custom_engine(ExplicitEngine)
            .build()
            .unwrap();
        let _components = lock_or_recover(&app.0.components);

        assert!(format!("{app:?}").contains("<locked>"));
    }

    #[test]
    fn late_lifecycle_enqueuer_drains_out_of_order_tickets_in_order() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let app = App::builder()
            .__custom_engine(ExplicitEngine)
            .middleware(RecordEvents(events.clone()))
            .build()
            .unwrap();
        let first = app.next_lifecycle_event();
        let second = app.next_lifecycle_event();
        let second_enqueued = Arc::new(Barrier::new(2));

        let later_app = app.clone();
        let later_barrier = second_enqueued.clone();
        let later = std::thread::spawn(move || {
            later_app.emit_lifecycle([PendingLifecycleEvent::new(
                second,
                Event::Unload {
                    component: Arc::from("second"),
                },
            )]);
            later_barrier.wait();
        });
        second_enqueued.wait();
        app.emit_lifecycle([PendingLifecycleEvent::new(
            first,
            Event::Unload {
                component: Arc::from("first"),
            },
        )]);
        later.join().unwrap();

        let components = events
            .lock()
            .unwrap()
            .iter()
            .map(|event| match event {
                Event::Unload { component } => component.to_string(),
                other => panic!("unexpected event: {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(components, ["first", "second"]);
    }

    #[test]
    fn component_links_track_the_validated_provider_generation() {
        const INTERFACE: &str = "example:greet/api@1.0.0";
        let provider_identity = Arc::new(());
        let validated_generation = Arc::new(());
        let compiled: Arc<dyn CompiledComponent> = Arc::new(StreamGeneration);
        let mut components = BTreeMap::from([
            (
                "consumer".to_owned(),
                LoadedComponent {
                    name: Arc::from("consumer"),
                    identity: Arc::new(()),
                    generation: Arc::new(Generation {
                        validation_identity: Arc::new(()),
                        imports: vec![Arc::from(INTERFACE)],
                        exports: Vec::new(),
                        compiled: compiled.clone(),
                    }),
                    links: LinkTable {
                        entries: HashMap::from([(
                            INTERFACE.to_owned(),
                            LinkedProvider::Component(ComponentLink {
                                name: Arc::from("provider"),
                                identity: provider_identity.clone(),
                                validated_generation: validated_generation.clone(),
                            }),
                        )]),
                        ..LinkTable::default()
                    },
                },
            ),
            (
                "provider".to_owned(),
                LoadedComponent {
                    name: Arc::from("provider"),
                    identity: provider_identity,
                    generation: Arc::new(Generation {
                        validation_identity: validated_generation,
                        imports: Vec::new(),
                        exports: vec![Arc::from(INTERFACE)],
                        compiled: compiled.clone(),
                    }),
                    links: LinkTable::default(),
                },
            ),
        ]);

        let app = App::builder()
            .__custom_engine(ExplicitEngine)
            .build()
            .unwrap();
        let consumer = GenerationImports::new(&app, &components["consumer"]);
        let Ok(resolved) = App::resolve_import_from(&components, &consumer, INTERFACE) else {
            panic!("component link did not resolve");
        };
        assert!(matches!(
            resolved,
            ResolvedImport::Component {
                generation_changed: false,
                ..
            }
        ));

        components.get_mut("provider").unwrap().generation = Arc::new(Generation {
            validation_identity: Arc::new(()),
            imports: Vec::new(),
            exports: vec![Arc::from(INTERFACE)],
            compiled,
        });
        let Ok(resolved) = App::resolve_import_from(&components, &consumer, INTERFACE) else {
            panic!("component link did not resolve");
        };
        assert!(matches!(
            resolved,
            ResolvedImport::Component {
                generation_changed: true,
                ..
            }
        ));
    }

    fn stream_component(name: &str, identity: Arc<()>) -> LoadedComponent {
        LoadedComponent {
            name: Arc::from(name),
            identity,
            generation: Arc::new(Generation {
                validation_identity: Arc::new(()),
                imports: Vec::new(),
                exports: Vec::new(),
                compiled: Arc::new(StreamGeneration),
            }),
            links: LinkTable::default(),
        }
    }

    #[test]
    fn handle_debug_reports_component_name() {
        let app = App::builder()
            .__custom_engine(ExplicitEngine)
            .build()
            .unwrap();
        let handle = Handle::for_loaded(
            app,
            &stream_component("greeter", Arc::new(())),
            "example:greet/greeter@1.0.0",
        );
        assert!(format!("{handle:?}").contains("greeter"));
    }

    #[test]
    fn explicit_engine_skips_the_default_factory() {
        let default_calls = Cell::new(0);
        App::builder()
            .__custom_engine(ExplicitEngine)
            .build_with(|| {
                default_calls.set(default_calls.get() + 1);
                Err(BuildError::MissingEngine)
            })
            .unwrap();

        assert_eq!(default_calls.get(), 0);
    }

    #[test]
    fn result_check_uses_the_signature_received_after_rerouting() {
        let app = App::builder()
            .__custom_engine(ExplicitEngine)
            .middleware(RerouteCall)
            .build()
            .unwrap();
        let values = ready(app.dispatch(
            Arc::new(ReturnReroutedValue),
            routing_call("original"),
            Liveness::default(),
            None,
        ))
        .unwrap();

        assert_eq!(values, [crate::Val::U32(7)]);
    }

    /// Reroutes `original` to `rerouted` and answers `cached` itself.
    struct RerouteOriginal;

    impl Middleware for RerouteOriginal {
        async fn call(&self, mut call: Call, next: crate::Next) -> Result<Response, CallError> {
            match call.function() {
                "original" => {
                    call.reroute(routing_signature("rerouted", crate::ValType::U32))?;
                    next.run(call).await
                }
                "cached" => Ok(call.respond_with(Some(crate::Val::from("cached")))?),
                _ => next.run(call).await,
            }
        }
    }

    /// Answers `rerouted` with a `u32` after yielding once, and anything else with `answer`.
    struct AnswerByFunction {
        answer: crate::Val,
    }

    impl CallTarget for AnswerByFunction {
        fn call(&self, call: Call) -> BoxFuture<'static, Result<Response, CallError>> {
            let signature = call.shared_signature();
            let answer = self.answer.clone();
            Box::pin(async move {
                if signature.function() == "rerouted" {
                    YieldOnce(false).await;
                    return Ok(Response::new(signature, vec![crate::Val::U32(7)]));
                }
                Ok(Response::new(signature, vec![answer]))
            })
        }
    }

    struct YieldOnce(bool);

    impl Future for YieldOnce {
        type Output = ();

        fn poll(mut self: std::pin::Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
            if self.0 {
                Poll::Ready(())
            } else {
                self.0 = true;
                context.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }

    fn routing_signature(function: &str, result: crate::ValType) -> Arc<Signature> {
        Arc::new(Signature::new(
            "example:routing/source@1.0.0",
            function,
            false,
            [],
            Some(result),
        ))
    }

    fn routing_call(function: &str) -> Call {
        Call::new(
            Caller::Host,
            "target",
            routing_signature(function, crate::ValType::String),
            Vec::new(),
        )
    }

    fn routing_app() -> App {
        App::builder()
            .__custom_engine(ExplicitEngine)
            .middleware(RerouteOriginal)
            .build()
            .unwrap()
    }

    fn run_to_end<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        loop {
            if let Poll::Ready(output) = future
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
            {
                return output;
            }
        }
    }

    #[test]
    fn a_mistyped_target_result_is_refused_at_the_boundary() {
        let target = Arc::new(AnswerByFunction {
            answer: crate::Val::U32(3),
        });

        let error =
            ready(routing_app().dispatch(target, routing_call("plain"), Liveness::default(), None))
                .unwrap_err();

        assert_eq!(error.kind(), crate::CallErrorKind::Trap);
        assert!(
            error.to_string().contains("expected string, found u32"),
            "{error}"
        );
    }

    #[test]
    fn a_short_circuit_after_a_rerouted_call_is_checked_against_its_own_function() {
        let app = routing_app();
        let target: Arc<dyn CallTarget> = Arc::new(AnswerByFunction {
            answer: crate::Val::from("plain"),
        });

        let rerouted = run_to_end(app.dispatch(
            target.clone(),
            routing_call("original"),
            Liveness::default(),
            None,
        ));
        let cached =
            run_to_end(app.dispatch(target, routing_call("cached"), Liveness::default(), None));

        assert_eq!(rerouted.unwrap(), [crate::Val::U32(7)]);
        assert_eq!(cached.unwrap(), [crate::Val::from("cached")]);
    }

    #[test]
    fn interleaved_calls_are_each_checked_against_their_own_function() {
        let app = routing_app();
        let target: Arc<dyn CallTarget> = Arc::new(AnswerByFunction {
            answer: crate::Val::from("plain"),
        });
        let mut context = Context::from_waker(Waker::noop());
        let mut rerouted = std::pin::pin!(app.dispatch(
            target.clone(),
            routing_call("original"),
            Liveness::default(),
            None
        ));

        assert!(rerouted.as_mut().poll(&mut context).is_pending());
        let plain = ready(app.dispatch(target, routing_call("plain"), Liveness::default(), None));
        let Poll::Ready(rerouted) = rerouted.as_mut().poll(&mut context) else {
            panic!("the rerouted call is still suspended");
        };

        assert_eq!(plain.unwrap(), [crate::Val::from("plain")]);
        assert_eq!(rerouted.unwrap(), [crate::Val::U32(7)]);
    }

    fn invocation_ends(events: &Mutex<Vec<Event>>) -> Vec<(InvocationId, InvocationOutcome)> {
        events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                Event::InvocationEnd {
                    invocation,
                    outcome,
                    ..
                } => Some((*invocation, *outcome)),
                _ => None,
            })
            .collect()
    }

    fn recording_app(events: &Arc<Mutex<Vec<Event>>>) -> App {
        App::builder()
            .__custom_engine(ExplicitEngine)
            .middleware(RecordEvents(events.clone()))
            .build()
            .unwrap()
    }

    #[test]
    fn invocation_end_reports_how_each_finished_call_ended() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let app = recording_app(&events);
        let answer: Arc<dyn CallTarget> = Arc::new(AnswerByFunction {
            answer: crate::Val::from("note"),
        });
        let mistyped: Arc<dyn CallTarget> = Arc::new(AnswerByFunction {
            answer: crate::Val::U32(3),
        });
        let (returned, refused, failed_check) = (
            InvocationId::__from_counter(1),
            InvocationId::__from_counter(2),
            InvocationId::__from_counter(3),
        );

        ready(app.dispatch(
            answer,
            routing_call("read"),
            Liveness::default(),
            Some(returned),
        ))
        .unwrap();
        ready(app.dispatch(
            Arc::new(Refuse),
            routing_call("read"),
            Liveness::default(),
            Some(refused),
        ))
        .unwrap_err();
        ready(app.dispatch(
            mistyped,
            routing_call("read"),
            Liveness::default(),
            Some(failed_check),
        ))
        .unwrap_err();

        assert_eq!(
            invocation_ends(&events),
            [
                (returned, InvocationOutcome::Returned),
                (
                    refused,
                    InvocationOutcome::Failed(crate::CallErrorKind::Refused)
                ),
                (
                    failed_check,
                    InvocationOutcome::Failed(crate::CallErrorKind::Trap)
                ),
            ]
        );
    }

    type Events = Arc<Mutex<Vec<Event>>>;

    /// Records, when dropped, how many invocations had ended by then.
    struct Cleanup {
        events: Events,
        ended_before: Arc<Mutex<Option<usize>>>,
    }

    impl Drop for Cleanup {
        fn drop(&mut self) {
            *self.ended_before.lock().unwrap() = Some(invocation_ends(&self.events).len());
        }
    }

    /// A component that never answers, like one waiting on a slow network.
    #[derive(Clone)]
    struct Hang {
        events: Events,
        ended_before: Arc<Mutex<Option<usize>>>,
    }

    impl Hang {
        fn new(events: &Events) -> Self {
            Self {
                events: events.clone(),
                ended_before: Arc::default(),
            }
        }

        /// How many invocations had ended when this component's work was dropped.
        fn cleaned_up_after(&self) -> Option<usize> {
            *self.ended_before.lock().unwrap()
        }
    }

    impl CallTarget for Hang {
        fn call(&self, _call: Call) -> BoxFuture<'static, Result<Response, CallError>> {
            let cleanup = Cleanup {
                events: self.events.clone(),
                ended_before: self.ended_before.clone(),
            };
            Box::pin(async move {
                let _cleanup = cleanup;
                std::future::pending().await
            })
        }
    }

    /// A summarizer that asks `translator`, which never answers, for a translation.
    struct CallTranslator {
        app: App,
        translator: Hang,
        liveness: Liveness,
    }

    impl CallTarget for CallTranslator {
        fn call(&self, call: Call) -> BoxFuture<'static, Result<Response, CallError>> {
            let translate = Call::new(
                Caller::Component(Arc::from("summarizer")),
                "translator",
                routing_signature("translate", crate::ValType::String),
                Vec::new(),
            );
            let nested = self.app.dispatch(
                Arc::new(self.translator.clone()),
                translate,
                self.liveness.clone(),
                Some(InvocationId::__from_counter(2)),
            );
            let signature = call.shared_signature();
            Box::pin(async move { Ok(Response::new(signature, nested.await?)) })
        }
    }

    fn summarize_call() -> Call {
        Call::new(
            Caller::Host,
            "summarizer",
            routing_signature("summarize", crate::ValType::String),
            Vec::new(),
        )
    }

    fn poll_once<F: Future + Unpin>(future: &mut F) -> Poll<F::Output> {
        std::pin::Pin::new(future).poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn dropping_a_call_inside_middleware_cancels_it_and_ends_it_once() {
        let events = Events::default();
        let app = recording_app(&events);
        let summarizer = Hang::new(&events);
        let liveness = Liveness::default();
        let invocation = InvocationId::__from_counter(1);
        let mut call = app.dispatch(
            Arc::new(summarizer.clone()),
            summarize_call(),
            liveness.clone(),
            Some(invocation),
        );

        assert!(poll_once(&mut call).is_pending());
        drop(call);

        assert!(liveness.is_cancelled());
        assert_eq!(summarizer.cleaned_up_after(), Some(0));
        assert_eq!(
            invocation_ends(&events),
            [(invocation, InvocationOutcome::Cancelled)]
        );
    }

    #[test]
    fn a_dropped_nested_call_ends_before_the_call_that_made_it() {
        let events = Events::default();
        let app = recording_app(&events);
        let translator = Hang::new(&events);
        let summary = Liveness::default();
        let translation = summary.child();
        let mut call = app.dispatch(
            Arc::new(CallTranslator {
                app: app.clone(),
                translator: translator.clone(),
                liveness: translation.clone(),
            }),
            summarize_call(),
            summary,
            Some(InvocationId::__from_counter(1)),
        );

        assert!(poll_once(&mut call).is_pending());
        drop(call);

        assert!(translation.is_cancelled());
        assert_eq!(translator.cleaned_up_after(), Some(0));
        assert_eq!(
            invocation_ends(&events),
            [
                (
                    InvocationId::__from_counter(2),
                    InvocationOutcome::Cancelled
                ),
                (
                    InvocationId::__from_counter(1),
                    InvocationOutcome::Cancelled
                )
            ]
        );
    }

    #[test]
    fn dropping_a_call_before_its_first_poll_ends_it_cancelled_once() {
        let events = Events::default();
        let app = recording_app(&events);
        let liveness = Liveness::default();
        let invocation = InvocationId::__from_counter(1);

        drop(app.dispatch(
            Arc::new(Hang::new(&events)),
            summarize_call(),
            liveness.clone(),
            Some(invocation),
        ));

        assert!(liveness.is_cancelled());
        assert_eq!(
            invocation_ends(&events),
            [(invocation, InvocationOutcome::Cancelled)]
        );
    }

    #[test]
    fn a_finished_call_ends_returned_and_one_dropped_before_its_result_ends_cancelled() {
        let events = Events::default();
        let app = recording_app(&events);
        let target: Arc<dyn CallTarget> = Arc::new(AnswerByFunction {
            answer: crate::Val::from("unused"),
        });
        let rerouted = || {
            Call::new(
                Caller::Host,
                "summarizer",
                routing_signature("rerouted", crate::ValType::U32),
                Vec::new(),
            )
        };
        let (finished, abandoned) = (Liveness::default(), Liveness::default());
        let (first, second) = (
            InvocationId::__from_counter(1),
            InvocationId::__from_counter(2),
        );

        let mut call = app.dispatch(target.clone(), rerouted(), finished.clone(), Some(first));
        assert!(poll_once(&mut call).is_pending());
        assert!(poll_once(&mut call).is_ready());
        drop(call);
        let mut call = app.dispatch(target, rerouted(), abandoned.clone(), Some(second));
        assert!(poll_once(&mut call).is_pending());
        drop(call);

        assert!(!finished.is_cancelled());
        assert!(abandoned.is_cancelled());
        assert_eq!(
            invocation_ends(&events),
            [
                (first, InvocationOutcome::Returned),
                (second, InvocationOutcome::Cancelled)
            ]
        );
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "a dispatched call was polled after it finished")]
    fn polling_a_finished_call_again_panics_in_debug_builds() {
        let app = recording_app(&Events::default());
        let target: Arc<dyn CallTarget> = Arc::new(AnswerByFunction {
            answer: crate::Val::from("note"),
        });
        let mut call = app.dispatch(target, routing_call("plain"), Liveness::default(), None);
        while poll_once(&mut call).is_pending() {}

        let _ = poll_once(&mut call);
    }

    /// An audit hook that panics when an invocation ends.
    struct PanicOnEnd;

    impl Middleware for PanicOnEnd {
        async fn call(&self, call: Call, next: crate::Next) -> Result<Response, CallError> {
            next.run(call).await
        }

        fn event(&self, event: &Event) {
            if matches!(event, Event::InvocationEnd { .. }) {
                panic!("audit log is full");
            }
        }
    }

    /// A summarizer whose network socket panics when the call holding it is dropped.
    struct PoisonedSocket;

    struct PanicOnDrop;

    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("network socket poisoned");
        }
    }

    impl CallTarget for PoisonedSocket {
        fn call(&self, _call: Call) -> BoxFuture<'static, Result<Response, CallError>> {
            let socket = PanicOnDrop;
            Box::pin(async move {
                let _socket = socket;
                std::future::pending().await
            })
        }
    }

    fn panic_message(payload: &(dyn Any + Send)) -> Option<&str> {
        payload.downcast_ref::<&str>().copied()
    }

    fn app_after_panicking_audit(events: &Events) -> App {
        App::builder()
            .__custom_engine(ExplicitEngine)
            .middleware(PanicOnEnd)
            .middleware(RecordEvents(events.clone()))
            .build()
            .unwrap()
    }

    #[test]
    fn a_panicking_end_hook_lets_the_dropped_call_finish_its_cleanup() {
        let events = Events::default();
        let app = app_after_panicking_audit(&events);
        let translator = Hang::new(&events);
        let summary = Liveness::default();
        let mut call = app.dispatch(
            Arc::new(CallTranslator {
                app: app.clone(),
                translator: translator.clone(),
                liveness: summary.child(),
            }),
            summarize_call(),
            summary,
            Some(InvocationId::__from_counter(1)),
        );
        assert!(poll_once(&mut call).is_pending());

        let panic =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(call))).unwrap_err();

        assert_eq!(panic_message(&*panic), Some("audit log is full"));
        assert_eq!(translator.cleaned_up_after(), Some(0));
        assert_eq!(
            invocation_ends(&events),
            [
                (
                    InvocationId::__from_counter(2),
                    InvocationOutcome::Cancelled
                ),
                (
                    InvocationId::__from_counter(1),
                    InvocationOutcome::Cancelled
                )
            ]
        );
    }

    #[test]
    fn a_call_dropped_by_an_unwind_keeps_the_original_panic() {
        let events = Events::default();
        let app = app_after_panicking_audit(&events);
        let invocation = InvocationId::__from_counter(1);

        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut call = app.dispatch(
                Arc::new(Hang::new(&events)),
                summarize_call(),
                Liveness::default(),
                Some(invocation),
            );
            assert!(poll_once(&mut call).is_pending());
            panic!("summary request failed");
        }))
        .unwrap_err();

        assert_eq!(panic_message(&*panic), Some("summary request failed"));
        assert_eq!(
            invocation_ends(&events),
            [(invocation, InvocationOutcome::Cancelled)]
        );
    }

    #[test]
    fn a_panic_while_dropping_the_running_call_is_resumed_after_its_end() {
        let events = Events::default();
        let app = recording_app(&events);
        let invocation = InvocationId::__from_counter(1);
        let mut call = app.dispatch(
            Arc::new(PoisonedSocket),
            summarize_call(),
            Liveness::default(),
            Some(invocation),
        );
        assert!(poll_once(&mut call).is_pending());

        let panic =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(call))).unwrap_err();

        assert_eq!(panic_message(&*panic), Some("network socket poisoned"));
        assert_eq!(
            invocation_ends(&events),
            [(invocation, InvocationOutcome::Cancelled)]
        );
    }

    type KeptChain = Arc<Mutex<Option<(crate::Next, Call)>>>;

    /// Keeps the rest of the chain to run later, as middleware that defers work might.
    struct KeepForLater(KeptChain);

    impl Middleware for KeepForLater {
        async fn call(&self, call: Call, next: crate::Next) -> Result<Response, CallError> {
            *self.0.lock().unwrap() = Some((next, call));
            std::future::pending().await
        }
    }

    type StartedStep = Arc<Mutex<Option<BoxFuture<'static, Result<Response, CallError>>>>>;

    /// Starts the rest of the chain, then keeps the started step to await later.
    struct StartForLater(StartedStep);

    impl Middleware for StartForLater {
        async fn call(&self, call: Call, next: crate::Next) -> Result<Response, CallError> {
            *self.0.lock().unwrap() = Some(next.run(call));
            std::future::pending().await
        }
    }

    /// Retries a call once when it traps.
    struct RetryOnce;

    impl Middleware for RetryOnce {
        async fn call(&self, call: Call, next: crate::Next) -> Result<Response, CallError> {
            match next.clone().run(call.clone()).await {
                Err(error) if error.kind() == crate::CallErrorKind::Trap => next.run(call).await,
                result => result,
            }
        }
    }

    /// Gives up on every call with a cancelled error of its own, as a confused timeout might.
    struct GiveUp;

    impl Middleware for GiveUp {
        fn call(
            &self,
            _call: Call,
            _next: crate::Next,
        ) -> impl Future<Output = Result<Response, CallError>> + crate::MaybeSend {
            std::future::ready(Err(CallError::cancelled("summary timed out")))
        }
    }

    /// A summarizer whose network fails once `failed` is set, counting each attempt.
    #[derive(Clone, Default)]
    struct FlakySummarizer {
        attempts: Arc<std::sync::atomic::AtomicUsize>,
        failed: Arc<std::sync::atomic::AtomicBool>,
    }

    impl FlakySummarizer {
        fn attempts(&self) -> usize {
            self.attempts.load(Ordering::Relaxed)
        }
    }

    impl CallTarget for FlakySummarizer {
        fn call(&self, _call: Call) -> BoxFuture<'static, Result<Response, CallError>> {
            self.attempts.fetch_add(1, Ordering::Relaxed);
            let failed = self.failed.clone();
            Box::pin(std::future::poll_fn(move |_| {
                if failed.load(Ordering::Relaxed) {
                    Poll::Ready(Err(CallError::trap("network dropped")))
                } else {
                    Poll::Pending
                }
            }))
        }
    }

    fn app_with(middleware: impl Middleware + 'static, events: &Events) -> App {
        App::builder()
            .__custom_engine(ExplicitEngine)
            .middleware(RecordEvents(events.clone()))
            .middleware(middleware)
            .build()
            .unwrap()
    }

    type PendingImport<'a> = BoxFuture<'a, Result<Vals, CallError>>;

    fn guest_importing(
        app: &App,
        interface: &str,
        links: LinkTable,
        compiled: Arc<dyn CompiledComponent>,
    ) -> GenerationImports {
        lock_or_recover(&app.0.components).insert(
            "guest".into(),
            LoadedComponent {
                name: Arc::from("guest"),
                identity: Arc::new(()),
                generation: Arc::new(Generation {
                    validation_identity: Arc::new(()),
                    imports: vec![Arc::from(interface)],
                    exports: Vec::new(),
                    compiled,
                }),
                links,
            },
        );
        GenerationImports::new(app, &lock_or_recover(&app.0.components)["guest"])
    }

    /// Checks that dropping an import leaves the guest that made it alive, and that cancelling
    /// the guest cancels the import, through the chain `KeepForLater` kept from each import.
    fn assert_import_has_its_own_token(
        imports: &GenerationImports,
        kept: &KeptChain,
        start: impl for<'a> Fn(&'a GenerationImports, InvocationContext) -> PendingImport<'a>,
    ) {
        let refused_after = |cancel: &dyn Fn(PendingImport<'_>, &InvocationContext)| {
            let guest =
                InvocationContext::default().with_invocation_id(InvocationId::__from_counter(1));
            let mut import = start(imports, guest.clone());
            assert!(poll_once(&mut import).is_pending());
            cancel(import, &guest);
            let (next, call) = kept.lock().unwrap().take().unwrap();
            assert_eq!(
                run_to_end(next.run(call)).unwrap_err().kind(),
                crate::CallErrorKind::Cancelled
            );
            guest
        };

        let guest = refused_after(&|import, _| drop(import));
        assert!(!guest.liveness().is_cancelled());
        refused_after(&|_import, guest| guest.liveness().cancel());
    }

    #[test]
    fn a_host_import_has_its_own_token_under_its_guest() {
        const NOTES: &str = "example:notes/notes@1.0.0";
        let read = Arc::new(Signature::new(
            NOTES,
            "read",
            false,
            [(Arc::from("name"), crate::ValType::String)],
            Some(crate::ValType::String),
        ));
        let kept = KeptChain::default();
        let app = app_with(KeepForLater(kept.clone()), &Events::default());
        let imports = guest_importing(
            &app,
            NOTES,
            signature_links(NOTES, read.clone()),
            Arc::new(SignatureComponent(read)),
        );

        assert_import_has_its_own_token(&imports, &kept, |imports, guest| {
            imports.call(
                guest,
                Arc::from("guest"),
                Arc::from(NOTES),
                Arc::from("read"),
                vec!["daily".into()],
            )
        });
    }

    #[test]
    fn a_component_import_has_its_own_token_under_its_guest() {
        const TRANSLATOR: &str = "example:translation/translator@1.0.0";
        let translate = Arc::new(Signature::new(
            TRANSLATOR,
            "translate",
            false,
            [(Arc::from("text"), crate::ValType::String)],
            Some(crate::ValType::String),
        ));
        let kept = KeptChain::default();
        let app = app_with(KeepForLater(kept.clone()), &Events::default());
        let translator = LoadedComponent {
            name: Arc::from("translator"),
            identity: Arc::new(()),
            generation: Arc::new(Generation {
                validation_identity: Arc::new(()),
                imports: Vec::new(),
                exports: vec![Arc::from(TRANSLATOR)],
                compiled: Arc::new(SignatureComponent(translate.clone())),
            }),
            links: LinkTable::default(),
        };
        let mut links = LinkTable::default();
        links.entries.insert(
            TRANSLATOR.to_owned(),
            LinkedProvider::Component(ComponentLink {
                name: translator.name.clone(),
                identity: translator.identity.clone(),
                validated_generation: translator.generation.validation_identity.clone(),
            }),
        );
        lock_or_recover(&app.0.components).insert("translator".into(), translator);
        let imports = guest_importing(
            &app,
            TRANSLATOR,
            links,
            Arc::new(SignatureComponent(translate)),
        );

        assert_import_has_its_own_token(&imports, &kept, |imports, guest| {
            imports.call(
                guest,
                Arc::from("guest"),
                Arc::from(TRANSLATOR),
                Arc::from("translate"),
                vec!["bonjour".into()],
            )
        });
    }

    #[test]
    #[cfg(feature = "wasi")]
    fn an_engine_import_has_its_own_token_under_its_guest() {
        const SETTINGS: &str = "system:settings/config@1.0.0";
        let kept = KeptChain::default();
        let app = app_with(KeepForLater(kept.clone()), &Events::default());
        let links = LinkTable {
            entries: HashMap::from([(
                SETTINGS.to_owned(),
                LinkedProvider::Engine {
                    provider: "settings",
                },
            )]),
            ..LinkTable::default()
        };
        let imports = guest_importing(&app, SETTINGS, links, Arc::new(StreamGeneration));

        assert_import_has_its_own_token(&imports, &kept, |imports, guest| {
            imports.call_engine(EngineCall::new(
                guest,
                Arc::from("guest"),
                Arc::from(SETTINGS),
                Arc::from("read"),
                vec!["theme".into()],
                crate::__engine::EngineFacts::none(),
                Arc::new(EchoTarget),
            ))
        });
    }

    #[test]
    fn kept_middleware_chain_cannot_reach_the_target_after_the_call_is_dropped() {
        let kept = KeptChain::default();
        let app = app_with(KeepForLater(kept.clone()), &Events::default());
        let summarizer = FlakySummarizer::default();
        let mut call = app.dispatch(
            Arc::new(summarizer.clone()),
            summarize_call(),
            Liveness::default(),
            Some(InvocationId::__from_counter(1)),
        );

        assert!(poll_once(&mut call).is_pending());
        drop(call);
        let (next, kept_call) = kept.lock().unwrap().take().unwrap();
        let error = run_to_end(next.run(kept_call)).unwrap_err();

        assert_eq!(error.kind(), crate::CallErrorKind::Cancelled);
        assert_eq!(summarizer.attempts(), 0);
    }

    #[test]
    fn a_chain_step_started_before_the_drop_refuses_when_polled_after_it() {
        let started = StartedStep::default();
        let app = app_with(StartForLater(started.clone()), &Events::default());
        let summarizer = FlakySummarizer::default();
        let mut call = app.dispatch(
            Arc::new(summarizer.clone()),
            summarize_call(),
            Liveness::default(),
            Some(InvocationId::__from_counter(1)),
        );

        assert!(poll_once(&mut call).is_pending());
        drop(call);
        let step = started.lock().unwrap().take().unwrap();
        let error = run_to_end(step).unwrap_err();

        assert_eq!(error.kind(), crate::CallErrorKind::Cancelled);
        assert_eq!(summarizer.attempts(), 0);
    }

    #[test]
    fn a_retry_after_cancellation_is_refused_and_ends_cancelled() {
        let events = Events::default();
        let app = app_with(RetryOnce, &events);
        let caller = Liveness::default();
        let summarizer = FlakySummarizer::default();
        let invocation = InvocationId::__from_counter(1);
        let mut call = app.dispatch(
            Arc::new(summarizer.clone()),
            summarize_call(),
            caller.child(),
            Some(invocation),
        );

        assert!(poll_once(&mut call).is_pending());
        caller.cancel();
        summarizer.failed.store(true, Ordering::Relaxed);
        let Poll::Ready(result) = poll_once(&mut call) else {
            panic!("the retried call is still suspended");
        };

        assert_eq!(result.unwrap_err().kind(), crate::CallErrorKind::Cancelled);
        assert_eq!(summarizer.attempts(), 1);
        assert_eq!(
            invocation_ends(&events),
            [(invocation, InvocationOutcome::Cancelled)]
        );
    }

    #[test]
    fn a_call_under_a_cancelled_caller_starts_ends_cancelled_and_never_runs() {
        let events = Events::default();
        let app = recording_app(&events);
        let caller = Liveness::default();
        caller.cancel();
        let summarizer = FlakySummarizer::default();
        let invocation = InvocationId::__from_counter(1);

        let result = run_to_end(app.dispatch(
            Arc::new(summarizer.clone()),
            summarize_call(),
            caller.child(),
            Some(invocation),
        ));

        assert_eq!(result.unwrap_err().kind(), crate::CallErrorKind::Cancelled);
        assert_eq!(summarizer.attempts(), 0);
        assert!(matches!(
            events.lock().unwrap().first(),
            Some(Event::InvocationStart { invocation: started, .. }) if *started == invocation
        ));
        assert_eq!(
            invocation_ends(&events),
            [(invocation, InvocationOutcome::Cancelled)]
        );
    }

    #[test]
    fn a_cancelled_error_from_middleware_of_a_live_call_ends_failed() {
        let events = Events::default();
        let app = app_with(GiveUp, &events);
        let invocation = InvocationId::__from_counter(1);

        let result = run_to_end(app.dispatch(
            Arc::new(FlakySummarizer::default()),
            summarize_call(),
            Liveness::default(),
            Some(invocation),
        ));

        assert_eq!(result.unwrap_err().kind(), crate::CallErrorKind::Cancelled);
        assert_eq!(
            invocation_ends(&events),
            [(
                invocation,
                InvocationOutcome::Failed(crate::CallErrorKind::Cancelled)
            )]
        );
    }

    struct Refuse;

    impl CallTarget for Refuse {
        fn call(&self, _call: Call) -> BoxFuture<'static, Result<Response, CallError>> {
            Box::pin(async { Err(CallError::refused("notes are private")) })
        }
    }

    fn resource_signature(
        interface: &str,
        resource_interface: &str,
        is_async: bool,
    ) -> Arc<Signature> {
        Arc::new(Signature::new(
            interface,
            "read",
            is_async,
            [(
                Arc::from("note"),
                crate::ValType::Resource {
                    interface: Arc::from(resource_interface),
                    name: Arc::from("note"),
                    ownership: crate::ResourceOwnership::Borrow,
                },
            )],
            Some(crate::ValType::String),
        ))
    }

    fn signature_links(interface: &str, signature: Arc<Signature>) -> LinkTable {
        let mut links = LinkTable::default();
        links.entries.insert(
            interface.to_owned(),
            LinkedProvider::Host {
                provider: HostProvider::new(Arc::new(SignatureProvider)),
                signatures: Arc::from([signature]),
            },
        );
        links
    }

    #[test]
    fn a_link_table_serves_an_import_by_its_exact_name_or_a_compatible_release() {
        let notes = "example:journal/notes@1.2.0";
        let keys = "example:keys/sessions@0.1.0";
        let links = host_links(&[notes, keys]);

        let served = |requested| links.serves(requested).map(|(interface, _)| interface);
        assert_eq!(served(keys), Some(keys));
        assert_eq!(served(notes), Some(notes));
        assert_eq!(served("example:journal/notes@1.0.0"), Some(notes));
        assert_eq!(served("example:keys/sessions@0.2.0"), None);
        assert_eq!(served("example:journal/notes@2.0.0"), None);
    }

    #[test]
    fn a_link_table_prefers_the_exact_name_over_a_compatible_release() {
        let exact = "example:journal/notes@1.2.0";
        for _ in 0..32 {
            let links = host_links(&["example:journal/notes@1.0.0", exact]);
            assert_eq!(
                links.serves(exact).map(|(interface, _)| interface),
                Some(exact)
            );
        }
    }

    fn host_links(interfaces: &[&str]) -> LinkTable {
        let mut links = LinkTable::default();
        for interface in interfaces {
            links.entries.extend(
                signature_links(
                    interface,
                    resource_signature(interface, "example:journal/notes@1.2.0", false),
                )
                .entries,
            );
        }
        links
    }

    #[test]
    fn compatible_resource_interface_versions_match_at_load() {
        let expected = resource_signature(
            "example:journal/notes@1.0.0",
            "example:journal/resources@1.0.0",
            false,
        );
        let provided = resource_signature(
            "example:journal/notes@1.0.1",
            "example:journal/resources@1.0.1",
            false,
        );

        assert_eq!(
            validate_provider_signatures(
                &SignatureComponent(expected),
                &signature_links("example:journal/notes@1.0.1", provided),
            ),
            Ok(())
        );
    }

    #[test]
    fn sync_and_async_provider_signatures_do_not_match() {
        let expected = resource_signature(
            "example:journal/notes@1.0.0",
            "example:journal/resources@1.0.0",
            false,
        );
        let provided = resource_signature(
            "example:journal/notes@1.0.0",
            "example:journal/resources@1.0.0",
            true,
        );

        let error = validate_provider_signatures(
            &SignatureComponent(expected),
            &signature_links("example:journal/notes@1.0.0", provided),
        )
        .unwrap_err();

        assert!(matches!(
            error,
            LifecycleError::SignatureMismatch {
                ref parameter,
                ref expected,
                ref provided,
                ..
            } if parameter == "function mode" && expected == "sync" && provided == "async"
        ));
    }

    #[test]
    fn handle_clones_share_one_live_interface_lease() {
        let app = App::builder()
            .__custom_engine(ExplicitEngine)
            .build()
            .unwrap();
        let identity = Arc::new(());
        let handle = Handle::for_loaded(
            app.clone(),
            &stream_component("journal", identity.clone()),
            "example:journal/notes",
        );
        let clone = handle.clone();
        let key = (IdentityKey(identity), "example:journal/notes");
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
            .__custom_engine(ExplicitEngine)
            .middleware(RewriteEngineImport)
            .build()
            .unwrap();
        lock_or_recover(&app.0.components).insert(
            "guest".into(),
            LoadedComponent {
                name: Arc::from("guest"),
                identity: Arc::new(()),
                generation: Arc::new(Generation {
                    validation_identity: Arc::new(()),
                    imports: vec![Arc::from(INTERFACE)],
                    exports: Vec::new(),
                    compiled: Arc::new(StreamGeneration),
                }),
                links: LinkTable {
                    entries: HashMap::from([(
                        INTERFACE.to_owned(),
                        LinkedProvider::Engine {
                            provider: "settings",
                        },
                    )]),
                    ..LinkTable::default()
                },
            },
        );
        let imports = GenerationImports::new(&app, &lock_or_recover(&app.0.components)["guest"]);
        let values = ready(imports.call_engine(EngineCall::new(
            InvocationContext::default(),
            Arc::from("guest"),
            Arc::from(INTERFACE),
            Arc::from("read"),
            vec!["original".into()],
            crate::__engine::EngineFacts::none(),
            Arc::new(EchoTarget),
        )))
        .unwrap();

        assert_eq!(values, [crate::Val::from("rewritten")]);
    }

    #[test]
    #[cfg(feature = "wasi")]
    fn pinned_engine_call_uses_its_own_import_signature() {
        const INTERFACE: &str = "system:settings/config@1.0.0";
        let signature = |params: &[(&str, crate::ValType)]| {
            Arc::new(Signature::new(
                INTERFACE,
                "read",
                false,
                params
                    .iter()
                    .map(|(name, ty)| (Arc::from(*name), ty.clone())),
                Some(crate::ValType::String),
            ))
        };
        let old_signature = signature(&[("value", crate::ValType::String)]);
        let new_signature = signature(&[
            ("value", crate::ValType::String),
            ("limit", crate::ValType::U32),
        ]);
        let app = App::builder()
            .__custom_engine(ExplicitEngine)
            .build()
            .unwrap();
        let component = LoadedComponent {
            name: Arc::from("guest"),
            identity: Arc::new(()),
            generation: Arc::new(Generation {
                validation_identity: Arc::new(()),
                imports: vec![Arc::from(INTERFACE)],
                exports: Vec::new(),
                compiled: Arc::new(SignatureComponent(old_signature)),
            }),
            links: LinkTable {
                entries: HashMap::from([(
                    INTERFACE.to_owned(),
                    LinkedProvider::Engine {
                        provider: "settings",
                    },
                )]),
                ..LinkTable::default()
            },
        };
        let pinned = GenerationImports::new(&app, &component);
        let mut reloaded = component;
        reloaded.generation = Arc::new(Generation {
            validation_identity: Arc::new(()),
            imports: vec![Arc::from(INTERFACE)],
            exports: Vec::new(),
            compiled: Arc::new(SignatureComponent(new_signature)),
        });
        lock_or_recover(&app.0.components).insert("guest".into(), reloaded);

        let values = ready(pinned.call_engine(EngineCall::new(
            InvocationContext::default(),
            Arc::from("guest"),
            Arc::from(INTERFACE),
            Arc::from("read"),
            vec!["pinned".into()],
            crate::__engine::EngineFacts::none(),
            Arc::new(EchoTarget),
        )))
        .unwrap();

        assert_eq!(values, [crate::Val::from("pinned")]);
    }

    #[test]
    fn engine_channel_events_reach_middleware() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let app = App::builder()
            .__custom_engine(ExplicitEngine)
            .middleware(RecordEvents(events.clone()))
            .build()
            .unwrap();

        let invocation = InvocationId::__from_counter(9);
        app.emit_engine_event(EngineEvent::ChannelOpen {
            invocation,
            stream: 7,
            direction: crate::ChannelDirection::HostToGuest,
        });
        app.emit_engine_event(EngineEvent::ChannelClose {
            invocation,
            stream: 7,
            direction: crate::ChannelDirection::HostToGuest,
        });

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

    fn route_across_component_boundary(param: crate::ValType, arg: crate::Val) -> CallError {
        let app = App::builder()
            .__custom_engine(ExplicitEngine)
            .build()
            .unwrap();
        let target = ComponentTarget::new(
            GenerationImports::new(&app, &stream_component("destination", Arc::new(()))),
            InvocationContext::default(),
            true,
        );
        let call = Call::new(
            Caller::Component(Arc::from("source")),
            "destination",
            Arc::new(Signature::new(
                "example:streams/probe@0.1.0",
                "accept",
                false,
                [(Arc::from("value"), param)],
                None,
            )),
            vec![arg],
        );
        ready(target.call(call)).unwrap_err()
    }

    #[test]
    fn routed_streams_are_refused_before_the_engine_call() {
        let error = route_across_component_boundary(
            crate::ValType::Stream(Some(Box::new(crate::ValType::U8))),
            crate::Val::from(crate::OutputStream::from_bytes(b"routed")),
        );

        assert_eq!(error.kind(), crate::CallErrorKind::Refused);
        assert_eq!(
            error.to_string(),
            "only plain values can cross between components"
        );
    }

    #[test]
    fn routed_resources_are_refused_before_the_engine_call() {
        let error = route_across_component_boundary(
            crate::ValType::Resource {
                interface: Arc::from("example:keys/sessions@0.1.0"),
                name: Arc::from("session"),
                ownership: crate::ResourceOwnership::Own,
            },
            crate::Val::Resource(Resource::__owned(
                "example:keys/sessions@0.1.0",
                "session",
                0,
            )),
        );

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

    struct StreamEngine;

    impl Engine for StreamEngine {
        fn compile(
            &self,
            _bytes: Arc<[u8]>,
        ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
            Box::pin(async { Ok(Arc::new(StreamGeneration) as Arc<dyn CompiledComponent>) })
        }
    }

    struct Notes(Handle);

    impl InterfaceHandle for Notes {
        const INTERFACE: &'static str = "example:journal/notes@1.0.0";

        fn from_loaded(handle: Handle) -> Self {
            Self(handle)
        }
    }

    fn notes_component() -> Component {
        use wit_component::{
            ComponentEncoder, StringEncoding, dummy_module, embed_component_metadata,
        };
        use wit_parser::{ManglingAndAbi, Resolve};

        let mut resolve = Resolve::default();
        let package = resolve
            .push_str(
                "journal.wit",
                "package example:journal@1.0.0;
                 interface notes { read: func() -> string; }
                 world plugin { export notes; }",
            )
            .unwrap();
        let world = resolve.select_world(&[package], Some("plugin")).unwrap();
        let mut module = dummy_module(&resolve, world, ManglingAndAbi::Standard32);
        embed_component_metadata(&mut module, &resolve, world, StringEncoding::UTF8).unwrap();
        let bytes = ComponentEncoder::default()
            .module(&module)
            .unwrap()
            .encode()
            .unwrap();
        Component::from_bytes(bytes).unwrap()
    }

    #[test]
    fn reusing_a_name_leaves_no_unloaded_bookkeeping_behind() {
        let app = App::builder()
            .__custom_engine(StreamEngine)
            .build()
            .unwrap();
        let component = notes_component();
        let first = ready(app.load("journal", component.clone()).into_future()).unwrap();
        let stale = first.get::<Notes>().unwrap();
        ready(first.unload().force().into_future()).unwrap();

        for _ in 0..1_000 {
            let loaded = ready(app.load("journal", component.clone()).into_future()).unwrap();
            drop(loaded.get::<Notes>().unwrap());
            ready(loaded.unload().into_future()).unwrap();
        }

        assert!(lock_or_recover(&app.0.components).is_empty());
        assert!(
            lock_or_recover(&app.0.lifecycle_events.state)
                .pending
                .is_empty()
        );
        assert_eq!(lock_or_recover(&app.0.handle_counts).len(), 1);
        let error = ready(stale.0.call(Notes::INTERFACE, "read", Vec::new())).unwrap_err();
        assert_eq!(error.to_string(), "component `journal` was unloaded");
        drop(stale);
        assert!(lock_or_recover(&app.0.handle_counts).is_empty());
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
    fn nested_values_are_plain() {
        let values = vec![Val::Record(vec![(
            String::from("items"),
            Val::List(vec![Val::Option(Some(Box::new(Val::U32(3))))]),
        )])];

        assert!(values_are_plain(&values));
    }

    const SESSIONS: &str = "example:keys/sessions@1.0.0";

    fn session_type() -> crate::ValType {
        crate::ValType::Resource {
            interface: Arc::from(SESSIONS),
            name: Arc::from("session"),
            ownership: crate::ResourceOwnership::Own,
        }
    }

    fn sessions_signature(function: &str, params: usize, opens: bool) -> Arc<Signature> {
        Arc::new(Signature::new(
            SESSIONS,
            function,
            false,
            ["first", "second"]
                .into_iter()
                .take(params)
                .map(|name| (Arc::from(name), session_type())),
            Some(if opens {
                session_type()
            } else {
                crate::ValType::String
            }),
        ))
    }

    /// A key store that opens numbered sessions, closes the ones it is given, and records the
    /// sessions dropped at it.
    #[derive(Clone, Default)]
    struct SessionStore {
        opened: Arc<std::sync::atomic::AtomicU32>,
        dropped: Arc<Mutex<Vec<u32>>>,
        panics_on_first_drop: bool,
        reuses_one_session: bool,
    }

    impl SessionStore {
        fn dropped(&self) -> Vec<u32> {
            self.dropped.lock().unwrap().clone()
        }
    }

    impl Provider for SessionStore {
        fn call<'a>(
            &'a self,
            _cx: &'a CallContext,
            call: Call,
        ) -> BoxFuture<'a, Result<Response, CallError>> {
            let response = if call.function() == "open" {
                let id = if self.reuses_one_session {
                    0
                } else {
                    self.opened.fetch_add(1, Ordering::Relaxed)
                };
                call.respond_with(Some(Val::Resource(Resource::__owned(
                    SESSIONS, "session", id,
                ))))
            } else {
                call.respond_with(Some(Val::from("closed")))
            };
            Box::pin(std::future::ready(response.map_err(CallError::from)))
        }

        fn drop_resource(&self, _cx: &CallContext, resource: Resource) -> Result<(), CallError> {
            let first = {
                let mut dropped = self.dropped.lock().unwrap();
                dropped.push(resource.id());
                dropped.len() == 1
            };
            assert!(
                !(first && self.panics_on_first_drop),
                "session store poisoned"
            );
            Ok(())
        }
    }

    struct SessionImports(Vec<Arc<Signature>>);

    impl CompiledComponent for SessionImports {
        fn import_signatures(&self) -> Vec<Arc<Signature>> {
            self.0.clone()
        }

        fn import_signature(&self, interface: &str, function: &str) -> Option<Arc<Signature>> {
            self.0
                .iter()
                .find(|signature| {
                    signature.interface() == interface && signature.function() == function
                })
                .cloned()
        }

        fn export_signatures(&self) -> Vec<Arc<Signature>> {
            Vec::new()
        }

        fn call(
            &self,
            _imports: Arc<dyn ImportDispatcher>,
            _context: InvocationContext,
            _component: Arc<str>,
            _interface: Arc<str>,
            _function: Arc<str>,
            _args: Vals,
        ) -> BoxFuture<'_, Result<Vals, CallError>> {
            Box::pin(async { unreachable!() })
        }
    }

    /// A guest that imports the session store through `middleware`, and the store's issuer.
    fn session_guest(
        middleware: impl Middleware + 'static,
        store: &SessionStore,
    ) -> (GenerationImports, wasm_junction_core::ResourceIssuer) {
        session_guest_recording(middleware, store, &Events::default())
    }

    /// A [`session_guest`] whose app records its events in `events`.
    fn session_guest_recording(
        middleware: impl Middleware + 'static,
        store: &SessionStore,
        events: &Events,
    ) -> (GenerationImports, wasm_junction_core::ResourceIssuer) {
        let signatures = vec![
            sessions_signature("open", 0, true),
            sessions_signature("close", 1, false),
            sessions_signature("close-both", 2, false),
        ];
        let host = HostProvider::new(Arc::new(store.clone()));
        let issuer = host.issuer().clone();
        let mut links = LinkTable::default();
        links.entries.insert(
            SESSIONS.to_owned(),
            LinkedProvider::Host {
                provider: host,
                signatures: Arc::from(signatures.clone()),
            },
        );
        let app = app_with(middleware, events);
        let imports = guest_importing(&app, SESSIONS, links, Arc::new(SessionImports(signatures)));
        (imports, issuer)
    }

    fn issued_session(id: u32, issuer: &wasm_junction_core::ResourceIssuer) -> Val {
        Val::Resource(Resource::__owned(SESSIONS, "session", id).__with_issuer(issuer.clone()))
    }

    fn call_sessions<'a>(
        imports: &'a GenerationImports,
        function: &str,
        args: Vals,
    ) -> PendingImport<'a> {
        imports.call(
            InvocationContext::default().with_invocation_id(InvocationId::__from_counter(1)),
            Arc::from("guest"),
            Arc::from(SESSIONS),
            Arc::from(function),
            args,
        )
    }

    /// Fails every call after the provider answered it, as a policy check on results would.
    struct RefuseAfterNext;

    impl Middleware for RefuseAfterNext {
        async fn call(&self, call: Call, next: crate::Next) -> Result<Response, CallError> {
            next.run(call).await?;
            Err(CallError::refused("result withheld by policy"))
        }
    }

    /// A guest call that hands its session to the session store's `close`.
    struct CloseSession {
        imports: Arc<GenerationImports>,
        issuer: wasm_junction_core::ResourceIssuer,
    }

    impl CallTarget for CloseSession {
        fn call(&self, call: Call) -> BoxFuture<'static, Result<Response, CallError>> {
            let imports = self.imports.clone();
            let session = issued_session(4, &self.issuer);
            Box::pin(async move {
                let closed = call_sessions(&imports, "close", vec![session]).await?;
                Ok(call.respond_with(closed.into_iter().next())?)
            })
        }
    }

    #[test]
    fn a_session_sent_to_an_unavailable_import_is_dropped_once_before_its_call_ends() {
        let store = SessionStore::default();
        let events = Events::default();
        let (imports, issuer) =
            session_guest_recording(RecordEvents(Events::default()), &store, &events);
        lock_or_recover(&imports.app.0.components).remove("guest");
        let app = imports.app.clone();
        let invocation = InvocationId::__from_counter(1);

        let error = run_to_end(app.dispatch(
            Arc::new(CloseSession {
                imports: Arc::new(imports),
                issuer,
            }),
            summarize_call(),
            Liveness::default(),
            Some(invocation),
        ))
        .unwrap_err();

        assert_eq!(error.kind(), crate::CallErrorKind::Unavailable);
        assert_eq!(store.dropped(), [4]);
        let events = events.lock().unwrap();
        let drops = events
            .iter()
            .enumerate()
            .filter(|(_, event)| matches!(event, Event::ResourceDrop { id: 4, .. }))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let end = events
            .iter()
            .position(|event| matches!(event, Event::InvocationEnd { .. }));
        assert_eq!(drops.len(), 1);
        assert!(end.is_some_and(|end| drops[0] < end), "{events:?}");
    }

    const THREADS: u64 = 8;
    const ROUNDS: u64 = 1000;

    /// A summary whose network answers once another thread opens its gate.
    #[derive(Clone, Default)]
    struct NetworkGate(Arc<(std::sync::atomic::AtomicBool, Mutex<Option<Waker>>)>);

    impl NetworkGate {
        fn open(&self) {
            self.0.0.store(true, Ordering::SeqCst);
            if let Some(waker) = self.0.1.lock().unwrap().take() {
                waker.wake();
            }
        }
    }

    impl CallTarget for NetworkGate {
        fn call(&self, call: Call) -> BoxFuture<'static, Result<Response, CallError>> {
            let gate = self.clone();
            Box::pin(std::future::poll_fn(move |context| {
                *gate.0.1.lock().unwrap() = Some(context.waker().clone());
                if gate.0.0.load(Ordering::SeqCst) {
                    Poll::Ready(Ok(call
                        .clone()
                        .respond_with(Some(crate::Val::from("summary")))?))
                } else {
                    Poll::Pending
                }
            }))
        }
    }

    /// Runs [`ROUNDS`] rounds on each of [`THREADS`] threads, each with its own invocation.
    fn on_many_threads(round: impl Fn(InvocationId, u64) + Sync) {
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let round = &round;
                scope.spawn(move || {
                    for index in 0..ROUNDS {
                        round(
                            InvocationId::__from_counter(thread * ROUNDS + index + 1),
                            index,
                        );
                    }
                });
            }
        });
    }

    #[test]
    fn a_call_finishing_or_dropped_while_its_answer_arrives_on_another_thread_ends_once() {
        let events = Events::default();
        let app = recording_app(&events);
        let expected = Mutex::new(std::collections::HashMap::new());
        let dropped = Mutex::new(Vec::new());
        let (network, answers) = std::sync::mpsc::channel::<NetworkGate>();
        let answering = std::thread::spawn(move || {
            for gate in answers {
                gate.open();
            }
        });
        on_many_threads(|invocation, round| {
            let gate = NetworkGate::default();
            let mut call = app.dispatch(
                Arc::new(gate.clone()),
                summarize_call(),
                Liveness::default(),
                Some(invocation),
            );
            assert!(poll_once(&mut call).is_pending());
            network.send(gate).unwrap();
            let outcome = if round % 2 == 0 {
                while poll_once(&mut call).is_pending() {
                    std::thread::yield_now();
                }
                InvocationOutcome::Returned
            } else {
                let outcome = if poll_once(&mut call).is_ready() {
                    InvocationOutcome::Returned
                } else {
                    InvocationOutcome::Cancelled
                };
                dropped.lock().unwrap().push(outcome);
                outcome
            };
            drop(call);
            expected.lock().unwrap().insert(invocation, outcome);
        });
        drop(network);
        answering.join().unwrap();

        let ends = invocation_ends(&events);
        assert_eq!(ends.len(), usize::try_from(THREADS * ROUNDS).unwrap());
        let ended = ends
            .into_iter()
            .collect::<std::collections::HashMap<_, _>>();
        let dropped = dropped.into_inner().unwrap();
        for outcome in [InvocationOutcome::Returned, InvocationOutcome::Cancelled] {
            assert!(
                dropped.contains(&outcome),
                "no dropped call ended {outcome:?}"
            );
        }
        assert_eq!(ended, expected.into_inner().unwrap());
    }

    /// A guest's invocation that opens a session, whose result middleware holds.
    struct OpenSession(Arc<GenerationImports>, InvocationId);

    impl CallTarget for OpenSession {
        fn call(&self, _call: Call) -> BoxFuture<'static, Result<Response, CallError>> {
            let imports = self.0.clone();
            let context = InvocationContext::default().with_invocation_id(self.1);
            Box::pin(async move {
                imports
                    .call(
                        context,
                        Arc::from("guest"),
                        Arc::from(SESSIONS),
                        Arc::from("open"),
                        Vec::new(),
                    )
                    .await?;
                Err(CallError::trap("the held session was delivered"))
            })
        }
    }

    #[test]
    fn calls_dropped_on_many_threads_after_their_session_opened_each_drop_it_once() {
        let store = SessionStore::default();
        let events = Events::default();
        let (imports, _) = session_guest_recording(HoldResult, &store, &events);
        let app = imports.app.clone();
        let guest = Arc::new(imports);
        on_many_threads(|invocation, _| {
            let mut call = app.dispatch(
                Arc::new(OpenSession(guest.clone(), invocation)),
                summarize_call(),
                Liveness::default(),
                Some(invocation),
            );
            assert!(poll_once(&mut call).is_pending());
            drop(call);
        });

        let races = usize::try_from(THREADS * ROUNDS).unwrap();
        let mut dropped = store.dropped();
        dropped.sort_unstable();
        dropped.dedup();
        assert_eq!(dropped.len(), races);
        let ends = invocation_ends(&events);
        assert_eq!(ends.len(), races);
        assert!(
            ends.iter()
                .all(|(_, outcome)| *outcome == InvocationOutcome::Cancelled)
        );
        let mut drops = std::collections::HashMap::new();
        for event in events.lock().unwrap().iter() {
            if let Event::ResourceDrop { invocation, .. } = event {
                *drops.entry(*invocation).or_insert(0) += 1;
            }
        }
        assert_eq!(drops.len(), races);
        assert!(drops.values().all(|count| *count == 1));
    }

    #[test]
    fn a_session_refused_after_it_was_opened_is_dropped_once() {
        let store = SessionStore::default();
        let (imports, _) = session_guest(RefuseAfterNext, &store);

        let error = run_to_end(call_sessions(&imports, "open", Vec::new())).unwrap_err();

        assert_eq!(error.kind(), crate::CallErrorKind::Refused);
        assert_eq!(store.dropped(), [0]);
    }

    #[test]
    fn a_session_delivered_before_a_refusal_is_left_to_its_provider() {
        let store = SessionStore::default();
        let (imports, issuer) = session_guest(RefuseAfterNext, &store);

        let error = run_to_end(call_sessions(
            &imports,
            "close",
            vec![issued_session(4, &issuer)],
        ))
        .unwrap_err();

        assert_eq!(error.kind(), crate::CallErrorKind::Refused);
        assert!(store.dropped().is_empty());
    }

    /// Waits for consent before the rest of the chain, and never gets it.
    struct AwaitConsent;

    impl Middleware for AwaitConsent {
        async fn call(&self, _call: Call, _next: crate::Next) -> Result<Response, CallError> {
            std::future::pending().await
        }
    }

    /// Holds every result for a slow audit write that never finishes.
    struct HoldResult;

    impl Middleware for HoldResult {
        async fn call(&self, call: Call, next: crate::Next) -> Result<Response, CallError> {
            next.run(call).await?;
            std::future::pending().await
        }
    }

    /// Calls the rest of the chain twice and answers with the second result, as a retry would.
    struct CallTwice;

    impl Middleware for CallTwice {
        async fn call(&self, call: Call, next: crate::Next) -> Result<Response, CallError> {
            next.clone().run(call.clone()).await?;
            next.run(call).await
        }
    }

    fn dropped_while_pending(imports: &GenerationImports, function: &str, args: Vals) {
        let mut import = call_sessions(imports, function, args);
        assert!(poll_once(&mut import).is_pending());
        drop(import);
    }

    #[test]
    fn a_dropped_import_drops_a_session_that_never_reached_the_provider_once() {
        let store = SessionStore::default();
        let (imports, issuer) = session_guest(AwaitConsent, &store);

        dropped_while_pending(&imports, "close", vec![issued_session(4, &issuer)]);

        assert_eq!(store.dropped(), [4]);
    }

    #[test]
    fn a_dropped_import_drops_a_session_the_provider_returned_once() {
        let store = SessionStore::default();
        let (imports, _) = session_guest(HoldResult, &store);

        dropped_while_pending(&imports, "open", Vec::new());

        assert_eq!(store.dropped(), [0]);
    }

    #[test]
    fn a_session_from_a_discarded_response_is_dropped_once() {
        let store = SessionStore::default();
        let (imports, _) = session_guest(CallTwice, &store);

        let values = run_to_end(call_sessions(&imports, "open", Vec::new())).unwrap();

        assert!(matches!(&values[..], [Val::Resource(session)] if session.id() == 1));
        assert_eq!(store.dropped(), [0]);
    }

    /// Calls the rest of the chain twice and answers with the first result.
    struct CallTwiceKeepFirst;

    impl Middleware for CallTwiceKeepFirst {
        async fn call(&self, call: Call, next: crate::Next) -> Result<Response, CallError> {
            let first = next.clone().run(call.clone()).await?;
            next.run(call).await?;
            Ok(first)
        }
    }

    /// Calls the rest of the chain twice, then refuses the result.
    struct CallTwiceThenRefuse;

    impl Middleware for CallTwiceThenRefuse {
        async fn call(&self, call: Call, next: crate::Next) -> Result<Response, CallError> {
            next.clone().run(call.clone()).await?;
            next.run(call).await?;
            Err(CallError::refused("result withheld by policy"))
        }
    }

    fn store_reusing_one_session() -> SessionStore {
        SessionStore {
            reuses_one_session: true,
            ..SessionStore::default()
        }
    }

    #[test]
    fn a_kept_first_response_drops_only_the_second_session() {
        let store = SessionStore::default();
        let (imports, _) = session_guest(CallTwiceKeepFirst, &store);

        let values = run_to_end(call_sessions(&imports, "open", Vec::new())).unwrap();

        assert!(matches!(&values[..], [Val::Resource(session)] if session.id() == 0));
        assert_eq!(store.dropped(), [1]);
    }

    #[test]
    fn a_session_returned_twice_and_kept_is_not_dropped() {
        let store = store_reusing_one_session();
        let (imports, _) = session_guest(CallTwiceKeepFirst, &store);

        let values = run_to_end(call_sessions(&imports, "open", Vec::new())).unwrap();

        assert!(matches!(&values[..], [Val::Resource(session)] if session.id() == 0));
        assert!(store.dropped().is_empty());
    }

    #[test]
    fn a_session_returned_twice_and_refused_is_dropped_once() {
        let store = store_reusing_one_session();
        let (imports, _) = session_guest(CallTwiceThenRefuse, &store);

        let error = run_to_end(call_sessions(&imports, "open", Vec::new())).unwrap_err();

        assert_eq!(error.kind(), crate::CallErrorKind::Refused);
        assert_eq!(store.dropped(), [0]);
    }

    /// Answers every call from a cache, without reaching the provider.
    struct AnswerFromCache;

    impl Middleware for AnswerFromCache {
        fn call(
            &self,
            call: Call,
            _next: crate::Next,
        ) -> impl Future<Output = Result<Response, CallError>> {
            std::future::ready(
                call.respond_with(Some(Val::from("closed")))
                    .map_err(CallError::from),
            )
        }
    }

    #[test]
    fn a_session_answered_without_its_provider_is_dropped_once() {
        let store = SessionStore::default();
        let (imports, issuer) = session_guest(AnswerFromCache, &store);

        let values = run_to_end(call_sessions(
            &imports,
            "close",
            vec![issued_session(4, &issuer)],
        ))
        .unwrap();

        assert_eq!(values, [Val::from("closed")]);
        assert_eq!(store.dropped(), [4]);
    }

    #[test]
    fn a_panicking_drop_leaves_the_other_dropped_sessions_to_drop() {
        let store = SessionStore {
            panics_on_first_drop: true,
            ..SessionStore::default()
        };
        let (imports, issuer) = session_guest(AwaitConsent, &store);

        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            dropped_while_pending(
                &imports,
                "close-both",
                vec![issued_session(4, &issuer), issued_session(5, &issuer)],
            );
        }))
        .unwrap_err();

        assert_eq!(panic_message(&*panic), Some("session store poisoned"));
        assert_eq!(store.dropped(), [4, 5]);
    }
}
