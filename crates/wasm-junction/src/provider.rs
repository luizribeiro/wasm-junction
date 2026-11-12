use std::sync::Arc;

#[cfg(feature = "wasi")]
use crate::__engine::WasiSettings;
use crate::{
    BoxFuture, Call, CallContext, CallError, HostBound, LinkTarget, Resource, Signature, Vals,
};

/// An object-safe implementation of one host or component interface.
pub trait Provider: HostBound {
    /// Invokes a function through its engine-neutral call representation.
    ///
    /// Provider-specific configuration belongs in the provider's constructor arguments. The
    /// [`CallContext`] carries request-scoped data, not application configuration.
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

/// An opaque host or built-in provider ready for component linking.
///
/// Generated interface bindings create these values with
/// `<interface>::provider(host)`. Built-in providers, such as `wasi::provider()`,
/// expose their own constructors. Pass the result to [`crate::Load::link`],
/// [`crate::Reload::link`], or [`crate::Loaded::relink`].
/// Clones share the same host value and its resource tables.
#[derive(Clone)]
pub struct Provided {
    kind: ProvidedKind,
}

/// Constructs a hand-written link without WIT signatures.
///
/// Load-time signature compatibility checks are skipped for links built through this low-level
/// helper. Generated providers use [`provided_with_signatures`] and are checked.
#[doc(hidden)]
#[must_use]
pub fn provided(interface: &'static str, provider: impl Provider + 'static) -> Provided {
    provided_with_signatures(interface, provider, [])
}

/// Constructs a generated link value with its WIT function signatures.
#[doc(hidden)]
#[must_use]
pub fn provided_with_signatures(
    interface: &'static str,
    provider: impl Provider + 'static,
    signatures: impl IntoIterator<Item = Arc<Signature>>,
) -> Provided {
    Provided {
        kind: ProvidedKind::Interface {
            interface,
            provider: HostProvider::new(Arc::new(provider)),
            signatures: signatures.into_iter().collect(),
        },
    }
}

/// A linked host provider.
#[derive(Clone)]
pub(crate) struct HostProvider {
    provider: Arc<dyn Provider>,
}

impl HostProvider {
    pub(crate) fn new(provider: Arc<dyn Provider>) -> Self {
        Self { provider }
    }

    pub(crate) const fn get(&self) -> &Arc<dyn Provider> {
        &self.provider
    }
}

#[derive(Clone)]
pub(crate) enum ProvidedKind {
    Interface {
        interface: &'static str,
        provider: HostProvider,
        signatures: Arc<[Arc<Signature>]>,
    },
    #[cfg(feature = "wasi")]
    Engine {
        name: &'static str,
        settings: Option<WasiSettings>,
    },
}

impl Provided {
    #[cfg(feature = "wasi-http")]
    pub(crate) const fn engine(name: &'static str) -> Self {
        Self {
            kind: ProvidedKind::Engine {
                name,
                settings: None,
            },
        }
    }

    #[cfg(feature = "wasi")]
    pub(crate) const fn wasi(settings: WasiSettings) -> Self {
        Self {
            kind: ProvidedKind::Engine {
                name: crate::__engine::WASI_PROVIDER_NAME,
                settings: Some(settings),
            },
        }
    }

    pub(crate) fn into_kind(self) -> ProvidedKind {
        self.kind
    }

    pub(crate) fn event_target(&self) -> LinkTarget {
        match &self.kind {
            ProvidedKind::Interface { .. } => LinkTarget::Host,
            #[cfg(feature = "wasi")]
            ProvidedKind::Engine { name, .. } => LinkTarget::BuiltIn {
                provider: Arc::from(*name),
            },
        }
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
            ProvidedKind::Engine { name, .. } => engine.provider_interfaces(name).ok_or(name),
        }
    }
}

impl std::fmt::Debug for Provided {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = formatter.debug_struct("Provided");
        match &self.kind {
            ProvidedKind::Interface {
                interface,
                provider,
                signatures,
            } => debug
                .field("interface", interface)
                .field("provider", &Arc::as_ptr(provider.get()))
                .field("signature_count", &signatures.len()),
            #[cfg(feature = "wasi")]
            ProvidedKind::Engine { name, settings } => debug
                .field("engine_provider", name)
                .field("configured", &settings.is_some()),
        }
        .finish()
    }
}
