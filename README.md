# wasm-junction

`wasm-junction` is an ergonomic Rust framework for building applications from WebAssembly
components. It runs natively with Wasmtime and in Chromium, Firefox, and Safari 27 or newer with
JSPI. The default engine is selected automatically: jco on `wasm32-unknown-unknown`, and Wasmtime
on native targets. The project is early in development and its API is not yet stable.

Nothing is linked to a component by default. Host providers and other loaded components are
linked explicitly on `app.load(...)` with `.link(...)` and `.link_component(...)`. Awaiting the
load returns a `Loaded` handle used for calls, relinking, reloads, and explicit unloads; dropping
the handle does not unload the component. Middleware observes every call across every link.

## Examples

- [`examples/assistant`](examples/assistant) assembles a chat model, notes, and web access from
  three components.
- [`examples/greeter`](examples/greeter) calls a component that reads users from a host provider.
- [`examples/clock`](examples/clock) intercepts WASI clock calls with middleware.
- [`examples/translate`](examples/translate) routes calls from one component to either of two
  component providers.
- [`examples/audit`](examples/audit) combines host resources, byte streams, and per-call data.
- [`examples/reload`](examples/reload) replaces a component while an earlier call is still running.
- [`examples/streams`](examples/streams) redacts and filters streams in middleware.

Run all checks with:

```sh
nix develop -c pre-commit run --all-files --hook-stage pre-push
```

On NixOS, use `nix develop .#nixos` instead, which supplies browsers that NixOS can run.
