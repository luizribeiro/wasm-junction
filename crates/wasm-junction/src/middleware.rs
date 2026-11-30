use std::fmt;
use std::future::Future;
use std::sync::Arc;

use wasm_junction_core::Liveness;

use crate::{
    BoxFuture, Call, CallError, CallErrorKind, ChannelDirection, HostBound, InvocationId,
    MaybeSend, Response,
};

/// A component import and the kind of link that serves it.
///
/// Lifecycle events use this summary instead of retaining provider configuration.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct EventLink {
    /// The versioned interface imported by the component.
    pub interface: Arc<str>,
    /// The application target selected for the import.
    pub target: LinkTarget,
}

impl EventLink {
    /// Describes one imported interface and the target serving it.
    #[must_use]
    pub fn new(interface: impl Into<Arc<str>>, target: LinkTarget) -> Self {
        Self {
            interface: interface.into(),
            target,
        }
    }
}

/// A secret-free target named by a lifecycle event.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LinkTarget {
    /// A host provider value.
    Host,
    /// A built-in provider implemented by the selected engine.
    BuiltIn {
        /// The stable provider name, such as `WASI` or `WASI HTTP`.
        provider: Arc<str>,
    },
    /// Another component loaded in the same application.
    Component {
        /// The application component name.
        component: Arc<str>,
    },
}

/// How an invocation ended, as reported by [`Event::InvocationEnd`].
///
/// Audit and information-flow middleware use it to tell a finished call from one its caller
/// abandoned.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvocationOutcome {
    /// The invocation returned a result to its caller.
    Returned,
    /// The invocation failed with an error of this kind.
    Failed(CallErrorKind),
    /// The invocation was cancelled: its caller, or the caller of an invocation enclosing it,
    /// dropped it before it finished.
    Cancelled,
}

impl InvocationOutcome {
    pub(crate) const fn of<T>(result: &Result<T, CallError>) -> Self {
        match result {
            Ok(_) => Self::Returned,
            Err(error) => Self::Failed(error.kind()),
        }
    }
}

/// A lifecycle notification observed by middleware.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A component was loaded under an application name.
    #[non_exhaustive]
    Load {
        /// The application component name.
        component: Arc<str>,
        /// The versioned interfaces exported by the component.
        exports: Vec<Arc<str>>,
        /// The component's imports and the links serving them.
        links: Vec<EventLink>,
    },
    /// A loaded component was removed.
    #[non_exhaustive]
    Unload {
        /// The application component name.
        component: Arc<str>,
    },
    /// A loaded component's generation was replaced.
    #[non_exhaustive]
    Reload {
        /// The application component name.
        component: Arc<str>,
        /// The interfaces exported by the previous generation.
        old_exports: Vec<Arc<str>>,
        /// The interfaces exported by the new generation.
        new_exports: Vec<Arc<str>>,
        /// Import links discarded with the previous generation.
        removed_links: Vec<EventLink>,
        /// Import links introduced by the new generation.
        added_links: Vec<EventLink>,
    },
    /// A loaded component's interface links were replaced.
    #[non_exhaustive]
    Relink {
        /// The application component name.
        component: Arc<str>,
        /// The versioned interfaces now served by the replacement link.
        interfaces: Vec<Arc<str>>,
        /// The replacement link's target.
        target: LinkTarget,
    },
    /// An invocation of the named component is beginning.
    #[non_exhaustive]
    InvocationStart {
        /// The application-local invocation identifier.
        invocation: InvocationId,
        /// The application name of the invoked component.
        component: Arc<str>,
    },
    /// An invocation of the named component has ended.
    #[non_exhaustive]
    InvocationEnd {
        /// The application-local invocation identifier.
        invocation: InvocationId,
        /// The application name of the invoked component.
        component: Arc<str>,
        /// How the invocation ended.
        outcome: InvocationOutcome,
    },
    /// A guest's owned host-resource handle is gone.
    ///
    /// This event fires before the provider's drop runs and remains observable whether that drop
    /// succeeds or fails.
    #[non_exhaustive]
    ResourceDrop {
        /// The invocation that owned the resource.
        invocation: InvocationId,
        /// The resource's defining versioned interface.
        interface: Arc<str>,
        /// The resource name within its defining interface.
        resource: Arc<str>,
        /// The provider-assigned resource id.
        id: u32,
    },
    /// A stream began crossing the engine boundary.
    #[non_exhaustive]
    ChannelOpen {
        /// The invocation whose call opened the channel.
        invocation: InvocationId,
        /// The opaque stream id.
        stream: u64,
        /// The direction items travel.
        direction: ChannelDirection,
    },
    /// A stream stopped crossing the engine boundary.
    #[non_exhaustive]
    ChannelClose {
        /// The invocation whose call opened the channel.
        invocation: InvocationId,
        /// The opaque stream id.
        stream: u64,
        /// The direction items traveled.
        direction: ChannelDirection,
    },
}

impl Event {
    /// Builds a channel-open event, for tests of middleware that renders events.
    #[doc(hidden)]
    #[must_use]
    pub const fn __channel_open(
        invocation: InvocationId,
        stream: u64,
        direction: ChannelDirection,
    ) -> Self {
        Self::ChannelOpen {
            invocation,
            stream,
            direction,
        }
    }

    /// Builds a channel-close event, for tests of middleware that renders events.
    #[doc(hidden)]
    #[must_use]
    pub const fn __channel_close(
        invocation: InvocationId,
        stream: u64,
        direction: ChannelDirection,
    ) -> Self {
        Self::ChannelClose {
            invocation,
            stream,
            direction,
        }
    }

    /// Builds a relink event, for tests of middleware that renders events.
    #[doc(hidden)]
    #[must_use]
    pub fn __relink(
        component: impl Into<Arc<str>>,
        interfaces: Vec<Arc<str>>,
        target: LinkTarget,
    ) -> Self {
        Self::Relink {
            component: component.into(),
            interfaces,
            target,
        }
    }
}

/// Logic that wraps every host-to-guest and guest-to-host call.
///
/// # Cancellation
///
/// A caller may drop a call at any time, so the future returned by [`Middleware::call`] can be
/// dropped at any `.await`, and the code after it never runs. Write middleware to be
/// cancel-safe:
///
/// - Hold counters, quotas and grants in guards that give them back in `Drop` unless the call
///   committed them.
/// - Commit audit records from [`Middleware::event`] on [`Event::InvocationEnd`], whose
///   [`InvocationOutcome`] tells a returned call from a failed or cancelled one, rather than
///   before or after calling `next`.
/// - Don't hold a synchronous lock across an `.await`.
/// - Re-check policy after a long wait, such as a consent prompt: a grant may have been revoked
///   while the call waited.
/// - Storing or spawning [`Next`] detaches work from its caller. Once the caller drops the call,
///   [`Next::run`] refuses with [`CallErrorKind::Cancelled`], but what the detached work did
///   before that stays done.
/// - Once a call reaches its provider, the resource handles it carries are the provider's, even if
///   the call is dropped there. Handles still on their way, in your middleware or in the result,
///   are dropped at their issuers for you, as are the caller's handles when you answer without
///   calling `next`.
/// - Wait by awaiting, never by blocking the thread.
/// - A timeout of your own around `next` drops the rest of the chain when it fires, which can
///   drop a provider in the middle of I/O. A side effect already started, such as an HTTP request
///   already sent, is not undone.
///
/// # Waiting
///
/// Middleware may wait as long as it needs before calling `next`, even days for a consent prompt:
///
/// - Await the wait. Blocking the thread stalls every other call that thread runs.
/// - The wait holds up no other call, reload or unload.
/// - A provider's own timeouts start when the call reaches it, not while it waits in middleware.
/// - A call released after a reload runs the version its component has when the call reaches it,
///   as [`Loaded::reload`](crate::Loaded::reload) describes.
pub trait Middleware: HostBound {
    /// Handles a call, optionally forwarding it through `next`.
    ///
    /// Return the [`Response`] that `next` produced, rewritten if needed, or one built with
    /// [`Call::respond`] to answer without running the rest of the chain.
    fn call(
        &self,
        call: Call,
        next: Next,
    ) -> impl Future<Output = Result<Response, CallError>> + MaybeSend;

    /// Observes an invocation or component lifecycle event.
    ///
    /// Component lifecycle events are delivered in swap order after each change is visible.
    /// Delivery may happen on another thread, and an operation may return before its event when
    /// another thread is already delivering earlier events. Retired providers and component
    /// versions may therefore be dropped after the operation that retired them returns, on the
    /// thread draining the event queue. A panic from this hook is re-raised on that draining
    /// thread, which may be another operation's caller.
    ///
    /// Hooks must not panic or block: they also run while a dropped call is cleaned up, on
    /// whichever thread dropped it. There, a panicking hook is caught so the remaining hooks and
    /// cleanup still run, and the first panic is resumed afterwards. If the call was dropped by
    /// an unwind already in progress, the hook's panic is discarded and the original one
    /// continues. On `wasm32-unknown-unknown` any panic aborts.
    fn event(&self, _event: &Event) {}
}

pub(crate) trait ErasedMiddleware: HostBound {
    fn call(&self, call: Call, next: Next) -> BoxFuture<'_, Result<Response, CallError>>;
    fn event(&self, event: &Event);
}

impl<T: Middleware> ErasedMiddleware for T {
    fn call(&self, call: Call, next: Next) -> BoxFuture<'_, Result<Response, CallError>> {
        Box::pin(Middleware::call(self, call, next))
    }

    fn event(&self, event: &Event) {
        Middleware::event(self, event);
    }
}

pub(crate) trait CallTarget: HostBound {
    fn call(&self, call: Call) -> BoxFuture<'static, Result<Response, CallError>>;
}

/// The remainder of a middleware chain.
///
/// Clone this value when a middleware may retry the wrapped call. A clone kept past the call,
/// stored or moved into spawned work, still belongs to that call: once its caller drops it,
/// [`Next::run`] refuses.
#[derive(Clone)]
pub struct Next {
    middleware: Arc<[Arc<dyn ErasedMiddleware>]>,
    index: usize,
    target: Arc<dyn CallTarget>,
    liveness: Liveness,
}

impl fmt::Debug for Next {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Next")
            .field("index", &self.index)
            .field(
                "remaining",
                &self.middleware.len().saturating_sub(self.index),
            )
            .finish_non_exhaustive()
    }
}

impl Next {
    pub(crate) fn new(
        middleware: Arc<[Arc<dyn ErasedMiddleware>]>,
        target: Arc<dyn CallTarget>,
        liveness: Liveness,
    ) -> Self {
        Self {
            middleware,
            index: 0,
            target,
            liveness,
        }
    }

    /// Continues the chain with `call`.
    ///
    /// Nothing runs until the returned future is polled. If the invocation was cancelled by then,
    /// because its caller dropped it, the future fails with [`CallErrorKind::Cancelled`] and
    /// nothing further in the chain runs. Each middleware and the target are checked as the
    /// chain reaches them; a target already running is not stopped by the cancellation, which
    /// is left to its engine.
    #[must_use]
    pub fn run(self, call: Call) -> BoxFuture<'static, Result<Response, CallError>> {
        Box::pin(async move {
            if self.liveness.is_cancelled() {
                return Err(CallError::cancelled(format!(
                    "call to `{}.{}` was cancelled",
                    call.interface(),
                    call.function()
                )));
            }
            if let Some(middleware) = self.middleware.get(self.index).cloned() {
                let next = Self {
                    index: self.index + 1,
                    ..self
                };
                middleware.call(call, next).await
            } else {
                self.target.call(call).await
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::test_views::{NOTES, Read};
    use crate::{CallErrorKind, Caller};

    #[test]
    fn next_debug_reports_chain_position() {
        let next = Next::new(
            Arc::from([]),
            Arc::new(UnreachableTarget),
            Liveness::default(),
        );
        let debug = format!("{next:?}");
        assert!(debug.contains("index: 0"));
        assert!(debug.contains("remaining: 0"));
    }

    struct UnreachableTarget;

    impl CallTarget for UnreachableTarget {
        fn call(&self, _call: Call) -> BoxFuture<'static, Result<Response, CallError>> {
            unreachable!()
        }
    }

    struct Record(&'static str, Arc<Mutex<Vec<&'static str>>>);

    impl Middleware for Record {
        async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
            self.1.lock().unwrap().push(self.0);
            let result = next.run(call).await;
            self.1.lock().unwrap().push(self.0);
            result
        }
    }

    struct Target(Arc<Mutex<Vec<&'static str>>>);

    impl CallTarget for Target {
        fn call(&self, call: Call) -> BoxFuture<'static, Result<Response, CallError>> {
            self.0.lock().unwrap().push("target");
            let signature = call.shared_signature();
            Box::pin(async move { Ok(Response::new(signature, call.into_engine_parts().0)) })
        }
    }

    fn call(name: &str) -> Call {
        Call::new(
            Caller::Host,
            "notebook",
            Arc::new(crate::Signature::new(
                NOTES,
                "read",
                false,
                [(Arc::from("name"), crate::ValType::String)],
                Some(crate::ValType::String),
            )),
            vec![name.into()],
        )
    }

    fn run(middleware: Vec<Arc<dyn ErasedMiddleware>>, call: Call) -> Result<Response, CallError> {
        run_traced(middleware, call, &Arc::new(Mutex::new(Vec::new())))
    }

    fn run_traced(
        middleware: Vec<Arc<dyn ErasedMiddleware>>,
        call: Call,
        trace: &Arc<Mutex<Vec<&'static str>>>,
    ) -> Result<Response, CallError> {
        block_on(
            Next::new(
                middleware.into(),
                Arc::new(Target(trace.clone())),
                Liveness::default(),
            )
            .run(call),
        )
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut context = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
                return output;
            }
        }
    }

    #[test]
    fn first_registered_middleware_is_outermost() {
        let trace = Arc::new(Mutex::new(Vec::new()));
        let middleware: Vec<Arc<dyn ErasedMiddleware>> = vec![
            Arc::new(Record("outer", trace.clone())),
            Arc::new(Record("inner", trace.clone())),
        ];
        let target = Arc::new(Target(trace.clone()));

        block_on(Next::new(middleware.into(), target, Liveness::default()).run(call("daily")))
            .unwrap();

        assert_eq!(
            *trace.lock().unwrap(),
            ["outer", "inner", "target", "inner", "outer"]
        );
    }

    #[test]
    fn middleware_can_short_circuit_rewrite_and_retry() {
        struct Behavior;
        impl Middleware for Behavior {
            async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
                let Some(read) = call.view::<Read>()? else {
                    return Err(CallError::trap("unexpected call"));
                };
                if read.0 == "secret" {
                    return Err(CallError::refused("access denied"));
                }
                call.set_view(Read(String::from("weekly")))?;
                let first = next.clone().run(call.clone()).await?;
                let second = next.run(call).await?;
                assert_eq!(first.get(), second.get());
                Ok(second)
            }
        }

        assert_eq!(
            run(vec![Arc::new(Behavior)], call("daily"))
                .unwrap()
                .get_as::<String>(),
            Ok("weekly".to_owned())
        );
        let refusal = run(vec![Arc::new(Behavior)], call("secret")).unwrap_err();
        assert_eq!(refusal.kind(), CallErrorKind::Refused);
        assert_eq!(refusal.to_string(), "access denied");
    }

    #[test]
    fn middleware_can_use_values_without_a_typed_view() {
        struct Raw;
        impl Middleware for Raw {
            async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
                call.args_mut().set("name", "raw")?;
                next.run(call).await
            }
        }

        assert_eq!(
            run(vec![Arc::new(Raw)], call("daily"))
                .unwrap()
                .get_as::<String>(),
            Ok("raw".to_owned())
        );
    }

    struct Summarize;

    impl Middleware for Summarize {
        async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
            let mut response = next.run(call).await?;
            if let Some(note) = response.view::<Read>()? {
                response.set_view::<Read>(format!("summary of {note}"))?;
            }
            Ok(response)
        }
    }

    struct SeeResult(Arc<Mutex<Vec<String>>>);

    impl Middleware for SeeResult {
        async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
            let response = next.run(call).await?;
            self.0.lock().unwrap().push(response.get_as::<String>()?);
            Ok(response)
        }
    }

    #[test]
    fn a_rewritten_result_reaches_outer_middleware_and_the_caller() {
        let seen = Arc::new(Mutex::new(Vec::new()));

        let response = run(
            vec![Arc::new(SeeResult(seen.clone())), Arc::new(Summarize)],
            call("daily"),
        )
        .unwrap();

        assert_eq!(*seen.lock().unwrap(), ["summary of daily"]);
        assert_eq!(
            response.view::<Read>(),
            Ok(Some("summary of daily".to_owned()))
        );
    }

    #[test]
    fn a_short_circuit_never_reaches_the_target() {
        struct Cached;
        impl Middleware for Cached {
            fn call(
                &self,
                call: Call,
                _next: Next,
            ) -> impl Future<Output = Result<Response, CallError>> + MaybeSend {
                std::future::ready(
                    call.respond::<Read>("cached note".to_owned())
                        .map_err(CallError::from),
                )
            }
        }
        let trace = Arc::new(Mutex::new(Vec::new()));

        let response = run_traced(vec![Arc::new(Cached)], call("daily"), &trace).unwrap();

        assert_eq!(response.view::<Read>(), Ok(Some("cached note".to_owned())));
        assert!(trace.lock().unwrap().is_empty());
    }
}
