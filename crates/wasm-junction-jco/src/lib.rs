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
//! A component's imports reach only the links you attach when you load it. WASI links are refused:
//! the browser engine does not supply WASI yet
//! ([#20](https://github.com/luizribeiro/wasm-junction/issues/20)).
//!
//! # Dropping a call
//!
//! Dropping a call stops it at once. The imports its guest waits on are dropped, their middleware
//! at whatever `.await` it reached, and the promises the guest waits on reject, so the guest stops
//! there. A host stream the guest was reading ends instead, because jco does not hand a failed read
//! to the guest; anything the guest tries after that is refused. Its streams are aborted rather
//! than ended, and the resource handles its guest owned are dropped at the providers that issued
//! them. A failed import rejects the same way, so a guest never carries on with a made-up result.
//!
//! One difference from Wasmtime remains: jco tells the host nothing when a guest cancels one of its
//! own pending imports, so that import keeps running, middleware included, until its call ends, and
//! can still reach its provider in that time: for example when a consent prompt is answered after
//! the guest gave up on the import, but before its call returned.
//!
//! # Call limit
//!
//! Each call creates a WebAssembly instance, and a browser page can reserve only so many
//! WebAssembly memories at once, so [`JcoEngine`] runs at most
//! [`max_calls_in_flight`](JcoEngine::max_calls_in_flight) calls at once. A call that would exceed
//! the limit fails immediately with
//! [`CallErrorKind::Unavailable`](wasm_junction_core::CallErrorKind::Unavailable), naming the
//! component, the function and the limit. It has already passed through middleware, but it never
//! reaches the guest or its imports, and it never waits: waiting is the application's choice, at
//! its own entry points. Use one engine per page, since the browser's cap is per page. The default
//! sits well below the lowest per-page cap measured across browsers (see the [README] for the
//! numbers and the command that measures them).
//!
//! The limit counts operations, not instances. One operation never refuses itself: a call made
//! inside a call, whether a guest calling another component through a link or a host provider
//! continuing the call that reached it, runs under the slot of the outermost call, yet every such
//! nested instance still uses browser memory. The default assumes an operation uses a handful of
//! instances; one that fans out past the browser's memory fails with the same `Unavailable` kind,
//! reporting that the browser ran out of WebAssembly memory. Host code that starts a fresh call
//! through the application takes a slot of its own. A `CallContext` kept and used to continue a
//! call after that call ended, or from another task, runs without a slot.
//!
//! There is one exception to never waiting: a call that already holds its slot and finds the
//! browser out of WebAssembly memory retries up to ten times, pausing up to about 0.5 s in total,
//! because the memory of finished calls stays reserved until garbage collection frees it. It waits
//! only for the browser, never for another call, so it cannot deadlock. A stack overflow in a start
//! function is also reported by browsers as a `RangeError`, so it goes through the same retries
//! before failing as `Unavailable`. The default relies on these retries, and on operations using
//! few instances.
//!
//! On Chromium, sustained bursts of calls can get this transient out-of-memory `Unavailable` even
//! under the limit, because the browser frees the memory of finished calls late. Retry such a
//! call, or lower your own fan-out.
//!
//! A slot is released exactly once, when the guest's side of its call settles: with a result or
//! with an error. Dropping a call future drops its pending imports and rejects the promises its
//! guest waits on, so the guest stops at those imports and the slot returns once the browser has
//! resumed it with the rejection, shortly after the drop. Until then a dropped call keeps its slot.
//! A stream the call returns does not keep the slot: guest streams end with their call, and a host
//! stream passed back through the guest holds no instance.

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

A call over the limit fails immediately with
[`CallErrorKind::Unavailable`](wasm_junction_core::CallErrorKind::Unavailable) instead of waiting:
retry it once calls finish, or raise the limit when the components are small. Set it before passing
the engine to `AppBuilder::engine`; setting it on a clone gives that clone a limit and a count of
its own. The [call limit](crate#call-limit) section says what the limit counts and when a call
waits.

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
const STREAM_READ_SETUP: &str = "const drop = readFn.drop;";
const STREAM_INJECT: &str = "const { readFn, hostWriteEnd, readEnd } = genArgs;";
const STREAM_LIFT: &str = "const rep = STREAMS.insert(stream);";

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
            let generated_source = preserve_stream_identity(&generated_source)?;
            source = Some(generated_source);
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
    if !source.contains(STREAM_READ_SETUP) {
        return Err(EngineError::new(
            "jco generated an unrecognized stream implementation: missing stream read lowering",
        ));
    }
    if !source.contains(STREAM_INJECT) {
        return Err(EngineError::new(
            "jco generated an unrecognized stream implementation: missing stream injection",
        ));
    }
    if !source.contains(STREAM_LIFT) {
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
    let source = source.replace(
        STREAM_READ_SETUP,
        "readFn.wasmJunctionOrigin = stream[wasmJunctionStreamId];\n      const drop = readFn.drop;",
    );
    let source = source.replace(
        STREAM_INJECT,
        "const { readFn, hostWriteEnd, readEnd } = genArgs;\n      if (readFn.wasmJunctionOrigin !== undefined) {\n        wasmJunctionStreamOrigins.set(readEnd.globalStreamMapRep(), readFn.wasmJunctionOrigin);\n      }",
    );
    Ok(source.replace(
        STREAM_LIFT,
        "const rep = STREAMS.insert(stream);\n      const wasmJunctionLiftedEnd = getStreamEnd({ tableIdx: streamTableIdx, streamEndWaitableIdx });\n      const wasmJunctionOrigin = wasmJunctionStreamOrigins.get(wasmJunctionLiftedEnd?.globalStreamMapRep());\n      if (wasmJunctionOrigin !== undefined) wasmJunctionStreamOrigins.set(rep, wasmJunctionOrigin);",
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
            ("hook", wasm_junction_conformance::hook_component()),
            (
                "hook-tricks",
                wasm_junction_conformance::hook_tricks_component(),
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
    fn refuses_stream_source_missing_each_required_pattern() {
        let required = [
            (STREAM_SYMBOLS, "async iterator symbols"),
            (STREAM_CONSTRUCTOR, "stream constructor"),
            (STREAM_READ_SETUP, "stream read lowering"),
            (STREAM_INJECT, "stream injection"),
            (STREAM_LIFT, "stream lifting"),
        ];
        let source = format!(
            "{STREAM_LOWERER}\n{STREAM_SYMBOLS}\n{STREAM_CONSTRUCTOR}\n{STREAM_READ_SETUP}\n{STREAM_INJECT}\n{STREAM_LIFT}"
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

    fn is_static_import(line: &str) -> bool {
        let line = line.trim_start();
        line.starts_with("import ") || line.starts_with("import{")
    }
}
