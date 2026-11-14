//! Browser-only engine and JavaScript Promise Integration tests.

#![cfg(target_family = "wasm")]

use std::cell::{Cell, RefCell};
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::Poll;

use js_sys::Uint8Array;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};
use wasm_encoder::{
    CodeSection, Component as EncodedComponent, EntityType, ExportKind, ExportSection, Function,
    FunctionSection, MemorySection, MemoryType, ModuleSection,
};
use wasm_encoder::{ImportSection, Instruction, Module, TypeSection, ValType as WasmValType};
use wasm_junction::__engine::{
    CompiledComponent, Engine, ImportDispatcher, InvocationContext, WASI_HTTP_PROVIDER_NAME,
    WASI_PROVIDER_NAME, import_dispatcher,
};
use wasm_junction::__private::{Handle, Provider, provided, provided_with_signatures};
use wasm_junction::{
    App, BoxFuture, Call, CallContext, CallError, CallErrorKind, Component, EngineError,
    InputStream, InterfaceHandle, LifecycleError, Loaded, Middleware, Next, OutputStream,
    OutputStreamWriter, Resource, Response, Signature, TrapCode, Val, ValType, Vals,
};
use wasm_junction_conformance::{
    ABANDONER, CYCLE_A, CYCLE_B, ConsentGate, DECORATION, DISPATCH_RUNNER, Fixture, FixtureHost,
    ForcedUnloadEnd, LifecycleStressShape, NAMED_VALUE_STREAM_PROBE, NOTES, PoisonHost,
    RESOURCE_CLIENT, RESOURCE_HOST, ReadJournal, ReloadGreeter, ReloadHost, ResourceHost,
    RetainHost, RoutedFixture, RoutedHost, STREAM_HOST, STREAM_PROBE, SUMMARIZER, StreamHost,
    TRANSLATOR, TRAP_PROBE, Trace, VALUE_STREAM_PROBE, ValueStreamHost, WRITER,
    abandoner_component, component, cycle_a_component, cycle_b_component, dispatch_component,
    named_value_stream_component, reload_v1_component, reload_v2_component, reload_v3_component,
    resource_component, resource_stream_component, run_chain_relink_then_unload,
    run_component_link_signature_mismatch, run_consumer_reload_signature_mismatch, run_cycle,
    run_default, run_dropped_call, run_dropped_call_into_a_reloaded_component,
    run_dropped_nested_call, run_dropped_reload, run_dropped_session_holder,
    run_dropped_sessions_in_flight, run_dropped_stream_reader_after_reload,
    run_dropped_stream_transfer, run_failed_relinks, run_failed_reloads, run_forced_break_and_heal,
    run_forced_reload_while_parked_before_instantiation, run_guest_abandoned_import,
    run_host_owned_resource_lending, run_lent_borrow_bound_to_issuer, run_many_parked_async_calls,
    run_many_parked_async_calls_then_unload, run_many_parked_sync_calls,
    run_many_parked_sync_calls_then_unload, run_name_reuse_during_call,
    run_parked_hop_keeps_its_link_across_a_relink, run_parked_hop_to_unloaded_component,
    run_parked_host_call_to_unloaded_component, run_pinned_caller_imports,
    run_pinned_import_signature, run_relink, run_relink_refusal, run_relink_signature_validation,
    run_reload, run_reload_between_imports, run_reload_function_shape_change,
    run_reload_while_parked_before_instantiation, run_rerouted_result_type, run_resource_refusal,
    run_resources, run_rewritten_result, run_routed, run_session_bound_to_issuer,
    run_session_cleanup_after_link_removed, run_session_refusals_drop_at_issuer,
    run_session_refused_after_opening, run_session_signing, run_stored_next_after_outer_drop,
    run_stored_next_after_outer_drop_and_unload, run_stream_across_forced_unload, run_streams,
    run_typed_handles, sample_note, sample_summary, stream_component, translator_component,
    trap_component, value_stream_component, writer_component,
};
use wasm_junction_jco::JcoEngine;
use wit_component::{ComponentEncoder, StringEncoding, dummy_module, embed_component_metadata};
use wit_parser::{ManglingAndAbi, Resolve};

wasm_junction::bindgen!({ path: "../wasm-junction-conformance/dispatch-wit" });

wasm_bindgen_test_configure!(run_in_dedicated_worker);

#[wasm_bindgen_test]
async fn wasi_provider_is_rejected_during_load() {
    let app = App::builder().build().unwrap();
    let error = app
        .load(
            "wasi",
            component_importing(
                "package wasi:cli@0.2.12; interface environment { get-environment: func() -> list<tuple<string, string>>; }",
                "wasi:cli/environment@0.2.12",
            ),
        )
        .link(wasm_junction::wasi::provider())
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::UnsupportedLink { provider } if provider == WASI_PROVIDER_NAME
    ));
}

#[wasm_bindgen_test]
async fn wasi_http_provider_is_rejected_during_load() {
    let app = App::builder().build().unwrap();
    let error = app
        .load(
            "http",
            component_importing(
                "package wasi:http@0.2.12; interface types {}",
                "wasi:http/types@0.2.12",
            ),
        )
        .link(wasm_junction::wasi::http::provider())
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::UnsupportedLink { provider } if provider == WASI_HTTP_PROVIDER_NAME
    ));
}

fn component_importing(dependency: &str, interface: &str) -> Component {
    let mut resolve = Resolve::default();
    resolve.push_str("dependency.wit", dependency).unwrap();
    let fixture = format!("package test:client@1.0.0; world plugin {{ import {interface}; }}");
    let package = resolve.push_str("fixture.wit", &fixture).unwrap();
    let world = resolve.select_world(&[package], Some("plugin")).unwrap();
    let mut module = dummy_module(&resolve, world, ManglingAndAbi::Standard32);
    embed_component_metadata(&mut module, &resolve, world, StringEncoding::UTF8).unwrap();
    let bytes = ComponentEncoder::default()
        .module(&module)
        .unwrap()
        .validate(true)
        .encode()
        .unwrap();
    Component::from_bytes(bytes).unwrap()
}

struct UncalledProvider;

impl Provider for UncalledProvider {
    fn call<'a>(
        &'a self,
        _cx: &'a CallContext,
        _call: Call,
    ) -> BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async { unreachable!() })
    }
}

#[wasm_bindgen_test]
async fn load_rejects_a_mismatched_provider_signature() {
    const INTERFACE: &str = "test:mismatch/notes@1.0.0";
    let component = component_importing(
        "package test:mismatch@1.0.0; interface notes { read: func(name: u32); }",
        INTERFACE,
    );
    let provided = Arc::new(Signature::new(
        INTERFACE,
        "read",
        false,
        [(Arc::from("name"), ValType::String)],
        None,
    ));

    let error = App::builder()
        .build()
        .unwrap()
        .load("mismatch", component)
        .link(provided_with_signatures(
            INTERFACE,
            UncalledProvider,
            [provided],
        ))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::SignatureMismatch {
            ref interface,
            ref function,
            ref parameter,
            ..
        } if interface == INTERFACE && function == "read" && parameter == "name"
    ));
}

#[derive(Clone)]
struct TrackingEngine {
    inner: JcoEngine,
    compiled: Rc<RefCell<Vec<Weak<dyn CompiledComponent>>>>,
}

impl TrackingEngine {
    fn new() -> Self {
        Self {
            inner: JcoEngine::new(),
            compiled: Rc::default(),
        }
    }

    fn compilation(&self, index: usize) -> Weak<dyn CompiledComponent> {
        self.compiled.borrow()[index].clone()
    }
}

impl Engine for TrackingEngine {
    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
        Box::pin(async move {
            let compiled = self.inner.compile(bytes).await?;
            self.compiled.borrow_mut().push(Arc::downgrade(&compiled));
            Ok(compiled)
        })
    }
}
#[wasm_bindgen(inline_js = r#"
export async function jspiSmoke(bytes) {
  if (typeof WebAssembly.Suspending !== 'function' ||
      typeof WebAssembly.promising !== 'function') {
    throw new Error('WebAssembly JSPI is unavailable');
  }
  const module = await WebAssembly.compile(bytes);
  const delayed = () => new Promise(resolve => setTimeout(() => resolve(41), 10));
  const instance = new WebAssembly.Instance(module, {
    host: { delayed: new WebAssembly.Suspending(delayed) },
  });
  return WebAssembly.promising(instance.exports.run)();
}

const instantiateCore = WebAssembly.instantiate;

let instantiationAttempts = 0;

export function failInstantiations(count, error) {
  let remaining = count;
  instantiationAttempts = 0;
  WebAssembly.instantiate = (...args) => {
    instantiationAttempts += 1;
    if (remaining === 0) return instantiateCore(...args);
    remaining -= 1;
    return Promise.reject(error);
  };
}

export function attemptedInstantiations() {
  return instantiationAttempts;
}

export function countLiveMemories(limit) {
  const memories = [];
  try {
    while (memories.length < limit) memories.push(new WebAssembly.Memory({ initial: 1 }));
  } catch {
    // The browser refused one more memory; the count so far is the measurement.
  }
  return memories.length;
}

export function restoreInstantiations() {
  WebAssembly.instantiate = instantiateCore;
}

export function delay(milliseconds) {
  return new Promise(resolve => setTimeout(resolve, milliseconds));
}
"#)]
extern "C" {
    #[wasm_bindgen(catch, js_name = jspiSmoke)]
    async fn jspi_smoke(bytes: Uint8Array) -> Result<JsValue, JsValue>;

    fn delay(milliseconds: u32) -> js_sys::Promise;

    #[wasm_bindgen(js_name = failInstantiations)]
    fn fail_instantiations(count: u32, error: JsValue);

    #[wasm_bindgen(js_name = attemptedInstantiations)]
    fn attempted_instantiations() -> u32;

    #[wasm_bindgen(js_name = restoreInstantiations)]
    fn restore_instantiations();

    #[wasm_bindgen(js_name = countLiveMemories)]
    fn count_live_memories(limit: u32) -> u32;
}

struct FailingInstantiations;

impl FailingInstantiations {
    fn start(count: u32, error: JsValue) -> Self {
        fail_instantiations(count, error);
        Self
    }
}

impl Drop for FailingInstantiations {
    fn drop(&mut self) {
        restore_instantiations();
    }
}

#[wasm_bindgen(module = "/js/benchmark.js")]
extern "C" {
    type Heartbeat;

    #[wasm_bindgen(js_name = benchmarkNow)]
    fn benchmark_now() -> f64;

    #[wasm_bindgen(js_name = benchmarkReport)]
    fn benchmark_report(message: &str);

    #[wasm_bindgen(js_name = benchmarkHeartbeatStart)]
    fn benchmark_heartbeat_start() -> Heartbeat;

    #[wasm_bindgen(js_name = benchmarkHeartbeatFinish)]
    async fn benchmark_heartbeat_finish(heartbeat: &Heartbeat, beats: u32) -> f64;
}

#[wasm_bindgen_test]
async fn suspends_and_resumes_a_core_wasm_call() {
    let result = jspi_smoke(Uint8Array::from(jspi_module().as_slice()))
        .await
        .unwrap();
    assert_eq!(result.as_f64(), Some(42.0));
}

#[wasm_bindgen_test]
async fn awaits_an_import_and_uses_a_fresh_instance() {
    let engine = JcoEngine::new();
    let app = App::builder().engine(engine.clone()).build().unwrap();
    let translator = app
        .load(
            "translator",
            Component::from_bytes(translator_component()).unwrap(),
        )
        .link(provided(DECORATION, DelayedDecoration))
        .await
        .unwrap();
    for text in ["first", "second"] {
        let result = translator
            .call(TRANSLATOR, "translate", vec![Val::from(text)])
            .await
            .unwrap();
        assert_eq!(result, [Val::from(format!("host: {text} #1"))]);
    }
    assert_eq!(wasm_junction_jco::__engine::instantiations(&engine), 2);
}

#[wasm_bindgen_test]
async fn wit_error_provider_refusal_and_guest_trap_remain_distinct() {
    let fixture = Fixture::new(JcoEngine::new()).await.unwrap();
    let refusal = fixture
        .call("summarize", vec![Val::from("private")])
        .await
        .unwrap();
    assert_eq!(
        refusal,
        [Val::Result(Err(Some(Box::new(Val::from(
            "permission denied"
        )))))]
    );

    let provider_refusal = fixture
        .call("summarize", vec![Val::from("provider-refusal")])
        .await
        .unwrap_err();
    assert_eq!(provider_refusal.kind(), CallErrorKind::Refused);
    assert_eq!(
        provider_refusal.to_string(),
        "notes provider refused the call"
    );

    let trap = fixture.call("crash", Vec::new()).await.unwrap_err();
    assert_eq!(trap.kind(), CallErrorKind::Trap);
    assert_eq!(
        trap.to_string(),
        "wasm trap: unreachable instruction executed"
    );
    assert_eq!(trap.trap_code(), Some(TrapCode::Unreachable));
    assert_eq!(trap.backtrace(), None);
}

#[wasm_bindgen_test]
async fn out_of_bounds_guest_trap_has_a_portable_code() {
    let error = common_guest_trap("out-of-bounds").await;
    assert_eq!(
        error.trap_code(),
        Some(TrapCode::MemoryOutOfBounds),
        "{error}"
    );
    assert_eq!(error.to_string(), "wasm trap: out of bounds memory access");
    assert_eq!(error.backtrace(), None);
}

#[wasm_bindgen_test]
async fn stack_overflow_guest_trap_has_a_portable_code() {
    let error = common_guest_trap("stack-overflow").await;
    assert_eq!(error.trap_code(), Some(TrapCode::StackOverflow), "{error}");
    assert_eq!(error.to_string(), "wasm trap: call stack exhausted");
    assert_eq!(error.backtrace(), None);
}

#[wasm_bindgen_test]
async fn integer_divide_by_zero_guest_trap_has_a_portable_code() {
    let error = common_guest_trap("integer-divide-by-zero").await;
    assert_eq!(
        error.trap_code(),
        Some(TrapCode::IntegerDivideByZero),
        "{error}"
    );
    assert_eq!(error.to_string(), "wasm trap: integer divide by zero");
}

async fn common_guest_trap(function: &str) -> CallError {
    let app = App::builder().engine(JcoEngine::new()).build().unwrap();
    let component = app
        .load(
            "trap-probe",
            Component::from_bytes(trap_component()).unwrap(),
        )
        .await
        .unwrap();
    component
        .call(TRAP_PROBE, function, Vec::new())
        .await
        .unwrap_err()
}

#[wasm_bindgen_test]
async fn refused_import_stops_before_later_host_effects() {
    let fixture = Fixture::new(JcoEngine::new()).await.unwrap();
    let error = fixture
        .call("summarize", vec![Val::from("provider-refusal")])
        .await
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.to_string(), "notes provider refused the call");
    assert_eq!(fixture.host().normalizations(), 0);
    assert_eq!(
        fixture.trace().entries(),
        [
            "invocation start summarizer",
            "call host → summarizer example:notes/summarizer@0.1.0.summarize(name=\"provider-refusal\")",
            "call summarizer → host example:notes/notes@0.1.0.read(name=\"provider-refusal\")",
            "trap summarizer → host example:notes/notes@0.1.0.read(notes provider refused the call)",
            "trap host → summarizer example:notes/summarizer@0.1.0.summarize(notes provider refused the call)",
            "invocation end summarizer",
        ]
    );
}

#[wasm_bindgen_test]
async fn repeatedly_importing_after_a_refusal_terminates_at_the_next_import() {
    let fixture = Fixture::new(JcoEngine::new()).await.unwrap();
    let error = fixture
        .call("repeat-after-refusal", Vec::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.to_string(), "notes provider refused the call");
    assert_eq!(fixture.host().reads(), 1);
}

#[wasm_bindgen_test]
async fn provider_error_does_not_leak_into_the_next_call() {
    let fixture = Fixture::new(JcoEngine::new()).await.unwrap();
    let refusal = fixture
        .call("summarize", vec![Val::from("provider-refusal")])
        .await
        .unwrap_err();
    assert_eq!(refusal.kind(), CallErrorKind::Refused);

    let result = fixture
        .call("summarize", vec![Val::from("daily")])
        .await
        .unwrap();
    assert_eq!(result, [sample_summary()]);
}

#[wasm_bindgen_test]
async fn full_note_matches_the_native_echo_result() {
    let fixture = Fixture::new(JcoEngine::new()).await.unwrap();
    let result = fixture.call("echo", vec![sample_note()]).await.unwrap();
    assert_eq!(result, [sample_note()]);
}

#[wasm_bindgen_test]
async fn default_engine_matches_the_engine_neutral_trace() {
    run_default().await.unwrap();
}

#[wasm_bindgen_test]
async fn routed_scenario_matches_the_engine_neutral_trace() {
    run_routed(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn conformance_relink_scenario_with_trace() {
    run_relink(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn relink_checks_provider_signatures() {
    run_relink_signature_validation(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn component_link_signature_mismatch() {
    run_component_link_signature_mismatch(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn failed_relink_is_atomic_and_silent() {
    run_failed_relinks(JcoEngine::new(), JcoEngine::new())
        .await
        .unwrap();

    let trace = Trace::with_lifecycle();
    let app = App::builder()
        .engine(JcoEngine::new())
        .middleware(trace.clone())
        .build()
        .unwrap();
    let loaded = app
        .load("summarizer", Component::from_bytes(component()).unwrap())
        .link(FixtureHost::default().provided())
        .await
        .unwrap();
    trace.clear();
    let error = loaded.relink(wasm_junction::wasi::provider()).unwrap_err();
    assert!(matches!(
        error,
        LifecycleError::UnsupportedLink { provider } if provider == WASI_PROVIDER_NAME
    ));
    loaded
        .call(SUMMARIZER, "summarize", vec![Val::from("daily")])
        .await
        .unwrap();
    assert!(
        !trace
            .entries()
            .iter()
            .any(|entry| entry.starts_with("relink "))
    );
}

#[wasm_bindgen_test]
async fn revoke_with_deny_all_provider_mid_call() {
    run_relink_refusal(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn host_resource_calls_cross_middleware_and_the_engine() {
    run_resources(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn hosts_can_lend_owned_resources_to_another_component() {
    run_host_owned_resource_lending(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn refused_resource_call_defers_the_drop_to_cleanup() {
    run_resource_refusal(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn bidirectional_streams_match_the_engine_neutral_trace() {
    run_streams(JcoEngine::new()).await.unwrap();
}

struct FilterValueItems;

impl Middleware for FilterValueItems {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() == "echo-strings" {
            let Val::Stream(mut stream) = call.args().get("values")?.clone() else {
                return Err(CallError::trap("values had the wrong shape"));
            };
            let stream = stream
                .take()
                .filter_items(|item| item != &Val::from("hidden"));
            call.args_mut().set("values", Val::Stream(stream))?;
        }
        next.run(call).await
    }
}

#[wasm_bindgen_test]
async fn host_value_stream_items_reach_the_guest_in_order() {
    let host = ValueStreamHost::default();
    let app = App::builder()
        .engine(JcoEngine::new())
        .middleware(FilterValueItems)
        .build()
        .unwrap();
    let component = app
        .load(
            "value-streams",
            Component::from_bytes(value_stream_component()).unwrap(),
        )
        .link(host.clone().provided())
        .await
        .unwrap();

    let input =
        OutputStream::from_items(["first".to_owned(), "hidden".to_owned(), "second".to_owned()]);
    assert_eq!(
        component
            .call(VALUE_STREAM_PROBE, "echo-strings", vec![input.into()],)
            .await
            .unwrap(),
        [Val::List(vec![Val::from("first"), Val::from("second")])]
    );

    assert_eq!(
        component
            .call(VALUE_STREAM_PROBE, "exchange-strings", Vec::new(),)
            .await
            .unwrap(),
        [Val::List(vec![
            Val::from("host one"),
            Val::from("host two")
        ])]
    );
    assert_eq!(host.strings(), ["guest one", "guest two"]);

    let mut returned = component
        .call(VALUE_STREAM_PROBE, "return-host-strings", Vec::new())
        .await
        .unwrap();
    let Val::Stream(stream) = returned.remove(0) else {
        panic!("expected a string stream")
    };
    assert_eq!(
        InputStream::<String>::from_handle(stream)
            .unwrap()
            .read_all()
            .await
            .unwrap(),
        ["host one", "host two"]
    );
}

#[wasm_bindgen_test]
async fn value_stream_recovers_after_the_guest_drops_early() {
    let app = App::builder().engine(JcoEngine::new()).build().unwrap();
    let component = app
        .load(
            "value-streams",
            Component::from_bytes(value_stream_component()).unwrap(),
        )
        .link(ValueStreamHost::default().provided())
        .await
        .unwrap();

    let (writer, output) = OutputStream::<String>::channel();
    writer.write(["first".to_owned()]).await.unwrap();
    component
        .call(VALUE_STREAM_PROBE, "drop-strings", vec![output.into()])
        .await
        .unwrap();
    assert_eq!(
        writer
            .write(["late".to_owned()])
            .await
            .unwrap_err()
            .to_string(),
        "stream reader is closed"
    );
    assert!(
        component
            .call(
                VALUE_STREAM_PROBE,
                "echo-strings",
                vec![OutputStream::from_items(["recovered".to_owned()]).into()],
            )
            .await
            .is_ok()
    );
}

#[wasm_bindgen_test]
async fn nested_and_named_value_streams_round_trip() {
    let app = App::builder().engine(JcoEngine::new()).build().unwrap();
    let provider = ValueStreamHost::default().provided();
    let values = app
        .load(
            "values",
            Component::from_bytes(value_stream_component()).unwrap(),
        )
        .link(provider.clone())
        .await
        .unwrap();
    let named = app
        .load(
            "named",
            Component::from_bytes(named_value_stream_component()).unwrap(),
        )
        .link(provider)
        .await
        .unwrap();

    let item = Val::List(vec![Val::Option(Some(Box::new(Val::from("nested"))))]);
    let stream = OutputStream::from_items([item.clone()]).__into_handle_with(Ok);
    assert_eq!(
        values
            .call(VALUE_STREAM_PROBE, "echo-nested", vec![Val::Stream(stream)])
            .await
            .unwrap(),
        [Val::List(vec![item])]
    );

    let note = Val::Record(vec![("text".to_owned(), Val::from("hello"))]);
    let stream = OutputStream::from_items([note.clone()]).__into_handle_with(Ok);
    assert_eq!(
        named
            .call(NAMED_VALUE_STREAM_PROBE, "echo", vec![Val::Stream(stream)])
            .await
            .unwrap(),
        [Val::List(vec![note])]
    );
}

#[derive(Default)]
struct InvalidResourceStreamState {
    active: AtomicUsize,
    constructor_calls: AtomicUsize,
    read: Mutex<Option<String>>,
}

#[derive(Clone, Default)]
struct InvalidResourceStreamHost(Arc<InvalidResourceStreamState>);

impl Provider for InvalidResourceStreamHost {
    fn call<'a>(
        &'a self,
        _cx: &'a CallContext,
        call: Call,
    ) -> BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move {
            match call.function() {
                "[constructor]session" => {
                    let constructed = self.0.constructor_calls.fetch_add(1, Ordering::Relaxed);
                    let id = u32::from(constructed >= 2);
                    if constructed != 1 {
                        self.0.active.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(call.respond_with(Some(
                        Resource::__owned(RESOURCE_HOST, "session", id).into(),
                    ))?)
                }
                "[method]session.profile" => {
                    Ok(call.respond_with(Some(Val::from("profile:recovered")))?)
                }
                "accept-sessions" => {
                    let Val::Stream(stream) = call.args().get("values")?.clone() else {
                        return Err(CallError::trap("accept-sessions expects a stream"));
                    };
                    let result = InputStream::<Resource>::from_handle(stream)?
                        .read_all()
                        .await
                        .map_or_else(|error| error.to_string(), |_| "stream completed".to_owned());
                    *self.0.read.lock().unwrap() = Some(result);
                    Ok(call.respond_with(Some(Val::from("reading")))?)
                }
                _ => Err(CallError::trap("unexpected resource call")),
            }
        })
    }

    fn drop_resource(&self, _cx: &CallContext, resource: Resource) -> Result<(), CallError> {
        assert_eq!(
            (resource.interface(), resource.name()),
            (RESOURCE_HOST, "session")
        );
        self.0.active.fetch_sub(1, Ordering::Relaxed);
        Ok(())
    }
}

#[wasm_bindgen_test]
async fn resource_streams_reject_foreign_handles_and_recover() {
    let host = InvalidResourceStreamHost::default();
    let app = App::builder().engine(JcoEngine::new()).build().unwrap();
    let resources = app
        .load(
            "resources",
            Component::from_bytes(resource_stream_component()).unwrap(),
        )
        .link(provided(RESOURCE_HOST, host.clone()))
        .await
        .unwrap();

    let error = resources
        .call(RESOURCE_CLIENT, "send-invalid-sessions", Vec::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert!(error.to_string().contains("is no longer owned"));
    let provider_read_to_the_end = host.0.read.lock().unwrap().take();
    assert_eq!(provider_read_to_the_end, None);
    assert_eq!(host.0.active.load(Ordering::Relaxed), 0);
    assert_eq!(
        resources
            .call(RESOURCE_CLIENT, "run", vec![Val::Bool(false)])
            .await
            .unwrap(),
        [Val::from("profile:recovered")]
    );
    assert_eq!(host.0.active.load(Ordering::Relaxed), 0);

    let foreign = OutputStream::from_items([Resource::__owned(
        "example:foreign/host@1.0.0",
        "session",
        7,
    )]);
    let error = resources
        .call(RESOURCE_CLIENT, "use-sessions", vec![foreign.into()])
        .await
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert!(
        error
            .to_string()
            .contains("does not match the resource type")
    );
    assert_eq!(
        resources
            .call(RESOURCE_CLIENT, "run", vec![Val::Bool(false)])
            .await
            .unwrap(),
        [Val::from("profile:recovered")]
    );
    assert_eq!(host.0.active.load(Ordering::Relaxed), 0);
}

#[wasm_bindgen_test]
async fn reload_scenario_matches_the_engine_neutral_trace() {
    run_reload(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn later_import_sees_target_reload_mid_call() {
    run_reload_between_imports(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn host_sessions_reach_their_provider_across_a_gate() {
    run_session_signing(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn resource_handle_bound_to_issuing_provider_after_relink() {
    run_session_bound_to_issuer(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn a_call_dropped_while_its_import_waits_ends_cancelled_and_never_reads() {
    run_dropped_call(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn a_call_dropped_mid_stream_aborts_the_stream_its_host_kept() {
    run_dropped_stream_transfer(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn a_call_dropped_while_its_guest_holds_a_session_drops_it_once() {
    run_dropped_session_holder(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn a_call_dropped_with_a_session_in_flight_drops_it_once() {
    run_dropped_sessions_in_flight(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn a_dropped_call_ends_the_component_it_called_first() {
    run_dropped_nested_call(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn many_parked_sync_calls_drop_while_others_complete() {
    run_many_parked_sync_calls(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn many_parked_async_calls_drop_while_others_complete() {
    run_many_parked_async_calls(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
#[ignore = "jco tells the host nothing when a guest cancels an import, so the import runs until \
            its call ends; see an_import_the_guest_cancels_runs_until_its_call_ends"]
async fn an_import_the_guest_cancels_is_dropped_before_the_guest_carries_on() {
    run_guest_abandoned_import(JcoEngine::new()).await.unwrap();
}

/// jco's `subtask.cancel` only marks a cancelled host import's task, so the host cannot tell
/// that the guest gave up on it. The import keeps running, its middleware included, until its
/// call ends and drops it with the call's other pending imports.
#[wasm_bindgen_test]
async fn an_import_the_guest_cancels_runs_until_its_call_ends() {
    let journal = ReadJournal::default();
    let gate = ConsentGate::new(NOTES, "read");
    let host = FixtureHost::default();
    let app = App::builder()
        .engine(JcoEngine::new())
        .middleware(journal.clone())
        .middleware(gate.clone())
        .build()
        .unwrap();
    let abandoner = app
        .load(
            "abandoner",
            Component::from_bytes(abandoner_component()).unwrap(),
        )
        .link(host.clone().provided())
        .await
        .unwrap();
    gate.park_next().unwrap();

    let output = abandoner
        .call(
            ABANDONER,
            "read-or-give-up",
            vec![Val::from("daily"), Val::from("weekly")],
        )
        .await
        .unwrap();
    gate.release();

    assert_eq!(output, [Val::from("gave up; Daily")]);
    assert_eq!(
        journal.entries(),
        [
            "read daily started",
            "read weekly started",
            "read weekly returned",
            "read daily dropped",
        ]
    );
    assert_eq!(host.reads(), 1);
}

#[wasm_bindgen_test]
async fn a_session_refused_after_it_was_opened_is_dropped_once() {
    run_session_refused_after_opening(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn a_rerouted_result_of_another_type_traps_when_lowered_into_the_guest() {
    let error = run_rerouted_result_type(JcoEngine::new()).await.unwrap();

    assert!(
        error
            .message()
            .contains("invalid WIT `result` value U32(42)"),
        "{error:?}"
    );
}

#[wasm_bindgen_test]
async fn a_rewritten_result_reaches_outer_middleware_and_both_callers() {
    run_rewritten_result(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn lent_borrow_stays_bound_to_its_issuer() {
    run_lent_borrow_bound_to_issuer(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn refused_sessions_are_dropped_at_their_issuer() {
    run_session_refusals_drop_at_issuer(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn resource_cleanup_after_reload_or_unload_removes_the_link() {
    run_session_cleanup_after_link_removed(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn parked_hop_target_force_unloaded_before_instantiation() {
    run_parked_hop_to_unloaded_component(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn host_call_parked_in_middleware_then_force_unload() {
    run_parked_host_call_to_unloaded_component(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn many_parked_sync_calls_then_force_unload() {
    run_many_parked_sync_calls_then_unload(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn many_parked_async_calls_then_force_unload() {
    run_many_parked_async_calls_then_unload(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn reload_while_call_parked_before_instantiation() {
    run_reload_while_parked_before_instantiation(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn forced_reload_while_call_parked_before_instantiation() {
    run_forced_reload_while_parked_before_instantiation(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn nested_drop_order_with_reloaded_callee() {
    run_dropped_call_into_a_reloaded_component(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn stored_next_run_after_outer_drop() {
    run_stored_next_after_outer_drop(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn stored_next_run_after_outer_drop_and_unload() {
    run_stored_next_after_outer_drop_and_unload(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn stream_read_across_forced_unload_aborts() {
    let end = run_stream_across_forced_unload(JcoEngine::new())
        .await
        .unwrap();
    assert_eq!(end, ForcedUnloadEnd::Aborted);
}

#[wasm_bindgen_test]
async fn dropped_stream_reader_frees_the_replaced_version() {
    run_dropped_stream_reader_after_reload(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn parked_hop_keeps_its_link_across_a_relink() {
    run_parked_hop_keeps_its_link_across_a_relink(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn chain_relink_middle_while_in_flight() {
    run_chain_relink_then_unload(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn pinned_call_uses_its_own_import_signatures() {
    run_pinned_import_signature(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn pinned_caller_imports_after_own_reload_drops_import() {
    run_pinned_caller_imports(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn in_flight_caller_rejects_links_from_reused_name() {
    run_name_reuse_during_call(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn relink_closes_cycle_then_unload_needs_force() {
    run_cycle(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn dropped_reload_future_changes_nothing() {
    run_dropped_reload(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn typed_handles_across_reload_and_forced_break() {
    run_typed_handles(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn reload_changing_function_shape_is_refused_under_live_handles() {
    run_reload_function_shape_change(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn consumer_reload_signature_mismatch_is_atomic_and_silent() {
    run_consumer_reload_signature_mismatch(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn forced_break_then_heal_and_dangling_dependents() {
    run_forced_break_and_heal(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn concurrent_calls_reloads_and_relinks_stress() {
    let out_of_memory = wasm_junction_conformance::run_lifecycle_stress(
        JcoEngine::new(),
        LifecycleStressShape::new(8, 20, 10).tolerating(ran_out_of_memory),
    )
    .await
    .unwrap();
    wasm_bindgen_test::console_log!("stress 8 × 20: {out_of_memory} calls ran out of memory");
}

#[wasm_bindgen_test]
async fn callers_at_the_default_limit_complete_under_lifecycle_changes() {
    let out_of_memory = wasm_junction_conformance::run_lifecycle_stress(
        JcoEngine::new(),
        LifecycleStressShape::new(DEFAULT_MAX_CALLS_IN_FLIGHT, 4, 2).tolerating(ran_out_of_memory),
    )
    .await
    .unwrap();
    wasm_bindgen_test::console_log!("stress 32 × 4: {out_of_memory} calls ran out of memory");
}

#[wasm_bindgen_test]
async fn failed_reload_leaves_old_version_and_emits_nothing() {
    let mut module = Module::new();
    let mut types = TypeSection::new();
    types.ty().function([], []);
    module.section(&types);
    let mut functions = FunctionSection::new();
    functions.function(0);
    module.section(&functions);
    let mut memories = MemorySection::new();
    memories.memory(MemoryType {
        minimum: 1 << 48,
        maximum: Some(1 << 48),
        memory64: true,
        shared: true,
        page_size_log2: None,
    });
    memories.memory(MemoryType {
        minimum: 0,
        maximum: None,
        memory64: false,
        shared: false,
        page_size_log2: None,
    });
    module.section(&memories);
    let mut function = Function::new([]);
    function.instruction(&Instruction::Unreachable);
    function.instruction(&Instruction::I64Add128);
    function.instruction(&Instruction::Drop);
    function.instruction(&Instruction::Drop);
    function.instruction(&Instruction::End);
    let mut code = CodeSection::new();
    code.function(&function);
    module.section(&code);
    let mut invalid = EncodedComponent::new();
    invalid.section(&ModuleSection(&module));
    let invalid = Component::from_bytes(invalid.finish()).unwrap();
    run_failed_reloads(JcoEngine::new(), invalid, JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
#[ignore = "run through scripts/browser-bench"]
async fn browser_dispatch_benchmark() {
    const CALLS: u32 = 100_000;
    const INSTANTIATIONS: u32 = 1_000;
    const SAMPLES: usize = 5;

    let app = App::builder().engine(JcoEngine::new()).build().unwrap();
    let dispatch = app
        .load(
            "dispatch",
            Component::from_bytes(dispatch_component()).unwrap(),
        )
        .link(pinger::provider(DispatchHost))
        .await
        .unwrap();
    dispatch_imports(&dispatch, 1).await;
    dispatch_noop(&dispatch).await;

    let mut imports = Vec::with_capacity(SAMPLES);
    let mut instances = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let start = benchmark_now();
        dispatch_imports(&dispatch, CALLS).await;
        imports.push((benchmark_now() - start) * 1_000.0 / f64::from(CALLS));

        let start = benchmark_now();
        for _ in 0..INSTANTIATIONS {
            dispatch_noop(&dispatch).await;
        }
        instances.push((benchmark_now() - start) * 1_000.0 / f64::from(INSTANTIATIONS));
    }

    benchmark_report(&format!(
        "host import: {:.1} us/call; samples {imports:.1?}",
        median(&imports)
    ));
    benchmark_report(&format!(
        "fresh instance + noop export: {:.1} us/call; samples {instances:.1?}",
        median(&instances)
    ));
}

struct DispatchHost;

impl pinger::Host for DispatchHost {
    fn ping(&self, _context: &CallContext, value: u32) -> Result<u32, CallError> {
        Ok(value + 1)
    }
}

async fn dispatch_imports(component: &Loaded, iterations: u32) {
    let values = component
        .call(DISPATCH_RUNNER, "imports", vec![Val::U32(iterations)])
        .await
        .unwrap();
    assert_eq!(values, [Val::U32(iterations)]);
}

async fn dispatch_noop(component: &Loaded) {
    let values = component
        .call(DISPATCH_RUNNER, "noop", Vec::new())
        .await
        .unwrap();
    assert_eq!(values, [Val::U32(0)]);
}

#[wasm_bindgen_test]
#[ignore = "run through scripts/browser-bench"]
async fn browser_reload_benchmark() {
    const SAMPLES: usize = 5;

    let host = ReloadHost::default();
    let app = App::builder().engine(JcoEngine::new()).build().unwrap();
    let greeter = app
        .load("greeter", benchmark_component(reload_v1_component()))
        .link(host.provided())
        .await
        .unwrap();

    let mut baseline = Vec::with_capacity(SAMPLES);
    let mut reloads = Vec::with_capacity(SAMPLES);
    let mut pauses = Vec::with_capacity(SAMPLES);
    for sample in 0..SAMPLES {
        let idle = benchmark_heartbeat_start();
        baseline.push(benchmark_heartbeat_finish(&idle, 100).await);
        let heartbeat = benchmark_heartbeat_start();
        let bytes = if sample % 2 == 0 {
            reload_v2_component()
        } else {
            reload_v1_component()
        };
        let start = benchmark_now();
        greeter.reload(benchmark_component(bytes)).await.unwrap();
        reloads.push(benchmark_now() - start);
        pauses.push(benchmark_heartbeat_finish(&heartbeat, 1).await);
    }

    benchmark_report(&format!(
        "jco reload: {:.1} ms; samples {reloads:.1?}",
        median(&reloads)
    ));
    benchmark_report(&format!(
        "idle heartbeat gap: {:.3} ms; samples {baseline:.3?}",
        median(&baseline)
    ));
    benchmark_report(&format!(
        "reload heartbeat gap: {:.1} ms; samples {pauses:.1?}",
        median(&pauses)
    ));
}

fn benchmark_component(bytes: &'static [u8]) -> Component {
    Component::from_bytes(bytes).unwrap()
}

fn median(samples: &[f64]) -> f64 {
    let mut samples = samples.to_vec();
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

async fn park_slow_call<'a>(
    greeter: &'a ReloadGreeter,
    host: &ReloadHost,
    name: &'a str,
) -> Pin<Box<dyn Future<Output = Result<String, CallError>> + 'a>> {
    let mut call = Box::pin(greeter.greet_slow(name));
    poll_fn(|context| match call.as_mut().poll(context) {
        Poll::Pending => Poll::Ready(()),
        Poll::Ready(result) => panic!("slow call ended early: {result:?}"),
    })
    .await;
    host.wait_until_entered().await;
    call
}

#[wasm_bindgen_test]
async fn retired_generation_drops_after_its_last_call() {
    let engine = TrackingEngine::new();
    let first_host = ReloadHost::default();
    let second_host = ReloadHost::default();
    let third_host = ReloadHost::default();
    let app = App::builder().engine(engine.clone()).build().unwrap();
    let loaded = app
        .load(
            "greeter",
            Component::from_bytes(reload_v1_component()).unwrap(),
        )
        .link(first_host.clone().provided())
        .await
        .unwrap();
    let greeter = loaded.get::<ReloadGreeter>().unwrap();
    let first = park_slow_call(&greeter, &first_host, "Ada").await;

    loaded.relink(second_host.clone().provided()).unwrap();
    loaded
        .reload(Component::from_bytes(reload_v2_component()).unwrap())
        .await
        .unwrap();
    let second = park_slow_call(&greeter, &second_host, "Bob").await;

    loaded.relink(third_host.clone().provided()).unwrap();
    loaded
        .reload(Component::from_bytes(reload_v3_component()).unwrap())
        .await
        .unwrap();
    let third = park_slow_call(&greeter, &third_host, "Cy").await;
    loaded
        .reload(Component::from_bytes(reload_v1_component()).unwrap())
        .await
        .unwrap();

    let first_generation = engine.compilation(0);
    let second_generation = engine.compilation(1);
    let third_generation = engine.compilation(2);
    assert!(first_generation.upgrade().is_some());
    assert!(second_generation.upgrade().is_some());
    assert!(third_generation.upgrade().is_some());

    second_host.release();
    assert_eq!(second.await.unwrap(), "v2: hello, Bob");
    assert!(second_generation.upgrade().is_none());
    first_host.release();
    assert_eq!(first.await.unwrap(), "v1: hello, Ada");
    assert!(first_generation.upgrade().is_none());
    third_host.release();
    assert_eq!(third.await.unwrap(), "v3: hello, Cy");
    assert!(third_generation.upgrade().is_none());

    for bytes in [reload_v2_component(), reload_v3_component()] {
        loaded
            .reload(Component::from_bytes(bytes).unwrap())
            .await
            .unwrap();
    }
    let generations = (0..6)
        .map(|index| engine.compilation(index))
        .collect::<Vec<_>>();
    assert!(
        generations[..5]
            .iter()
            .all(|generation| generation.upgrade().is_none())
    );
    assert!(generations[5].upgrade().is_some());
}

#[wasm_bindgen_test]
async fn old_generation_stays_alive_until_its_returned_stream_ends() {
    let engine = TrackingEngine::new();
    let app = App::builder().engine(engine.clone()).build().unwrap();
    let streams = app
        .load(
            "streams",
            Component::from_bytes(stream_component()).unwrap(),
        )
        .link(StreamHost::default().provided())
        .await
        .unwrap();
    let old = engine.compilation(0);
    let mut returned = streams
        .call(STREAM_PROBE, "return-host", Vec::new())
        .await
        .unwrap();
    let stream = InputStream::try_from(returned.remove(0)).unwrap();

    streams
        .reload(Component::from_bytes(stream_component()).unwrap())
        .await
        .unwrap();
    assert!(old.upgrade().is_some());
    assert_eq!(stream.read_all().await.unwrap(), b"Have a good day.");
    assert!(old.upgrade().is_none());
}

#[wasm_bindgen_test]
async fn host_streams_reach_the_guest_and_close_on_early_drop() {
    let host = StreamHost::default();
    let app = App::builder().engine(JcoEngine::new()).build().unwrap();
    let streams = app
        .load(
            "streams",
            Component::from_bytes(stream_component()).unwrap(),
        )
        .link(host.clone().provided())
        .await
        .unwrap();

    let mut nested = streams
        .call(
            STREAM_PROBE,
            "echo-optional",
            vec![Val::Option(Some(Box::new(
                OutputStream::from_bytes(b"nested export").into(),
            )))],
        )
        .await
        .unwrap();
    let Val::Option(Some(stream)) = nested.remove(0) else {
        panic!("echo-optional did not return a stream option");
    };
    assert_eq!(
        InputStream::try_from(*stream)
            .unwrap()
            .read_all()
            .await
            .unwrap(),
        b"nested export"
    );

    streams
        .call(STREAM_PROBE, "drop-early", Vec::new())
        .await
        .unwrap();
    assert!(host.reader_closed());
    assert_eq!(
        host.write_error().as_deref(),
        Some("stream reader is closed")
    );

    let error = streams
        .call(STREAM_PROBE, "return-guest", Vec::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert!(error.to_string().contains("store ends with each call"));
}

#[wasm_bindgen_test]
async fn guest_reads_the_first_chunk_before_requesting_the_second() {
    let host = StreamHost::default();
    let app = App::builder().engine(JcoEngine::new()).build().unwrap();
    let streams = app
        .load(
            "streams",
            Component::from_bytes(stream_component()).unwrap(),
        )
        .link(host.clone().provided())
        .await
        .unwrap();
    let result = streams
        .call(STREAM_PROBE, "incremental", Vec::new())
        .await
        .unwrap();
    assert_eq!(result, [Val::from("first second")]);
    assert!(host.advanced());
}

#[wasm_bindgen_test]
async fn open_guest_stream_is_aborted_when_its_store_ends() {
    let host = RetainHost::default();
    let app = App::builder().engine(JcoEngine::new()).build().unwrap();
    let streams = app
        .load(
            "streams",
            Component::from_bytes(stream_component()).unwrap(),
        )
        .link(host.clone().provided())
        .await
        .unwrap();
    streams
        .call(STREAM_PROBE, "leave-open", Vec::new())
        .await
        .unwrap();

    assert_eq!(host.first(), b"written");
    let mut input = host.take_input().unwrap();
    assert_eq!(input.read().await.unwrap(), Some(b"in flight".to_vec()));
    assert_eq!(
        input.read().await.unwrap_err().to_string(),
        "stream was aborted when its invocation ended"
    );
}

#[wasm_bindgen_test]
async fn a_failed_import_stops_the_guest_before_its_stream_effects() {
    let host = PoisonHost::default();
    let app = App::builder().engine(JcoEngine::new()).build().unwrap();
    let streams = app
        .load(
            "streams",
            Component::from_bytes(stream_component()).unwrap(),
        )
        .link(host.clone().provided())
        .await
        .unwrap();
    let error = streams
        .call(STREAM_PROBE, "poison-streams", Vec::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.to_string(), "stream refused");

    let mut guest = host.take_guest().unwrap();
    let source = host.take_source().unwrap();
    assert_eq!(
        guest.read().await.unwrap_err().to_string(),
        "stream was aborted when its invocation ended"
    );
    assert_eq!(
        source.write(b"late").await.unwrap_err().to_string(),
        "stream reader is closed"
    );
    assert_eq!(host.advances(), 0);
}

#[wasm_bindgen_test]
async fn completed_invocation_cleans_up_retained_host_resources() {
    let host = ResourceHost::default();
    let app = App::builder().engine(JcoEngine::new()).build().unwrap();
    let component = app
        .load(
            "resource-client",
            Component::from_bytes(resource_component()).unwrap(),
        )
        .link(host.clone().provided())
        .await
        .unwrap();
    let result = component
        .call(RESOURCE_CLIENT, "retain", Vec::new())
        .await
        .unwrap();
    assert_eq!(result, [Val::from("profile:Grace")]);
    assert_eq!(host.active_resources(), 0);
}

#[wasm_bindgen_test]
async fn resources_cross_guest_exports_as_borrows_and_owned_values() {
    let host = ResourceHost::default();
    let component = resource_app(host.clone()).await;

    let owned = one_resource(
        &call_resource_host(&component, "[constructor]session", vec![Val::from("Lin")]).await,
    );
    let borrowed = owned.borrow();
    let inspected = component
        .call(RESOURCE_CLIENT, "inspect", vec![Val::Resource(borrowed)])
        .await
        .unwrap();
    assert_eq!(inspected, [Val::from("profile:Lin")]);
    assert_eq!(host.active_resources(), 1);

    let borrowed = owned.borrow();
    let error = component
        .call(RESOURCE_CLIENT, "round-trip", vec![Val::Resource(borrowed)])
        .await
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert!(error.to_string().contains("requires Own"), "{error}");

    let returned = component
        .call(RESOURCE_CLIENT, "round-trip", vec![Val::Resource(owned)])
        .await
        .unwrap();
    let [Val::Resource(returned)] = returned.as_slice() else {
        panic!("guest did not return the owned session")
    };
    drop_host_resource(&component, returned.clone());
    assert_eq!(host.active_resources(), 0);

    let file = one_resource(
        &call_resource_host(&component, "open-file", vec![Val::from("notes.txt")]).await,
    );
    let error = component
        .call(
            RESOURCE_CLIENT,
            "round-trip",
            vec![Val::Resource(file.clone())],
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert!(
        error
            .to_string()
            .contains("does not match the resource type")
    );
    drop_host_resource(&component, file);
}

struct WrongResourceResult;

impl Provider for WrongResourceResult {
    fn call<'a>(
        &'a self,
        _context: &'a CallContext,
        call: Call,
    ) -> BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move {
            match call.function() {
                "[constructor]session" => Ok(call.respond_with(Some(Val::Resource(
                    Resource::__owned(wasm_junction_conformance::RESOURCE_HOST, "file", 0),
                )))?),
                function => Err(CallError::unavailable(format!(
                    "wrong resource host has no `{function}` function"
                ))),
            }
        })
    }
}

#[wasm_bindgen_test]
async fn provider_resource_results_match_the_import_signature() {
    let app = App::builder().engine(JcoEngine::new()).build().unwrap();
    let component = app
        .load(
            "resource-client",
            Component::from_bytes(resource_component()).unwrap(),
        )
        .link(provided(
            wasm_junction_conformance::RESOURCE_HOST,
            WrongResourceResult,
        ))
        .await
        .unwrap();
    let error = component
        .call(RESOURCE_CLIENT, "run", vec![Val::Bool(false)])
        .await
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Trap);
    assert_eq!(
        error.to_string(),
        "example:resources/host@1.0.0.[constructor]session: result: resource `example:resources/host@1.0.0/file` does not match `example:resources/host@1.0.0/session`"
    );
}

async fn resource_app(host: ResourceHost) -> Loaded {
    let app = App::builder().engine(JcoEngine::new()).build().unwrap();
    app.load(
        "resource-client",
        Component::from_bytes(resource_component()).unwrap(),
    )
    .link(host.provided())
    .await
    .unwrap()
}

async fn call_resource_host(component: &Loaded, function: &str, args: Vals) -> Vals {
    ImportDispatcher::call(
        &*import_dispatcher(component).unwrap(),
        InvocationContext::default(),
        Arc::from("resource-client"),
        Arc::from(wasm_junction_conformance::RESOURCE_HOST),
        Arc::from(function),
        args,
    )
    .await
    .unwrap()
}

fn drop_host_resource(component: &Loaded, resource: Resource) {
    ImportDispatcher::drop_resource(
        &*import_dispatcher(component).unwrap(),
        InvocationContext::default(),
        Arc::from("resource-client"),
        resource,
    )
    .unwrap();
}

fn one_resource(values: &[Val]) -> Resource {
    let [Val::Resource(resource)] = values else {
        panic!("host did not return a resource")
    };
    resource.clone()
}

#[wasm_bindgen_test]
async fn routed_calls_use_fresh_callee_instances() {
    let engine = JcoEngine::new();
    let fixture = RoutedFixture::new(engine.clone()).await.unwrap();
    assert_eq!(
        fixture.write("write", "one").await.unwrap(),
        "host[session=42, hop=writer-to-translator]: one #1"
    );
    assert_eq!(
        fixture.write("write", "two").await.unwrap(),
        "host[session=42, hop=writer-to-translator]: two #1"
    );
    assert_eq!(wasm_junction_jco::__engine::instantiations(&engine), 4);
}

#[wasm_bindgen_test]
async fn malformed_component_has_a_typed_compilation_error() {
    let result = JcoEngine::new()
        .compile(Arc::from(&b"not a component"[..]))
        .await;
    let Err(error) = result else {
        panic!("malformed bytes compiled")
    };
    assert!(!error.to_string().is_empty());
}

struct AwaitTimer(Rc<Cell<bool>>);

impl Middleware for AwaitTimer {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() == "normalize" {
            JsFuture::from(delay(10))
                .await
                .map_err(|error| CallError::trap(format!("timer failed: {error:?}")))?;
            self.0.set(true);
        }
        next.run(call).await
    }
}

struct AwaitRoutedCall(Rc<Cell<bool>>);

impl Middleware for AwaitRoutedCall {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.callee() == "translator" {
            JsFuture::from(delay(10))
                .await
                .map_err(|error| CallError::trap(format!("timer failed: {error:?}")))?;
            self.0.set(true);
        }
        next.run(call).await
    }
}

struct RecordCalls(Rc<RefCell<Vec<String>>>);

impl Middleware for RecordCalls {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        self.0.borrow_mut().push(call.interface().to_owned());
        next.run(call).await
    }
}

#[derive(Clone)]
struct CycleA(Handle);

impl InterfaceHandle for CycleA {
    const INTERFACE: &'static str = CYCLE_A;

    fn from_loaded(handle: Handle) -> Self {
        Self(handle)
    }
}

#[derive(Clone, Default)]
struct CycleBack {
    target: Rc<RefCell<Option<CycleA>>>,
    starts_fresh_calls: bool,
}

impl Provider for CycleBack {
    fn call<'a>(
        &'a self,
        context: &'a CallContext,
        call: Call,
    ) -> BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move {
            let handle = self
                .target
                .borrow()
                .clone()
                .ok_or_else(|| CallError::unavailable("cycle target is not loaded"))?
                .0;
            let handle = if self.starts_fresh_calls {
                handle
            } else {
                handle.within(context)
            };
            let result = handle
                .call(
                    CYCLE_A,
                    "recurse",
                    call.args()
                        .iter()
                        .map(|(_, value)| value)
                        .cloned()
                        .collect(),
                )
                .await?;
            Ok(call.respond_with(result.into_iter().next())?)
        })
    }
}

struct RefuseDecoration(Rc<Cell<usize>>);

impl Middleware for RefuseDecoration {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == DECORATION {
            self.0.set(self.0.get() + 1);
            Err(CallError::refused("decoration refused"))
        } else {
            next.run(call).await
        }
    }
}

#[wasm_bindgen_test]
async fn nested_routed_call_can_await_a_timer() {
    let waited = Rc::new(Cell::new(false));
    let app = App::builder()
        .engine(JcoEngine::new())
        .middleware(AwaitRoutedCall(waited.clone()))
        .build()
        .unwrap();
    let translator = app
        .load(
            "translator",
            Component::from_bytes(translator_component()).unwrap(),
        )
        .link(RoutedHost::default().provided())
        .await
        .unwrap();
    let writer = app
        .load("writer", Component::from_bytes(writer_component()).unwrap())
        .link_component(&translator)
        .await
        .unwrap();
    let result = writer
        .call(WRITER, "write-async", vec![Val::from("async")])
        .await
        .unwrap();
    assert_eq!(result, [Val::from("host: async #1")]);
    assert!(waited.get());
}

#[wasm_bindgen_test]
async fn refusal_in_a_routed_callee_stops_its_later_import() {
    let refusals = Rc::new(Cell::new(0));
    let host = RoutedHost::default();
    let app = App::builder()
        .engine(JcoEngine::new())
        .middleware(RefuseDecoration(refusals.clone()))
        .build()
        .unwrap();
    let translator = app
        .load(
            "translator",
            Component::from_bytes(translator_component()).unwrap(),
        )
        .link(host.clone().provided())
        .await
        .unwrap();
    let writer = app
        .load("writer", Component::from_bytes(writer_component()).unwrap())
        .link_component(&translator)
        .await
        .unwrap();

    let error = writer
        .call(WRITER, "write-twice", vec![Val::from("blocked")])
        .await
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.to_string(), "decoration refused");
    assert_eq!(refusals.get(), 1);
    assert!(host.callers().is_empty());
}

#[wasm_bindgen_test]
async fn cyclic_routed_calls_stop_at_the_depth_limit_without_leaking_errors() {
    let calls = Rc::new(RefCell::new(Vec::new()));
    let cycle_back = CycleBack::default();
    let app = App::builder()
        .engine(JcoEngine::new())
        .max_call_depth(3)
        .middleware(RecordCalls(calls.clone()))
        .build()
        .unwrap();
    let b = app
        .load("b", Component::from_bytes(cycle_b_component()).unwrap())
        .link(provided(CYCLE_A, cycle_back.clone()))
        .await
        .unwrap();
    let a = app
        .load("a", Component::from_bytes(cycle_a_component()).unwrap())
        .link_component(&b)
        .await
        .unwrap();
    *cycle_back.target.borrow_mut() = Some(a.get::<CycleA>().unwrap());
    let translator = app
        .load(
            "translator",
            Component::from_bytes(translator_component()).unwrap(),
        )
        .link(RoutedHost::default().provided())
        .await
        .unwrap();
    let writer = app
        .load("writer", Component::from_bytes(writer_component()).unwrap())
        .link_component(&translator)
        .await
        .unwrap();

    let error = a
        .call(CYCLE_A, "recurse", vec![Val::U32(0), Val::U32(u32::MAX)])
        .await
        .unwrap_err();
    assert_eq!(
        error.kind(),
        CallErrorKind::Refused,
        "{error:?}; calls={:?}",
        calls.borrow()
    );
    assert_eq!(error.to_string(), "maximum call depth of 3 exceeded");
    assert_eq!(
        *calls.borrow(),
        [CYCLE_A, CYCLE_B, CYCLE_A, CYCLE_A, CYCLE_B, CYCLE_A]
    );

    let result = writer
        .call(WRITER, "write", vec![Val::from("after")])
        .await
        .unwrap();
    assert_eq!(result, [Val::from("host: after #1")]);
}

#[wasm_bindgen_test]
async fn middleware_can_await_a_timer_during_a_plain_import() {
    let waited = Rc::new(Cell::new(false));
    let app = App::builder()
        .engine(JcoEngine::new())
        .middleware(AwaitTimer(waited.clone()))
        .build()
        .unwrap();
    let summarizer = app
        .load("summarizer", Component::from_bytes(component()).unwrap())
        .link(FixtureHost::default().provided())
        .await
        .unwrap();
    let values = summarizer
        .call(SUMMARIZER, "echo", vec![sample_note()])
        .await
        .unwrap();
    assert_eq!(values, [sample_note()]);
    assert!(waited.get());
}

struct DelayedDecoration;

impl Provider for DelayedDecoration {
    fn call<'a>(
        &'a self,
        _context: &'a CallContext,
        call: Call,
    ) -> BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move {
            let text = call.args().get_as::<String>("text")?;
            JsFuture::from(delay(10))
                .await
                .map_err(|error| CallError::trap(format!("timer failed: {error:?}")))?;
            Ok(call.respond_with(Some(Val::from(format!("host: {text}"))))?)
        })
    }
}

fn jspi_module() -> Vec<u8> {
    let mut module = Module::new();
    let mut types = TypeSection::new();
    types.ty().function([], [WasmValType::I32]);
    module.section(&types);
    let mut imports = ImportSection::new();
    imports.import("host", "delayed", EntityType::Function(0));
    module.section(&imports);
    let mut functions = FunctionSection::new();
    functions.function(0);
    module.section(&functions);
    let mut exports = ExportSection::new();
    exports.export("run", ExportKind::Func, 1);
    module.section(&exports);
    let mut code = CodeSection::new();
    let mut run = Function::new([]);
    run.instruction(&Instruction::Call(0));
    run.instruction(&Instruction::I32Const(1));
    run.instruction(&Instruction::I32Add);
    run.instruction(&Instruction::End);
    code.function(&run);
    module.section(&code);
    module.finish()
}

#[derive(Clone)]
struct HoldImport {
    function: &'static str,
    state: Rc<RefCell<HeldImports>>,
}

#[derive(Default)]
struct HeldImports {
    entered: usize,
    forwarded: usize,
    released: bool,
    waiting: Vec<std::task::Waker>,
    observer: Option<std::task::Waker>,
}

impl HoldImport {
    fn new(function: &'static str) -> Self {
        Self {
            function,
            state: Rc::default(),
        }
    }

    fn entered(&self) -> usize {
        self.state.borrow().entered
    }

    fn forwarded(&self) -> usize {
        self.state.borrow().forwarded
    }

    fn release(&self) {
        let mut state = self.state.borrow_mut();
        state.released = true;
        state.waiting.drain(..).for_each(std::task::Waker::wake);
    }
}

impl Middleware for HoldImport {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() == self.function {
            let observer = {
                let mut state = self.state.borrow_mut();
                state.entered += 1;
                state.observer.take()
            };
            if let Some(observer) = observer {
                observer.wake();
            }
            poll_fn(|context| {
                let mut state = self.state.borrow_mut();
                if state.released {
                    Poll::Ready(())
                } else {
                    state.waiting.push(context.waker().clone());
                    Poll::Pending
                }
            })
            .await;
            self.state.borrow_mut().forwarded += 1;
        }
        next.run(call).await
    }
}

type PendingCall<'a> = Pin<Box<dyn Future<Output = Result<Vals, CallError>> + 'a>>;

async fn finish_or_hold(calls: &mut Vec<PendingCall<'_>>, hold: &HoldImport) -> Vec<CallError> {
    let mut finished = Vec::new();
    poll_fn(|context| {
        calls.retain_mut(|call| match call.as_mut().poll(context) {
            Poll::Ready(result) => {
                finished.push(result.unwrap_err());
                false
            }
            Poll::Pending => true,
        });
        let mut state = hold.state.borrow_mut();
        if state.entered == calls.len() {
            Poll::Ready(())
        } else {
            state.observer = Some(context.waker().clone());
            Poll::Pending
        }
    })
    .await;
    finished
}

async fn join_all<T>(calls: Vec<Pin<Box<dyn Future<Output = T> + '_>>>) -> Vec<T> {
    let mut calls = calls.into_iter().map(Some).collect::<Vec<_>>();
    let mut results = calls.iter().map(|_| None).collect::<Vec<_>>();
    poll_fn(|context| {
        for (slot, result) in calls.iter_mut().zip(&mut results) {
            if let Some(Poll::Ready(output)) = slot.as_mut().map(|call| call.as_mut().poll(context))
            {
                *result = Some(output);
                *slot = None;
            }
        }
        if calls.iter().all(Option::is_none) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    results.into_iter().map(Option::unwrap).collect()
}

fn calls_in_flight(limit: usize) -> JcoEngine {
    JcoEngine::new().max_calls_in_flight(std::num::NonZeroUsize::new(limit).unwrap())
}

async fn held_summarizer(engine: JcoEngine, host: FixtureHost) -> (HoldImport, Loaded) {
    let hold = HoldImport::new("read");
    let app = App::builder()
        .engine(engine)
        .middleware(hold.clone())
        .build()
        .unwrap();
    let summarizer = app
        .load("summarizer", Component::from_bytes(component()).unwrap())
        .link(host.provided())
        .await
        .unwrap();
    (hold, summarizer)
}

fn summarize(summarizer: &Loaded) -> PendingCall<'_> {
    Box::pin(summarizer.call(SUMMARIZER, "summarize", vec![Val::from("daily")]))
}

#[wasm_bindgen_test]
async fn calls_over_the_limit_are_refused_before_reaching_the_guest() {
    let host = FixtureHost::default();
    let (hold, summarizer) = held_summarizer(calls_in_flight(3), host.clone()).await;
    let mut calls = (0..5).map(|_| summarize(&summarizer)).collect();

    let refused = finish_or_hold(&mut calls, &hold).await;
    assert_eq!(hold.entered(), 3);
    assert_eq!(refused.len(), 2);
    for error in refused {
        assert_eq!(error.kind(), CallErrorKind::Unavailable);
        assert_eq!(
            error.to_string(),
            format!(
                "browser engine at its limit of 3 calls in flight; refused a call to \
                 `{SUMMARIZER}.summarize` of component `summarizer`; retry once calls finish or \
                 raise the limit with `JcoEngine::max_calls_in_flight`"
            )
        );
    }

    hold.release();
    for call in calls {
        assert_eq!(call.await.unwrap(), [sample_summary()]);
    }
    assert_eq!(host.reads(), 3);
    let again = join_all((0..3).map(|_| summarize(&summarizer)).collect()).await;
    assert!(again.iter().all(Result::is_ok), "{again:?}");
    assert_eq!(host.reads(), 6);
}

#[wasm_bindgen_test]
async fn failed_calls_free_their_slot() {
    let (hold, summarizer) = held_summarizer(calls_in_flight(1), FixtureHost::default()).await;
    hold.release();

    let trap = summarizer
        .call(SUMMARIZER, "crash", Vec::new())
        .await
        .unwrap_err();
    assert_eq!(trap.kind(), CallErrorKind::Trap);
    let refused = summarizer
        .call(SUMMARIZER, "summarize", vec![Val::from("provider-refusal")])
        .await
        .unwrap_err();
    assert_eq!(refused.kind(), CallErrorKind::Refused);
    assert_eq!(summarize(&summarizer).await.unwrap(), [sample_summary()]);
}

#[wasm_bindgen_test]
async fn a_dropped_call_keeps_its_slot_until_its_guest_stops() {
    let (hold, summarizer) = held_summarizer(calls_in_flight(1), FixtureHost::default()).await;
    let mut parked = vec![summarize(&summarizer)];
    assert!(finish_or_hold(&mut parked, &hold).await.is_empty());
    drop(parked);

    let refused = echo(&summarizer).await.unwrap_err();
    assert_eq!(refused.kind(), CallErrorKind::Unavailable);
    let mut attempts = 0;
    while let Err(error) = echo(&summarizer).await {
        assert_eq!(error.kind(), CallErrorKind::Unavailable);
        attempts += 1;
        assert!(attempts < 100, "the dropped call never released its slot");
        JsFuture::from(delay(10)).await.unwrap();
    }
}

#[wasm_bindgen_test]
async fn consent_granted_after_a_drop_reaches_neither_the_provider_nor_the_guest() {
    let host = FixtureHost::default();
    let (hold, summarizer) = held_summarizer(calls_in_flight(1), host.clone()).await;
    let mut parked = vec![summarize(&summarizer)];
    assert!(finish_or_hold(&mut parked, &hold).await.is_empty());
    drop(parked);
    hold.release();

    let mut attempts = 0;
    while let Err(error) = echo(&summarizer).await {
        assert_eq!(error.kind(), CallErrorKind::Unavailable);
        attempts += 1;
        assert!(attempts < 100, "the dropped guest never settled");
        JsFuture::from(delay(10)).await.unwrap();
    }
    assert_eq!(hold.forwarded(), 0);
    assert_eq!(host.reads(), 0);
    assert_eq!(host.normalizations(), 1);
}

#[wasm_bindgen_test]
async fn a_call_dropped_while_its_guest_reads_a_host_stream_stops_the_read() {
    let host = PoisonHost::default();
    let app = App::builder().engine(calls_in_flight(1)).build().unwrap();
    let streams = app
        .load(
            "streams",
            Component::from_bytes(stream_component()).unwrap(),
        )
        .link(host.clone().provided())
        .await
        .unwrap();
    {
        let reading = streams.call(STREAM_PROBE, "incremental", Vec::new());
        let mut reading = std::pin::pin!(reading);
        let mut settle = JsFuture::from(delay(50));
        poll_fn(|context| {
            assert!(reading.as_mut().poll(context).is_pending());
            if host.advances() == 1 && Pin::new(&mut settle).poll(context).is_ready() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    let echo = || {
        streams.call(
            STREAM_PROBE,
            "echo-bytes",
            vec![Val::Bytes(b"note".to_vec())],
        )
    };
    let mut attempts = 0;
    while let Err(error) = echo().await {
        assert_eq!(error.kind(), CallErrorKind::Unavailable);
        attempts += 1;
        assert!(attempts < 100, "the dropped guest never stopped reading");
        JsFuture::from(delay(10)).await.unwrap();
    }
    let source = host.take_source().unwrap();
    assert_eq!(
        source.write(b"late").await.unwrap_err().to_string(),
        "stream reader is closed"
    );
}

#[derive(Default)]
struct UnfinishedState {
    writer: Option<OutputStreamWriter>,
    audits: usize,
    advances: usize,
    aborts_on_advance: bool,
}

/// Serves `chunks` as a stream that sends one chunk and never finishes, accepts every `poison`,
/// and counts `advance`; when armed, `advance` aborts the stream instead, as a failed source
/// would.
#[derive(Clone, Default)]
struct UnfinishedChunks(Arc<Mutex<UnfinishedState>>);

impl Provider for UnfinishedChunks {
    fn call<'a>(
        &'a self,
        _cx: &'a CallContext,
        call: Call,
    ) -> BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move {
            match call.function() {
                "chunks" => {
                    let (writer, stream) = OutputStream::channel();
                    writer.write(b"first".to_vec()).await?;
                    self.0.lock().unwrap().writer = Some(writer);
                    Ok(call.respond_with(Some(stream.into()))?)
                }
                "poison" => {
                    self.0.lock().unwrap().audits += 1;
                    Ok(call.respond_with(None)?)
                }
                "advance" => {
                    let mut state = self.0.lock().unwrap();
                    if state.aborts_on_advance {
                        if let Some(writer) = state.writer.take() {
                            writer.abort();
                        }
                    } else {
                        state.advances += 1;
                    }
                    Ok(call.respond_with(None)?)
                }
                function => Err(CallError::unavailable(format!("no `{function}`"))),
            }
        })
    }
}

#[wasm_bindgen_test]
async fn a_guest_reading_to_the_end_after_its_call_dropped_reaches_no_provider() {
    let host = UnfinishedChunks::default();
    let app = App::builder().engine(calls_in_flight(1)).build().unwrap();
    let streams = app
        .load(
            "streams",
            Component::from_bytes(stream_component()).unwrap(),
        )
        .link(provided(STREAM_HOST, host.clone()))
        .await
        .unwrap();
    {
        let reading = streams.call(STREAM_PROBE, "poison-streams", Vec::new());
        let mut reading = std::pin::pin!(reading);
        let mut settle = JsFuture::from(delay(50));
        poll_fn(|context| {
            assert!(reading.as_mut().poll(context).is_pending());
            if host.0.lock().unwrap().audits == 1 && Pin::new(&mut settle).poll(context).is_ready()
            {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    let mut attempts = 0;
    while let Err(error) = streams
        .call(
            STREAM_PROBE,
            "echo-bytes",
            vec![Val::Bytes(b"note".to_vec())],
        )
        .await
    {
        assert_eq!(error.kind(), CallErrorKind::Unavailable);
        attempts += 1;
        assert!(attempts < 100, "the dropped guest never settled");
        JsFuture::from(delay(10)).await.unwrap();
    }
    assert_eq!(host.0.lock().unwrap().advances, 0);
}

#[wasm_bindgen_test]
async fn a_host_stream_whose_provider_fails_fails_its_call() {
    let host = UnfinishedChunks::default();
    host.0.lock().unwrap().aborts_on_advance = true;
    let app = App::builder().engine(calls_in_flight(1)).build().unwrap();
    let streams = app
        .load(
            "streams",
            Component::from_bytes(stream_component()).unwrap(),
        )
        .link(provided(STREAM_HOST, host.clone()))
        .await
        .unwrap();

    let error = streams
        .call(STREAM_PROBE, "incremental", Vec::new())
        .await
        .unwrap_err();

    assert_eq!(error.kind(), CallErrorKind::Trap);
    assert!(error.to_string().contains("aborted"), "{error}");
    let echoed = streams
        .call(
            STREAM_PROBE,
            "echo-bytes",
            vec![Val::Bytes(b"note".to_vec())],
        )
        .await
        .unwrap();
    assert_eq!(echoed, [Val::Bytes(b"note".to_vec())]);
}

#[wasm_bindgen_test]
async fn parked_dropped_calls_fill_the_limit() {
    let (hold, summarizer) = held_summarizer(calls_in_flight(3), FixtureHost::default()).await;
    let mut parked = (0..3).map(|_| summarize(&summarizer)).collect();
    assert!(finish_or_hold(&mut parked, &hold).await.is_empty());
    drop(parked);

    let error = echo(&summarizer).await.unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(
        error.to_string().contains("limit of 3 calls in flight"),
        "{error}"
    );
}

fn echo(summarizer: &Loaded) -> PendingCall<'_> {
    Box::pin(summarizer.call(SUMMARIZER, "echo", vec![sample_note()]))
}

#[wasm_bindgen_test]
async fn a_returned_host_stream_does_not_hold_its_slot() {
    let app = App::builder().engine(calls_in_flight(1)).build().unwrap();
    let streams = app
        .load(
            "streams",
            Component::from_bytes(stream_component()).unwrap(),
        )
        .link(StreamHost::default().provided())
        .await
        .unwrap();
    let mut returned = streams
        .call(STREAM_PROBE, "return-host", Vec::new())
        .await
        .unwrap();
    let stream = InputStream::try_from(returned.remove(0)).unwrap();

    let echoed = streams
        .call(
            STREAM_PROBE,
            "echo-bytes",
            vec![Val::Bytes(b"note".to_vec())],
        )
        .await
        .unwrap();
    assert_eq!(echoed, [Val::Bytes(b"note".to_vec())]);
    assert_eq!(stream.read_all().await.unwrap(), b"Have a good day.");
}

#[wasm_bindgen_test]
async fn calls_between_components_share_their_callers_slot() {
    let (hold, writer, _translator) = held_writer(calls_in_flight(3)).await;
    let mut calls = (0..3).map(|_| write(&writer)).collect();

    assert!(finish_or_hold(&mut calls, &hold).await.is_empty());
    hold.release();
    for result in join_all(calls).await {
        let values = result.unwrap();
        let [Val::String(text)] = values.as_slice() else {
            panic!("expected one string");
        };
        assert!(text.starts_with("host: draft"), "{text}");
    }
}

async fn cycle_app(limit: usize, starts_fresh_calls: bool, max_call_depth: usize) -> Loaded {
    let cycle_back = CycleBack {
        starts_fresh_calls,
        ..CycleBack::default()
    };
    let app = App::builder()
        .engine(calls_in_flight(limit))
        .max_call_depth(max_call_depth)
        .build()
        .unwrap();
    let b = app
        .load("b", Component::from_bytes(cycle_b_component()).unwrap())
        .link(provided(CYCLE_A, cycle_back.clone()))
        .await
        .unwrap();
    let a = app
        .load("a", Component::from_bytes(cycle_a_component()).unwrap())
        .link_component(&b)
        .await
        .unwrap();
    *cycle_back.target.borrow_mut() = Some(a.get::<CycleA>().unwrap());
    a
}

async fn recurse(a: &Loaded, max: u32) -> Result<Vals, CallError> {
    a.call(CYCLE_A, "recurse", vec![Val::U32(0), Val::U32(max)])
        .await
}

async fn cycle(limit: usize, starts_fresh_calls: bool) -> Result<Vals, CallError> {
    recurse(&cycle_app(limit, starts_fresh_calls, 64).await, 2).await
}

#[wasm_bindgen_test]
async fn a_host_continuing_a_call_shares_its_slot() {
    assert_eq!(cycle(1, false).await.unwrap(), [Val::from("a1>b>a1")]);
}

#[wasm_bindgen_test]
async fn a_host_starting_a_fresh_call_takes_a_new_slot() {
    let error = cycle(1, true).await.unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(
        error.to_string().contains("limit of 1 calls in flight"),
        "{error}"
    );
    assert_eq!(cycle(2, true).await.unwrap(), [Val::from("a1>b>a1")]);
}

#[wasm_bindgen_test]
async fn a_nested_call_refused_by_the_depth_limit_frees_the_outer_slot() {
    let a = cycle_app(1, false, 1).await;
    let error = recurse(&a, 5).await.unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.to_string(), "maximum call depth of 1 exceeded");
    assert_eq!(recurse(&a, 0).await.unwrap(), [Val::from("a1")]);
}

async fn summarize_while_instantiations_fail(
    count: u32,
    error: JsValue,
) -> Result<Vals, CallError> {
    let (hold, summarizer) = held_summarizer(calls_in_flight(1), FixtureHost::default()).await;
    hold.release();
    let _failing = FailingInstantiations::start(count, error);
    summarize(&summarizer).await
}

#[wasm_bindgen_test]
async fn instantiation_out_of_memory_is_unavailable() {
    let chromium = js_sys::RangeError::new(
        "WebAssembly.instantiate(): Out of memory: Cannot allocate Wasm memory for new instance",
    );
    for (error, reported) in [
        (JsValue::from(chromium), "Cannot allocate Wasm memory"),
        (
            js_sys::RangeError::new("could not reserve memory").into(),
            "could not reserve memory",
        ),
        (JsValue::from_str("out of memory"), "(out of memory)"),
    ] {
        let error = summarize_while_instantiations_fail(u32::MAX, error)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), CallErrorKind::Unavailable);
        let message = error.to_string();
        assert!(
            message.starts_with(&format!(
                "browser engine ran out of WebAssembly memory for a call to \
                 `{SUMMARIZER}.summarize` of component `summarizer`"
            )),
            "{message}"
        );
        assert!(message.contains(reported), "{message}");
    }
}

#[wasm_bindgen_test]
async fn other_instantiation_failures_stay_traps() {
    let error = summarize_while_instantiations_fail(1, js_sys::Error::new("link failed").into())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Trap);
}

#[wasm_bindgen_test]
async fn instantiation_retries_while_memory_is_reclaimed() {
    let values = summarize_while_instantiations_fail(3, JsValue::from_str("out of memory"))
        .await
        .unwrap();
    assert_eq!(values, [sample_summary()]);
}

#[wasm_bindgen_test]
async fn instantiation_retries_are_bounded() {
    let started = js_sys::Date::now();
    let error = summarize_while_instantiations_fail(u32::MAX, JsValue::from_str("out of memory"))
        .await
        .unwrap_err();
    let elapsed = js_sys::Date::now() - started;

    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(
        attempted_instantiations() <= 11,
        "{}",
        attempted_instantiations()
    );
    assert!(elapsed < 1000.0, "{elapsed} ms");
}

const DEFAULT_MAX_CALLS_IN_FLIGHT: usize = 32;

/// Chromium frees the memory of finished calls late, so a burst can get this refusal even under
/// the limit; any other error, and any trap, still fails a stress run.
fn ran_out_of_memory(error: &CallError) -> bool {
    error.kind() == CallErrorKind::Unavailable
        && error.message().contains("ran out of WebAssembly memory")
}

#[wasm_bindgen_test]
async fn callers_past_the_default_limit_see_only_refusals() {
    let callers = DEFAULT_MAX_CALLS_IN_FLIGHT + 8;
    let (hold, writer, _translator) = held_writer(JcoEngine::new()).await;
    let mut calls = (0..callers).map(|_| write(&writer)).collect();

    let refused = finish_or_hold(&mut calls, &hold).await;
    assert_eq!(hold.entered(), DEFAULT_MAX_CALLS_IN_FLIGHT);
    assert_eq!(refused.len(), callers - DEFAULT_MAX_CALLS_IN_FLIGHT);
    for error in &refused {
        assert_eq!(error.kind(), CallErrorKind::Unavailable, "{error}");
        assert!(
            error.to_string().contains(&format!(
                "limit of {DEFAULT_MAX_CALLS_IN_FLIGHT} calls in flight"
            )),
            "{error}"
        );
    }
    hold.release();
    assert!(join_all(calls).await.iter().all(Result::is_ok));
}

async fn held_writer(engine: JcoEngine) -> (HoldImport, Loaded, Loaded) {
    let hold = HoldImport::new("decorate");
    let app = App::builder()
        .engine(engine)
        .middleware(hold.clone())
        .build()
        .unwrap();
    let translator = app
        .load(
            "translator",
            Component::from_bytes(translator_component()).unwrap(),
        )
        .link(RoutedHost::default().provided())
        .await
        .unwrap();
    let writer = app
        .load("writer", Component::from_bytes(writer_component()).unwrap())
        .link_component(&translator)
        .await
        .unwrap();
    (hold, writer, translator)
}

fn write(writer: &Loaded) -> PendingCall<'_> {
    Box::pin(writer.call(WRITER, "write", vec![Val::from("draft")]))
}

#[wasm_bindgen_test]
#[ignore = "measures the browser; run it explicitly with --include-ignored"]
fn live_webassembly_memory_cap() {
    let memories = count_live_memories(4096);
    wasm_bindgen_test::console_log!("live WebAssembly memories a page holds: {memories}");
    assert!(memories > DEFAULT_MAX_CALLS_IN_FLIGHT.try_into().unwrap());
}
