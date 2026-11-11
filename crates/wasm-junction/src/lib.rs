//! Engine-neutral building blocks for applications composed from WebAssembly components.
//!
//! The API is intentionally small while the framework is under active development.
//!
//! ```
//! use wasm_junction as _;
//! ```
//!
//! ```compile_fail,E0599
//! wasm_junction::App::builder().provide(());
//! ```
//!
//! ```compile_fail,E0599
//! let _ = wasm_junction::BuildError::DuplicateProvider;
//! ```
//!
//! ```compile_fail,E0599
//! let _ = wasm_junction::BuildError::UnsupportedEngineProvider;
//! ```
//!
//! ```compile_fail,E0599
//! let app = wasm_junction::App::builder().build()?;
//! app.check();
//! # Ok::<(), wasm_junction::BuildError>(())
//! ```
//!
//! ```compile_fail,E0432
//! use wasm_junction::Candidate;
//! ```
//!
//! ```compile_fail,E0432
//! use wasm_junction::IssueKind;
//! ```
//!
//! ```compile_fail,E0432
//! use wasm_junction::ResolutionIssue;
//! ```
//!
//! ```compile_fail,E0599
//! let _ = wasm_junction::LifecycleError::WouldMakeAmbiguous;
//! ```
//!
//! ```compile_fail,E0599
//! let app = wasm_junction::App::builder().build()?;
//! app.link("consumer", "example:translate/translator@1.0.0", "provider")?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! ```compile_fail,E0599
//! let app = wasm_junction::App::builder().build()?;
//! let _ = app.get::<()>("component");
//! # Ok::<(), wasm_junction::BuildError>(())
//! ```
//!
//! ```compile_fail,E0599
//! let app = wasm_junction::App::builder().build()?;
//! let _ = app.has::<()>("component");
//! # Ok::<(), wasm_junction::BuildError>(())
//! ```
//!
//! ```compile_fail,E0599
//! let app = wasm_junction::App::builder().build()?;
//! let _ = app.call("component", "example:api/service@1.0.0", "run", Vec::new());
//! # Ok::<(), wasm_junction::BuildError>(())
//! ```
//!
//! ```compile_fail,E0599
//! let app = wasm_junction::App::builder().build()?;
//! let component = wasm_junction::Component::from_bytes(Vec::new())?;
//! let _ = app.reload("component", component);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! ```compile_fail,E0599
//! let app = wasm_junction::App::builder().build()?;
//! let _ = app.unload("component");
//! # Ok::<(), wasm_junction::BuildError>(())
//! ```
//!
//! ```compile_fail,E0599
//! let app = wasm_junction::App::builder().build()?;
//! let component = wasm_junction::Component::from_bytes(Vec::new())?;
//! let _ = app.reload_force("component", component);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! ```compile_fail,E0599
//! let app = wasm_junction::App::builder().build()?;
//! let _ = app.unload_force("component");
//! # Ok::<(), wasm_junction::BuildError>(())
//! ```
//!
//! ```compile_fail,E0599
//! let _ = wasm_junction::LifecycleError::UnknownComponent("component".into());
//! let _ = wasm_junction::LookupError::UnknownComponent("component".into());
//! ```
//!
//! ```compile_fail,E0599
//! let app = wasm_junction::App::builder().build()?;
//! let components = std::iter::empty::<(&str, wasm_junction::Component)>();
//! let _ = app.load_all(components);
//! # Ok::<(), wasm_junction::BuildError>(())
//! ```
//!
//! ```compile_fail,E0599
//! let app = wasm_junction::App::builder().build()?;
//! app.configure("component", ());
//! # Ok::<(), wasm_junction::BuildError>(())
//! ```
//!
//! ```compile_fail,E0432
//! use wasm_junction::WasiSettings;
//! ```
//!
//! ```compile_fail,E0432
//! use wasm_junction::Access;
//! ```
//!
//! ```compile_fail,E0599
//! let _ = wasm_junction::LookupError::ProviderNotRegistered;
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod app;
mod call;
mod component;
mod context;
mod middleware;
mod provider;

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
    pub use crate::provider::{Provider, provided};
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
#[doc(hidden)]
pub mod __engine {
    pub use wasm_junction_core::{
        Access, CompiledComponent, Engine, EngineEvent, ImportDispatcher, ImportTarget,
        InvocationContext, WASI_HTTP_PROVIDER_NAME, WASI_PROVIDER_NAME, WasiSettings,
    };
}

#[cfg(feature = "wasi")]
pub mod wasi;

pub use app::{
    App, AppBuilder, BuildError, InterfaceHandle, LifecycleError, Load, Loaded, LookupError,
    Reload, Unload,
};
pub use call::{Call, Caller, TypedCall};
pub use component::{Component, ComponentError};
pub use context::CallContext;
pub use middleware::{Event, Middleware, Next};
pub use provider::Provided;
pub use wasm_junction_core::{
    BoxFuture, CallError, CallErrorKind, ChannelDirection, EngineError, Extensions, FutureHandle,
    GuestBacktrace, GuestFrame, HostBound, InputStream, InvocationId, MaybeSend, OutputStream,
    OutputStreamWriter, Resource, ResourceOwnership, StreamError, StreamHandle, TrapCode,
    TypeError, Val, Vals,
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
///
/// Futures and streams nested beyond one `option` or `result` are rejected until their runtime
/// support is available.
///
/// ```compile_fail
/// wasm_junction::bindgen!({ path: "tests/fixtures/unsupported/wit" });
/// ```
pub use wasm_junction_macros::bindgen;
