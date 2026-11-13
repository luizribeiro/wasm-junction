//! Engine contracts and engine-neutral component values for wasm-junction.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod cleanup;
mod context;
mod engine;
mod error;
mod facts;
mod future;
mod future_value;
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
    WASI_PROVIDER_NAME, WasiSettings,
};
pub use error::{CallError, CallErrorKind, GuestBacktrace, GuestFrame, TrapCode};
pub use facts::wasi;
pub use facts::{EditableFact, EngineFacts, Facts};
pub use future::{BoxFuture, HostBound, MaybeSend};
pub use future_value::FutureHandle;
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
