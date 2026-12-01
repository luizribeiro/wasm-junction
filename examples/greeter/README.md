# Greeter

This example loads a WebAssembly component into an ordinary Rust host and calls it. The host gives
the component an in-memory user directory. The guest picks a greeting in each user's language.
Middleware traces every call in both directions. The user provider is linked directly to the
component that imports it, at its load site: the `app.load(…)` call, where each capability is
linked. That makes the component's host capabilities visible in one place.

Run it from the repository root:

```sh
nix develop -c cargo run -p wasm-junction-example-greeter
```

The output is deterministic:

```text
call host → greeter example:greeter/greeter@0.1.0.greet(id=1)
call greeter → host example:greeter/users@0.1.0.lookup(id=1)
return greeter → host example:greeter/users@0.1.0.lookup(some({name: "Ada", language: "en"}))
return host → greeter example:greeter/greeter@0.1.0.greet(ok("Hello, Ada!"))
result 1: Hello, Ada!
call host → greeter example:greeter/greeter@0.1.0.greet(id=2)
call greeter → host example:greeter/users@0.1.0.lookup(id=2)
return greeter → host example:greeter/users@0.1.0.lookup(some({name: "Luiz", language: "pt"}))
return host → greeter example:greeter/greeter@0.1.0.greet(ok("Olá, Luiz!"))
result 2: Olá, Luiz!
call host → greeter example:greeter/greeter@0.1.0.greet(id=99)
call greeter → host example:greeter/users@0.1.0.lookup(id=99)
return greeter → host example:greeter/users@0.1.0.lookup(none)
return host → greeter example:greeter/greeter@0.1.0.greet(err("user 99 not found"))
result 99: error: user 99 not found
```

## In the browser

Native builds run components on Wasmtime by default, and browsers on jco. Call `.engine(…)` on the
builder to override the target's default engine.

Run the browser test, which runs the example inside a Web Worker, in Chromium, Firefox, and
WebKit. The first run downloads each browser.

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
- `src/bindings.rs` generates the host traits, providers, typed call views (which let middleware
  read a call's arguments as Rust types), and typed handles from the WIT package with
  `wasm_junction::bindgen!`.
- `src/trace.rs` is the example's tracing middleware.
- `src/lib.rs` builds the app, links the user provider while loading the component, and makes
  typed calls through the loaded component handle.
- `src/main.rs` uses Tokio to run that target-neutral workflow and print its output.
- `tests/` runs the executable and checks its complete output.
