use std::any::Any;
use std::fmt;
use std::sync::Arc;

use crate::HostBound;
use crate::wasi::filesystem::Preopen;
use crate::wasi::http::OutgoingRequest;
use crate::wasi::sockets::Addresses;

mod sealed {
    pub trait Sealed {}
}

/// A host fact whose edits are applied to the operation the host performs.
///
/// This trait is sealed. [`wasi::http::OutgoingRequest`] is the only editable fact.
pub trait EditableFact: sealed::Sealed + Any + Clone + HostBound {}

#[derive(Clone)]
enum Fact {
    Filesystem(Preopen),
    Sockets(Addresses),
    Http(OutgoingRequest),
}

impl Fact {
    fn as_any(&self) -> &dyn Any {
        match self {
            Self::Filesystem(value) => value,
            Self::Sockets(value) => value,
            Self::Http(value) => value,
        }
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        match self {
            Self::Filesystem(value) => value,
            Self::Sockets(value) => value,
            Self::Http(value) => value,
        }
    }
}

/// A read-only typed view of the host fact resolved for one engine call.
///
/// A call carries at most one fact. Middleware can inspect it but cannot construct, replace, or
/// remove it. Only facts implementing [`EditableFact`] can be changed through
/// `wasm_junction::Call::fact_mut`.
///
/// Middleware reads the fact through `call.facts()`. This check, for example, finds filesystem
/// calls on a descriptor that comes from the directory the guest sees as `/notes`:
///
/// ```
/// # extern crate wasm_junction_core as wasm_junction;
/// use wasm_junction::Facts;
/// use wasm_junction::wasi::filesystem::Preopen;
///
/// fn reaches_notes(facts: &Facts) -> bool {
///     facts
///         .get::<Preopen>()
///         .is_some_and(|preopen| preopen.guest_paths.iter().any(|path| path == "/notes"))
/// }
/// # assert!(!reaches_notes(Facts::empty()));
/// ```
#[derive(Clone)]
pub struct Facts {
    value: Option<Arc<Fact>>,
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
        self.value.as_deref()?.as_any().downcast_ref()
    }

    /// Returns whether the host fact on this call has type `T`.
    #[must_use]
    pub fn contains<T: Any + HostBound>(&self) -> bool {
        self.get::<T>().is_some()
    }

    fn get_mut<T: EditableFact>(&mut self) -> Option<&mut T> {
        Arc::make_mut(self.value.as_mut()?)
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
/// envelope before dispatch, while middleware receives only its read-only [`Facts`] view, which
/// it cannot build:
///
/// ```compile_fail
/// use wasm_junction_core::{Facts, wasi::filesystem::Preopen};
///
/// let forged = Facts::__engine(Preopen::new(vec!["/private".to_owned()]));
/// # let _ = forged;
/// ```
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
        Self::one(Fact::Filesystem(value), false, 0)
    }

    /// Creates an engine call carrying socket addresses.
    #[must_use]
    pub fn sockets(value: Addresses) -> Self {
        Self::one(Fact::Sockets(value), false, 0)
    }

    /// Creates an outgoing HTTP send whose request fact can be edited.
    #[must_use]
    pub fn outgoing_request(value: OutgoingRequest) -> Self {
        Self::one(Fact::Http(value), true, 0)
    }

    /// Creates a derived HTTP-handle call with read-only request context.
    #[must_use]
    pub fn http_context(value: OutgoingRequest, context_copies: usize) -> Self {
        Self::one(Fact::Http(value), false, context_copies)
    }

    fn one(value: Fact, editable: bool, context_copies: usize) -> Self {
        Self {
            facts: Facts {
                value: Some(Arc::new(value)),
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
    use super::{EngineFacts, Facts};
    use crate::wasi::http::{Method, OutgoingRequest};

    fn request() -> OutgoingRequest {
        OutgoingRequest::new(
            Method::Get,
            None,
            Some("example.test".to_owned()),
            None,
            Vec::new(),
        )
    }

    #[test]
    fn empty_facts_have_no_value() {
        let facts = &Facts::EMPTY;
        assert!(!facts.contains::<OutgoingRequest>());
        assert!(facts.get::<OutgoingRequest>().is_none());
    }

    #[test]
    fn facts_get_and_contains_their_single_type() {
        let facts = EngineFacts::outgoing_request(request());
        assert!(facts.facts().contains::<OutgoingRequest>());
        assert_eq!(facts.facts().get::<OutgoingRequest>(), Some(&request()));
    }

    #[test]
    fn cloning_copies_on_edit() {
        let mut first = EngineFacts::outgoing_request(request());
        let second = first.clone();
        first
            .fact_mut::<OutgoingRequest>()
            .unwrap()
            .headers
            .push(("x-test".to_owned(), b"first".to_vec()));

        assert_eq!(
            first
                .facts()
                .get::<OutgoingRequest>()
                .unwrap()
                .headers
                .len(),
            1
        );
        assert!(
            second
                .facts()
                .get::<OutgoingRequest>()
                .unwrap()
                .headers
                .is_empty()
        );
    }
}

/// Engine-neutral WASI facts used by engine implementations.
pub mod wasi;
