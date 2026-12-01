# wasm-junction

[![crates.io](https://img.shields.io/crates/v/wasm-junction.svg)](https://crates.io/crates/wasm-junction)
[![docs.rs](https://img.shields.io/docsrs/wasm-junction)](https://docs.rs/wasm-junction)
[![CI](https://github.com/luizribeiro/wasm-junction/actions/workflows/ci.yml/badge.svg)](https://github.com/luizribeiro/wasm-junction/actions/workflows/ci.yml)
[![MSRV 1.98](https://img.shields.io/badge/MSRV-1.98-blue.svg)](Cargo.toml)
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

wasm-junction needs Rust 1.98 or newer.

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

## Examples

- [`examples/greeter`](examples/greeter) calls a component that reads users from a host provider.
- [`examples/clock`](examples/clock) intercepts WASI clock calls with middleware.
- [`examples/files`](examples/files) gives a guest one directory and keeps it out of another.
- [`examples/http`](examples/http) shows middleware an outgoing WASI HTTP request before it is sent.
- [`examples/translate`](examples/translate) routes calls from one component to either of two
  component providers.
- [`examples/audit`](examples/audit) combines host resources, byte streams, and per-call data.
- [`examples/reload`](examples/reload) replaces a component while an earlier call is still running.
- [`examples/streams`](examples/streams) redacts and filters streams in middleware.
- [`examples/assistant`](examples/assistant) assembles a chat model, notes, and web access from
  three components.

Run all checks with:

```sh
nix develop -c pre-commit run --all-files --hook-stage pre-push
```

On NixOS, use `nix develop .#nixos` instead, which supplies browsers that NixOS can run.
