use std::any::{Any, TypeId, type_name};
use std::sync::Arc;

use crate::{CallError, HostBound, Resource, ResourceTable};

/// A host value whose type is checked at run time.
///
/// This runtime-internal type is not part of the public API and may change in any release.
#[doc(hidden)]
#[cfg(not(target_arch = "wasm32"))]
pub type AnyHostValue = dyn Any + Send + Sync;

/// A host value whose type is checked at run time.
///
/// This runtime-internal type is not part of the public API and may change in any release.
#[doc(hidden)]
#[cfg(target_arch = "wasm32")]
pub type AnyHostValue = dyn Any;

/// One resource's [`ResourceTable`], with its value type checked at run time.
///
/// Use it to file values in a provider's table without knowing the provider's value type, as the
/// framework does for the values a host passes to a component's exports.
///
/// This runtime-internal trait is not part of the public API and may change in any release.
///
/// ```
/// use std::any::TypeId;
/// use wasm_junction_core::{HostValueTable, ResourceTable};
///
/// let table = ResourceTable::<String>::new("example:hooks/tools@0.1.0", "paused-call");
/// let tools: &dyn HostValueTable = &table;
///
/// assert_eq!(tools.value_type(), TypeId::of::<String>());
/// let call = tools.insert_value(Box::new(String::from("read-file"))).unwrap();
/// assert!(tools.insert_value(Box::new(7_u32)).is_err());
/// assert_eq!(table.take(&call).unwrap(), "read-file");
/// ```
#[doc(hidden)]
pub trait HostValueTable {
    /// Returns the type of the values the table holds.
    fn value_type(&self) -> TypeId;

    /// Returns the name of the values' type, for error messages.
    fn value_type_name(&self) -> &'static str;

    /// Stores an owned value, as [`ResourceTable::insert`] does.
    ///
    /// # Errors
    ///
    /// Returns a [`CallError`] when `value` isn't of the table's type, or after all `u32` ids
    /// have been allocated.
    fn insert_value(&self, value: Box<AnyHostValue>) -> Result<Resource, CallError>;

    /// Lends a value its owner keeps, as [`ResourceTable::lend`] does. `value` holds an `Arc` of
    /// the table's type.
    ///
    /// # Errors
    ///
    /// Returns a [`CallError`] when `value` isn't an `Arc` of the table's type, or after all `u32`
    /// ids have been allocated.
    fn lend_value(&self, value: Box<AnyHostValue>) -> Result<Resource, CallError>;

    /// Removes and returns an owned value, as [`ResourceTable::take`] does.
    ///
    /// # Errors
    ///
    /// Returns a [`CallError`] for a borrow, the wrong resource type, or an unknown id.
    fn take_value(&self, resource: &Resource) -> Result<Box<AnyHostValue>, CallError>;

    /// Returns whether the table holds the value, as [`ResourceTable::holds`] does.
    fn holds_value(&self, resource: &Resource) -> bool;

    /// Forgets a lent value, as [`ResourceTable::end_loan`] does.
    fn end_value_loan(&self, resource: &Resource);
}

impl<T: Any + HostBound> HostValueTable for ResourceTable<T> {
    fn value_type(&self) -> TypeId {
        TypeId::of::<T>()
    }

    fn value_type_name(&self) -> &'static str {
        type_name::<T>()
    }

    fn insert_value(&self, value: Box<AnyHostValue>) -> Result<Resource, CallError> {
        self.insert(*value.downcast::<T>().map_err(|_| mismatch::<T>())?)
    }

    fn lend_value(&self, value: Box<AnyHostValue>) -> Result<Resource, CallError> {
        self.lend(*value.downcast::<Arc<T>>().map_err(|_| mismatch::<T>())?)
    }

    fn take_value(&self, resource: &Resource) -> Result<Box<AnyHostValue>, CallError> {
        Ok(Box::new(self.take(resource)?))
    }

    fn holds_value(&self, resource: &Resource) -> bool {
        self.holds(resource)
    }

    fn end_value_loan(&self, resource: &Resource) {
        self.end_loan(resource);
    }
}

fn mismatch<T>() -> CallError {
    CallError::refused(format!("the table holds `{}` values", type_name::<T>()))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn a_lent_value_stays_with_its_owner() {
        let table = ResourceTable::<String>::new("example:hooks/tools@0.1.0", "paused-call");
        let tools: &dyn HostValueTable = &table;
        let call = Arc::new(String::from("read-file"));

        let lent = tools.lend_value(Box::new(call.clone())).unwrap();
        assert!(Arc::ptr_eq(&table.borrow(&lent).unwrap(), &call));
        assert!(tools.take_value(&lent).is_err());
        tools.end_value_loan(&lent);

        assert!(!tools.holds_value(&lent));
        assert_eq!(Arc::strong_count(&call), 1);
        let error = tools.lend_value(Box::new(Arc::new(7_u32))).unwrap_err();
        assert!(
            error.to_string().contains("`alloc::string::String`"),
            "{error}"
        );
    }

    #[test]
    fn a_taken_value_keeps_its_type() {
        let table = ResourceTable::<String>::new("example:hooks/tools@0.1.0", "paused-call");
        let tools: &dyn HostValueTable = &table;
        let call = tools
            .insert_value(Box::new(String::from("read-file")))
            .unwrap();

        assert!(tools.holds_value(&call));
        let value = tools.take_value(&call).unwrap();
        assert_eq!(
            value.downcast_ref::<String>().map(String::as_str),
            Some("read-file")
        );
        assert!(!tools.holds_value(&call));
    }
}
