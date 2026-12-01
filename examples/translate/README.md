# Translate

This example routes a writer component's `translator` import to other WebAssembly components.
The translators are deterministic fakes: each has a tiny built-in dictionary and marks its output,
so no network service or credentials are needed.

Run it from the repository root:

```sh
nix develop -c cargo run -p wasm-junction-example-translate
```

The output is deterministic:

```text
call host → writer example:translate/writer@0.1.0.write(text="hello", target-language="pt")
call writer → deepl example:translate/translator@0.1.0.translate(text="hello", target-language="pt")
return writer → deepl example:translate/translator@0.1.0.translate(ok("[DeepL] olá"))
return host → writer example:translate/writer@0.1.0.write(ok("Draft: [DeepL] olá"))
linked to deepl: Draft: [DeepL] olá
call host → writer example:translate/writer@0.1.0.write(text="hello", target-language="pt")
call writer → google example:translate/translator@0.1.0.translate(text="hello", target-language="pt")
return writer → google example:translate/translator@0.1.0.translate(ok("[Google] oi"))
return host → writer example:translate/writer@0.1.0.write(ok("Draft: [Google] oi"))
linked to google: Draft: [Google] oi
```

## In the browser

Run the browser test, which runs the example inside a Web Worker, in Chromium, Firefox, and
WebKit. The first run downloads each browser.

```sh
nix develop -c scripts/browser-test all -- -p wasm-junction-example-translate --lib
```

The native entry point and the browser test call the same `run` function. In a browser, loading
each embedded component also transpiles it to JavaScript on the Worker's thread.

The executable demonstrates explicit wiring, and that each call goes to whichever component the
import is linked to at the time of the call, so relinking takes effect without reloading:

1. It loads `deepl`, then loads a `writer` with its translator import explicitly linked to the
   loaded DeepL component.
2. The first draft is served by `deepl` and printed as `linked to deepl: Draft: [DeepL] olá`.
3. It loads `google` on its own; nothing is wired to it just because its exports match the
   writer's import.
4. It relinks the loaded writer to `google`, and without reloading the writer prints
   `linked to google: Draft: [Google] oi` for the next draft.

Tracing middleware prints each caller and callee. A single draft visibly crosses both component
boundaries: `host → writer`, followed by `writer → deepl` or `writer → google`.

The files are intentionally self-contained:

- `wit/translate.wit` defines the imported translator interface, the writer interface, and both
  component worlds.
- `guest/` is an isolated Rust workspace containing the writer, fake DeepL, and fake Google
  components.
- `build.rs` builds all three guests for `wasm32-unknown-unknown` and componentizes them without
  WASI.
- `src/bindings.rs` generates typed host bindings from the WIT package.
- `src/trace.rs` contains the example's tracing middleware.
- `src/lib.rs` loads, explicitly links, relinks, and calls the components.
- `src/main.rs` uses Tokio to run that target-neutral workflow and print its output.
- `tests/` runs the executable and checks its complete output.

The fake dictionary recognizes `hello` translated to Portuguese. Other inputs return an ordinary
WIT `result` error from the selected translator.
