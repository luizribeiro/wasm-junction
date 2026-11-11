use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::{
    App, Candidate, ClaimedLinks, ComponentLink, Generation, LifecycleError, LinkTable,
    LoadedComponent, ProspectiveComponent, interfaces_compatible, linked_providers,
    lock_or_recover, prospective_components, resolution_candidates_excluding,
    sorted_resource_exports,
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
    identity: Option<Arc<()>>,
}

struct ReloadLinks {
    legacy: HashMap<String, String>,
    components: HashMap<String, ComponentLink>,
    providers: LinkTable,
}

impl App {
    /// Removes a component when no component or live handle depends on it.
    ///
    /// Calls already in progress finish on the removed generation.
    ///
    /// # Errors
    ///
    /// - [`LifecycleError::UnknownComponent`] when `name` is not loaded.
    /// - [`LifecycleError::InUse`] when another component or live handle still uses an export.
    pub async fn unload(&self, name: &str) -> Result<(), LifecycleError> {
        // Keep the public lifecycle API async even though generation retirement is immediate.
        std::future::ready(self.unload_inner(name, None, false)).await
    }

    /// Removes a component even when components or live handles depend on it.
    ///
    /// # Errors
    ///
    /// Returns [`LifecycleError::UnknownComponent`] when `name` is not loaded.
    pub async fn unload_force(&self, name: &str) -> Result<(), LifecycleError> {
        // Keep the public lifecycle API async even though generation retirement is immediate.
        std::future::ready(self.unload_inner(name, None, true)).await
    }

    pub(super) async fn unload_loaded(
        &self,
        name: &str,
        identity: &Arc<()>,
        force: bool,
    ) -> Result<(), LifecycleError> {
        std::future::ready(self.unload_inner(name, Some(identity), force)).await
    }

    fn unload_inner(
        &self,
        name: &str,
        identity: Option<&Arc<()>>,
        force: bool,
    ) -> Result<(), LifecycleError> {
        let mut components = self.lock_components();
        let Some(component) = components.get(name) else {
            return Err(identity.map_or_else(
                || LifecycleError::UnknownComponent(name.to_owned()),
                |_| LifecycleError::Unloaded,
            ));
        };
        if identity.is_some_and(|identity| !Arc::ptr_eq(identity, &component.identity)) {
            return Err(LifecycleError::Unloaded);
        }
        if !force {
            let handles = lock_or_recover(&self.0.handle_counts);
            let prospective = prospective_components(&components);
            let dependents = breaking_dependents(
                &self.0.providers,
                &components,
                &prospective,
                &handles,
                name,
                &[],
            );
            if !dependents.is_empty() {
                return Err(LifecycleError::InUse {
                    component: name.to_owned(),
                    dependents,
                });
            }
        }
        let removed = components
            .remove(name)
            .ok_or_else(|| LifecycleError::UnknownComponent(name.to_owned()))?;
        lock_or_recover(&self.0.unloaded)
            .insert(name.to_owned(), removed.generation.exports.clone());
        lock_or_recover(&self.0.settings).remove(name);
        drop(components);
        self.emit(&crate::Event::Unload {
            component: Arc::from(name),
        });
        Ok(())
    }

    /// Compiles and atomically replaces a loaded component generation.
    ///
    /// Calls already in progress finish on the generation they started on. New calls and existing
    /// typed handles use the replacement. Explicit links remain when the replacement still imports
    /// a compatible interface; links for removed imports are discarded.
    ///
    /// # Errors
    ///
    /// - [`LifecycleError::UnknownComponent`] when `name` is not loaded.
    /// - [`LifecycleError::MissingImports`] when a replacement import has no provider.
    /// - [`LifecycleError::ResourceExports`] when a replacement export defines a guest resource.
    /// - [`LifecycleError::WouldMakeAmbiguous`] when the replacement makes an import ambiguous.
    /// - [`LifecycleError::InUse`] when another component or live handle still uses an export the
    ///   replacement would remove.
    /// - [`LifecycleError::Compile`] when the engine cannot compile the replacement.
    pub async fn reload(&self, name: &str, component: Component) -> Result<(), LifecycleError> {
        self.reload_inner(name, component, false).await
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
    /// - [`LifecycleError::UnknownComponent`] when a target is not loaded.
    /// - [`LifecycleError::DuplicateTarget`] when a target name is repeated in the batch.
    /// - [`LifecycleError::MissingImports`] when a replacement import has no provider after
    ///   considering the complete batch.
    /// - [`LifecycleError::ResourceExports`] when a replacement export defines a guest resource.
    /// - [`LifecycleError::WouldMakeAmbiguous`] when the replacements make an import ambiguous.
    /// - [`LifecycleError::InUse`] when another component or live handle still uses an export a
    ///   replacement would remove.
    /// - [`LifecycleError::Compile`] when the engine cannot compile a replacement.
    pub async fn reload_all<N>(
        &self,
        components: impl IntoIterator<Item = (N, Component)>,
    ) -> Result<(), LifecycleError>
    where
        N: Into<String>,
    {
        let mut names = HashSet::new();
        let mut pending = Vec::new();
        for (name, component) in components {
            let name = name.into();
            if !names.insert(name.clone()) {
                return Err(LifecycleError::DuplicateTarget(name));
            }
            pending.push(pending_reload(name, component)?);
        }
        self.reload_pending(pending, false).await
    }

    /// Replaces a loaded component even when the change breaks its dependents.
    ///
    /// # Errors
    ///
    /// - [`LifecycleError::UnknownComponent`] when `name` is not loaded.
    /// - [`LifecycleError::MissingImports`] when a replacement import has no provider.
    /// - [`LifecycleError::ResourceExports`] when a replacement export defines a guest resource.
    /// - [`LifecycleError::WouldMakeAmbiguous`] when the replacement makes an import ambiguous.
    /// - [`LifecycleError::Compile`] when the engine cannot compile the replacement.
    pub async fn reload_force(
        &self,
        name: &str,
        component: Component,
    ) -> Result<(), LifecycleError> {
        self.reload_inner(name, component, true).await
    }

    async fn reload_inner(
        &self,
        name: &str,
        component: Component,
        force: bool,
    ) -> Result<(), LifecycleError> {
        let pending = vec![pending_reload(name.to_owned(), component)?];
        self.reload_pending(pending, force).await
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
        let mut pending = pending_reload(name, component)?;
        pending.links = linked_providers(links, &*self.0.engine, &pending.imports)?;
        pending.component_links = component_links;
        pending.identity = Some(identity);
        self.reload_pending(vec![pending], force).await
    }

    async fn reload_pending(
        &self,
        pending: Vec<PendingReload>,
        force: bool,
    ) -> Result<(), LifecycleError> {
        self.validate_reloads(&pending, force, &self.lock_components())?;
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
        self.validate_reloads(&pending, force, &components)?;
        let mut events = Vec::with_capacity(pending.len());
        for (replacement, compiled) in pending.into_iter().zip(compiled) {
            let loaded = components
                .get(&replacement.name)
                .ok_or_else(|| LifecycleError::UnknownComponent(replacement.name.clone()))?;
            let links = self.reload_links(&replacement, loaded, &components)?;
            let loaded = components
                .get_mut(&replacement.name)
                .ok_or_else(|| LifecycleError::UnknownComponent(replacement.name.clone()))?;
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
        force: bool,
        components: &std::collections::BTreeMap<String, LoadedComponent>,
    ) -> Result<(), LifecycleError> {
        let handles = lock_or_recover(&self.0.handle_counts);
        let mut prospective = prospective_components(components);
        for replacement in pending {
            let loaded = components.get(&replacement.name).ok_or_else(|| {
                replacement.identity.as_ref().map_or_else(
                    || LifecycleError::UnknownComponent(replacement.name.clone()),
                    |_| LifecycleError::Unloaded,
                )
            })?;
            if replacement
                .identity
                .as_ref()
                .is_some_and(|identity| !Arc::ptr_eq(identity, &loaded.identity))
            {
                return Err(LifecycleError::Unloaded);
            }
            let next = prospective
                .get_mut(&replacement.name)
                .ok_or_else(|| LifecycleError::UnknownComponent(replacement.name.clone()))?;
            let links = self.reload_links(replacement, loaded, components)?;
            next.links = links.legacy;
            next.provider_links = links.providers;
            next.component_links = links.components;
            next.imports.clone_from(&replacement.imports);
            next.exports.clone_from(&replacement.exports);
        }
        if !force {
            for replacement in pending {
                let dependents = breaking_dependents(
                    &self.0.providers,
                    components,
                    &prospective,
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
        let required = pending
            .iter()
            .map(|replacement| replacement.name.clone())
            .collect();
        let problems = self.resolve_prospective(&prospective, &required);
        if !problems.missing.is_empty() {
            return Err(LifecycleError::MissingImports(problems.missing));
        }
        if !problems.ambiguous.is_empty() {
            return Err(LifecycleError::WouldMakeAmbiguous {
                issues: problems.ambiguous,
            });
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

fn pending_reload(name: String, component: Component) -> Result<PendingReload, LifecycleError> {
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
        identity: None,
    })
}

fn breaking_dependents(
    providers: &HashMap<&'static str, Arc<dyn crate::provider::Provider>>,
    components: &std::collections::BTreeMap<String, LoadedComponent>,
    consumers: &std::collections::BTreeMap<String, ProspectiveComponent>,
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
        for interface in &component.imports {
            if component.links.contains_key(interface)
                || component
                    .component_links
                    .keys()
                    .any(|linked| interfaces_compatible(interface, linked))
            {
                continue;
            }
            let candidates =
                resolution_candidates_excluding(providers, components, interface, Some(consumer));
            if candidates == [Candidate::Component(name.to_owned())]
                && !exports
                    .iter()
                    .any(|export| interfaces_compatible(interface, export))
            {
                dependents.push(format!("{consumer} imports `{interface}`"));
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
