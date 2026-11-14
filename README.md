# wasm-junction

`wasm-junction` is an ergonomic Rust framework for building applications from WebAssembly
components. It runs natively with Wasmtime and in Chromium, Firefox, and Safari 27 or newer with
JSPI. The default engine is selected automatically: jco on `wasm32-unknown-unknown`, and Wasmtime
on native targets. The project is early in development and its API is not yet stable.

Nothing is linked to a component by default. Host providers and other loaded components are
linked explicitly on `app.load(...)` with `.link(...)` and `.link_component(...)`. Awaiting the
load returns a `Loaded` handle used for calls, relinking, reloads, and explicit unloads; dropping
the handle does not unload the component. Middleware observes every call across every link.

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

[`bindgen!`](https://docs.rs/wasm-junction/latest/wasm_junction/macro.bindgen.html) generates a
typed provider for `users` and a typed handle for `greeter`. The host implements the provider,
links it to the component's import, and calls the export:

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
pass `path: "wit"`. The [greeter example](examples/greeter) builds the same application with its
guest and a tracing middleware, ready to run.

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
