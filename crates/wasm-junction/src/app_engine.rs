use std::sync::Arc;

use crate::__engine::Engine;

/// An engine that [`AppBuilder::engine`](crate::AppBuilder::engine) accepts.
///
/// [`WasmtimeEngine`] implements it on native targets and [`JcoEngine`] on
/// `wasm32-unknown-unknown`. It is sealed, so no other type can implement it:
///
/// ```compile_fail,E0277
/// struct MyEngine;
///
/// impl wasm_junction::AppEngine for MyEngine {}
/// ```
#[cfg_attr(
    all(feature = "wasmtime", not(target_family = "wasm")),
    doc = "[`WasmtimeEngine`]: crate::wasmtime::WasmtimeEngine"
)]
#[cfg_attr(
    not(all(feature = "wasmtime", not(target_family = "wasm"))),
    doc = "[`WasmtimeEngine`]: https://docs.rs/wasm-junction/latest/wasm_junction/wasmtime/struct.WasmtimeEngine.html"
)]
#[cfg_attr(
    all(feature = "jco", target_family = "wasm", target_os = "unknown"),
    doc = "[`JcoEngine`]: crate::jco::JcoEngine"
)]
#[cfg_attr(
    not(all(feature = "jco", target_family = "wasm", target_os = "unknown")),
    doc = "[`JcoEngine`]: https://docs.rs/wasm-junction/latest/wasm32-unknown-unknown/wasm_junction/jco/struct.JcoEngine.html"
)]
pub trait AppEngine: sealed::Sealed {}

pub(crate) mod sealed {
    use super::{Arc, Engine};

    pub trait Sealed {
        fn into_engine(self) -> Arc<dyn Engine>;
    }
}

#[cfg_attr(
    not(any(
        all(feature = "wasmtime", not(target_family = "wasm")),
        all(feature = "jco", target_family = "wasm", target_os = "unknown")
    )),
    allow(
        unused_macros,
        reason = "a build without an engine for its target has none to seal"
    )
)]
macro_rules! app_engine {
    ($engine:ty) => {
        impl sealed::Sealed for $engine {
            #[cfg_attr(
                target_family = "wasm",
                allow(
                    clippy::arc_with_non_send_sync,
                    reason = "the browser engine stays on one thread behind the engine-neutral Arc"
                )
            )]
            fn into_engine(self) -> Arc<dyn Engine> {
                Arc::new(self)
            }
        }

        impl AppEngine for $engine {}
    };
}

#[cfg(all(feature = "wasmtime", not(target_family = "wasm")))]
app_engine!(wasm_junction_wasmtime::WasmtimeEngine);

#[cfg(all(feature = "jco", target_family = "wasm", target_os = "unknown"))]
app_engine!(wasm_junction_jco::JcoEngine);
