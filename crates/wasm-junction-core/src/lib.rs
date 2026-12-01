//! The engine contract and the engine-neutral value model of [wasm-junction].
//!
//! Applications depend on [wasm-junction], not on this crate: it re-exports the values, errors,
//! streams and resources they use, and picks an engine for them.
//!
//! This crate is the contract that wasm-junction's two engines, Wasmtime natively and jco in the
//! browser, implement. An engine implements [`Engine`] to compile components into a
//! [`CompiledComponent`], runs their exports, and sends every guest import to the
//! [`ImportDispatcher`] it is given, so that middleware sees it. This crate names no engine's
//! types and builds for `wasm32-unknown-unknown`, so one engine can serve native targets and
//! another the browser.
//!
//! Applications can't plug in an engine of their own in 0.1: wasm-junction runs only the two
//! engines it bundles.
//!
//! [wasm-junction]: https://docs.rs/wasm-junction

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod cleanup;
mod context;
mod engine;
mod error;
mod facts;
mod future;
mod future_value;
mod host_value;
mod interface;
mod invocation;
mod liveness;
mod resource;
mod signature;
mod stream;
mod val_type;
mod values;

pub use cleanup::CleanupPanics;
pub use context::{Extensions, InvocationContext};
pub use engine::{
    Access, ChannelDirection, CompiledComponent, Engine, EngineCall, EngineCallParts, EngineError,
    EngineEvent, EngineTargetCall, ImportDispatcher, ImportTarget, WASI_HTTP_PROVIDER_NAME,
    WASI_PROVIDER_NAME, WasiHttpSettings, WasiSettings,
};
pub use error::{CallError, CallErrorKind, GuestBacktrace, GuestFrame, TrapCode};
pub use facts::wasi;
pub use facts::{EditableFact, EngineFacts, Facts};
pub use future::{BoxFuture, HostBound, MaybeSend};
pub use future_value::FutureHandle;
pub use host_value::{AnyHostValue, HostValueTable};
pub use interface::interfaces_compatible;
pub use invocation::InvocationId;
pub use liveness::Liveness;
pub use resource::{
    HeldResources, Resource, ResourceIssuer, ResourceOwnership, ResourceTable,
    validate_resource_for_invocation, validate_resource_lowering,
};
pub use signature::{Signature, SignatureMismatch};
pub use stream::{InputStream, OutputStream, OutputStreamWriter, StreamError, StreamHandle};
pub use val_type::ValType;
pub use values::{TypeError, Val, Vals};
