use std::sync::Arc;

#[cfg(feature = "wasi-http")]
use crate::__engine::WasiHttpSettings;
#[cfg(feature = "wasi")]
use crate::__engine::WasiSettings;
use wasm_junction_core::{HostValueTable, ResourceIssuer};

use crate::{
    BoxFuture, Call, CallContext, CallError, HostBound, LinkTarget, Resource, Response, Signature,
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
    ) -> BoxFuture<'a, Result<Response, CallError>>;

    /// Drops one owned resource after its guest handle is released.
    ///
    /// The hand-written default is unavailable because this base trait stores no resource value.
    /// Generated providers override it to remove the value from their internal `ResourceTable`
    /// and drop that value by default.
    /// The context identifies the component that released the handle and carries its invocation
    /// data.
    ///
    /// # Cancellation
    ///
    /// When a call is dropped, this runs synchronously from a `Drop`, on the thread that drops the
    /// call, for each handle the guest still owned and each handle on its way between the guest
    /// and this provider. Don't block in it, and don't panic: a panic leaves the other drops to
    /// run, then carries on unless that thread is already unwinding.
    ///
    /// A handle passed to [`Provider::call`] is the provider's from then on. If the future of
    /// that call is dropped, the framework does not drop the handle; release it in the provider,
    /// for example from that future's own `Drop`.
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

    /// Returns the table of host values for one of this provider's resources.
    ///
    /// The framework files there the values a typed call passes to a component linked to this
    /// provider. The hand-written default has no tables; generated providers return the
    /// `ResourceTable` of each resource they define.
    fn host_values(&self, _resource: &str) -> Option<&dyn HostValueTable> {
        None
    }
}

/// An opaque host or built-in provider ready for component linking.
///
/// Generated interface bindings create these values with
/// `<interface>::provider(host)`. Built-in providers, such as `wasi::provider()`,
/// expose their own constructors. Pass the result to [`crate::Load::link`],
/// [`crate::Reload::link`], or [`crate::Loaded::relink`].
/// Clones share the same host value and its resource tables.
///
/// Each value is the issuer of the resource handles its provider hands out, and it accepts only
/// those handles. Two limits follow from that:
///
/// - **A refused streamed handle fails the whole read.** When a stream argument carries a handle
///   this provider did not issue, the read that meets it fails, and the other items of the same
///   chunk never reach the provider. The refused item's owned handles are dropped at their issuer;
///   the rest stay with the stream and are released when it is aborted.
/// - **Equal ids from two providers can't meet in one invocation.** Handle ids are unique only
///   within their issuer. When a guest invocation would hold two handles of the same resource
///   type and id from different providers, the call that brings in the second one fails with
///   [`CallErrorKind::Unavailable`](crate::CallErrorKind::Unavailable), and that handle is dropped
///   at its issuer. Resources of compatible releases of an interface, as
///   [`interfaces_compatible`](crate::interfaces_compatible) decides, count as the same type: a
///   `note` from a provider of `notes@0.5.1` and one from a provider of `notes@0.5.0` collide on
///   equal ids.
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

/// A host provider and the issuer recorded on every resource it hands out.
///
/// Clones of one [`Provided`] share the issuer, so a handle stays valid wherever that value is
/// linked. Building another `Provided` from the same host value makes a new issuer with its own
/// resource tables, so handles never cross between the two.
#[derive(Clone)]
pub(crate) struct HostProvider {
    provider: Arc<dyn Provider>,
    issuer: ResourceIssuer,
}

struct IssuedBy(Arc<dyn Provider>);

impl HostProvider {
    #[cfg_attr(
        target_family = "wasm",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "browser providers stay on one thread behind the engine-neutral Arc issuer"
        )
    )]
    pub(crate) fn new(provider: Arc<dyn Provider>) -> Self {
        Self {
            issuer: ResourceIssuer::new(Arc::new(IssuedBy(provider.clone()))),
            provider,
        }
    }

    pub(crate) const fn get(&self) -> &Arc<dyn Provider> {
        &self.provider
    }

    pub(crate) const fn issuer(&self) -> &ResourceIssuer {
        &self.issuer
    }

    /// Returns the provider that issued `resource`, wherever it is linked now.
    pub(crate) fn issuer_of(resource: &Resource) -> Option<Arc<dyn Provider>> {
        resource
            .__issuer()?
            .downcast_ref::<IssuedBy>()
            .map(|issued| issued.0.clone())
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
        settings: EngineSettings,
    },
}

/// The configuration a built-in engine link carries to each invocation.
#[cfg(feature = "wasi")]
#[derive(Clone)]
pub(crate) enum EngineSettings {
    Wasi(WasiSettings),
    #[cfg(feature = "wasi-http")]
    Http(WasiHttpSettings),
}

impl Provided {
    #[cfg(feature = "wasi-http")]
    pub(crate) const fn http(settings: WasiHttpSettings) -> Self {
        Self {
            kind: ProvidedKind::Engine {
                name: crate::__engine::WASI_HTTP_PROVIDER_NAME,
                settings: EngineSettings::Http(settings),
            },
        }
    }

    #[cfg(feature = "wasi")]
    pub(crate) const fn wasi(settings: WasiSettings) -> Self {
        Self {
            kind: ProvidedKind::Engine {
                name: crate::__engine::WASI_PROVIDER_NAME,
                settings: EngineSettings::Wasi(settings),
            },
        }
    }

    /// Links an imported interface that this host doesn't serve.
    ///
    /// WIT has no optional imports, and a load fails with
    /// [`LifecycleError::MissingImports`](crate::LifecycleError::MissingImports) while an import
    /// has no link. Use this when a component imports an interface your embedder can't offer, but
    /// you still want the exports that don't need it: for example, a component that exports a
    /// background task and a command, and imports a user interface that a headless embedder
    /// doesn't have.
    ///
    /// The component loads and its exports run as usual until the guest calls into `interface`.
    /// Each such call fails with [`CallErrorKind::Unavailable`](crate::CallErrorKind::Unavailable)
    /// and a message naming the interface, and so does the export call that made it. That covers
    /// the interface's functions and its resources' constructors, methods and static functions.
    /// Like any refused import, it ends that export call: the guest can't catch it and carry on.
    /// The refusal has kind `Unavailable`, not `Trap`, and like any failed call it leaves the
    /// component's later calls unaffected. Middleware sees each refused call and its error like
    /// any other call, so tracing and auditing middleware records it.
    ///
    /// `interface` is the imported interface's name, such as the `INTERFACE` constant that
    /// [`bindgen!`](crate::bindgen) generates for it.
    ///
    /// ```no_run
    /// use wasm_junction::{App, CallErrorKind, Component, Provided, Val};
    ///
    /// # async fn run_headless(app: &App) -> Result<(), Box<dyn std::error::Error>> {
    /// let assistant = app
    ///     .load("assistant", Component::from_file("assistant.wasm")?)
    ///     .link(Provided::unavailable("example:assistant/ui@0.1.0"))
    ///     .await?;
    /// let tasks = "example:assistant/tasks@0.1.0";
    /// let inbox = vec![Val::List(vec![Val::from("Lunch on Friday?")])];
    /// assistant.call(tasks, "summarise-inbox", inbox).await?;
    ///
    /// let announced = assistant
    ///     .call(tasks, "announce", vec![Val::from("Inbox is up to date")])
    ///     .await;
    /// assert!(matches!(announced, Err(error) if error.kind() == CallErrorKind::Unavailable));
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn unavailable(interface: &'static str) -> Self {
        provided(interface, Unavailable)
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

/// The provider of an interface linked with [`Provided::unavailable`].
struct Unavailable;

impl Provider for Unavailable {
    fn call<'a>(
        &'a self,
        _cx: &'a CallContext,
        call: Call,
    ) -> BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(std::future::ready(Err(CallError::unavailable(format!(
            "interface `{}` is unavailable: `{}` was refused",
            call.interface(),
            call.function()
        )))))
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
            ProvidedKind::Engine { name, .. } => debug.field("engine_provider", name),
        }
        .finish()
    }
}
