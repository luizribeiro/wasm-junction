use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use wasm_junction_core::{CompiledComponent, Signature};

use super::{
    App, ClaimedLinks, ComponentTargets, Generation, LifecycleError, LinkTable, LinkedImports,
    LinkedProvider, LoadedComponent, ProspectiveExports, Reload, interfaces_compatible,
    linked_imports, linked_providers, lock_or_recover, sorted_resource_exports,
    validate_link_signatures_with,
};
use crate::Component;
use crate::component::ComponentParts;

struct PendingReload {
    bytes: Arc<[u8]>,
    name: String,
    imports: Vec<String>,
    exports: Vec<String>,
    links: LinkTable,
    component_links: Vec<super::Loaded>,
    identity: Arc<()>,
    force: bool,
}

#[derive(Clone)]
struct SignatureGeneration {
    identity: Arc<()>,
    exports: Vec<Arc<str>>,
    compiled: Arc<dyn CompiledComponent>,
}

type SignatureView = BTreeMap<String, SignatureGeneration>;

impl App {
    pub(super) async fn unload_loaded(
        &self,
        name: &str,
        identity: &Arc<()>,
        force: bool,
    ) -> Result<(), LifecycleError> {
        std::future::ready(self.unload_inner(name, identity, force)).await
    }

    fn unload_inner(
        &self,
        name: &str,
        identity: &Arc<()>,
        force: bool,
    ) -> Result<(), LifecycleError> {
        let mut components = self.lock_components();
        let component = components.get(name).ok_or(LifecycleError::Unloaded)?;
        if !Arc::ptr_eq(identity, &component.identity) {
            return Err(LifecycleError::Unloaded);
        }
        if !force {
            let handles = lock_or_recover(&self.0.handle_counts);
            let links = linked_imports(&components);
            let dependents = breaking_dependents(&components, &links, &handles, name, &[], None);
            if !dependents.is_empty() {
                return Err(LifecycleError::InUse {
                    component: name.to_owned(),
                    dependents,
                });
            }
        }
        let removed = components.remove(name).ok_or(LifecycleError::Unloaded)?;
        let ticket = self.next_lifecycle_event();
        drop(components);
        self.emit_lifecycle([super::PendingLifecycleEvent::retiring(
            ticket,
            crate::Event::Unload {
                component: Arc::from(name),
            },
            removed.links,
            Some(removed.generation),
        )]);
        Ok(())
    }

    /// Replaces several loaded components as one atomic operation.
    ///
    /// Replacement imports are checked against all other replacements, regardless of order.
    /// Each component keeps explicit links for compatible replacement imports and discards links
    /// for imports it no longer has.
    ///
    /// # Errors
    ///
    /// No component is changed when this method returns an error.
    ///
    /// - [`LifecycleError::Unloaded`] when a target was unloaded.
    /// - [`LifecycleError::ForeignApp`] when a target belongs to another application.
    /// - [`LifecycleError::DuplicateTarget`] when a target appears more than once in the batch.
    /// - [`LifecycleError::MissingImports`] when a replacement import has no link after
    ///   considering the complete batch.
    /// - [`LifecycleError::SignatureMismatch`] when a replacement import differs from its link.
    /// - [`LifecycleError::ResourceExports`] when a replacement export defines a guest resource.
    /// - [`LifecycleError::InUse`] when another component or live handle still uses an export or
    ///   function shape a replacement would remove.
    /// - [`LifecycleError::Compile`] when the engine cannot compile a replacement.
    pub async fn reload_all(
        &self,
        reloads: impl IntoIterator<Item = Reload>,
    ) -> Result<(), LifecycleError> {
        let mut targets = HashSet::new();
        let mut pending = Vec::new();
        for reload in reloads {
            if !Arc::ptr_eq(&self.0, &reload.app.0) {
                return Err(LifecycleError::ForeignApp {
                    component: reload.name.to_string(),
                });
            }
            if !targets.insert(Arc::as_ptr(&reload.identity)) {
                return Err(LifecycleError::DuplicateTarget(reload.name.to_string()));
            }
            pending.push(self.pending_reload(reload)?);
        }
        self.reload_pending(pending).await
    }

    pub(super) async fn reload_loaded(
        &self,
        name: String,
        identity: Arc<()>,
        component: Component,
        links: Vec<crate::Provided>,
        component_links: Vec<super::Loaded>,
        force: bool,
    ) -> Result<(), LifecycleError> {
        let reload = Reload {
            app: self.clone(),
            name: Arc::from(name),
            identity,
            component,
            links,
            component_links,
            force,
        };
        let pending = self.pending_reload(reload)?;
        self.reload_pending(vec![pending]).await
    }

    fn pending_reload(&self, reload: Reload) -> Result<PendingReload, LifecycleError> {
        let mut pending = pending_reload(
            reload.name.to_string(),
            reload.component,
            reload.identity,
            reload.force,
        )?;
        pending.links = linked_providers(reload.links, &*self.0.engine, &pending.imports)?;
        pending.component_links = reload.component_links;
        Ok(pending)
    }

    #[cfg_attr(
        target_family = "wasm",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "reloaded generations use Arc so in-flight calls can retain them on every engine"
        )
    )]
    async fn reload_pending(&self, pending: Vec<PendingReload>) -> Result<(), LifecycleError> {
        let prospective = prospective_exports(&pending);
        self.reload_link_view(&pending, &self.lock_components(), &prospective)?;
        let mut compiled = Vec::with_capacity(pending.len());
        for replacement in &pending {
            compiled.push(
                self.0
                    .engine
                    .compile(replacement.bytes.clone())
                    .await
                    .map_err(LifecycleError::Compile)?,
            );
        }
        let mut components = self.lock_components();
        let links = self.validate_reloads(&pending, &compiled, &components, &prospective)?;
        let validated_consumers = pending
            .iter()
            .map(|replacement| replacement.name.clone())
            .collect::<HashSet<_>>();
        let validated_providers = pending
            .iter()
            .filter(|replacement| !replacement.force)
            .map(|replacement| replacement.name.clone())
            .collect::<HashSet<_>>();
        let target_order = pending
            .iter()
            .enumerate()
            .map(|(index, replacement)| (replacement.name.as_str(), index))
            .collect::<HashMap<_, _>>();
        let mut loaded = components
            .values_mut()
            .filter_map(|component| {
                target_order
                    .get(component.name.as_ref())
                    .map(|index| (*index, component))
            })
            .collect::<Vec<_>>();
        loaded.sort_by_key(|(index, _)| *index);
        debug_assert_eq!(loaded.len(), pending.len());
        drop(target_order);
        let mut retired = Vec::with_capacity(pending.len());
        for (((replacement, compiled), links), (_, loaded)) in
            pending.into_iter().zip(compiled).zip(links).zip(loaded)
        {
            let old_event_links = loaded
                .links
                .event_links(loaded.generation.imports.iter().map(AsRef::as_ref));
            let new_event_links = links.event_links(replacement.imports.iter().map(String::as_str));
            let (removed_links, added_links) = link_changes(&old_event_links, &new_event_links);
            let new_exports = replacement
                .exports
                .iter()
                .cloned()
                .map(Arc::from)
                .collect::<Vec<_>>();
            let old_links = std::mem::replace(&mut loaded.links, links);
            let old_generation = std::mem::replace(
                &mut loaded.generation,
                Arc::new(Generation {
                    validation_identity: Arc::new(()),
                    imports: replacement.imports.into_iter().map(Arc::from).collect(),
                    exports: new_exports.clone(),
                    compiled,
                }),
            );
            retired.push((
                crate::Event::Reload {
                    component: loaded.name.clone(),
                    old_exports: old_generation.exports.clone(),
                    new_exports,
                    removed_links,
                    added_links,
                },
                old_links,
                Some(old_generation),
            ));
        }
        refresh_validated_generations(&mut components, &validated_consumers, &validated_providers);
        let events = retired
            .into_iter()
            .map(|(event, links, generation)| {
                super::PendingLifecycleEvent::retiring(
                    self.next_lifecycle_event(),
                    event,
                    links,
                    generation,
                )
            })
            .collect::<Vec<_>>();
        drop(components);
        self.emit_lifecycle(events);
        Ok(())
    }

    fn validate_reloads(
        &self,
        pending: &[PendingReload],
        compiled: &[Arc<dyn CompiledComponent>],
        components: &BTreeMap<String, LoadedComponent>,
        prospective: &ProspectiveExports,
    ) -> Result<Vec<LinkTable>, LifecycleError> {
        let (reload_links, links_by_component) =
            self.reload_link_view(pending, components, prospective)?;
        let signatures = signature_view(components, pending, compiled, prospective);
        let handles = lock_or_recover(&self.0.handle_counts);
        for (compiled, links) in compiled.iter().zip(&reload_links) {
            validate_link_signatures_with(&**compiled, links, |link, interface, function| {
                signatures.export_signature(link, interface, function)
            })?;
        }
        for replacement in pending {
            if !replacement.force {
                let dependents = breaking_dependents(
                    components,
                    &links_by_component,
                    &handles,
                    &replacement.name,
                    &replacement.exports,
                    Some(&signatures),
                );
                if !dependents.is_empty() {
                    return Err(LifecycleError::InUse {
                        component: replacement.name.clone(),
                        dependents,
                    });
                }
            }
        }
        drop(handles);
        Ok(reload_links)
    }

    fn reload_link_view(
        &self,
        pending: &[PendingReload],
        components: &BTreeMap<String, LoadedComponent>,
        prospective: &ProspectiveExports,
    ) -> Result<(Vec<LinkTable>, BTreeMap<String, LinkedImports>), LifecycleError> {
        validate_reload_targets(pending, components)?;
        let mut links_by_component = linked_imports(components);
        let mut reload_links = Vec::with_capacity(pending.len());
        for replacement in pending {
            let loaded = components
                .get(&replacement.name)
                .ok_or(LifecycleError::Unloaded)?;
            let links = self.reload_links(replacement, loaded, components, prospective)?;
            reload_links.push(links);
        }
        for (replacement, links) in pending.iter().zip(&reload_links) {
            let next = links_by_component
                .get_mut(&replacement.name)
                .ok_or(LifecycleError::Unloaded)?;
            next.links.clone_from(links);
            next.imports.clone_from(&replacement.imports);
        }
        for replacement in pending {
            let links = links_by_component
                .get(&replacement.name)
                .ok_or(LifecycleError::Unloaded)?;
            validate_reload_links(links, components)?;
        }
        Ok((reload_links, links_by_component))
    }

    fn reload_links(
        &self,
        replacement: &PendingReload,
        loaded: &LoadedComponent,
        components: &std::collections::BTreeMap<String, LoadedComponent>,
        prospective: &ProspectiveExports,
    ) -> Result<LinkTable, LifecycleError> {
        let retained = retained_links(&loaded.links, &replacement.imports);
        let mut links = retained.merged(&replacement.links);
        let additions = self.linked_components_with(
            &replacement.name,
            Some(&loaded.identity),
            &replacement.imports,
            ClaimedLinks {
                links: &replacement.links,
                additions: LinkTable::default(),
            },
            ComponentTargets {
                handles: &replacement.component_links,
                components,
                prospective: Some(prospective),
            },
        )?;
        links.replace_with(&additions);
        Ok(links)
    }
}

fn link_changes(
    old: &[crate::EventLink],
    new: &[crate::EventLink],
) -> (Vec<crate::EventLink>, Vec<crate::EventLink>) {
    let removed = old
        .iter()
        .filter(|link| !new.contains(link))
        .cloned()
        .collect();
    let added = new
        .iter()
        .filter(|link| !old.contains(link))
        .cloned()
        .collect();
    (removed, added)
}

fn pending_reload(
    name: String,
    component: Component,
    identity: Arc<()>,
    force: bool,
) -> Result<PendingReload, LifecycleError> {
    let ComponentParts {
        bytes,
        imports,
        exports,
        resource_exports,
        ..
    } = component.into_parts();
    let resource_exports = sorted_resource_exports(resource_exports);
    if !resource_exports.is_empty() {
        return Err(LifecycleError::ResourceExports(resource_exports));
    }
    Ok(PendingReload {
        bytes,
        name,
        imports,
        exports,
        links: LinkTable::default(),
        component_links: Vec::new(),
        identity,
        force,
    })
}

fn validate_reload_targets(
    pending: &[PendingReload],
    components: &BTreeMap<String, LoadedComponent>,
) -> Result<(), LifecycleError> {
    for replacement in pending {
        let loaded = components
            .get(&replacement.name)
            .ok_or(LifecycleError::Unloaded)?;
        if !Arc::ptr_eq(&replacement.identity, &loaded.identity) {
            return Err(LifecycleError::Unloaded);
        }
    }
    Ok(())
}

fn signature_view(
    components: &BTreeMap<String, LoadedComponent>,
    pending: &[PendingReload],
    compiled: &[Arc<dyn CompiledComponent>],
    prospective: &ProspectiveExports,
) -> SignatureView {
    let mut view = components
        .iter()
        .map(|(name, component)| {
            (
                name.clone(),
                SignatureGeneration {
                    identity: component.identity.clone(),
                    exports: component.generation.exports.clone(),
                    compiled: component.generation.compiled.clone(),
                },
            )
        })
        .collect::<SignatureView>();
    for (replacement, compiled) in pending.iter().zip(compiled) {
        view.insert(
            replacement.name.clone(),
            SignatureGeneration {
                identity: replacement.identity.clone(),
                exports: prospective
                    .get(&replacement.name)
                    .into_iter()
                    .flatten()
                    .cloned()
                    .map(Arc::from)
                    .collect(),
                compiled: compiled.clone(),
            },
        );
    }
    view
}

fn prospective_exports(pending: &[PendingReload]) -> ProspectiveExports {
    ProspectiveExports(
        pending
            .iter()
            .map(|replacement| (replacement.name.clone(), replacement.exports.clone()))
            .collect(),
    )
}

fn refresh_validated_generations(
    components: &mut BTreeMap<String, LoadedComponent>,
    validated_consumers: &HashSet<String>,
    validated_providers: &HashSet<String>,
) {
    let generations = components
        .iter()
        .map(|(name, component)| {
            (
                name.clone(),
                (
                    component.identity.clone(),
                    component.generation.validation_identity.clone(),
                ),
            )
        })
        .collect::<BTreeMap<_, _>>();
    for (consumer, component) in components {
        for provider in component.links.entries.values_mut() {
            let LinkedProvider::Component(link) = provider else {
                continue;
            };
            if !validated_consumers.contains(consumer)
                && !validated_providers.contains(link.name.as_ref())
            {
                continue;
            }
            let Some((_identity, generation)) = generations
                .get(link.name.as_ref())
                .filter(|(identity, _)| Arc::ptr_eq(identity, &link.identity))
            else {
                continue;
            };
            link.validated_generation.clone_from(generation);
        }
    }
}

impl SignatureGeneration {
    fn export_signature(&self, interface: &str, function: &str) -> Option<Arc<Signature>> {
        let interface = self
            .exports
            .iter()
            .find(|export| interfaces_compatible(interface, export))?;
        self.compiled.export_signature(interface, function)
    }
}

trait SignatureViewExt {
    fn export_signature(
        &self,
        link: &super::ComponentLink,
        interface: &str,
        function: &str,
    ) -> Option<Arc<Signature>>;
}

impl SignatureViewExt for SignatureView {
    fn export_signature(
        &self,
        link: &super::ComponentLink,
        interface: &str,
        function: &str,
    ) -> Option<Arc<Signature>> {
        let component = self
            .get(link.name.as_ref())
            .filter(|component| Arc::ptr_eq(&component.identity, &link.identity))?;
        component.export_signature(interface, function)
    }
}

fn breaking_dependents(
    components: &std::collections::BTreeMap<String, LoadedComponent>,
    consumers: &std::collections::BTreeMap<String, LinkedImports>,
    handles: &HashMap<(super::IdentityKey, &'static str), usize>,
    name: &str,
    exports: &[String],
    signatures: Option<&SignatureView>,
) -> Vec<String> {
    let mut dependents = Vec::new();
    for (consumer, component) in consumers {
        if consumer == name {
            continue;
        }
        for (interface, provider) in &component.links.entries {
            let LinkedProvider::Component(target) = provider else {
                continue;
            };
            let targets_component = target.name.as_ref() == name
                && components
                    .get(name)
                    .is_some_and(|provider| Arc::ptr_eq(&provider.identity, &target.identity));
            if targets_component && link_breaks(signatures, consumer, interface, target, exports) {
                dependents.push(consumer.clone());
            }
        }
    }
    if let Some(component) = components.get(name) {
        for ((handle_identity, interface), count) in handles {
            if handle_identity.matches(&component.identity)
                && *count > 0
                && handle_breaks(component, interface, exports, signatures)
            {
                dependents.push(format!("host handle for `{name}` uses `{interface}`"));
            }
        }
    }
    dependents.sort();
    dependents.dedup();
    dependents
}

fn link_breaks(
    signatures: Option<&SignatureView>,
    consumer: &str,
    interface: &str,
    target: &super::ComponentLink,
    exports: &[String],
) -> bool {
    let Some(signatures) = signatures else {
        return !exports
            .iter()
            .any(|export| interfaces_compatible(interface, export));
    };
    let Some(consumer) = signatures.get(consumer) else {
        return true;
    };
    let Some(provider) = signatures
        .get(target.name.as_ref())
        .filter(|provider| Arc::ptr_eq(&provider.identity, &target.identity))
    else {
        return true;
    };
    if !provider
        .exports
        .iter()
        .any(|export| interfaces_compatible(interface, export))
    {
        return true;
    }
    consumer
        .compiled
        .import_signatures()
        .iter()
        .filter(|signature| interfaces_compatible(interface, signature.interface()))
        .any(|expected| !has_compatible_signature(expected, provider))
}

fn handle_breaks(
    current: &LoadedComponent,
    interface: &str,
    exports: &[String],
    signatures: Option<&SignatureView>,
) -> bool {
    if !current.exports_interface(interface) {
        return false;
    }
    let Some(signatures) = signatures else {
        return !exports
            .iter()
            .any(|export| interfaces_compatible(interface, export));
    };
    let Some(replacement) = signatures.get(current.name.as_ref()) else {
        return true;
    };
    if !replacement
        .exports
        .iter()
        .any(|export| interfaces_compatible(interface, export))
    {
        return true;
    }
    current
        .generation
        .compiled
        .export_signatures()
        .iter()
        .filter(|signature| interfaces_compatible(interface, signature.interface()))
        .any(|expected| !has_compatible_signature(expected, replacement))
}

fn has_compatible_signature(expected: &Signature, provider: &SignatureGeneration) -> bool {
    provider
        .export_signature(expected.interface(), expected.function())
        .is_some_and(|provided| {
            expected
                .mismatch(&provided, interfaces_compatible)
                .is_none()
        })
}

fn retained_links(links: &LinkTable, imports: &[String]) -> LinkTable {
    let entries: HashMap<String, LinkedProvider> = links
        .entries
        .iter()
        .filter(|(interface, _)| {
            imports
                .iter()
                .any(|import| interfaces_compatible(import, interface))
        })
        .map(|(interface, provider)| (interface.clone(), provider.clone()))
        .collect();
    #[cfg(feature = "wasi")]
    let serves = |name: &str| {
        entries.values().any(
            |provider| matches!(provider, LinkedProvider::Engine { provider } if *provider == name),
        )
    };
    #[cfg(feature = "wasi")]
    let settings = (
        links
            .wasi
            .clone()
            .filter(|_| serves(crate::__engine::WASI_PROVIDER_NAME)),
        links
            .http
            .clone()
            .filter(|_| serves(crate::__engine::WASI_HTTP_PROVIDER_NAME)),
    );
    #[cfg(not(feature = "wasi"))]
    let settings = (None, None);
    LinkTable {
        entries,
        wasi: settings.0,
        http: settings.1,
    }
}

fn validate_reload_links(
    linked: &LinkedImports,
    components: &BTreeMap<String, LoadedComponent>,
) -> Result<(), LifecycleError> {
    let missing = linked
        .imports
        .iter()
        .filter(|import| {
            linked.links.serves(import).is_none_or(|(_, provider)| {
                let LinkedProvider::Component(target) = provider else {
                    return false;
                };
                !components
                    .get(target.name.as_ref())
                    .is_some_and(|component| Arc::ptr_eq(&component.identity, &target.identity))
            })
        })
        .cloned()
        .collect();
    super::missing_imports_result(missing)
}
