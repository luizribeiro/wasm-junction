//! The browser engine of [wasm-junction], which runs components with
//! [jco](https://github.com/bytecodealliance/jco)-generated JavaScript.
//!
//! Most applications depend on [wasm-junction] instead, which uses this engine on
//! `wasm32-unknown-unknown` without any setup. To change its settings, such as
//! [`JcoEngine::max_calls_in_flight`], use the facade's re-export, `wasm_junction::jco::JcoEngine`,
//! and pass the engine to `AppBuilder::engine`. Depend on this crate directly only for
//! engine-level tests. The [README] lists the browsers it supports and what it needs from a page.
//!
//! [wasm-junction]: https://docs.rs/wasm-junction
//! [README]: https://github.com/luizribeiro/wasm-junction/tree/v0.1.0/crates/wasm-junction-jco
//!
//! Each guest import dispatches through the link table supplied for that loaded component, so no
//! matching export or host provider is wired implicitly. Built-in WASI provider links are
//! unsupported in the browser engine.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

#[cfg(target_family = "wasm")]
use std::num::NonZeroUsize;

use js_component_bindgen::{AsyncMode, InstantiationMode, TranspileOpts, transpile};
use wasm_junction_core::EngineError;

#[cfg(target_family = "wasm")]
const DEFAULT_MAX_CALLS_IN_FLIGHT: NonZeroUsize = NonZeroUsize::MIN.saturating_add(31);

macro_rules! max_calls_in_flight_doc {
    () => {
        r"Sets how many calls this engine runs at once; the default is 32.

Each call creates a WebAssembly instance, and a browser page can reserve only so many WebAssembly
memories at once. A call that would exceed the limit fails immediately with
[`CallErrorKind::Unavailable`](wasm_junction_core::CallErrorKind::Unavailable), naming the
component, the function and the limit. It has already passed through middleware, but it never
reaches the guest or its imports, and it never waits: waiting is the application's choice, at its
own entry points. Retry once calls finish, or raise the limit when the components are small: set
it on the facade's `wasm_junction::jco::JcoEngine` and pass the engine to `AppBuilder::engine`.

There is one exception to never waiting: a call that already holds its slot and finds the browser
out of WebAssembly memory retries, at most ten times with pauses of at most about 0.3 s in total,
within 500 ms, because the memory of finished calls stays reserved until garbage collection frees
it. It waits only for the browser, never for another call, so it cannot deadlock. A stack overflow
in a start function is also reported by browsers as a `RangeError`, so it goes through the same
retries before failing as `Unavailable`. The default relies on these retries, and on operations
using few instances.

On Chromium, sustained bursts of calls can get this transient out-of-memory `Unavailable` even
under the limit, because the browser frees the memory of finished calls late. Retry such a call, or
lower your own fan-out.

The default sits well below the lowest per-page cap measured across browsers (see the crate
README for the numbers and the command that measures them).

The limit counts operations, not instances. One operation never refuses itself: a call made inside
a call, whether a guest calling another component through a link or a host provider continuing the
call that reached it, runs under the slot of the outermost call, yet every such nested instance
still uses browser memory. The default assumes an operation uses a handful of instances; one that
fans out past the browser's memory fails with the same `Unavailable` kind, reporting that the
browser ran out of WebAssembly memory. Host code that starts a fresh call through the application
takes a slot of its own. A `CallContext` kept and used to continue a call after that call ended, or
from another task, runs without a slot.

The limit belongs to the engine value it is set on. Set it before passing the engine to
`AppBuilder::engine`, and use one engine per page, since the browser's cap is per page: setting it on a
clone gives that clone a limit and a count of its own.

A slot is released exactly once, when the guest's side of its call settles: with a result or with
an error. Dropping a call future drops its pending imports and rejects the promises its guest waits
on, so the guest stops at those imports and the slot returns once the browser has resumed it with
the rejection, shortly after the drop. Until then a dropped call keeps its slot. A stream the call
returns does not keep the slot: guest streams end with their call, and a host stream passed back
through the guest holds no instance.

```
use std::num::NonZeroUsize;

use wasm_junction_jco::JcoEngine;

let engine = JcoEngine::new().max_calls_in_flight(NonZeroUsize::new(16).unwrap());
```"
    };
}

const STREAM_LOWERER: &str = "function _lowerFlatStream(meta) {";
const STREAM_SYMBOLS: &str = "const symbolAsyncIterator = Symbol.asyncIterator;";
const STREAM_CONSTRUCTOR: &str = "this[symbolRscRep] = args.globalRep;";
const STREAM_READ_RETURN: &str =
    "return readFn;\n    }\n    \n    function _lowerFlatStream(meta) {";
const VALUE_STREAM_READ_RETURN: &str =
    "return readFn;\n  }\n  \n  function _lowerFlatStream(meta) {";
const STREAM_INJECT: &str = "const { readFn, hostWriteEnd, readEnd } = genArgs;\n      if (!readEnd) { throw new TypeError('missing read end'); }";
const VALUE_STREAM_INJECT: &str = "const { readFn, hostWriteEnd, readEnd } = genArgs;\n    if (!readEnd) { throw new TypeError('missing read end'); }";
const STREAM_LIFT: &str = "const rep = STREAMS.insert(stream);\n      stream.setRep(rep);";
const VALUE_STREAM_LIFT: &str = "const rep = STREAMS.insert(stream);\n    stream.setRep(rep);";

mod types;
#[cfg(target_family = "wasm")]
mod values;

#[derive(Debug)]
struct TranspiledComponent {
    source: String,
    modules: Vec<(String, Vec<u8>)>,
    signatures: types::Signatures,
}

fn transpile_component(bytes: &[u8]) -> Result<TranspiledComponent, EngineError> {
    let signatures = types::Signatures::from_component(bytes).map_err(|error| {
        EngineError::new(format!(
            "could not transpile WebAssembly component: {error}"
        ))
    })?;
    let output = transpile(
        bytes,
        TranspileOpts {
            name: "component".to_owned(),
            no_typescript: true,
            instantiation_mode: Some(InstantiationMode::Async),
            nodejs_compat_disabled: true,
            async_mode: Some(AsyncMode::JavaScriptPromiseIntegration {
                imports: vec!["*".to_owned()],
                exports: vec!["*".to_owned()],
            }),
            ..TranspileOpts::default()
        },
    )
    .map_err(|error| {
        EngineError::new(format!(
            "could not transpile WebAssembly component: {error:#}"
        ))
    })?;

    let mut source = None;
    let mut modules = Vec::new();
    for (name, bytes) in output.files {
        let extension = std::path::Path::new(&name).extension();
        if extension.is_some_and(|extension| extension.eq_ignore_ascii_case("js")) {
            let generated_source = String::from_utf8(bytes).map_err(|error| {
                EngineError::new(format!("jco generated invalid UTF-8 JavaScript: {error}"))
            })?;
            let generated_source = repair_char_lowering(&generated_source)?;
            let generated_source = preserve_stream_identity(&generated_source)?;
            source = Some(rethrow_failed_imports(&generated_source)?);
        } else if extension.is_some_and(|extension| extension.eq_ignore_ascii_case("wasm")) {
            modules.push((name, bytes));
        }
    }
    source
        .map(|source| TranspiledComponent {
            source,
            modules,
            signatures,
        })
        .ok_or_else(|| EngineError::new("jco did not generate a JavaScript module"))
}

fn preserve_stream_identity(source: &str) -> Result<String, EngineError> {
    if !source.contains(STREAM_LOWERER) {
        return Ok(source.to_owned());
    }
    let required = [
        (STREAM_SYMBOLS, "async iterator symbols"),
        (STREAM_CONSTRUCTOR, "stream constructor"),
    ];
    if let Some((_, name)) = required
        .into_iter()
        .find(|(pattern, _)| !source.contains(pattern))
    {
        return Err(EngineError::new(format!(
            "jco generated an unrecognized stream implementation: missing {name}"
        )));
    }
    if !source.contains(STREAM_READ_RETURN) && !source.contains(VALUE_STREAM_READ_RETURN) {
        return Err(EngineError::new(
            "jco generated an unrecognized stream implementation: missing stream read lowering",
        ));
    }
    if !source.contains(STREAM_INJECT) && !source.contains(VALUE_STREAM_INJECT) {
        return Err(EngineError::new(
            "jco generated an unrecognized stream implementation: missing stream injection",
        ));
    }
    if !source.contains(STREAM_LIFT) && !source.contains(VALUE_STREAM_LIFT) {
        return Err(EngineError::new(
            "jco generated an unrecognized stream implementation: missing stream lifting",
        ));
    }
    let source = source.replacen(
        STREAM_SYMBOLS,
        &format!(
            "{STREAM_SYMBOLS}\n  const wasmJunctionStreamId = Symbol.for('wasm-junction:stream-id');\n  const wasmJunctionStreamOrigins = new Map();"
        ),
        1,
    );
    let source = source.replace(
        STREAM_CONSTRUCTOR,
        &format!(
            "{STREAM_CONSTRUCTOR}\n      const wasmJunctionOrigin = wasmJunctionStreamOrigins.get(args.globalRep);\n      if (wasmJunctionOrigin !== undefined) this[wasmJunctionStreamId] = wasmJunctionOrigin;"
        ),
    );
    let source = source
        .replace(
            STREAM_READ_RETURN,
            "readFn.wasmJunctionOrigin = stream[wasmJunctionStreamId];\n      return readFn;\n    }\n    \n    function _lowerFlatStream(meta) {",
        )
        .replace(
            VALUE_STREAM_READ_RETURN,
            "readFn.wasmJunctionOrigin = stream[wasmJunctionStreamId];\n    return readFn;\n  }\n  \n  function _lowerFlatStream(meta) {",
        );
    let source = source
        .replace(
            STREAM_INJECT,
            "const { readFn, hostWriteEnd, readEnd } = genArgs;\n      if (!readEnd) { throw new TypeError('missing read end'); }\n      if (readFn.wasmJunctionOrigin !== undefined) {\n        wasmJunctionStreamOrigins.set(readEnd.globalStreamMapRep(), readFn.wasmJunctionOrigin);\n      }",
        )
        .replace(
            VALUE_STREAM_INJECT,
            "const { readFn, hostWriteEnd, readEnd } = genArgs;\n    if (!readEnd) { throw new TypeError('missing read end'); }\n    if (readFn.wasmJunctionOrigin !== undefined) {\n      wasmJunctionStreamOrigins.set(readEnd.globalStreamMapRep(), readFn.wasmJunctionOrigin);\n    }",
        );
    Ok(source
        .replace(
            STREAM_LIFT,
            "const rep = STREAMS.insert(stream);\n      const wasmJunctionLiftedEnd = getStreamEnd({ tableIdx: streamTableIdx, streamEndWaitableIdx });\n      const wasmJunctionOrigin = wasmJunctionStreamOrigins.get(wasmJunctionLiftedEnd?.globalStreamMapRep());\n      if (wasmJunctionOrigin !== undefined) wasmJunctionStreamOrigins.set(rep, wasmJunctionOrigin);\n      stream.setRep(rep);",
        )
        .replace(
            VALUE_STREAM_LIFT,
            "const rep = STREAMS.insert(stream);\n    const wasmJunctionLiftedEnd = getStreamEnd({ tableIdx: streamTableIdx, streamEndWaitableIdx });\n    const wasmJunctionOrigin = wasmJunctionStreamOrigins.get(wasmJunctionLiftedEnd?.globalStreamMapRep());\n    if (wasmJunctionOrigin !== undefined) wasmJunctionStreamOrigins.set(rep, wasmJunctionOrigin);\n    stream.setRep(rep);",
        ))
}

/// Makes a failed host import throw at the guest's call site.
///
/// jco settles a failed import that returns no `result` by cancelling the import's task, and the
/// promise it hands the guest never settles, so the guest would stay suspended forever. Throwing
/// instead traps the guest at that import.
fn rethrow_failed_imports(source: &str) -> Result<String, EngineError> {
    const FAILURE: &str = "[Instruction::CallInterface] error during async call";
    const CANCEL: &str = "task.reject(err);";
    const SETTLE: &str = "return task.completionPromise();";
    const MAX_HANDLER_LENGTH: usize = 512;
    let unrecognized =
        || EngineError::new("jco generated an unrecognized host import failure handler");
    let mut output = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(start) = rest.find(FAILURE) {
        let handler = start + FAILURE.len();
        let settle = rest[handler..]
            .find(SETTLE)
            .filter(|&settle| {
                settle < MAX_HANDLER_LENGTH && rest[handler..handler + settle].contains(CANCEL)
            })
            .ok_or_else(unrecognized)?;
        output.push_str(&rest[..handler + settle]);
        output.push_str("throw err;");
        rest = &rest[handler + settle + SETTLE.len()..];
    }
    output.push_str(rest);
    Ok(output)
}

fn repair_char_lowering(source: &str) -> Result<String, EngineError> {
    const INTRINSIC: &str = "_lowerFlatChar";
    const BROKEN_LOWERING: &str =
        "new DataView(ctx.memory.buffer).setUint32(ctx.storagePtr, i32ToChar(ctx.vals[0]), true);";
    if !source.contains(INTRINSIC) {
        return Ok(source.to_owned());
    }
    if !source.contains(BROKEN_LOWERING) {
        return Err(EngineError::new(
            "jco generated an unrecognized `_lowerFlatChar` implementation",
        ));
    }
    // js-component-bindgen 2.13's lowering path calls the lifting helper `i32ToChar` on a string.
    Ok(source.replace(
        BROKEN_LOWERING,
        "const value = ctx.vals[0];\n\
         if (typeof value !== 'string' || [...value].length !== 1) {\n\
           throw new TypeError('invalid WIT char');\n\
         }\n\
         const codePoint = value.codePointAt(0);\n\
         if (codePoint >= 0xD800 && codePoint <= 0xDFFF) {\n\
           throw new TypeError('invalid WIT char');\n\
         }\n\
         new DataView(ctx.memory.buffer).setUint32(ctx.storagePtr, codePoint, true);",
    ))
}

#[cfg(target_family = "wasm")]
mod browser;
#[cfg(not(target_family = "wasm"))]
mod native;

#[cfg(target_family = "wasm")]
pub use browser::JcoEngine;
#[cfg(not(target_family = "wasm"))]
pub use native::JcoEngine;

/// Internal contracts used by the engine and its conformance tests.
///
/// This module is not part of the public API and may change in any release.
#[doc(hidden)]
pub mod __engine {
    #[cfg(target_family = "wasm")]
    use crate::JcoEngine;

    /// Returns the number of component instances created by an engine under test.
    #[cfg(target_family = "wasm")]
    #[must_use]
    pub fn instantiations(engine: &JcoEngine) -> u64 {
        engine.instantiations()
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;

    #[test]
    fn transpiles_every_conformance_component_for_browsers() {
        let components = [
            (
                "value-streams",
                wasm_junction_conformance::value_stream_component(),
            ),
            (
                "named-value-streams",
                wasm_junction_conformance::named_value_stream_component(),
            ),
            (
                "resource-stream",
                wasm_junction_conformance::resource_stream_component(),
            ),
            ("notes", wasm_junction_conformance::component()),
            (
                "translator",
                wasm_junction_conformance::translator_component(),
            ),
            ("writer", wasm_junction_conformance::writer_component()),
            ("cycle-a", wasm_junction_conformance::cycle_a_component()),
            ("cycle-b", wasm_junction_conformance::cycle_b_component()),
            ("resources", wasm_junction_conformance::resource_component()),
            (
                "resource-forger",
                wasm_junction_conformance::resource_forger_component(),
            ),
            ("streams", wasm_junction_conformance::stream_component()),
            (
                "reload-v1",
                wasm_junction_conformance::reload_v1_component(),
            ),
            (
                "reload-v2",
                wasm_junction_conformance::reload_v2_component(),
            ),
            (
                "reload-breaking",
                wasm_junction_conformance::reload_breaking_component(),
            ),
            (
                "reload-writer",
                wasm_junction_conformance::reload_writer_component(),
            ),
        ];
        for (name, bytes) in components {
            let output = transpile_component(bytes)
                .unwrap_or_else(|error| panic!("could not transpile {name}: {error}"));
            assert!(!output.modules.is_empty());
            assert!(!output.source.lines().any(is_static_import));
            assert!(!output.source.contains("node:"));
        }
        let source = transpile_component(wasm_junction_conformance::component())
            .unwrap()
            .source;
        assert!(source.contains("WebAssembly.Suspending"));
        assert!(source.contains("WebAssembly.promising"));
        assert!(rethrows_every_failed_import(&source));
        assert!(source.contains("invalid WIT char"));
        assert!(source.contains("codePoint >= 0xD800 && codePoint <= 0xDFFF"));
        assert!(!source.contains("i32ToChar(ctx.vals[0])"));
        let streams = transpile_component(wasm_junction_conformance::stream_component())
            .unwrap()
            .source;
        assert!(streams.contains("wasmJunctionStreamOrigins"));
        assert!(streams.contains("wasm-junction:stream-id"));
        assert!(streams.matches("readFn.wasmJunctionOrigin").count() > 2);
        assert!(streams.contains("wasmJunctionLiftedEnd"));
        let value_streams =
            transpile_component(wasm_junction_conformance::value_stream_component())
                .unwrap()
                .source;
        assert!(value_streams.contains("wasmJunctionStreamOrigins"));
        assert!(value_streams.contains("wasm-junction:stream-id"));
        assert!(value_streams.matches("readFn.wasmJunctionOrigin").count() > 2);
        assert!(value_streams.contains("wasmJunctionLiftedEnd"));
        let output = transpile_component(wasm_junction_conformance::component()).unwrap();
        let signature = output
            .signatures
            .export(wasm_junction_conformance::SUMMARIZER, "echo")
            .unwrap();
        assert!(!signature.params.is_empty());
        assert!(signature.result.is_some());
        let shared = output
            .signatures
            .export_signature(wasm_junction_conformance::SUMMARIZER, "echo")
            .unwrap();
        assert_eq!(shared.params()[0].0.as_ref(), "value");
        assert!(matches!(
            shared.params()[0].1,
            wasm_junction_core::ValType::Record(_)
        ));
        assert_eq!(types::ValueType::String.name(), "string");
    }

    #[test]
    fn refuses_non_component_bytes_with_context() {
        let error = transpile_component(b"not a component").unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("could not transpile WebAssembly component:")
        );
    }

    #[test]
    fn refuses_an_unrecognized_char_lowerer() {
        let error = repair_char_lowering("function _lowerFlatChar() { return 0; }").unwrap_err();
        assert_eq!(
            error.to_string(),
            "jco generated an unrecognized `_lowerFlatChar` implementation"
        );
    }

    #[test]
    fn leaves_source_without_a_char_lowerer_untouched() {
        let source = "export const answer = 42;";
        assert_eq!(repair_char_lowering(source).unwrap(), source);
    }

    #[test]
    fn refuses_stream_source_missing_each_required_pattern() {
        let required = [
            (STREAM_SYMBOLS, "async iterator symbols"),
            (STREAM_CONSTRUCTOR, "stream constructor"),
            (STREAM_READ_RETURN, "stream read lowering"),
            (STREAM_INJECT, "stream injection"),
            (STREAM_LIFT, "stream lifting"),
        ];
        let source = format!(
            "{STREAM_LOWERER}\n{STREAM_SYMBOLS}\n{STREAM_CONSTRUCTOR}\n{STREAM_READ_RETURN}\n{STREAM_INJECT}\n{STREAM_LIFT}"
        );
        for (pattern, name) in required {
            let error = preserve_stream_identity(&source.replacen(pattern, "", 1)).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("jco generated an unrecognized stream implementation: missing {name}")
            );
        }
    }

    #[test]
    fn leaves_source_without_streams_untouched() {
        let source = "export const answer = 42;";
        assert_eq!(preserve_stream_identity(source).unwrap(), source);
    }

    const FAILED_IMPORT: &str = "} catch (err) {\n\
        _debugLog('[Instruction::CallInterface] error during async call', {\n\
        taskID: task.id(),\n\
        err,\n\
        });\n\
        task.reject(err);\n\
        task.exit();\n\
        return task.completionPromise();\n\
        }";

    #[test]
    fn a_failed_host_import_throws_at_its_call_site() {
        let source = format!("{FAILED_IMPORT}\n{FAILED_IMPORT}\nreturn task.completionPromise();");

        let source = rethrow_failed_imports(&source).unwrap();

        assert_eq!(source.matches("task.exit();\nthrow err;").count(), 2);
        assert!(source.ends_with("\nreturn task.completionPromise();"));
    }

    #[test]
    fn a_failed_host_import_is_patched_whatever_logs_its_failure() {
        let source = FAILED_IMPORT.replace("_debugLog(", "debugTrace(");

        let source = rethrow_failed_imports(&source).unwrap();

        assert!(source.contains("task.exit();\nthrow err;"));
    }

    /// The failure handler that `js-component-bindgen` generates today for a host import returning
    /// no `result`; this test fails when the dependency changes it, so the patch is checked again.
    #[test]
    fn todays_generated_host_import_failure_handler_is_patched() {
        const HANDLER: &str = "\
      _debugLog('[Instruction::CallInterface] error during async call', {
        taskID: task.id(),
        subtaskID: task.getParentSubtask()?.id(),
        err,
      });
      getOrCreateAsyncState(0).markTrapped(err);
      task.setErrored(err);
      task.reject(err);
      task.exit();
      return task.completionPromise();";
        let source = transpile_component(wasm_junction_conformance::component())
            .unwrap()
            .source;

        assert!(
            source.contains(&HANDLER.replace("return task.completionPromise();", "throw err;"))
        );
    }

    #[test]
    fn refuses_an_unrecognized_host_import_failure_handler() {
        let source = FAILED_IMPORT.replace("task.reject(err);", "");

        let error = rethrow_failed_imports(&source).unwrap_err();

        assert_eq!(
            error.to_string(),
            "jco generated an unrecognized host import failure handler"
        );
    }

    #[test]
    fn leaves_source_without_host_import_failures_untouched() {
        let source = "export function instantiate() { return task.completionPromise(); }";
        assert_eq!(rethrow_failed_imports(source).unwrap(), source);
    }

    fn rethrows_every_failed_import(source: &str) -> bool {
        let handlers = source
            .split("[Instruction::CallInterface] error during async call")
            .skip(1)
            .collect::<Vec<_>>();
        !handlers.is_empty()
            && handlers.iter().all(|handler| {
                let end = handler.find("\n    }").unwrap_or(handler.len());
                handler[..end].contains("throw err;")
                    && !handler[..end].contains("completionPromise")
            })
    }

    fn is_static_import(line: &str) -> bool {
        let line = line.trim_start();
        line.starts_with("import ") || line.starts_with("import{")
    }
}
