# wasm-junction

[![crates.io](https://img.shields.io/crates/v/wasm-junction.svg)](https://crates.io/crates/wasm-junction)
[![docs.rs](https://img.shields.io/docsrs/wasm-junction)](https://docs.rs/wasm-junction)
[![CI](https://github.com/luizribeiro/wasm-junction/actions/workflows/ci.yml/badge.svg)](https://github.com/luizribeiro/wasm-junction/actions/workflows/ci.yml)
[![MSRV 1.97](https://img.shields.io/badge/MSRV-1.97-blue.svg)](Cargo.toml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

Build Rust applications out of WebAssembly components, with middleware on every call. The same
host code runs natively on Wasmtime and in the browser on jco, and a component can be replaced
while the application runs.

You load components into an `App` and link each of their imports to a host provider or to
another component's exports. Nothing is linked unless you link it. Every call between the host
and a component, and between two components, passes through the middleware you register, in the
order you register it. Middleware can let a call through, change its arguments or its result,
answer it itself, or refuse it.

## Install

```sh
cargo add wasm-junction
```

wasm-junction needs Rust 1.97 or newer.

| Feature                | Default | Enables                                                            |
| ---------------------- | :-----: | ------------------------------------------------------------------ |
| `wasmtime`             |   yes   | The Wasmtime engine on native targets                              |
| `parallel-compilation` |   yes   | Wasmtime compiles on every core; turn it off for steadier CPU use  |
| `jco`                  |   yes   | The jco engine on `wasm32-unknown-unknown`                         |
| `wasi`                 |   yes   | WASI Preview 2 on Wasmtime                                         |
| `wasi-p3`              |   no    | WASI Preview 3 interfaces on Wasmtime                              |
| `wasi-http`            |   no    | Outgoing HTTP, seen by middleware before each request is sent      |

## Quick start

A component imports `users` and exports `greeter`, both described in a WIT package:

```wit
package example:greeter@0.1.0;

interface users {
  record user { name: string, language: string }
  lookup: func(id: u32) -> option<user>;
}

interface greeter {
  greet: async func(id: u32) -> result<string, string>;
}

world plugin {
  import users;
  export greeter;
}
```

`bindgen!` generates a typed provider for `users` and a typed handle for `greeter`. The host
implements the provider, links it to the component's import, and calls the export:

```rust
use wasm_junction::{App, CallContext, CallError, Component};

wasm_junction::bindgen!({ path: "tests/fixtures/greeter/wit" });

struct Users;

impl users::Host for Users {
    fn lookup(&self, _cx: &CallContext, id: u32) -> Result<Option<users::User>, CallError> {
        Ok((id == 1).then(|| users::User {
            name: "Ada".to_owned(),
            language: "en".to_owned(),
        }))
    }
}

async fn greet() -> Result<String, Box<dyn std::error::Error>> {
    let app = App::builder().build()?;
    let plugin = app
        .load("greeter", Component::from_file("greeter.wasm")?)
        .link(users::provider(Users))
        .await?;
    let greeting = plugin.get::<greeter::Greeter>()?.greet(1).await??;
    Ok(greeting)
}
```

The `path` given to `bindgen!` is relative to your crate's `Cargo.toml`: here it names a copy of
the package kept in this repository. In your crate, save the package as `wit/package.wit` and
pass `path: "wit"`.

`greeter.wasm` is an ordinary Rust guest built with
[wit-bindgen](https://crates.io/crates/wit-bindgen): compile it for `wasm32-unknown-unknown` and
wrap it with `wasm-tools component new`, or target `wasm32-wasip2` if it uses WASI. The
[greeter example](examples/greeter) has the guest, the host and a tracing middleware. Run it with
`nix develop -c cargo run -p wasm-junction-example-greeter`.

### Add middleware

Middleware wraps every call. This one, for the same `greeter` component, refuses lookups of user
0 and returns a guest user when the provider finds nobody. `Lookup` is the typed view of
`users.lookup` that `bindgen!` generates:

```rust
use wasm_junction::{App, Call, CallError, Middleware, Next, Response};

wasm_junction::bindgen!({ path: "tests/fixtures/greeter/wit" });

use users::call::Lookup;

/// Refuses lookups of user 0 and greets unknown users as guests.
struct Guard;

impl Middleware for Guard {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.view::<Lookup>()?.is_some_and(|lookup| lookup.id == 0) {
            return Err(CallError::refused("user 0 is reserved"));
        }
        let mut response = next.run(call).await?;
        let unknown_user = matches!(response.view::<Lookup>()?, Some(None));
        if unknown_user {
            let guest = users::User {
                name: "guest".to_owned(),
                language: "en".to_owned(),
            };
            response.set_view::<Lookup>(Some(guest))?;
        }
        Ok(response)
    }
}
```

Register it when you build the app, with `App::builder().middleware(Guard).build()?`. Middleware
registered first runs outermost. Without bindings, middleware reads arguments by their WIT names,
so one middleware can cover every interface.

The [documentation](https://docs.rs/wasm-junction) goes on from here: linking, middleware,
reloads, engines and errors.

## Supported platforms

wasm-junction picks its engine from the compilation target: Wasmtime for native targets, and jco
for `wasm32-unknown-unknown`, which runs in the browser. Application code is the same on both.

|                  | Native                 | Browser                                                  |
| ---------------- | ---------------------- | -------------------------------------------------------- |
| Engine           | Wasmtime 51            | jco                                                      |
| Platforms        | Linux, macOS           | Chromium, Firefox, Safari 27 or newer (needs JSPI)       |
| Tested in CI     | yes                    | Chromium, Firefox and WebKit, through Playwright         |
| WASI             | Preview 2, Preview 3   | Not yet: a WASI link is refused when the component loads |
| Component reload | yes                    | yes                                                      |

The browser engine imports generated modules from Blob URLs, so a strict Content Security Policy
must allow `script-src blob:`.

## Performance

Release builds on an Apple M3 Ultra, medians of five, with the same guest everywhere. Plain
Wasmtime runs the same guest and host import with no wasm-junction in the path, defining the
import with dynamic values (`func_new_async`), as wasm-junction does. With a typed import
(`func_wrap_async`), plain Wasmtime takes 38 ns per call.

| | Plain Wasmtime | wasm-junction on Wasmtime 51 | Chromium 153 | Firefox 155 | WebKit 26.6 |
|---|---:|---:|---:|---:|---:|
| Host import call | 94 ns | 700 ns | 7.7 µs | 61 µs | 10 µs |
| Each middleware on a call | | 45 ns | | | |
| Fresh instance plus a trivial call | 20 µs | 21 µs | 144 µs | 1.0 ms | 1.2 ms |
| Reload (compile and swap) | | 6.1 ms | 7.0 ms | 12 ms | 9.5 ms |

Each exported call runs in a fresh instance, so no state carries over from one call to the next.

Wasmtime compiles each component when the application loads it. With a compile cache
(`WasmtimeEngine::compile_cache`), a 325 KiB component loads in 3.9 ms instead of 16.5 ms; the
first load, which also stores the compiled component, takes 25.5 ms.

Rerun the numbers with `cargo bench -p wasm-junction-wasmtime --bench dispatch`,
`--bench baseline`, `--bench reload` and `--bench compile_cache`, and `scripts/browser-bench all`.

## Examples

Each example is a self-contained directory with its own README, and a test checks its output.
They are grouped by what their middleware does.

**Observing calls**
- [`greeter`](examples/greeter): a host provider gives a component its users; middleware traces
  every call. Start here.
- [`audit`](examples/audit): host resources, byte streams and per-call data, logged by
  middleware.

**Testing**
- [`clock`](examples/clock): middleware gives an ordinary `wasm32-wasip2` guest a fixed clock.

**Access policy**
- [`files`](examples/files): a guest gets one directory and is kept out of another.
- [`http`](examples/http): middleware sees an outgoing HTTP request before it is sent.
- [`assistant`](examples/assistant): an LLM agent assembled from three components. A policy in
  middleware tracks what each tool call brings into the conversation, and asks you before a later
  call could send private data out or act on untrusted content.

**Changing data in flight**
- [`streams`](examples/streams): middleware redacts and filters byte and typed streams.

**Linking and replacing components**
- [`translate`](examples/translate): routes a component's import to either of two components.
- [`reload`](examples/reload): replaces a component while an earlier call is still running.

The [crate documentation](https://docs.rs/wasm-junction) explains the design: what is
guaranteed, and why middleware runs in the host rather than in wrapper components.

## Status

0.1 is the first release. The API will change before 1.0, and a minor version may break it. Not
supported yet:

- CPU, time and memory limits on guests
  ([#5](https://github.com/luizribeiro/wasm-junction/issues/5)). Nothing bounds how long a guest
  runs or how much memory it takes, so a runaway component can hang or exhaust its host. Only run
  components you trust.
- WASI in the browser ([#20](https://github.com/luizribeiro/wasm-junction/issues/20)). The
  browser engine refuses a WASI link when the component loads.
- A call can't return a stream or future its guest created.
- Typed nested resources in handles ([#17](https://github.com/luizribeiro/wasm-junction/issues/17)).

The native engine works around two open Wasmtime issues,
[wasmtime#15495](https://github.com/bytecodealliance/wasmtime/issues/15495) and
[wasmtime#8748](https://github.com/bytecodealliance/wasmtime/issues/8748), in its HTTP support.

## Contributing

Everything builds in the flake's dev shell. Run the full checks, including the browser tests,
with:

```sh
nix develop -c pre-commit run --all-files --hook-stage pre-push
```

On NixOS, use `nix develop .#nixos` instead, which supplies browsers that NixOS can run.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your
option.
