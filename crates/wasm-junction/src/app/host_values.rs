use std::any::{Any, TypeId, type_name};
use std::sync::Arc;

use wasm_junction_core::HostValueTable;

use super::{Handle, LinkedProvider};
use crate::__engine::InvocationContext;
use crate::provider::HostProvider;
use crate::{CallContext, CallError, Caller, HostBound, Resource, Vals};

/// The host values one typed call gives to a component, filed in the tables of the providers
/// linked to that component.
///
/// The call owns the values it gives, and settles them as it settles any handle a host passes,
/// as [`Middleware`](crate::Middleware) describes. A value given to a call that never starts,
/// because a later argument was refused, is dropped at its provider when this is dropped.
///
/// This runtime-internal type is not part of the public API and may change in any release.
#[doc(hidden)]
#[derive(Debug)]
pub struct HostValues<'a> {
    handle: &'a Handle,
    context: InvocationContext,
    given: Vec<Resource>,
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
        let provider = self.linked_provider(interface)?;
        let given = checked_table::<T>(&provider, interface, resource)?
            .insert_value(Box::new(value))?
            .__with_issuer(provider.issuer().clone());
        self.given.push(given.clone());
        Ok(given)
    }

    /// Calls the export with `args`, which hands the given values over to the call.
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
        self.handle
            .call_as(self.context.clone(), interface, function, args)
            .await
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
        let unused = std::mem::take(&mut self.given);
        self.handle.app.drop_unreported(&self.cx(), unused);
    }
}

/// Returns the table `provider` keeps `resource` values in, when it keeps values of type `T`.
fn checked_table<'a, T: Any>(
    provider: &'a HostProvider,
    interface: &str,
    resource: &str,
) -> Result<&'a dyn HostValueTable, CallError> {
    let table = provider.get().host_values(resource).ok_or_else(|| {
        CallError::unavailable(format!(
            "the provider linked for `{interface}` holds no `{resource}` values"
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
