use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

#[cfg(target_arch = "wasm32")]
use std::cell::RefCell;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Mutex;

use crate::interface::{InterfaceTrack, TrackVersion};
use crate::{AnyHostValue, CallError, HostBound, InvocationId};

/// The provider that issued a host resource handle, compared by identity.
///
/// This runtime-internal type is not part of the public API and may change in any release.
#[doc(hidden)]
#[derive(Clone)]
pub struct ResourceIssuer(Arc<AnyHostValue>);

impl ResourceIssuer {
    /// Wraps the value that identifies and reaches the issuing provider.
    #[must_use]
    pub fn new<T: Any + HostBound>(value: Arc<T>) -> Self {
        Self(value)
    }

    /// Returns the wrapped value when it has type `T`.
    #[must_use]
    pub fn downcast_ref<T: Any>(&self) -> Option<&T> {
        self.0.downcast_ref()
    }
}

impl PartialEq for ResourceIssuer {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ResourceIssuer {}

impl fmt::Debug for ResourceIssuer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ResourceIssuer(..)")
    }
}

/// A host resource handle represented independently of any component engine.
///
/// Equality and hashing ignore the issuer, so an engine can find the handle it holds from the id
/// a guest presents and recover the issuer from the stored value.
#[derive(Clone, Debug)]
pub struct Resource {
    interface: Arc<str>,
    track: InterfaceTrack,
    name: Arc<str>,
    id: u32,
    ownership: ResourceOwnership,
    invocation: Option<InvocationId>,
    issuer: Option<ResourceIssuer>,
}

impl PartialEq for Resource {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for Resource {}

impl Hash for Resource {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

impl Resource {
    /// Creates a handle for a resource owned by the recipient.
    ///
    /// This runtime-internal method is not part of the public API and may change in any release.
    #[doc(hidden)]
    #[must_use]
    pub fn __owned(interface: impl Into<Arc<str>>, name: impl Into<Arc<str>>, id: u32) -> Self {
        Self::new(interface, name, id, ResourceOwnership::Own, None)
    }

    /// Creates a handle borrowed for the duration of a call.
    ///
    /// This runtime-internal method is not part of the public API and may change in any release.
    #[doc(hidden)]
    #[must_use]
    pub fn __borrowed(interface: impl Into<Arc<str>>, name: impl Into<Arc<str>>, id: u32) -> Self {
        Self::new(interface, name, id, ResourceOwnership::Borrow, None)
    }

    /// Returns a borrowed view of this handle.
    ///
    /// Use this to lend a handle received from a call without transferring its ownership.
    #[must_use]
    pub fn borrow(&self) -> Self {
        Self {
            ownership: ResourceOwnership::Borrow,
            ..self.clone()
        }
    }

    /// Records the provider that issued this handle.
    ///
    /// This runtime-internal method is not part of the public API and may change in any release.
    #[doc(hidden)]
    #[must_use]
    pub fn __with_issuer(mut self, issuer: ResourceIssuer) -> Self {
        self.issuer = Some(issuer);
        self
    }

    /// Returns the provider that issued this handle, when the app recorded one.
    #[doc(hidden)]
    #[must_use]
    pub const fn __issuer(&self) -> Option<&ResourceIssuer> {
        self.issuer.as_ref()
    }

    fn key(
        &self,
    ) -> (
        (&str, &TrackVersion),
        &str,
        u32,
        ResourceOwnership,
        Option<InvocationId>,
    ) {
        (
            self.track.key(&self.interface),
            &self.name,
            self.id,
            self.ownership,
            self.invocation,
        )
    }

    /// Creates an invocation-owned handle for an engine-provided resource.
    #[doc(hidden)]
    #[must_use]
    pub fn __owned_for_invocation(
        interface: impl Into<Arc<str>>,
        name: impl Into<Arc<str>>,
        id: u32,
        invocation: InvocationId,
    ) -> Self {
        Self::new(
            interface,
            name,
            id,
            ResourceOwnership::Own,
            Some(invocation),
        )
    }

    /// Creates an invocation-borrowed handle for an engine-provided resource.
    #[doc(hidden)]
    #[must_use]
    pub fn __borrowed_for_invocation(
        interface: impl Into<Arc<str>>,
        name: impl Into<Arc<str>>,
        id: u32,
        invocation: InvocationId,
    ) -> Self {
        Self::new(
            interface,
            name,
            id,
            ResourceOwnership::Borrow,
            Some(invocation),
        )
    }

    fn new(
        interface: impl Into<Arc<str>>,
        name: impl Into<Arc<str>>,
        id: u32,
        ownership: ResourceOwnership,
        invocation: Option<InvocationId>,
    ) -> Self {
        let interface = interface.into();
        Self {
            track: InterfaceTrack::of(&interface),
            interface,
            name: name.into(),
            id,
            ownership,
            invocation,
            issuer: None,
        }
    }

    /// Returns the defining versioned interface name.
    #[must_use]
    pub fn interface(&self) -> &str {
        &self.interface
    }

    /// Returns the resource name within its defining interface.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns whether this handle is a `name` resource of `interface` or of a compatible version
    /// of it, as [`interfaces_compatible`](crate::interfaces_compatible) decides.
    ///
    /// This runtime-internal method is not part of the public API and may change in any release.
    #[doc(hidden)]
    #[must_use]
    pub fn __has_type(&self, interface: &str, name: &str) -> bool {
        *self.name == *name
            && self.track.key(&self.interface) == InterfaceTrack::of(interface).key(interface)
    }

    /// Returns the provider-assigned identifier.
    #[must_use]
    pub const fn id(&self) -> u32 {
        self.id
    }

    /// Returns whether ownership moves with this handle.
    #[must_use]
    pub const fn ownership(&self) -> ResourceOwnership {
        self.ownership
    }

    /// Returns the invocation provenance attached by an engine.
    #[doc(hidden)]
    #[must_use]
    pub const fn invocation_id(&self) -> Option<InvocationId> {
        self.invocation
    }
}

/// Whether a [`Resource`] transfers ownership or temporarily borrows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResourceOwnership {
    /// Ownership moves to the recipient.
    Own,
    /// The recipient borrows the resource for one call.
    Borrow,
}

/// Validates a resource before an engine lowers it into a component call.
///
/// The returned value tells the engine whether it must retain the resource until ownership is
/// returned or the invocation ends.
#[doc(hidden)]
pub fn validate_resource_lowering(
    resource: &Resource,
    expected_interface: &str,
    expected_name: &str,
    expected_ownership: ResourceOwnership,
) -> Result<bool, CallError> {
    if resource.ownership() != expected_ownership {
        return Err(CallError::refused(format!(
            "resource `{}/{}#{}` has {:?} ownership but the call requires {:?}",
            resource.interface(),
            resource.name(),
            resource.id(),
            resource.ownership(),
            expected_ownership
        )));
    }
    if !resource.__has_type(expected_interface, expected_name) {
        return Err(CallError::refused(format!(
            "resource `{}/{}` does not match the resource type `{expected_interface}/{expected_name}` declared by the call",
            resource.interface(),
            resource.name()
        )));
    }
    Ok(expected_ownership == ResourceOwnership::Own)
}

/// The host resources a guest holds during one engine invocation.
///
/// Engines record each handle they lower into the guest with its issuer, and look the handle up
/// again from the id the guest presents, so the issuer survives the round trip through the guest.
#[doc(hidden)]
#[derive(Clone, Debug, Default)]
pub struct HeldResources {
    owned: HashSet<Resource>,
    lent: HashSet<Resource>,
    orphaned: Vec<Resource>,
}

impl HeldResources {
    /// Records a handle lowered into the guest: owned until returned or dropped, borrowed until
    /// the invocation ends.
    ///
    /// # Errors
    ///
    /// Fails `Unavailable` when a live handle from another provider already uses the id, since the
    /// guest could not tell them apart. A refused owned handle is kept for [`Self::drain`], so it
    /// is still dropped at its issuer.
    pub fn retain_lowered(&mut self, resource: Resource) -> Result<(), CallError> {
        let collides = [&self.owned, &self.lent].into_iter().any(|held| {
            [ResourceOwnership::Own, ResourceOwnership::Borrow]
                .into_iter()
                .filter_map(|ownership| {
                    held.get(&Resource {
                        ownership,
                        ..resource.clone()
                    })
                })
                .any(|existing| existing.issuer != resource.issuer)
        });
        if collides {
            let error = CallError::unavailable(format!(
                "resource `{}/{}#{}` collides with a live handle from another provider",
                resource.interface, resource.name, resource.id
            ));
            if resource.ownership == ResourceOwnership::Own {
                self.orphaned.push(resource);
            }
            return Err(error);
        }
        match resource.ownership {
            ResourceOwnership::Own => self.owned.insert(resource),
            ResourceOwnership::Borrow => self.lent.insert(resource),
        };
        Ok(())
    }

    /// Records an owned handle that the engine itself tracks for the invocation.
    pub fn insert_owned(&mut self, resource: Resource) -> bool {
        self.owned.insert(resource)
    }

    /// Takes back the held owned handle matching `released`, issuer included.
    pub fn take_owned(&mut self, released: &Resource) -> Option<Resource> {
        self.owned.take(released)
    }

    /// Returns a guest's borrow with the issuer of the handle it borrows, when one is held.
    #[must_use]
    pub fn borrow(&self, borrowed: Resource) -> Resource {
        let owned = Resource {
            ownership: ResourceOwnership::Own,
            ..borrowed.clone()
        };
        self.owned
            .get(&owned)
            .or_else(|| self.lent.get(&borrowed))
            .map_or(borrowed, Resource::borrow)
    }

    /// Removes every handle the guest still owns, in a stable order for end-of-call cleanup.
    pub fn drain(&mut self) -> Vec<Resource> {
        self.lent.clear();
        let mut resources = self
            .owned
            .drain()
            .chain(self.orphaned.drain(..))
            .collect::<Vec<_>>();
        resources.sort_by(|left, right| {
            (left.interface(), left.name(), left.id()).cmp(&(
                right.interface(),
                right.name(),
                right.id(),
            ))
        });
        resources
    }
}

/// Validates an engine resource's declared type, ownership, and invocation provenance.
#[doc(hidden)]
pub fn validate_resource_for_invocation(
    resource: &Resource,
    expected_interface: &str,
    expected_name: &str,
    expected_ownership: ResourceOwnership,
    invocation: InvocationId,
) -> Result<(), CallError> {
    validate_resource_lowering(
        resource,
        expected_interface,
        expected_name,
        expected_ownership,
    )?;
    if resource.invocation_id() != Some(invocation) {
        return Err(CallError::refused(format!(
            "resource `{expected_interface}/{expected_name}#{}` does not belong to this invocation",
            resource.id()
        )));
    }
    Ok(())
}

/// A provider-owned table that keeps host resource values alive across calls.
pub struct ResourceTable<T: HostBound> {
    interface: Arc<str>,
    name: Arc<str>,
    #[cfg(target_arch = "wasm32")]
    state: Arc<RefCell<TableState<T>>>,
    #[cfg(not(target_arch = "wasm32"))]
    state: Arc<Mutex<TableState<T>>>,
}

impl<T: HostBound> fmt::Debug for ResourceTable<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResourceTable")
            .field("interface", &self.interface)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl<T: HostBound> Clone for ResourceTable<T> {
    fn clone(&self) -> Self {
        Self {
            interface: self.interface.clone(),
            name: self.name.clone(),
            state: self.state.clone(),
        }
    }
}

struct TableState<T> {
    next: Option<u32>,
    values: HashMap<u32, Arc<T>>,
    lent: HashSet<u32>,
}

impl<T: HostBound> ResourceTable<T> {
    /// Creates an empty table for one resource from its defining interface.
    #[must_use]
    pub fn new(interface: impl Into<Arc<str>>, name: impl Into<Arc<str>>) -> Self {
        Self::with_next_id(interface, name, Some(0))
    }

    #[doc(hidden)]
    pub fn __new_with_next_id(
        interface: impl Into<Arc<str>>,
        name: impl Into<Arc<str>>,
        next: u32,
    ) -> Self {
        Self::with_next_id(interface, name, Some(next))
    }

    fn with_next_id(
        interface: impl Into<Arc<str>>,
        name: impl Into<Arc<str>>,
        next: Option<u32>,
    ) -> Self {
        Self {
            interface: interface.into(),
            name: name.into(),
            #[cfg(target_arch = "wasm32")]
            state: Arc::new(RefCell::new(TableState::with_next_id(next))),
            #[cfg(not(target_arch = "wasm32"))]
            state: Arc::new(Mutex::new(TableState::with_next_id(next))),
        }
    }

    /// Stores a value and returns a newly owned handle whose id is never reused.
    ///
    /// # Errors
    ///
    /// Returns a [`CallError`] after all `u32` ids have been allocated.
    pub fn insert(&self, value: T) -> Result<Resource, CallError> {
        Ok(Resource::__owned(
            self.interface.clone(),
            self.name.clone(),
            self.state()?
                .insert(Arc::new(value))
                .ok_or_else(|| self.exhausted())?,
        ))
    }

    /// Stores a value its owner keeps and returns a handle that borrows it, for lending the value
    /// to one call.
    ///
    /// The table shares `value` until [`Self::end_loan`], so it never drops the value and never
    /// hands it out by [`Self::take`].
    ///
    /// # Errors
    ///
    /// Returns a [`CallError`] after all `u32` ids have been allocated.
    pub fn lend(&self, value: Arc<T>) -> Result<Resource, CallError> {
        let mut state = self.state()?;
        let id = state.insert(value).ok_or_else(|| self.exhausted())?;
        state.lent.insert(id);
        Ok(Resource::__borrowed(
            self.interface.clone(),
            self.name.clone(),
            id,
        ))
    }

    /// Forgets a value lent with [`Self::lend`]; any other id changes nothing.
    pub fn end_loan(&self, resource: &Resource) {
        if self.validate(resource).is_ok()
            && let Ok(mut state) = self.state()
            && state.lent.remove(&resource.id)
        {
            state.values.remove(&resource.id);
        }
    }

    /// Returns whether the table holds the value `resource` identifies.
    #[must_use]
    pub fn holds(&self, resource: &Resource) -> bool {
        self.validate(resource).is_ok()
            && self
                .state()
                .is_ok_and(|state| state.values.contains_key(&resource.id))
    }

    fn exhausted(&self) -> CallError {
        CallError::trap(format!(
            "resource table for `{}/{}` is exhausted",
            self.interface, self.name
        ))
    }

    /// Borrows the value identified by `resource` while running `operation`.
    ///
    /// # Errors
    ///
    /// Returns a [`CallError`] for the wrong resource type or an unknown id.
    pub fn with<R>(
        &self,
        resource: &Resource,
        operation: impl FnOnce(&T) -> R,
    ) -> Result<R, CallError> {
        let value = self.borrow(resource)?;
        Ok(operation(&value))
    }

    /// Returns shared ownership of a borrowed value without retaining the table lock.
    ///
    /// # Errors
    ///
    /// Returns a [`CallError`] for the wrong resource type or an unknown id.
    pub fn borrow(&self, resource: &Resource) -> Result<Arc<T>, CallError> {
        self.validate(resource)?;
        self.state()?
            .values
            .get(&resource.id)
            .cloned()
            .ok_or_else(|| self.unknown(resource.id))
    }

    /// Removes and returns a value whose owned handle crossed back to the provider.
    ///
    /// # Errors
    ///
    /// Returns a [`CallError`] for a borrow, the wrong resource type, or an unknown id.
    pub fn take(&self, resource: &Resource) -> Result<T, CallError> {
        self.validate(resource)?;
        if resource.ownership != ResourceOwnership::Own {
            return Err(CallError::trap(format!(
                "cannot take borrowed resource `{}/{}`",
                self.interface, self.name
            )));
        }
        let mut state = self.state()?;
        if state.lent.contains(&resource.id) {
            return Err(CallError::trap(format!(
                "cannot take resource `{}/{}` id {}, which its owner only lent",
                self.interface, self.name, resource.id
            )));
        }
        let value = state
            .values
            .remove(&resource.id)
            .ok_or_else(|| self.unknown(resource.id))?;
        match Arc::try_unwrap(value) {
            Ok(value) => Ok(value),
            Err(value) => {
                state.values.insert(resource.id, value);
                Err(CallError::trap(format!(
                    "cannot take resource `{}/{}` id {} while it is borrowed",
                    self.interface, self.name, resource.id
                )))
            }
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn state(&self) -> Result<std::cell::RefMut<'_, TableState<T>>, CallError> {
        self.state
            .try_borrow_mut()
            .map_err(|_| CallError::trap("resource table is already borrowed"))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn state(&self) -> Result<std::sync::MutexGuard<'_, TableState<T>>, CallError> {
        self.state
            .lock()
            .map_err(|_| CallError::trap("resource table lock is poisoned"))
    }

    fn validate(&self, resource: &Resource) -> Result<(), CallError> {
        if resource.__has_type(&self.interface, &self.name) {
            Ok(())
        } else {
            Err(CallError::trap(format!(
                "expected resource `{}/{}`, got `{}/{}`",
                self.interface, self.name, resource.interface, resource.name
            )))
        }
    }

    fn unknown(&self, id: u32) -> CallError {
        CallError::trap(format!(
            "unknown resource `{}/{}` id {id}",
            self.interface, self.name
        ))
    }
}

impl<T> TableState<T> {
    fn with_next_id(next: Option<u32>) -> Self {
        Self {
            next,
            values: HashMap::new(),
            lent: HashSet::new(),
        }
    }

    fn insert(&mut self, value: Arc<T>) -> Option<u32> {
        let id = self.next?;
        self.next = id.checked_add(1);
        self.values.insert(id, value);
        Some(id)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use std::collections::HashSet;

    use super::{
        HeldResources, ResourceIssuer, TableState, validate_resource_for_invocation,
        validate_resource_lowering,
    };
    use crate::{CallErrorKind, InvocationId, Resource, ResourceOwnership, ResourceTable, Val};

    const KEYS: &str = "example:keys/sessions@0.1.0";

    fn issuer(key: &'static str) -> ResourceIssuer {
        ResourceIssuer::new(Arc::new(key))
    }

    const NOTES: &str = "example:evolve/notes@0.5.0";
    const NEWER_NOTES: &str = "example:evolve/notes@0.5.1";
    const INCOMPATIBLE_NOTES: &str = "example:evolve/notes@0.6.0";

    #[test]
    fn a_guest_presents_a_note_from_a_compatible_release_as_its_own() {
        let shelf = issuer("shelf");
        let mut held = HeldResources::default();
        for id in [0, 1] {
            held.retain_lowered(
                Resource::__owned(NEWER_NOTES, "note", id).__with_issuer(shelf.clone()),
            )
            .unwrap();
        }

        let borrowed = held.borrow(Resource::__borrowed(NOTES, "note", 0));
        assert_eq!(borrowed.interface(), NEWER_NOTES);
        assert_eq!(borrowed.__issuer(), Some(&shelf));
        let taken = held.take_owned(&Resource::__owned(NOTES, "note", 1));
        assert_eq!(taken.unwrap().__issuer(), Some(&shelf));
        let foreign = Resource::__owned(INCOMPATIBLE_NOTES, "note", 0);
        assert_eq!(held.take_owned(&foreign), None);
        assert_eq!(held.borrow(foreign.borrow()).__issuer(), None);
    }

    #[test]
    fn equal_ids_from_providers_of_compatible_releases_collide() {
        let mut held = HeldResources::default();
        held.retain_lowered(Resource::__owned(NOTES, "note", 0).__with_issuer(issuer("older")))
            .unwrap();

        let error = held
            .retain_lowered(
                Resource::__owned(NEWER_NOTES, "note", 0).__with_issuer(issuer("newer")),
            )
            .unwrap_err();

        assert_eq!(error.kind(), CallErrorKind::Unavailable);
        held.retain_lowered(
            Resource::__owned(INCOMPATIBLE_NOTES, "note", 0).__with_issuer(issuer("next")),
        )
        .unwrap();
        assert_eq!(held.drain().len(), 3);
    }

    #[test]
    fn notes_lower_and_return_only_within_a_compatible_release() {
        let table = ResourceTable::new(NEWER_NOTES, "note");
        let note = table.insert("groceries").unwrap();
        let own = ResourceOwnership::Own;

        assert!(validate_resource_lowering(&note, NOTES, "note", own).is_ok());
        assert_eq!(
            table.take(&Resource::__owned(NOTES, "note", 0)).unwrap(),
            "groceries"
        );
        let error = validate_resource_lowering(&note, INCOMPATIBLE_NOTES, "note", own).unwrap_err();
        assert_eq!(error.kind(), CallErrorKind::Refused);
        assert!(validate_resource_lowering(&note, NOTES, "draft", own).is_err());
        let foreign = table.insert("chores").unwrap();
        let error = table
            .take(&Resource::__owned(INCOMPATIBLE_NOTES, "note", foreign.id()))
            .unwrap_err();
        assert_eq!(error.kind(), CallErrorKind::Trap);
    }

    #[test]
    fn issuer_travels_with_the_handle_but_not_its_identity() {
        let first = issuer("key-1");
        let session = Resource::__owned(KEYS, "session", 0).__with_issuer(first.clone());

        assert_eq!(session.borrow().__issuer(), Some(&first));
        assert_eq!(session, Resource::__owned(KEYS, "session", 0));
        let held = HashSet::from([session]);
        let found = held.get(&Resource::__owned(KEYS, "session", 0)).unwrap();
        assert_eq!(found.__issuer().unwrap().downcast_ref(), Some(&"key-1"));
        assert_ne!(found.__issuer(), Some(&issuer("key-1")));
        assert_eq!(format!("{first:?}"), "ResourceIssuer(..)");
    }

    #[test]
    fn lowering_refuses_an_id_held_from_another_provider() {
        let (first, second) = (issuer("key-1"), issuer("key-2"));
        let mut held = HeldResources::default();
        let session = Resource::__owned(KEYS, "session", 0);
        held.retain_lowered(session.clone().__with_issuer(first.clone()))
            .unwrap();
        held.retain_lowered(session.clone().__with_issuer(first.clone()))
            .unwrap();

        let error = held
            .retain_lowered(session.clone().__with_issuer(second.clone()))
            .unwrap_err();

        assert_eq!(error.kind(), CallErrorKind::Unavailable);
        assert!(error.to_string().contains("another provider"), "{error}");
        let issuers = held
            .drain()
            .iter()
            .map(|resource| resource.__issuer().cloned())
            .collect::<Vec<_>>();
        assert_eq!(issuers, [Some(first), Some(second)]);
    }

    #[test]
    fn lowering_refuses_a_borrow_colliding_with_an_owned_handle() {
        let mut held = HeldResources::default();
        held.retain_lowered(Resource::__owned(KEYS, "session", 0).__with_issuer(issuer("key-1")))
            .unwrap();

        let error = held
            .retain_lowered(Resource::__borrowed(KEYS, "session", 0).__with_issuer(issuer("key-2")))
            .unwrap_err();

        assert_eq!(error.kind(), CallErrorKind::Unavailable);
        assert_eq!(held.drain().len(), 1);
    }

    #[test]
    fn guest_borrow_takes_the_issuer_of_the_held_handle() {
        let (owner, lender) = (issuer("key-1"), issuer("key-2"));
        let mut held = HeldResources::default();
        held.retain_lowered(Resource::__owned(KEYS, "session", 0).__with_issuer(owner.clone()))
            .unwrap();
        held.retain_lowered(Resource::__borrowed(KEYS, "session", 1).__with_issuer(lender.clone()))
            .unwrap();

        let of_owned = held.borrow(Resource::__borrowed(KEYS, "session", 0));
        let lent = held.borrow(Resource::__borrowed(KEYS, "session", 1));
        let unheld = held.borrow(Resource::__borrowed(KEYS, "session", 2));

        assert_eq!(of_owned.ownership(), ResourceOwnership::Borrow);
        assert_eq!(of_owned.__issuer(), Some(&owner));
        assert_eq!(lent.__issuer(), Some(&lender));
        assert_eq!(unheld.__issuer(), None);
        assert_eq!(
            held.drain().len(),
            1,
            "lent borrows are not dropped at cleanup"
        );
    }

    #[test]
    fn table_debug_names_its_resource() {
        let table = ResourceTable::<String>::new("example:notes/store@1.0.0", "note");

        let debug = format!("{table:?}");

        assert!(debug.contains("example:notes/store@1.0.0"));
        assert!(debug.contains("note"));
    }

    #[test]
    fn resource_value_preserves_identity_and_ownership() {
        let resource = Resource::__borrowed("example:host/files@1.0.0", "file", 7);
        assert_eq!(resource.interface(), "example:host/files@1.0.0");
        assert_eq!(resource.name(), "file");
        assert_eq!(resource.id(), 7);
        assert_eq!(resource.ownership(), ResourceOwnership::Borrow);
        assert_eq!(Val::Resource(resource.clone()), Val::Resource(resource));
    }

    #[test]
    fn borrowed_view_preserves_identity_and_invocation() {
        let invocation = InvocationId::__from_counter(7);
        let owned =
            Resource::__owned_for_invocation("example:host/files@1.0.0", "file", 3, invocation);

        let borrowed = owned.borrow();

        assert_eq!(borrowed.interface(), owned.interface());
        assert_eq!(borrowed.name(), owned.name());
        assert_eq!(borrowed.id(), owned.id());
        assert_eq!(borrowed.invocation_id(), Some(invocation));
        assert_eq!(borrowed.ownership(), ResourceOwnership::Borrow);
        assert_eq!(owned.ownership(), ResourceOwnership::Own);
    }

    #[test]
    fn lowering_validation_reports_whether_ownership_needs_tracking() {
        let owned = Resource::__owned("example:notes/store@1.0.0", "note", 7);
        assert!(
            validate_resource_lowering(
                &owned,
                "example:notes/store@1.0.0",
                "note",
                ResourceOwnership::Own,
            )
            .unwrap()
        );
        let error = validate_resource_lowering(
            &owned,
            "example:notes/store@1.0.0",
            "folder",
            ResourceOwnership::Own,
        )
        .unwrap_err();
        assert!(error.to_string().contains("resource type"));
    }

    #[test]
    fn invocation_validation_rejects_foreign_and_unscoped_handles() {
        let current = InvocationId::__from_counter(1);
        let foreign = Resource::__borrowed_for_invocation(
            "wasi:io/poll@0.2.12",
            "pollable",
            3,
            InvocationId::__from_counter(2),
        );
        for resource in [
            foreign,
            Resource::__borrowed("wasi:io/poll@0.2.12", "pollable", 3),
        ] {
            let error = validate_resource_for_invocation(
                &resource,
                "wasi:io/poll@0.2.12",
                "pollable",
                ResourceOwnership::Borrow,
                current,
            )
            .unwrap_err();
            assert!(error.to_string().contains("does not belong"));
        }
    }

    #[test]
    fn table_ids_do_not_wrap() {
        let mut state = TableState::with_next_id(Some(u32::MAX));
        assert_eq!(state.insert(Arc::new("last")), Some(u32::MAX));
        assert_eq!(state.insert(Arc::new("overflow")), None);
    }

    #[test]
    fn table_keeps_borrows_and_consumes_owned_values() {
        let table = ResourceTable::new("example:host/api@1.0.0", "session");
        let owned = table.insert(String::from("Ada")).unwrap();
        let borrowed = owned.borrow();
        assert_eq!(table.with(&borrowed, String::len).unwrap(), 3);
        assert!(
            table
                .take(&borrowed)
                .unwrap_err()
                .to_string()
                .contains("borrowed")
        );
        assert_eq!(table.take(&owned).unwrap(), "Ada");
        assert!(
            table
                .with(&owned, String::len)
                .unwrap_err()
                .to_string()
                .contains("unknown")
        );
    }

    #[test]
    fn table_rejects_other_resource_types() {
        let table: ResourceTable<()> = ResourceTable::new("example:host/api@1.0.0", "session");
        let wrong = Resource::__owned("example:host/api@1.0.0", "file", 0);
        assert!(
            table
                .with(&wrong, |()| ())
                .unwrap_err()
                .to_string()
                .contains("file")
        );
    }

    #[test]
    fn a_lent_value_is_shared_until_the_loan_ends() {
        let table = ResourceTable::new("example:hooks/tools@0.1.0", "paused-call");
        let call = Arc::new(String::from("read-file"));
        let lent = table.lend(call.clone()).unwrap();

        assert_eq!(lent.ownership(), ResourceOwnership::Borrow);
        assert!(Arc::ptr_eq(&table.borrow(&lent).unwrap(), &call));
        assert!(table.take(&lent).is_err());
        let owned = table.insert(String::from("write-file")).unwrap();
        table.end_loan(&owned);
        assert!(table.holds(&owned), "ending a loan dropped an owned value");

        table.end_loan(&lent);
        assert!(!table.holds(&lent));
        assert_eq!(Arc::strong_count(&call), 1);
    }

    #[test]
    fn a_lent_value_cannot_be_taken_even_when_the_table_shares_it_alone() {
        let table = ResourceTable::new("example:hooks/tools@0.1.0", "paused-call");
        let lent = table.lend(Arc::new(String::from("read-file"))).unwrap();
        let forged = Resource::__owned(lent.interface(), lent.name(), lent.id());

        let error = table.take(&forged).unwrap_err();

        assert!(error.to_string().contains("only lent"), "{error}");
        assert!(table.holds(&lent));
    }

    #[test]
    fn holds_tracks_owned_values_until_taken() {
        let table = ResourceTable::new("example:hooks/tools@0.1.0", "paused-call");
        let owned = table.insert(String::from("read-file")).unwrap();
        let other = Resource::__owned("example:hooks/tools@0.1.0", "plan", owned.id());

        assert!(table.holds(&owned));
        assert!(!table.holds(&other));
        table.take(&owned).unwrap();
        assert!(!table.holds(&owned));
    }

    #[test]
    fn taking_a_borrowed_value_preserves_it_for_a_later_owner() {
        let table = ResourceTable::new("example:host/api@1.0.0", "session");
        let owned = table.insert(String::from("Ada")).unwrap();
        let borrowed = table.borrow(&owned).unwrap();

        let error = table.take(&owned).unwrap_err();
        assert!(error.to_string().contains("while it is borrowed"));
        assert_eq!(borrowed.as_str(), "Ada");

        drop(borrowed);
        assert_eq!(table.take(&owned).unwrap(), "Ada");
    }
}
