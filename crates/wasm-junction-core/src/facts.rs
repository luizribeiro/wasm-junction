use std::any::Any;
use std::fmt;
use std::sync::Arc;

use crate::HostBound;
use crate::wasi::filesystem::Preopen;
use crate::wasi::sockets::Addresses;
mod sealed {
    pub trait Sealed {}
}

trait FactValue: Any + HostBound {
    fn clone_box(&self) -> Box<dyn FactValue>;
    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

impl Clone for Box<dyn FactValue> {
    fn clone(&self) -> Self {
        self.as_ref().clone_box()
    }
}

impl<T: Any + Clone + HostBound> FactValue for T {
    fn clone_box(&self) -> Box<dyn FactValue> {
        Box::new(self.clone())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// A host fact whose edits are applied to the operation the host performs.
///
/// This trait is sealed so the framework controls which host facts can be edited.
pub trait EditableFact: sealed::Sealed + Any + Clone + HostBound {}

/// A read-only typed view of the host fact resolved for one engine call.
///
/// A call carries at most one fact. Middleware can inspect it but cannot construct, replace, or
/// remove it. Only facts implementing [`EditableFact`] can be changed through
/// `wasm_junction::Call::fact_mut`.
#[derive(Clone)]
pub struct Facts {
    value: Option<Arc<Box<dyn FactValue>>>,
}

impl Facts {
    const EMPTY: Self = Self { value: None };

    /// Returns the empty facts view used by calls built outside an engine.
    #[doc(hidden)]
    #[must_use]
    pub const fn empty() -> &'static Self {
        &Self::EMPTY
    }

    /// Returns the host fact of type `T`, if that fact applies to this call.
    #[must_use]
    pub fn get<T: Any + HostBound>(&self) -> Option<&T> {
        self.value.as_deref()?.as_ref().as_any().downcast_ref()
    }

    /// Returns whether the host fact on this call has type `T`.
    #[must_use]
    pub fn contains<T: Any + HostBound>(&self) -> bool {
        self.get::<T>().is_some()
    }

    fn get_mut<T: EditableFact>(&mut self) -> Option<&mut T> {
        Arc::make_mut(self.value.as_mut()?)
            .as_mut()
            .as_any_mut()
            .downcast_mut()
    }
}

impl fmt::Debug for Facts {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Facts")
            .field("present", &self.value.is_some())
            .finish_non_exhaustive()
    }
}

/// Engine-owned fact data transported through one imported call.
///
/// This is engine-only SPI; middleware never constructs it. Engine implementations create the
/// envelope before dispatch, while middleware receives only its read-only [`Facts`] view.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct EngineFacts {
    facts: Facts,
    context_copies: usize,
    editable: bool,
}

impl EngineFacts {
    /// Creates an engine call with no host fact.
    #[must_use]
    pub const fn none() -> Self {
        Self {
            facts: Facts::EMPTY,
            context_copies: 0,
            editable: false,
        }
    }

    /// Creates an engine call carrying filesystem paths.
    #[must_use]
    pub fn filesystem(value: Preopen) -> Self {
        Self::one(value, false, 0)
    }

    /// Creates an engine call carrying socket addresses.
    #[must_use]
    pub fn sockets(value: Addresses) -> Self {
        Self::one(value, false, 0)
    }

    fn one<T: Any + Clone + HostBound>(value: T, editable: bool, context_copies: usize) -> Self {
        Self {
            facts: Facts {
                value: Some(Arc::new(Box::new(value))),
            },
            context_copies,
            editable,
        }
    }

    /// Returns the middleware-visible view.
    #[must_use]
    pub const fn facts(&self) -> &Facts {
        &self.facts
    }

    /// Returns an editable fact only when this engine call permits edits.
    pub fn fact_mut<T: EditableFact>(&mut self) -> Option<&mut T> {
        self.editable.then(|| self.facts.get_mut()).flatten()
    }

    /// Returns the number of resource contexts represented by a derived HTTP fact.
    #[must_use]
    pub const fn context_copies(&self) -> usize {
        self.context_copies
    }
}

#[cfg(test)]
mod tests {
    use super::Facts;

    #[test]
    fn empty_facts_have_no_value() {
        let facts = &Facts::EMPTY;
        assert!(!facts.contains::<String>());
        assert!(facts.get::<String>().is_none());
    }
}

/// Engine-neutral WASI facts used by engine implementations.
pub mod wasi;
