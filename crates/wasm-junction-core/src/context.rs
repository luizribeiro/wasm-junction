use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use crate::{InvocationId, Liveness, WasiHttpSettings, WasiSettings, future::HostBound};

trait ExtensionValue: Any + HostBound {
    fn clone_box(&self) -> Box<dyn ExtensionValue>;
    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
    fn into_any(self: Box<Self>) -> Box<dyn Any>;
}

impl Clone for Box<dyn ExtensionValue> {
    fn clone(&self) -> Self {
        self.as_ref().clone_box()
    }
}

impl<T: Any + Clone + HostBound> ExtensionValue for T {
    fn clone_box(&self) -> Box<dyn ExtensionValue> {
        Box::new(self.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// Type-indexed data attached to one call.
///
/// Clones share their type map until either copy is mutated. Mutation then clones each stored
/// value, so independently modified calls never observe one another's changes.
#[derive(Clone, Default)]
pub struct Extensions {
    values: Option<Arc<HashMap<TypeId, Box<dyn ExtensionValue>>>>,
}

impl Extensions {
    /// Attaches `value`, replacing the existing value of the same type.
    pub fn insert<T: Any + Clone + HostBound>(&mut self, value: T) -> Option<T> {
        Arc::make_mut(self.values.get_or_insert_default())
            .insert(TypeId::of::<T>(), Box::new(value))
            .and_then(|previous| previous.into_any().downcast().ok())
            .map(|previous| *previous)
    }

    /// Returns the attached value of type `T`, if that type is present.
    #[must_use]
    pub fn get<T: Any + HostBound>(&self) -> Option<&T> {
        self.values
            .as_ref()?
            .get(&TypeId::of::<T>())?
            .as_ref()
            .as_any()
            .downcast_ref()
    }

    /// Returns the attached value of type `T` mutably, if that type is present.
    pub fn get_mut<T: Any + HostBound>(&mut self) -> Option<&mut T> {
        Arc::make_mut(self.values.as_mut()?)
            .get_mut(&TypeId::of::<T>())?
            .as_mut()
            .as_any_mut()
            .downcast_mut()
    }

    /// Removes and returns the attached value of type `T`, if that type is present.
    pub fn remove<T: Any + HostBound>(&mut self) -> Option<T> {
        Arc::make_mut(self.values.as_mut()?)
            .remove(&TypeId::of::<T>())?
            .into_any()
            .downcast()
            .ok()
            .map(|value| *value)
    }

    /// Returns whether a value of type `T` is attached.
    #[must_use]
    pub fn contains<T: Any + HostBound>(&self) -> bool {
        self.values
            .as_ref()
            .is_some_and(|values| values.contains_key(&TypeId::of::<T>()))
    }
}

impl fmt::Debug for Extensions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Extensions")
            .field("len", &self.values.as_deref().map_or(0, HashMap::len))
            .finish_non_exhaustive()
    }
}

/// Per-invocation data carried through an engine and its imported calls.
#[derive(Clone, Debug, Default)]
pub struct InvocationContext {
    id: Option<InvocationId>,
    extensions: Extensions,
    wasi: Arc<WasiSettings>,
    http: Arc<WasiHttpSettings>,
    call_depth: usize,
    liveness: Liveness,
}

impl InvocationContext {
    /// Creates context with one attached value for cross-crate dispatcher tests.
    #[doc(hidden)]
    pub fn with<T: Any + Clone + HostBound>(value: T) -> Self {
        let mut extensions = Extensions::default();
        extensions.insert(value);
        Self {
            id: None,
            extensions,
            wasi: Arc::new(WasiSettings::default()),
            http: Arc::default(),
            call_depth: 0,
            liveness: Liveness::default(),
        }
    }

    /// Returns this invocation's application-local identifier, when assigned by a dispatcher.
    #[doc(hidden)]
    #[must_use]
    pub const fn invocation_id(&self) -> Option<InvocationId> {
        self.id
    }

    /// Starts invocation `id` within this context, preserving all propagated context.
    ///
    /// The new invocation gets its own [`Liveness`], cancelled with this context's.
    #[doc(hidden)]
    #[must_use]
    pub fn with_invocation_id(&self, id: InvocationId) -> Self {
        let mut context = self.clone();
        context.id = Some(id);
        context.liveness = self.liveness.child();
        context
    }

    /// Returns whether the caller still wants this invocation.
    ///
    /// Engines check it before starting work for the invocation and stop when it is cancelled.
    #[doc(hidden)]
    #[must_use]
    pub const fn liveness(&self) -> &Liveness {
        &self.liveness
    }

    /// Returns data attached to this invocation.
    #[must_use]
    pub fn extensions(&self) -> &Extensions {
        &self.extensions
    }

    /// Returns the WASI configuration captured for this invocation.
    #[doc(hidden)]
    #[must_use]
    pub fn wasi(&self) -> &WasiSettings {
        &self.wasi
    }

    /// Replaces the attached data while preserving the invocation depth.
    #[doc(hidden)]
    #[must_use]
    pub fn with_extensions(&self, extensions: Extensions) -> Self {
        Self {
            id: self.id,
            extensions,
            wasi: self.wasi.clone(),
            http: self.http.clone(),
            call_depth: self.call_depth,
            liveness: self.liveness.clone(),
        }
    }

    /// Replaces the captured WASI configuration while preserving per-call data and depth.
    #[doc(hidden)]
    #[must_use]
    pub fn with_wasi(&self, wasi: Arc<WasiSettings>) -> Self {
        Self {
            id: self.id,
            extensions: self.extensions.clone(),
            wasi,
            http: self.http.clone(),
            call_depth: self.call_depth,
            liveness: self.liveness.clone(),
        }
    }

    /// Returns the outgoing HTTP configuration captured for this invocation.
    #[doc(hidden)]
    #[must_use]
    pub const fn http(&self) -> &Arc<WasiHttpSettings> {
        &self.http
    }

    /// Replaces the captured outgoing HTTP configuration while preserving everything else.
    #[doc(hidden)]
    #[must_use]
    pub fn with_http(mut self, http: Arc<WasiHttpSettings>) -> Self {
        self.http = http;
        self
    }

    /// Returns a copy entered one component-to-component call deeper.
    ///
    /// The copy keeps this invocation's [`Liveness`]; the nested call gets its own child token
    /// when it starts its invocation with [`InvocationContext::with_invocation_id`].
    ///
    /// This is public only for the facade dispatcher across the crate boundary. Engine
    /// implementations should pass invocation context through unchanged.
    #[doc(hidden)]
    #[must_use]
    pub fn descend(&self) -> Self {
        Self {
            id: self.id,
            extensions: self.extensions.clone(),
            wasi: self.wasi.clone(),
            http: self.http.clone(),
            call_depth: self.call_depth.saturating_add(1),
            liveness: self.liveness.clone(),
        }
    }

    /// Returns the number of component-to-component calls entered by this invocation.
    ///
    /// This is public only for the facade dispatcher across the crate boundary. Engine
    /// implementations should not interpret this value.
    #[doc(hidden)]
    #[must_use]
    pub const fn call_depth(&self) -> usize {
        self.call_depth
    }

    /// Returns whether this invocation runs inside another one: a component calling another
    /// through a link, or a host provider continuing the call that reached it.
    ///
    /// Engines use this to treat such calls as part of the operation that started them.
    #[doc(hidden)]
    #[must_use]
    pub const fn is_nested(&self) -> bool {
        self.call_depth > 0
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{Extensions, InvocationContext};
    use crate::{InvocationId, WasiHttpSettings, WasiSettings};

    #[derive(Clone)]
    struct Marker(u32);

    struct CloneProbe(Arc<AtomicUsize>);

    impl Clone for CloneProbe {
        fn clone(&self) -> Self {
            self.0.fetch_add(1, Ordering::Relaxed);
            Self(self.0.clone())
        }
    }

    #[test]
    fn extensions_replace_mutate_remove_and_report_presence() {
        let mut extensions = Extensions::default();
        assert_eq!(extensions.insert(Marker(7)).map(|marker| marker.0), None);
        assert!(extensions.contains::<Marker>());
        assert_eq!(
            extensions.insert(Marker(11)).map(|marker| marker.0),
            Some(7)
        );
        extensions.get_mut::<Marker>().unwrap().0 = 13;

        let cloned = extensions.clone();
        assert_eq!(
            extensions.remove::<Marker>().map(|marker| marker.0),
            Some(13)
        );
        assert!(!extensions.contains::<Marker>());
        assert_eq!(cloned.get::<Marker>().map(|marker| marker.0), Some(13));
    }

    #[test]
    fn attached_data_is_retrieved_by_type() {
        let context = InvocationContext::with(Marker(42));
        let marker = context.extensions().get::<Marker>();

        assert_eq!(marker.map(|marker| marker.0), Some(42));
    }

    #[test]
    fn descending_preserves_attached_data() {
        let id = InvocationId::__from_counter(7);
        let context = InvocationContext::with(Marker(42))
            .with_invocation_id(id)
            .descend();

        assert_eq!(context.call_depth(), 1);
        assert_eq!(context.invocation_id(), Some(id));
        assert_eq!(
            context.extensions().get::<Marker>().map(|marker| marker.0),
            Some(42)
        );
    }

    #[test]
    fn http_settings_follow_nested_calls_and_survive_wasi_changes() {
        let http = Arc::new(WasiHttpSettings::new().trust_root(b"local test CA".to_vec()));
        let context = InvocationContext::with(Marker(42)).with_http(http.clone());

        let nested = context
            .descend()
            .with_invocation_id(InvocationId::__from_counter(3))
            .with_wasi(Arc::new(WasiSettings::new().env("MODE", "preview")))
            .with_extensions(Extensions::default());

        assert_eq!(InvocationContext::default().http().trust_roots().len(), 0);
        assert!(Arc::ptr_eq(nested.http(), &http));
    }

    #[test]
    fn empty_extensions_hold_nothing_until_a_value_is_attached() {
        let mut extensions = Extensions::default();
        assert!(!extensions.contains::<Marker>());
        assert!(extensions.get_mut::<Marker>().is_none());
        assert!(extensions.remove::<Marker>().is_none());

        let empty = extensions.clone();
        assert!(extensions.insert(Marker(42)).is_none());

        assert_eq!(extensions.get::<Marker>().map(|marker| marker.0), Some(42));
        assert!(empty.get::<Marker>().is_none());
    }

    #[test]
    fn cloned_extensions_share_values_and_replace_by_type() {
        let marker = Arc::new(Marker(42));
        let mut extensions = Extensions::default();
        extensions.insert(marker.clone());

        let clone = extensions.clone();
        assert!(Arc::ptr_eq(clone.get::<Arc<Marker>>().unwrap(), &marker));

        extensions.insert(Arc::new(Marker(7)));
        assert_eq!(extensions.get::<Arc<Marker>>().unwrap().0, 7);
        assert_eq!(clone.get::<Arc<Marker>>().unwrap().0, 42);
    }

    #[test]
    fn cloning_extensions_copies_values_only_on_mutation() {
        let clones = Arc::new(AtomicUsize::new(0));
        let mut extensions = Extensions::default();
        extensions.insert(CloneProbe(clones.clone()));

        let mut clone = extensions.clone();
        assert_eq!(clones.load(Ordering::Relaxed), 0);
        let _ = clone.get_mut::<CloneProbe>();

        assert_eq!(clones.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn cancelling_an_invocation_cancels_the_calls_it_made() {
        let summary =
            InvocationContext::with(Marker(1)).with_invocation_id(InvocationId::__from_counter(1));
        let translation = summary
            .descend()
            .with_invocation_id(InvocationId::__from_counter(2));
        let unrelated =
            InvocationContext::with(Marker(1)).with_invocation_id(InvocationId::__from_counter(3));

        summary.liveness().cancel();

        assert!(translation.liveness().is_cancelled());
        assert!(!unrelated.liveness().is_cancelled());
    }

    #[test]
    fn descending_keeps_the_token_until_the_nested_invocation_starts() {
        let summary =
            InvocationContext::with(Marker(1)).with_invocation_id(InvocationId::__from_counter(1));
        let descended = summary.descend();
        let translation = descended.with_invocation_id(InvocationId::__from_counter(2));

        translation.liveness().cancel();
        assert!(!descended.liveness().is_cancelled());
        descended.liveness().cancel();

        assert!(summary.liveness().is_cancelled());
    }

    #[test]
    fn each_new_invocation_can_be_cancelled_alone() {
        let handle_context = InvocationContext::with(Marker(1));
        let first = handle_context.with_invocation_id(InvocationId::__from_counter(1));
        let second = handle_context.with_invocation_id(InvocationId::__from_counter(2));

        first.liveness().cancel();

        assert!(!second.liveness().is_cancelled());
        assert!(!handle_context.liveness().is_cancelled());
        assert!(
            first
                .with_extensions(first.extensions().clone())
                .liveness()
                .is_cancelled()
        );
    }

    #[test]
    fn only_descended_contexts_are_nested() {
        let fresh =
            InvocationContext::with(Marker(1)).with_invocation_id(InvocationId::__from_counter(3));
        assert!(!fresh.is_nested());
        assert!(fresh.descend().is_nested());
        assert!(
            fresh
                .descend()
                .with_invocation_id(InvocationId::__from_counter(4))
                .is_nested()
        );
    }
}
