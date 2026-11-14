//! Browser tests of reloads, relinks and unloads, including with calls in flight.

#![cfg(target_family = "wasm")]

mod support;

use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::task::Poll;

use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};
use wasm_encoder::{
    CodeSection, Component as EncodedComponent, Function, FunctionSection, Instruction,
    MemorySection, MemoryType, Module, ModuleSection, TypeSection,
};
use wasm_junction::__engine::WASI_PROVIDER_NAME;
use wasm_junction::{App, CallError, Component, LifecycleError, Val};
use wasm_junction_conformance::{
    FixtureHost, ReloadGreeter, ReloadHost, SUMMARIZER, Trace, component, reload_v1_component,
    reload_v2_component, reload_v3_component, run_chain_relink_then_unload,
    run_component_link_signature_mismatch, run_consumer_reload_signature_mismatch, run_cycle,
    run_dropped_reload, run_failed_relinks, run_failed_reloads, run_forced_break_and_heal,
    run_forced_reload_while_parked_before_instantiation, run_many_parked_async_calls_then_unload,
    run_many_parked_sync_calls_then_unload, run_name_reuse_during_call,
    run_parked_hop_keeps_its_link_across_a_relink, run_parked_hop_to_unloaded_component,
    run_parked_host_call_to_unloaded_component, run_pinned_caller_imports,
    run_pinned_import_signature, run_relink, run_relink_refusal, run_relink_signature_validation,
    run_reload, run_reload_between_imports, run_reload_function_shape_change,
    run_reload_while_parked_before_instantiation, run_session_bound_to_issuer,
    run_session_cleanup_after_link_removed, run_typed_handles,
};
use wasm_junction_jco::JcoEngine;

use support::TrackingEngine;

wasm_bindgen_test_configure!(run_in_dedicated_worker);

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
async fn reload_scenario_matches_the_engine_neutral_trace() {
    run_reload(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn later_import_sees_target_reload_mid_call() {
    run_reload_between_imports(JcoEngine::new()).await.unwrap();
}

#[wasm_bindgen_test]
async fn resource_handle_bound_to_issuing_provider_after_relink() {
    run_session_bound_to_issuer(JcoEngine::new()).await.unwrap();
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
    let app = App::builder()
        .__custom_engine(engine.clone())
        .build()
        .unwrap();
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
