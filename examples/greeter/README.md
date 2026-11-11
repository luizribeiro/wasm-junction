# Greeter

This example assembles a WebAssembly component from an ordinary Rust host. The host provides an
in-memory user directory, middleware traces calls in both directions, and the guest chooses a
greeting from each user's language. The user provider is linked directly to the component that
imports it, making that component's host capabilities visible at its load site.

Run it from the repository root:

```sh
nix develop -c cargo run -p wasm-junction-example-greeter
```

## In the browser

Run the dedicated-Worker browser test in Chromium, Firefox, and WebKit:

```sh
nix develop -c scripts/browser-test all -- -p wasm-junction-example-greeter --lib
```

The native entry point and the browser test call the same `run` function. In a browser, loading
the embedded component also transpiles it to JavaScript on the Worker's thread.

The files are intentionally self-contained:

- `wit/greeter.wit` defines the imported `users` interface, exported `greeter` interface, and
  component world.
- `guest/` is an isolated Rust workspace for the component implementation.
- `build.rs` builds that guest for `wasm32-unknown-unknown` and componentizes it without WASI.
- `src/bindings.rs` generates the host traits, providers, typed call views, and typed handles from
  the WIT package with `wasm_junction::bindgen!`.
- `src/trace.rs` is the example's tracing middleware.
- `src/lib.rs` builds the app, links the user provider while loading the component, and makes
  typed calls through the loaded component handle.
- `src/main.rs` uses Tokio to run that target-neutral workflow and print its output.
- `tests/` runs the executable and checks its complete output.

Call `.engine(…)` on the builder to override the target's default engine.
