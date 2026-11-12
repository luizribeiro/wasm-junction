# wasm-junction-jco

This crate runs WebAssembly components in browsers. It transpiles component bytes with jco at
load time, connects each explicitly linked import to wasm-junction's dispatcher, and creates a
fresh instance for each exported call. Missing and conflicting links are rejected before
transpilation. The browser engine does not supply WASI, so components with WASI provider links are
also rejected at load time.

The engine requires JavaScript Promise Integration (JSPI), available in current Chromium and
Firefox and in Safari 27 or newer. Generated modules are imported through Blob URLs, so a strict
Content Security Policy must allow `script-src blob:`. Transpiling happens on the application's
thread and can pause it for a few milliseconds during a load or reload.

The lifecycle stress suite uses four concurrent callers over 20 rounds. Higher fan-out creates
one WebAssembly instance per in-flight call and can exceed Chromium's WebAssembly memory budget
before garbage collection runs; sequential calls and completed generations are reclaimed.

Browser tests run in dedicated Workers on Chromium, Firefox, and WebKit. From the repository root:

```sh
nix develop -c scripts/browser-test all -- --workspace-tests
```
