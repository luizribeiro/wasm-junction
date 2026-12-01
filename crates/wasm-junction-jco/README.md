# wasm-junction-jco

Early in development; the API is not yet stable.

The browser engine of [wasm-junction](https://crates.io/crates/wasm-junction). Most applications
depend on `wasm-junction`, which uses this engine on `wasm32-unknown-unknown` without any setup and
re-exports it as `wasm_junction::jco::JcoEngine` for changing its settings. Depend on this crate
directly only for engine-level tests.

This crate runs WebAssembly components in browsers. It transpiles component bytes with jco at
load time, connects each explicitly linked import to wasm-junction's dispatcher, and creates a
fresh instance for each exported call. Missing and conflicting links are rejected before
transpilation. The browser engine does not supply WASI, so components with WASI provider links are
also rejected at load time.

The engine requires JavaScript Promise Integration (JSPI), available in current Chromium and
Firefox and in Safari 27 or newer. Generated modules are imported through Blob URLs, so a strict
Content Security Policy must allow `script-src blob:`. Transpiling happens on the application's
thread and can pause it for a few milliseconds during a load or reload.

Each call creates a WebAssembly instance, and a browser page can hold only so many WebAssembly
memories at once. The engine therefore runs at most 32 calls at once by default. A call over the
limit has already passed through middleware, but it fails immediately, before the guest runs,
with an `Unavailable` error such as:

```text
browser engine at its limit of 32 calls in flight; refused a call to
`example:notes/summarizer@0.1.0.summarize` of component `summarizer`; retry once calls finish
or raise the limit with `JcoEngine::max_calls_in_flight`
```

The engine never queues a refused call: retry it once other calls finish, or raise the limit when
the components are small, by passing a configured engine to the application. Use one engine per
page, since the browser's cap is per page.

```rust
use std::num::NonZeroUsize;

use wasm_junction::{App, jco::JcoEngine};

let app = App::builder()
    .engine(JcoEngine::new().max_calls_in_flight(NonZeroUsize::new(64).unwrap()))
    .build()?;
```

The [documentation](https://docs.rs/wasm-junction-jco/latest/wasm_junction_jco/) covers what
the limit counts, when a call retries, what dropping a call does, and the rest of the engine's
behaviour.

The default comes from the lowest of these caps, measured on 2026-11-13 by counting live
WebAssembly memories until the browser refused one. The WebKit row is the engine build Playwright
ships, not a Safari release, and the test stops counting at 4,096:

| Browser                        | Live memories |
| ------------------------------ | ------------- |
| Chromium 153                   | 123 to 124    |
| Firefox 155                    | 998           |
| Playwright's WebKit build 26.6 | 4,096 or more |

To measure a browser again, in a clone of the repository (on NixOS, use `nix develop .#nixos`):

```sh
nix develop -c scripts/browser-test chromium -- -p wasm-junction-jco \
  --test browser -- --include-ignored live_webassembly_memory_cap
```

Browser tests run in dedicated Workers on Chromium, Firefox, and WebKit. In a clone of the
repository:

```sh
nix develop -c scripts/browser-test all -- --workspace-tests
```

## Links

- [Documentation](https://docs.rs/wasm-junction-jco)
- [Project README](https://github.com/luizribeiro/wasm-junction/blob/v0.1.0/README.md)
- [Examples](https://github.com/luizribeiro/wasm-junction/tree/v0.1.0/examples)
