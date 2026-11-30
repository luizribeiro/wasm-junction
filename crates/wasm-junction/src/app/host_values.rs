use std::any::{Any, TypeId, type_name};
use std::sync::Arc;

use wasm_junction_core::HostValueTable;

use super::{Handle, LinkedProvider};
use crate::__engine::InvocationContext;
use crate::provider::{HostProvider, Provider};
use crate::{CallContext, CallError, Caller, HostBound, Resource, Val, Vals};

/// The host values one typed call gives or lends to a component, filed in the tables of the
/// providers linked to that component.
///
/// The call owns the values it gives, and settles them as it settles any handle a host passes,
/// as [`Middleware`](crate::Middleware) describes. A value given to a call that never starts,
/// because a later argument was refused, is dropped at its provider when this is dropped. A lent
/// value leaves its table when the call settles or is dropped, and is never dropped there.
///
/// This runtime-internal type is not part of the public API and may change in any release.
#[doc(hidden)]
#[derive(Debug)]
pub struct HostValues<'a> {
    handle: &'a Handle,
    context: InvocationContext,
    given: Vec<Resource>,
    lent: Vec<Resource>,
}

impl Handle {
    /// Starts a call that passes host values to this handle's component.
    ///
    /// # Errors
    ///
    /// Fails when the app has run out of invocation ids.
    #[doc(hidden)]
    pub fn host_values(&self) -> Result<HostValues<'_>, CallError> {
        Ok(HostValues {
            handle: self,
            context: self.new_invocation()?,
            given: Vec::new(),
            lent: Vec::new(),
        })
    }
}

impl HostValues<'_> {
    /// Files `value` in the table of the provider linked for `interface`, and returns the handle
    /// that gives it to the guest.
    ///
    /// # Errors
    ///
    /// Fails `Refused` when that provider keeps another type of `resource` values, and
    /// `Unavailable` when no host provider for `interface` is linked to the component.
    pub fn give<T: Any + HostBound>(
        &mut self,
        interface: &str,
        resource: &str,
        value: T,
    ) -> Result<Resource, CallError> {
        let given = self.file::<T>(interface, resource, |table| {
            table.insert_value(Box::new(value))
        })?;
        self.given.push(given.clone());
        Ok(given)
    }

    /// Lends `value` to the guest for the call, through the table of the provider linked for
    /// `interface`, and returns the handle that borrows it.
    ///
    /// # Errors
    ///
    /// Fails as [`Self::give`] does.
    pub fn lend<T: Any + HostBound>(
        &mut self,
        interface: &str,
        resource: &str,
        value: &Arc<T>,
    ) -> Result<Resource, CallError> {
        let lent = self.file::<T>(interface, resource, |table| {
            table.lend_value(Box::new(Arc::clone(value)))
        })?;
        self.lent.push(lent.clone());
        Ok(lent)
    }

    fn file<T: Any>(
        &self,
        interface: &str,
        resource: &str,
        store: impl FnOnce(&dyn HostValueTable) -> Result<Resource, CallError>,
    ) -> Result<Resource, CallError> {
        let provider = self.linked_provider(interface)?;
        let filed = store(checked_table::<T>(&**provider.get(), interface, resource)?)?;
        Ok(filed.__with_issuer(provider.issuer().clone()))
    }

    /// Calls the export with `args`, which hands the given values over to the call, and ends
    /// the loans once the call settles.
    ///
    /// # Errors
    ///
    /// Returns the call's error.
    pub async fn call(
        &mut self,
        interface: &str,
        function: &'static str,
        args: Vals,
    ) -> Result<Vals, CallError> {
        self.given.clear();
        let result = self
            .handle
            .call_as(self.context.clone(), interface, function, args)
            .await;
        self.end_loans();
        result
    }

    fn end_loans(&mut self) {
        for lent in self.lent.drain(..) {
            if let Some(issuer) = HostProvider::issuer_of(&lent)
                && let Some(table) = issuer.host_values(lent.name())
            {
                table.end_value_loan(&lent);
            }
        }
    }

    /// Takes the value an owned handle in the call's result refers to out of the table of the
    /// provider that issued it.
    ///
    /// # Errors
    ///
    /// Fails `Unavailable` when no host provider issued the handle, and `Refused` when its issuer
    /// keeps another type of values, which drops the handle at its issuer.
    pub fn take<T: Any + HostBound>(&self, resource: Resource) -> Result<T, CallError> {
        let (interface, name) = (resource.interface(), resource.name());
        let issuer = HostProvider::issuer_of(&resource).ok_or_else(|| {
            CallError::unavailable(format!(
                "resource `{interface}/{name}#{}` was not issued by a host provider",
                resource.id()
            ))
        })?;
        let table = match checked_table::<T>(&*issuer, interface, name) {
            Ok(table) => table,
            Err(refusal) => return Err(self.release(&[Val::Resource(resource)], refusal)),
        };
        table
            .take_value(&resource)?
            .downcast::<T>()
            .map(|value| *value)
            .map_err(|_| CallError::trap("a resource table returned a value of another type"))
    }

    /// Drops the owned handles in `values` at their issuers, for a result the call can't hand
    /// back, and adds any failed drop to `error`.
    #[must_use]
    pub fn release(&self, values: &[Val], error: CallError) -> CallError {
        self.handle
            .app
            .release_resources(&self.cx(), Val::__owned_resources(values), error)
    }

    fn cx(&self) -> CallContext {
        CallContext::new(Caller::Host, self.context.clone())
    }

    fn linked_provider(&self, interface: &str) -> Result<HostProvider, CallError> {
        let handle = self.handle;
        let components = handle.app.lock_components();
        let component = components
            .get(handle.component.as_ref())
            .filter(|component| Arc::ptr_eq(&component.identity, &handle.identity))
            .ok_or_else(|| {
                CallError::unavailable(format!("component `{}` was unloaded", handle.component))
            })?;
        match component.links.serves(interface) {
            Some((_, LinkedProvider::Host { provider, .. })) => Ok(provider.clone()),
            _ => Err(CallError::unavailable(format!(
                "component `{}` has no host provider linked for `{interface}`",
                handle.component
            ))),
        }
    }
}

impl Drop for HostValues<'_> {
    fn drop(&mut self) {
        self.end_loans();
        let unused = std::mem::take(&mut self.given);
        self.handle.app.drop_unreported(&self.cx(), unused);
    }
}

/// Returns the table `provider` keeps `resource` values in, when it keeps values of type `T`.
fn checked_table<'a, T: Any>(
    provider: &'a dyn Provider,
    interface: &str,
    resource: &str,
) -> Result<&'a dyn HostValueTable, CallError> {
    let table = provider.host_values(resource).ok_or_else(|| {
        CallError::unavailable(format!(
            "the provider for `{interface}` holds no `{resource}` values"
        ))
    })?;
    if table.value_type() == TypeId::of::<T>() {
        Ok(table)
    } else {
        Err(CallError::refused(format!(
            "`{interface}/{resource}` values are `{}`, not `{}`",
            table.value_type_name(),
            type_name::<T>()
        )))
    }
}
