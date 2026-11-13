//! Engine-neutral building blocks for applications composed from WebAssembly components.
//!
//! The API is intentionally small while the framework is under active development.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod app;
mod call;
mod component;
mod context;
mod middleware;
mod provider;
mod response;
#[cfg(test)]
mod test_views;

/// Implementation details used by bindings generated with [`bindgen!`].
///
/// This module is not part of the public API and may change in any release.
///
/// ```compile_fail,E0432
/// use wasm_junction::Handle;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::ResourceTable;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::Provider;
/// ```
///
/// ```compile_fail,E0599
/// let _ = wasm_junction::Provided::new;
/// ```
///
/// ```compile_fail,E0599
/// let _ = wasm_junction::Resource::owned("example:notes/store@1.0.0", "note", 0);
/// ```
///
/// ```compile_fail,E0599
/// let _ = wasm_junction::Resource::borrowed("example:notes/store@1.0.0", "note", 0);
/// ```
#[doc(hidden)]
pub mod __private {
    pub use crate::app::Handle;
    pub use crate::provider::{Provider, provided, provided_with_signatures};
    pub use wasm_junction_core::ResourceTable;
}

/// Internal contracts between the facade and its selected engine.
///
/// This module is not part of the public API and may change in any release.
///
/// ```compile_fail,E0432
/// use wasm_junction::CompiledComponent;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::Engine;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::EngineEvent;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::ImportDispatcher;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::ImportTarget;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::InvocationContext;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::WASI_HTTP_PROVIDER_NAME;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::WASI_PROVIDER_NAME;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::Access;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::WasiSettings;
/// ```
#[doc(hidden)]
pub mod __engine {
    /// Returns type-only imports for engine and conformance checks.
    #[must_use]
    pub fn component_type_imports(component: &crate::Component) -> &[String] {
        component.type_imports()
    }

    /// Returns the dispatcher that serves a loaded component's guest imports.
    ///
    /// # Errors
    ///
    /// Returns [`LookupError::Unloaded`](crate::LookupError::Unloaded) once the component is
    /// unloaded.
    pub fn import_dispatcher(
        loaded: &crate::Loaded,
    ) -> Result<std::sync::Arc<dyn ImportDispatcher>, crate::LookupError> {
        loaded.import_dispatcher()
    }

    pub use wasm_junction_core::{
        Access, CompiledComponent, Engine, EngineCall, EngineCallParts, EngineEvent, EngineFacts,
        EngineTargetCall, ImportDispatcher, ImportTarget, InvocationContext, Liveness,
        WASI_HTTP_PROVIDER_NAME, WASI_PROVIDER_NAME, WasiSettings,
    };
}

#[cfg(feature = "wasi")]
pub mod wasi;

pub use app::{
    App, AppBuilder, BuildError, InterfaceHandle, LifecycleError, Load, Loaded, LookupError,
    Reload, Unload,
};
pub use call::{ArgError, ArgErrorKind, Args, ArgsMut, Call, Caller, TypedCall};
pub use component::{Component, ComponentError};
pub use context::CallContext;
pub use middleware::{Event, EventLink, InvocationOutcome, LinkTarget, Middleware, Next};
pub use provider::Provided;
pub use response::Response;
pub use wasm_junction_core::{
    BoxFuture, CallError, CallErrorKind, ChannelDirection, EditableFact, EngineError, Extensions,
    Facts, FutureHandle, GuestBacktrace, GuestFrame, HostBound, InputStream, InvocationId,
    MaybeSend, OutputStream, OutputStreamWriter, Resource, ResourceOwnership, Signature,
    StreamError, StreamHandle, TrapCode, TypeError, Val, ValType, Vals, interfaces_compatible,
};
/// Generates bindings for every interface in a local WIT package.
///
/// Generated WIT errors display enum and payload-free variant cases by their
/// kebab-case names. Variant payloads follow the case name, while record
/// errors display declaration-ordered `field: value` pairs. Values use
/// [`Display`](std::fmt::Display) when available and compact debug output otherwise.
///
/// Typed handles use the interface's `UpperCamelCase` name. When that name is reserved by the
/// generated surface, `Handle` is appended: `host` generates `host::HostHandle`, for example.
/// Function views use the function's `UpperCamelCase` name under the interface's `call` module;
/// resource functions flatten the resource and member names, such as `call::SessionProfile`.
/// Types remain directly under the interface module. Rust keywords become raw identifiers, and a
/// parameter named `cx` gains a trailing underscore.
///
/// A host provider accepts only resource handles that it issued itself, and each interface's
/// [`Provided`] is its own issuer. A host function whose parameter is a resource defined in
/// another host interface is therefore refused: every call passing such a handle fails with
/// [`CallErrorKind::Unavailable`], because a different provider issued it. Declare functions that
/// take a resource in the interface that defines it, for example as methods.
///
/// Generation fails when two interfaces, two types, two functions, or two cases, fields, or flags
/// map to the same Rust identifier. The diagnostic names both conflicting WIT items rather than
/// silently renaming either one.
///
/// Futures and streams nested beyond one `option` or `result` are rejected until their runtime
/// support is available.
///
/// ```compile_fail
/// wasm_junction::bindgen!({ path: "tests/fixtures/unsupported/wit" });
/// ```
pub use wasm_junction_macros::bindgen;
