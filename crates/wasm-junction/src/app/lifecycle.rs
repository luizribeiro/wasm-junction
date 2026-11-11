use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::{
    App, ClaimedLinks, ComponentLink, Generation, LifecycleError, LinkTable, LinkedImports,
    LoadedComponent, Reload, interfaces_compatible, linked_imports, linked_providers,
    lock_or_recover, sorted_resource_exports, validate_linked_imports,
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

struct ReloadLinks {
    legacy: HashMap<String, String>,
    components: HashMap<String, ComponentLink>,
    providers: LinkTable,
}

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
            let dependents = breaking_dependents(&components, &links, &handles, name, &[]);
            if !dependents.is_empty() {
                return Err(LifecycleError::InUse {
                    component: name.to_owned(),
                    dependents,
                });
            }
        }
        let removed = components.remove(name).ok_or(LifecycleError::Unloaded)?;
        lock_or_recover(&self.0.unloaded)
            .insert(name.to_owned(), removed.generation.exports.clone());
        lock_or_recover(&self.0.settings).remove(name);
        drop(components);
        self.emit(&crate::Event::Unload {
            component: Arc::from(name),
        });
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
    /// - [`LifecycleError::MissingImports`] when a replacement import has no provider after
    ///   considering the complete batch.
    /// - [`LifecycleError::ResourceExports`] when a replacement export defines a guest resource.
    /// - [`LifecycleError::InUse`] when another component or live handle still uses an export a
    ///   replacement would remove.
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
        self.validate_reloads(&pending, &self.lock_components())?;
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
        self.validate_reloads(&pending, &components)?;
        let mut events = Vec::with_capacity(pending.len());
        for (replacement, compiled) in pending.into_iter().zip(compiled) {
            let loaded = components
                .get(&replacement.name)
                .ok_or(LifecycleError::Unloaded)?;
            let links = self.reload_links(&replacement, loaded, &components)?;
            let loaded = components
                .get_mut(&replacement.name)
                .ok_or(LifecycleError::Unloaded)?;
            loaded.provider_links = links.providers;
            loaded.component_links = links.components;
            loaded.links = links.legacy;
            let old_exports = loaded.generation.exports.clone();
            let new_exports = replacement
                .exports
                .iter()
                .cloned()
                .map(Arc::from)
                .collect::<Vec<_>>();
            loaded.generation = Arc::new(Generation {
                imports: replacement.imports.into_iter().map(Arc::from).collect(),
                exports: new_exports.clone(),
                compiled,
            });
            events.push(crate::Event::Reload {
                component: loaded.name.clone(),
                old_exports,
                new_exports,
            });
        }
        drop(components);
        for event in events {
            self.emit(&event);
        }
        Ok(())
    }

    fn validate_reloads(
        &self,
        pending: &[PendingReload],
        components: &std::collections::BTreeMap<String, LoadedComponent>,
    ) -> Result<(), LifecycleError> {
        let handles = lock_or_recover(&self.0.handle_counts);
        let mut links_by_component = linked_imports(components);
        for replacement in pending {
            let loaded = components
                .get(&replacement.name)
                .ok_or(LifecycleError::Unloaded)?;
            if !Arc::ptr_eq(&replacement.identity, &loaded.identity) {
                return Err(LifecycleError::Unloaded);
            }
            let next = links_by_component
                .get_mut(&replacement.name)
                .ok_or(LifecycleError::Unloaded)?;
            let links = self.reload_links(replacement, loaded, components)?;
            next.links = links.legacy;
            next.provider_links = links.providers;
            next.component_links = links.components;
            next.imports.clone_from(&replacement.imports);
        }
        for replacement in pending {
            if !replacement.force {
                let dependents = breaking_dependents(
                    components,
                    &links_by_component,
                    &handles,
                    &replacement.name,
                    &replacement.exports,
                );
                if !dependents.is_empty() {
                    return Err(LifecycleError::InUse {
                        component: replacement.name.clone(),
                        dependents,
                    });
                }
            }
        }
        for replacement in pending {
            let links = links_by_component
                .get(&replacement.name)
                .ok_or(LifecycleError::Unloaded)?;
            validate_linked_imports(
                &links.imports,
                &links.links,
                &links.component_links,
                &links.provider_links,
            )?;
        }
        Ok(())
    }

    fn reload_links(
        &self,
        replacement: &PendingReload,
        loaded: &LoadedComponent,
        components: &std::collections::BTreeMap<String, LoadedComponent>,
    ) -> Result<ReloadLinks, LifecycleError> {
        let legacy = retained_links(&loaded.links, &replacement.imports);
        let merged = loaded
            .provider_links
            .merged(&replacement.links, &replacement.imports)?;
        let providers = retained_provider_links(&merged, &replacement.imports);
        let mut component_links =
            retained_component_links(&loaded.component_links, &replacement.imports);
        let additions = self.linked_components(
            &replacement.name,
            Some(&loaded.identity),
            &replacement.imports,
            ClaimedLinks {
                provider_links: &providers,
                legacy_links: &legacy,
                component_links: &component_links,
                additions: HashMap::new(),
            },
            &replacement.component_links,
            components,
        )?;
        component_links.extend(additions);
        Ok(ReloadLinks {
            legacy,
            components: component_links,
            providers,
        })
    }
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

fn breaking_dependents(
    components: &std::collections::BTreeMap<String, LoadedComponent>,
    consumers: &std::collections::BTreeMap<String, LinkedImports>,
    handles: &HashMap<(String, &'static str), usize>,
    name: &str,
    exports: &[String],
) -> Vec<String> {
    let mut dependents = Vec::new();
    for (consumer, component) in consumers {
        if consumer == name {
            continue;
        }
        for (interface, provider) in &component.links {
            if provider == name
                && !exports
                    .iter()
                    .any(|export| interfaces_compatible(interface, export))
            {
                dependents.push(format!("{consumer} links `{interface}`"));
            }
        }
        for (interface, target) in &component.component_links {
            if target.name.as_ref() == name
                && components
                    .get(name)
                    .is_some_and(|provider| Arc::ptr_eq(&provider.identity, &target.identity))
                && !exports
                    .iter()
                    .any(|export| interfaces_compatible(interface, export))
            {
                dependents.push(consumer.clone());
            }
        }
    }
    if let Some(component) = components.get(name) {
        for ((handle_component, interface), count) in handles {
            if handle_component == name
                && *count > 0
                && component.exports_interface(interface)
                && !exports
                    .iter()
                    .any(|export| interfaces_compatible(interface, export))
            {
                dependents.push(format!("host handle for `{name}` uses `{interface}`"));
            }
        }
    }
    dependents.sort();
    dependents.dedup();
    dependents
}

fn retained_links(links: &HashMap<String, String>, imports: &[String]) -> HashMap<String, String> {
    imports
        .iter()
        .filter_map(|import| {
            links
                .iter()
                .find(|(linked, _)| interfaces_compatible(import, linked))
                .map(|(_, provider)| (import.clone(), provider.clone()))
        })
        .collect()
}

fn retained_component_links(
    links: &HashMap<String, ComponentLink>,
    imports: &[String],
) -> HashMap<String, ComponentLink> {
    imports
        .iter()
        .filter_map(|import| {
            links
                .iter()
                .find(|(linked, _)| interfaces_compatible(import, linked))
                .map(|(_, provider)| (import.clone(), provider.clone()))
        })
        .collect()
}

fn retained_provider_links(links: &LinkTable, imports: &[String]) -> LinkTable {
    let providers = links
        .providers
        .iter()
        .filter(|(interface, _)| {
            imports
                .iter()
                .any(|import| interfaces_compatible(import, interface))
        })
        .map(|(&interface, provider)| (interface, provider.clone()))
        .collect();
    LinkTable { providers }
}
