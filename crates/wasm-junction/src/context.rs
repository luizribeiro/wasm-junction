use std::any::Any;
use std::sync::Arc;

use crate::__engine::InvocationContext;
use crate::{Caller, Extensions, HostBound, InvocationId};

/// Information propagated through a call to a host provider.
///
/// Provider configuration belongs in the provider's constructor arguments. Use this context for
/// the caller identity and request-scoped values attached through [`Self::extensions`].
#[derive(Debug)]
pub struct CallContext {
    caller: Caller,
    invocation: InvocationContext,
}

impl CallContext {
    pub(crate) fn new(caller: Caller, invocation: InvocationContext) -> Self {
        Self { caller, invocation }
    }

    /// Creates an empty context for unit-testing a provider without an engine.
    ///
    /// The context identifies the named component as the provider's caller.
    ///
    /// ```
    /// use wasm_junction::{CallContext, CallError};
    ///
    /// wasm_junction::bindgen!({ path: "tests/fixtures/app-journal/wit" });
    ///
    /// struct Notes;
    ///
    /// impl notes::Host for Notes {
    ///     fn read(&self, cx: &CallContext, name: String) -> Result<String, CallError> {
    ///         Ok(format!("{} read {name}", cx.caller()))
    ///     }
    /// }
    ///
    /// let context = CallContext::for_test("summarizer");
    /// assert_eq!(
    ///     notes::Host::read(&Notes, &context, "daily".into())?,
    ///     "summarizer read daily"
    /// );
    /// # Ok::<(), CallError>(())
    /// ```
    #[must_use]
    pub fn for_test(name: impl Into<String>) -> Self {
        Self::new(
            Caller::Component(Arc::from(name.into())),
            InvocationContext::default(),
        )
    }

    /// Returns this test context with one attached value.
    #[must_use]
    pub fn with<T: Any + Clone + HostBound>(mut self, value: T) -> Self {
        let mut extensions = self.invocation.extensions().clone();
        extensions.insert(value);
        self.invocation = self.invocation.with_extensions(extensions);
        self
    }

    /// Returns the host or named component that made the call.
    #[must_use]
    pub const fn caller(&self) -> &Caller {
        &self.caller
    }

    /// Returns the invocation that made this host call.
    #[must_use]
    pub fn invocation_id(&self) -> Option<InvocationId> {
        self.invocation.invocation_id()
    }

    /// Returns the values attached to this call.
    ///
    /// ```
    /// use wasm_junction::CallContext;
    ///
    /// #[derive(Debug, PartialEq)]
    /// #[derive(Clone)]
    /// struct SessionId(u64);
    ///
    /// let context = CallContext::for_test("writer").with(SessionId(42));
    /// assert_eq!(context.extensions().get::<SessionId>(), Some(&SessionId(42)));
    /// ```
    #[must_use]
    pub fn extensions(&self) -> &Extensions {
        self.invocation.extensions()
    }

    pub(crate) const fn invocation(&self) -> &InvocationContext {
        &self.invocation
    }
}
