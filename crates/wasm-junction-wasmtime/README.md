# wasm-junction-wasmtime

The Wasmtime engine of [wasm-junction](https://crates.io/crates/wasm-junction), for native
targets. Most applications depend on `wasm-junction` instead, which uses this engine on native
targets without any setup and re-exports it as `wasm_junction::wasmtime::WasmtimeEngine`. Depend on
this crate directly only for engine-level tests.

- [Documentation](https://docs.rs/wasm-junction-wasmtime)
- [Project README](https://github.com/luizribeiro/wasm-junction#readme)
- [Examples](https://github.com/luizribeiro/wasm-junction/tree/v0.1.0/examples)
