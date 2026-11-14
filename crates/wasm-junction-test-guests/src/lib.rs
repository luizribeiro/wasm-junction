//! Built WebAssembly components used by engine tests and benchmarks.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::task::{Context, Poll, Waker};

/// A component that greets the users its `example:greeter/users` import returns, in the
/// documentation's quick start.
pub const GREETER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/greeter.wasm"));

/// A WASI Preview 2 component used to exercise host capabilities.
pub const WASI_TEST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/wasi-test.wasm"));

/// A component that imports only the WASI Preview 2 environment interface.
pub const WASI_RELOAD_ENVIRONMENT: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/wasi-reload-environment.wasm"));

/// A compatible component that also imports WASI Preview 2 filesystem interfaces.
pub const WASI_RELOAD_FILESYSTEM: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/wasi-reload-filesystem.wasm"));

/// A WASI HTTP Preview 2 component used to exercise outgoing requests.
pub const WASI_HTTP_P2_TEST: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/wasi-http-p2-test.wasm"));

/// A component whose imports and exports cover shared call facts.
pub const CALL_FACTS_TEST: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/call-facts-test.wasm"));

/// A WASI Preview 3 component used to exercise asynchronous capabilities.
pub const WASI_P3_TEST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/wasi-p3-test.wasm"));

/// A WASI HTTP Preview 3 component used to exercise outgoing requests.
pub const WASI_HTTP_TEST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/wasi-http-test.wasm"));

/// An agent component that routes two calls through a host-controlled gate.
pub const WASI_ROUTE_TEST: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/wasi-route-test.wasm"));

/// Runs `future` to completion on the current thread.
///
/// Documentation examples use it to call components that need no async runtime, such as
/// [`GREETER`] on Wasmtime.
pub fn block_on<F: IntoFuture>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future.into_future());
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
    }
}
