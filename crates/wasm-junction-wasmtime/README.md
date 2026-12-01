# wasm-junction-wasmtime

Early in development; the API is not yet stable.

The Wasmtime engine of [wasm-junction](https://crates.io/crates/wasm-junction), for native
targets. Most applications depend on `wasm-junction` instead, which uses this engine on native
targets without any setup and re-exports it as `wasm_junction::wasmtime::WasmtimeEngine`. Depend on
this crate directly only for engine-level tests.

Each call owns its Wasmtime store. Returned streams must originate in the host and have no items
left in Wasmtime's buffer. A guest-created stream or future, or a partially consumed host stream
with buffered items, is refused because its remaining data cannot outlive that store.

Features: `wasi`, `wasi-p3`, `wasi-http` and `parallel-compilation`; `wasi` and
`parallel-compilation` are on by default.

- [Documentation](https://docs.rs/wasm-junction-wasmtime)
- [Project README](https://github.com/luizribeiro/wasm-junction/blob/v0.1.0/README.md)
- [Examples](https://github.com/luizribeiro/wasm-junction/tree/v0.1.0/examples)
