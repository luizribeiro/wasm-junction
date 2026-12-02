//! The [Wasmtime](https://wasmtime.dev) engine of [wasm-junction], for native targets.
//!
//! Most applications depend on [wasm-junction] instead, which uses this engine on native targets
//! without any setup and re-exports [`WasmtimeEngine`] as `wasm_junction::wasmtime::WasmtimeEngine`
//! for passing to [`AppBuilder::engine`]. Depend on this crate directly only for engine-level tests.
//!
//! | Feature                | Default | Enables                                                              |
//! | ---------------------- | ------- | -------------------------------------------------------------------- |
//! | `wasi`                 | yes     | WASI Preview 2, linked with [`wasi::provider()`].                    |
//! | `parallel-compilation` | yes     | Wasmtime compiles on every core. Turn it off for steadier CPU use.   |
//! | `wasi-p3`              | no      | The supported WASI Preview 3 interfaces. Implies `wasi`.             |
//! | `wasi-http`            | no      | Outgoing HTTP, linked with [`wasi::http::provider()`]. Implies `wasi`. |
//!
//! Linking `wasi::http::provider()` is the component's outgoing HTTP grant. Raw TCP, UDP, and name
//! lookup are a separate capability, off by default and enabled with
//! [`wasi::provider().sockets(true)`][sockets]. Every linked WASI call passes through application
//! middleware.
//!
//! Applications turn off `parallel-compilation` through wasm-junction's feature of the same name,
//! which enables this one. Calls made during compilation can take longer while the cores are
//! occupied; `cargo bench -p wasm-junction-wasmtime --bench reload` measures them.
//!
//! [wasm-junction]: https://docs.rs/wasm-junction
//! [`AppBuilder::engine`]: https://docs.rs/wasm-junction/latest/wasm_junction/struct.AppBuilder.html#method.engine
//! [`wasi::provider()`]: https://docs.rs/wasm-junction/latest/wasm_junction/wasi/fn.provider.html
//! [`wasi::http::provider()`]: https://docs.rs/wasm-junction/latest/wasm_junction/wasi/http/fn.provider.html
//! [sockets]: https://docs.rs/wasm-junction/latest/wasm_junction/wasi/struct.WasiProvider.html#method.sockets

#![deny(unsafe_code)]
#![warn(missing_docs)]

mod compile_cache;
mod engine;
mod futures;
mod imports;
mod signatures;
mod stream_types;
mod stream_values;
mod streams;
mod values;
#[cfg(feature = "wasi")]
mod wasi;

#[cfg(feature = "wasi")]
const STATIC_STREAM_INTERFACES: &[&str] = wasi::STATIC_STREAM_INTERFACES;
#[cfg(not(feature = "wasi"))]
const STATIC_STREAM_INTERFACES: &[&str] = &[];

pub use engine::WasmtimeEngine;

#[cfg(feature = "wasi")]
const P2_WASI_INTERFACES: &[&str] = &[
    "wasi:cli/environment@0.2.12",
    "wasi:cli/exit@0.2.12",
    "wasi:cli/stderr@0.2.12",
    "wasi:cli/stdin@0.2.12",
    "wasi:cli/stdout@0.2.12",
    "wasi:cli/terminal-input@0.2.12",
    "wasi:cli/terminal-output@0.2.12",
    "wasi:cli/terminal-stderr@0.2.12",
    "wasi:cli/terminal-stdin@0.2.12",
    "wasi:cli/terminal-stdout@0.2.12",
    "wasi:clocks/monotonic-clock@0.2.12",
    "wasi:clocks/wall-clock@0.2.12",
    "wasi:filesystem/preopens@0.2.12",
    "wasi:filesystem/types@0.2.12",
    "wasi:io/error@0.2.12",
    "wasi:io/poll@0.2.12",
    "wasi:io/streams@0.2.12",
    "wasi:random/insecure-seed@0.2.12",
    "wasi:random/insecure@0.2.12",
    "wasi:random/random@0.2.12",
    "wasi:sockets/instance-network@0.2.12",
    "wasi:sockets/ip-name-lookup@0.2.12",
    "wasi:sockets/network@0.2.12",
    "wasi:sockets/tcp-create-socket@0.2.12",
    "wasi:sockets/tcp@0.2.12",
    "wasi:sockets/udp-create-socket@0.2.12",
    "wasi:sockets/udp@0.2.12",
];

#[cfg(feature = "wasi-p3")]
const P3_WASI_INTERFACES: [&str; 21] = [
    "wasi:cli/environment@0.3.0",
    "wasi:cli/exit@0.3.0",
    "wasi:cli/types@0.3.0",
    "wasi:cli/stderr@0.3.0",
    "wasi:cli/stdin@0.3.0",
    "wasi:cli/stdout@0.3.0",
    "wasi:cli/terminal-input@0.3.0",
    "wasi:cli/terminal-output@0.3.0",
    "wasi:cli/terminal-stderr@0.3.0",
    "wasi:cli/terminal-stdin@0.3.0",
    "wasi:cli/terminal-stdout@0.3.0",
    "wasi:clocks/types@0.3.0",
    "wasi:clocks/monotonic-clock@0.3.0",
    "wasi:clocks/system-clock@0.3.0",
    "wasi:filesystem/preopens@0.3.0",
    "wasi:filesystem/types@0.3.0",
    "wasi:random/insecure-seed@0.3.0",
    "wasi:random/insecure@0.3.0",
    "wasi:random/random@0.3.0",
    "wasi:sockets/ip-name-lookup@0.3.0",
    "wasi:sockets/types@0.3.0",
];

/// Internal contracts used by the engine and its conformance tests.
///
/// This module is not part of the public API and may change in any release.
#[doc(hidden)]
pub mod __engine {
    use crate::WasmtimeEngine;

    #[cfg(feature = "wasi")]
    use super::P2_WASI_INTERFACES;
    #[cfg(feature = "wasi-p3")]
    use super::P3_WASI_INTERFACES;

    /// WASI interfaces available through a component's WASI provider link.
    #[cfg(all(feature = "wasi", not(feature = "wasi-p3")))]
    pub const WASI_INTERFACES: &[&str] = P2_WASI_INTERFACES;

    /// WASI interfaces available through a component's WASI provider link.
    #[cfg(feature = "wasi-p3")]
    pub const WASI_INTERFACES: &[&str] = &{
        let mut interfaces = [""; P2_WASI_INTERFACES.len() + P3_WASI_INTERFACES.len()];
        let mut index = 0;
        while index < P2_WASI_INTERFACES.len() {
            interfaces[index] = P2_WASI_INTERFACES[index];
            index += 1;
        }
        let mut p3 = 0;
        while p3 < P3_WASI_INTERFACES.len() {
            interfaces[index] = P3_WASI_INTERFACES[p3];
            index += 1;
            p3 += 1;
        }
        interfaces
    };

    /// WASI HTTP interfaces available through a component's explicit HTTP provider link.
    #[cfg(all(feature = "wasi-http", not(feature = "wasi-p3")))]
    pub const WASI_HTTP_INTERFACES: &[&str] = &[
        "wasi:http/outgoing-handler@0.2.12",
        "wasi:http/types@0.2.12",
    ];

    /// WASI HTTP interfaces available through a component's explicit HTTP provider link.
    #[cfg(all(feature = "wasi-http", feature = "wasi-p3"))]
    pub const WASI_HTTP_INTERFACES: &[&str] = &[
        "wasi:http/outgoing-handler@0.2.12",
        "wasi:http/types@0.2.12",
        "wasi:http/client@0.3.0",
        "wasi:http/types@0.3.0",
    ];

    /// Returns the number of stores instantiated by an engine under test.
    #[must_use]
    pub fn instantiations(engine: &WasmtimeEngine) -> u64 {
        engine.instantiations()
    }

    /// Returns the number of components an engine under test compiled rather than loaded from
    /// its compile cache.
    #[must_use]
    pub fn compilations(engine: &WasmtimeEngine) -> u64 {
        engine.compilations()
    }
}
