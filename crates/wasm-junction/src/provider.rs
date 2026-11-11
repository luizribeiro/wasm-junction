use std::sync::Arc;

use crate::{BoxFuture, Call, CallContext, CallError, HostBound, Resource, Vals};

/// An object-safe implementation of one host or component interface.
pub trait Provider: HostBound {
    /// Invokes a function through its engine-neutral call representation.
    fn call<'a>(
        &'a self,
        cx: &'a CallContext,
        call: Call,
    ) -> BoxFuture<'a, Result<Vals, CallError>>;

    /// Drops one owned resource after its guest handle is released.
    ///
    /// The hand-written default is unavailable because this base trait stores no resource value.
    /// Generated providers override it to remove the value from their internal `ResourceTable`
    /// and drop that value by default.
    /// The context identifies the component that released the handle and carries its invocation
    /// data.
    ///
    /// # Errors
    ///
    /// Returns a [`CallError`] when the resource type or id is unknown.
    fn drop_resource(&self, _cx: &CallContext, resource: Resource) -> Result<(), CallError> {
        Err(CallError::unavailable(format!(
            "provider cannot drop resource `{}/{}` id {}",
            resource.interface(),
            resource.name(),
            resource.id()
        )))
    }
}

/// An opaque host or built-in provider ready for app registration.
///
/// Generated interface bindings create these values with
/// `<interface>::provider(host)`. Built-in providers, such as `wasi::provider()`,
/// expose their own constructors. Pass the result to [`crate::AppBuilder::provide`].
/// Clones share the same host value and its resource tables.
#[derive(Clone)]
pub struct Provided {
    kind: ProvidedKind,
}

/// Constructs the opaque registration produced by generated bindings.
#[doc(hidden)]
#[must_use]
pub fn provided(interface: &'static str, provider: impl Provider + 'static) -> Provided {
    Provided {
        kind: ProvidedKind::Interface {
            interface,
            provider: Arc::new(provider),
        },
    }
}

#[derive(Clone)]
pub(crate) enum ProvidedKind {
    Interface {
        interface: &'static str,
        provider: Arc<dyn Provider>,
    },
    #[cfg(feature = "wasi")]
    Engine(&'static str),
}

impl Provided {
    #[cfg(feature = "wasi")]
    pub(crate) const fn engine(name: &'static str) -> Self {
        Self {
            kind: ProvidedKind::Engine(name),
        }
    }

    pub(crate) fn into_kind(self) -> ProvidedKind {
        self.kind
    }

    #[cfg_attr(
        not(feature = "wasi"),
        allow(
            clippy::unnecessary_wraps,
            reason = "the internal contract is shared with builds where engine providers can be unsupported"
        )
    )]
    pub(crate) fn interfaces<'a>(
        &'a self,
        engine: &'a dyn crate::__engine::Engine,
    ) -> Result<&'a [&'static str], &'static str> {
        #[cfg(not(feature = "wasi"))]
        let _ = engine;
        match &self.kind {
            ProvidedKind::Interface { interface, .. } => Ok(std::slice::from_ref(interface)),
            #[cfg(feature = "wasi")]
            ProvidedKind::Engine(name) => engine.provider_interfaces(name).ok_or(name),
        }
    }

    #[cfg(feature = "wasi")]
    pub(crate) const fn is_engine(&self) -> bool {
        matches!(&self.kind, ProvidedKind::Engine(_))
    }
}

impl std::fmt::Debug for Provided {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = formatter.debug_struct("Provided");
        match &self.kind {
            ProvidedKind::Interface {
                interface,
                provider,
            } => debug
                .field("interface", interface)
                .field("provider", &Arc::as_ptr(provider)),
            #[cfg(feature = "wasi")]
            ProvidedKind::Engine(name) => debug.field("engine_provider", name),
        }
        .finish()
    }
}
