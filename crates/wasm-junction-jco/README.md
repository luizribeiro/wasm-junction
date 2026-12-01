# wasm-junction-jco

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

Dropping a call stops it at once. The imports its guest waits on are dropped, their middleware at
whatever `.await` it reached, and the promises the guest waits on reject, so the guest stops there.
A host stream the guest was reading ends instead, because jco does not hand a failed read to the
guest; anything the guest tries after that is refused. Its streams are aborted rather than ended,
and the resource handles its guest owned are dropped at the providers that issued them. A failed
import rejects the same way, so a guest never carries on with a made-up result. One difference from
Wasmtime remains: jco tells the host nothing when a guest cancels one of its own pending imports,
so that import keeps running, middleware included, until its call ends, and can still reach its
provider in that time: for example when a consent prompt is answered after the guest gave up on the
import, but before its call returned.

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

The limit counts operations, not instances. Calls made inside a call, between linked components or
through a host provider continuing the call, share its slot, yet each of those instances still
uses browser memory. The default assumes an operation uses a handful of instances; one that fans
out past the browser's memory fails with the same `Unavailable` kind, saying the browser ran out
of WebAssembly memory. The memory of finished calls stays reserved until garbage collection frees
it, so a call that runs out of memory while instantiating retries up to ten times, pausing up to about
0.5 s in total; that is the only time a call waits. A stack overflow
in a start function is also reported as a `RangeError` and goes through the same retries. A
dropped call keeps its slot until its guest stops, which happens promptly: dropping the call
rejects the imports its guest waits on.

On Chromium, sustained bursts of calls can get this transient out-of-memory `Unavailable` even under
the limit, because the browser frees the memory of finished calls late. Retry such a call, or lower
your own fan-out.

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
- [Project README](https://github.com/luizribeiro/wasm-junction#readme)
- [Examples](https://github.com/luizribeiro/wasm-junction/tree/v0.1.0/examples)
