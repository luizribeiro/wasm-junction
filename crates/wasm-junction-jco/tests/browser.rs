//! Browser-only engine and JavaScript Promise Integration tests.

#![cfg(target_family = "wasm")]

mod support;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use js_sys::Uint8Array;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};
use wasm_encoder::{CodeSection, EntityType, ExportKind, ExportSection, Function, FunctionSection};
use wasm_encoder::{ImportSection, Instruction, Module, TypeSection, ValType as WasmValType};
use wasm_junction::__engine::{
    Engine, ImportDispatcher, InvocationContext, WASI_HTTP_PROVIDER_NAME, WASI_PROVIDER_NAME,
    import_dispatcher,
};
use wasm_junction::__private::{Provider, provided, provided_with_signatures};
use wasm_junction::{
    App, BoxFuture, Call, CallContext, CallError, CallErrorKind, Component, LifecycleError, Loaded,
    Middleware, Next, Resource, Response, Signature, TrapCode, Val, ValType, Vals,
};
use wasm_junction_conformance::{
    CYCLE_A, CYCLE_B, DECORATION, DISPATCH_RUNNER, Fixture, FixtureHost, RESOURCE_CLIENT,
    ReloadHost, ResourceHost, RoutedFixture, RoutedHost, SUMMARIZER, TRANSLATOR, TRAP_PROBE,
    WRITER, component, cycle_a_component, cycle_b_component, dispatch_component,
    reload_v1_component, reload_v2_component, resource_component, run_default,
    run_host_owned_resource_lending, run_incompatible_resource_versions,
    run_lent_borrow_bound_to_issuer, run_middleware_calling_the_app_while_a_call_waits,
    run_newer_guest_on_older_provider, run_older_guest_on_newer_provider,
    run_older_guest_with_newer_resources, run_provider_continuing_its_invocation,
    run_provider_starting_a_fresh_invocation, run_rerouted_result_type, run_resource_refusal,
    run_resources, run_rewritten_result, run_routed, run_session_refusals_drop_at_issuer,
    run_session_refused_after_opening, run_session_signing, run_settled_export_handles,
    run_typed_handles_across_releases, run_unavailable_interface, run_unavailable_resources,
    sample_note, sample_summary, translator_component, trap_component, writer_component,
};
use wasm_junction_conformance::{
    run_given_host_values, run_host_value_results_by_issuer, run_host_values_of_failed_calls,
    run_lent_host_values, run_returned_host_values, run_unconsumed_host_values,
};
use wasm_junction_jco::JcoEngine;
use wit_component::{ComponentEncoder, StringEncoding, dummy_module, embed_component_metadata};
use wit_parser::{ManglingAndAbi, Resolve};

use support::{
    CycleA, CycleBack, DEFAULT_MAX_CALLS_IN_FLIGHT, count_live_memories, delay, jspi_smoke,
};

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
async fn typed_calls_give_host_values_to_guests() {
    run_given_host_values(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn host_values_a_call_never_consumes_are_dropped_once() {
    run_unconsumed_host_values(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn host_values_of_calls_that_fail_before_the_guest_are_dropped() {
    run_host_values_of_failed_calls(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn typed_calls_lend_host_values_for_one_call() {
    run_lent_host_values(JcoEngine::new(), false).await.unwrap();
}

#[wasm_bindgen_test]
async fn typed_calls_take_returned_host_values_back() {
    run_returned_host_values(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn host_value_results_come_back_from_their_issuer() {
    run_host_value_results_by_issuer(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn export_handles_middleware_strands_are_dropped_within_the_call() {
    run_settled_export_handles(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn refused_resource_call_defers_the_drop_to_cleanup() {
    run_resource_refusal(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn unavailable_interface_refuses_only_the_calls_into_it() {
    run_unavailable_interface(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn unavailable_interface_refuses_its_resources() {
    run_unavailable_resources(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn host_sessions_reach_their_provider_across_a_gate() {
    run_session_signing(JcoEngine::new()).await.unwrap();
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
        .call(RESOURCE_CLIENT, "round-trip", vec![Val::Resource(file)])
        .await
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert!(
        error
            .to_string()
            .contains("does not match the resource type")
    );
    assert_eq!(host.active_resources(), 0);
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

#[wasm_bindgen_test]
async fn middleware_can_call_the_app_while_a_call_waits_in_it() {
    run_middleware_calling_the_app_while_a_call_waits(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn a_provider_continuing_its_invocation_passes_on_the_caller_session() {
    run_provider_continuing_its_invocation(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn a_provider_starting_a_fresh_invocation_is_detected() {
    run_provider_starting_a_fresh_invocation(JcoEngine::new())
        .await
        .unwrap();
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

#[wasm_bindgen_test]
#[ignore = "measures the browser; run it explicitly with --include-ignored"]
fn live_webassembly_memory_cap() {
    let memories = count_live_memories(4096);
    wasm_bindgen_test::console_log!("live WebAssembly memories a page holds: {memories}");
    assert!(memories > DEFAULT_MAX_CALLS_IN_FLIGHT.try_into().unwrap());
}

#[wasm_bindgen_test]
async fn older_guest_links_to_a_newer_compatible_provider() {
    run_older_guest_on_newer_provider(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn newer_guest_is_refused_by_an_older_provider() {
    run_newer_guest_on_older_provider(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn older_guest_uses_resources_of_a_newer_compatible_provider() {
    run_older_guest_with_newer_resources(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn resources_of_an_incompatible_release_are_refused() {
    run_incompatible_resource_versions(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn typed_handles_check_every_function_across_releases() {
    run_typed_handles_across_releases(JcoEngine::new())
        .await
        .unwrap();
}
