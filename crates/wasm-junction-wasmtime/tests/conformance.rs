//! End-to-end conformance checks for the native engine.

#[cfg(feature = "wasi")]
#[path = "support/test_directory.rs"]
mod test_directory;

use std::future::{Future, IntoFuture, poll_fn};
use std::pin::Pin;
#[cfg(feature = "wasi")]
use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

#[cfg(feature = "wasi")]
use test_directory::TestDirectory;
use wasm_junction::__engine::{
    CompiledComponent, Engine, ImportDispatcher, InvocationContext, import_dispatcher,
};
use wasm_junction::__private::{Handle, Provider, provided, provided_with_signatures};
#[cfg(feature = "wasi")]
use wasm_junction::Caller;
use wasm_junction::{
    App, BoxFuture, Call, CallContext, CallError, CallErrorKind, Component, EngineError,
    InterfaceHandle, LifecycleError, Loaded, Middleware, Next, Resource, Response, Signature,
    TrapCode, Val, ValType, Vals,
};
use wasm_junction_conformance::{
    CYCLE_A, CYCLE_B, ConsentGate, DECORATION, Fixture, FixtureHost, ForcedUnloadEnd,
    LifecycleStressShape, NOTES, RELOAD_GREETER, RESOURCE_CLIENT, RESOURCE_HOST, ReloadGreeter,
    ReloadHost, ResourceHost, RoutedFixture, RoutedHost, SUMMARIZER, TRAP_PROBE, Trace, WRITER,
    component, cycle_a_component, cycle_b_component, reload_v1_component, reload_v2_component,
    reload_v3_component, resource_component, run, run_chain_relink_then_unload,
    run_component_link_signature_mismatch, run_consent_gate,
    run_consumer_reload_signature_mismatch, run_cycle, run_dropped_call,
    run_dropped_call_awaited_by_a_provider, run_dropped_call_cancelling_a_kept_nested_call,
    run_dropped_call_into_a_reloaded_component, run_dropped_nested_call, run_dropped_reload,
    run_dropped_session_holder, run_dropped_sessions_in_flight,
    run_dropped_stream_reader_after_reload, run_dropped_stream_transfer, run_failed_relinks,
    run_failed_reloads, run_forced_break_and_heal,
    run_forced_reload_while_parked_before_instantiation, run_guest_abandoned_import,
    run_guest_resource_forgery, run_host_owned_resource_lending,
    run_incompatible_resource_versions, run_lent_borrow_bound_to_issuer,
    run_many_parked_async_calls, run_many_parked_async_calls_then_unload,
    run_many_parked_sync_calls, run_many_parked_sync_calls_then_unload,
    run_middleware_calling_the_app_while_a_call_waits, run_name_reuse_during_call,
    run_newer_guest_on_older_provider, run_older_guest_on_newer_provider,
    run_older_guest_with_newer_resources, run_parked_hop_keeps_its_link_across_a_relink,
    run_parked_hop_to_unloaded_component, run_parked_host_call_to_unloaded_component,
    run_pinned_caller_imports, run_pinned_import_signature, run_provider_continuing_its_invocation,
    run_provider_starting_a_fresh_invocation, run_relink, run_relink_refusal,
    run_relink_signature_validation, run_reload, run_reload_all_atomicity,
    run_reload_between_imports, run_reload_function_shape_change,
    run_reload_while_parked_before_instantiation, run_rerouted_result_type, run_resource_refusal,
    run_resources, run_rewritten_result, run_routed, run_session_bound_to_issuer,
    run_session_cleanup_after_link_removed, run_session_refusals_drop_at_issuer,
    run_session_refused_after_opening, run_session_signing, run_settled_export_handles,
    run_stored_next_after_outer_drop, run_stored_next_after_outer_drop_and_unload,
    run_stream_across_forced_unload, run_typed_handles, run_typed_handles_across_releases,
    run_unavailable_interface, run_unavailable_resources, sample_note, translator_component,
    trap_component, writer_component,
};
use wasm_junction_conformance::{
    run_given_host_values, run_host_value_results_by_issuer, run_host_values_of_failed_calls,
    run_lent_host_values, run_returned_host_values, run_unconsumed_host_values,
};
use wasm_junction_wasmtime::WasmtimeEngine;

// Scenarios compile components inside this window, which can take tens of seconds on a loaded
// machine; a deadlock never finishes, so a generous limit loses nothing.
const DEADLOCK_TIMEOUT: Duration = Duration::from_secs(180);

#[cfg(feature = "wasi")]
const WASI_COMPONENT: &[u8] = wasm_junction_test_guests::WASI_TEST;
#[cfg(feature = "wasi")]
const WASI_ROUTE_COMPONENT: &[u8] = wasm_junction_test_guests::WASI_ROUTE_TEST;
#[cfg(feature = "wasi")]
const ENVIRONMENT: &str = "test:wasi/environment@0.1.0";
#[cfg(feature = "wasi")]
const WASI_ENVIRONMENT: &str = "wasi:cli/environment@0.2.12";
#[cfg(feature = "wasi")]
const WALL_CLOCK: &str = "wasi:clocks/wall-clock@0.2.12";
#[cfg(feature = "wasi")]
const MONOTONIC_CLOCK: &str = "wasi:clocks/monotonic-clock@0.2.12";
#[cfg(feature = "wasi")]
const ROUTE_GATE: &str = "test:wasi-route/gate@0.1.0";
#[cfg(feature = "wasi")]
const ROUTE_AGENT: &str = "test:wasi-route/agent@0.1.0";

struct ThreadWake(std::thread::Thread);

impl Wake for ThreadWake {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on<F: IntoFuture>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future.into_future());
    let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::park(),
        }
    }
}

fn loaded(engine: &WasmtimeEngine) -> Fixture {
    block_on(Fixture::new(engine.clone())).unwrap()
}

fn call_resource_host(component: &Loaded, function: &str, args: Vals) -> Vals {
    block_on(ImportDispatcher::call(
        &*import_dispatcher(component).unwrap(),
        InvocationContext::default(),
        Arc::from("resource-client"),
        Arc::from(RESOURCE_HOST),
        Arc::from(function),
        args,
    ))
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

#[test]
fn successful_scenario_matches_the_engine_neutral_trace() {
    block_on(run(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn consent_gate_releases_before_the_provider_runs() {
    block_on(run_consent_gate(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn a_call_dropped_while_its_import_waits_ends_cancelled_and_never_reads() {
    block_on(run_dropped_call(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn a_call_dropped_mid_stream_aborts_the_stream_its_host_kept() {
    block_on(run_dropped_stream_transfer(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn a_call_dropped_while_its_guest_holds_a_session_drops_it_once() {
    block_on(run_dropped_session_holder(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn a_call_dropped_with_a_session_in_flight_drops_it_once() {
    block_on(run_dropped_sessions_in_flight(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn a_session_refused_after_it_was_opened_is_dropped_once() {
    block_on(run_session_refused_after_opening(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn a_dropped_call_ends_the_component_it_called_first() {
    block_on(run_dropped_nested_call(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn a_dropped_call_cancels_the_call_its_provider_awaits_first() {
    block_on(run_dropped_call_awaited_by_a_provider(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn a_dropped_call_cancels_the_nested_call_its_provider_kept() {
    block_on(run_dropped_call_cancelling_a_kept_nested_call(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn many_parked_sync_calls_drop_while_others_complete() {
    block_on(run_many_parked_sync_calls(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn many_parked_async_calls_drop_while_others_complete() {
    block_on(run_many_parked_async_calls(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn middleware_can_call_the_app_while_a_call_waits_in_it() {
    block_on(run_middleware_calling_the_app_while_a_call_waits(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn a_provider_continuing_its_invocation_passes_on_the_caller_session() {
    block_on(run_provider_continuing_its_invocation(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn a_provider_starting_a_fresh_invocation_is_detected() {
    block_on(run_provider_starting_a_fresh_invocation(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn an_import_the_guest_cancels_is_dropped_before_the_guest_carries_on() {
    block_on(run_guest_abandoned_import(WasmtimeEngine::new().unwrap())).unwrap();
}

struct UncalledProvider;

#[cfg(feature = "wasi")]
struct OpenGateProvider;

#[cfg(feature = "wasi")]
impl Provider for OpenGateProvider {
    fn call<'a>(
        &'a self,
        _context: &'a CallContext,
        call: Call,
    ) -> BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move { Ok(call.respond_with(None)?) })
    }
}

impl Provider for UncalledProvider {
    fn call<'a>(
        &'a self,
        _context: &'a CallContext,
        _call: Call,
    ) -> BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async { unreachable!() })
    }
}

#[test]
fn real_component_signature_mismatch_is_refused_at_load() {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let provided = provided_with_signatures(
        NOTES,
        UncalledProvider,
        [Arc::new(Signature::new(
            NOTES,
            "normalize",
            false,
            [(Arc::from("value"), ValType::String)],
            Some(ValType::String),
        ))],
    );

    let error = block_on(
        app.load("summarizer", Component::from_bytes(component()).unwrap())
            .link(provided)
            .into_future(),
    )
    .unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::SignatureMismatch {
            ref interface,
            ref function,
            ref parameter,
            ..
        } if interface == NOTES && function == "normalize" && parameter == "value"
    ));
}

#[test]
fn routed_scenario_matches_the_engine_neutral_trace() {
    block_on(run_routed(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn conformance_relink_scenario_with_trace() {
    block_on(run_relink(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn relink_checks_provider_signatures() {
    block_on(run_relink_signature_validation(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn component_link_signature_mismatch() {
    block_on(run_component_link_signature_mismatch(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn older_guest_links_to_a_newer_compatible_provider() {
    block_on(run_older_guest_on_newer_provider(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn newer_guest_is_refused_by_an_older_provider() {
    block_on(run_newer_guest_on_older_provider(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn older_guest_uses_resources_of_a_newer_compatible_provider() {
    block_on(run_older_guest_with_newer_resources(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn resources_of_an_incompatible_release_are_refused() {
    block_on(run_incompatible_resource_versions(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn typed_handles_check_every_function_across_releases() {
    block_on(run_typed_handles_across_releases(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn failed_relink_is_atomic_and_silent() {
    block_on(run_failed_relinks(
        WasmtimeEngine::new().unwrap(),
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn revoke_with_deny_all_provider_mid_call() {
    block_on(run_relink_refusal(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn refused_resource_call_defers_the_drop_to_cleanup() {
    block_on(run_resource_refusal(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn unavailable_interface_refuses_only_the_calls_into_it() {
    block_on(run_unavailable_interface(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn unavailable_interface_refuses_its_resources() {
    block_on(run_unavailable_resources(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn reload_scenario_progresses_on_a_current_thread_runtime() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let engine = WasmtimeEngine::new().unwrap();
    let (sender, receiver) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        sender.send(runtime.block_on(run_reload(engine))).unwrap();
    });
    receiver
        .recv_timeout(DEADLOCK_TIMEOUT)
        .expect("reload scenario deadlocked")
        .unwrap();
    worker.join().unwrap();
}

#[test]
fn later_import_sees_target_reload_mid_call() {
    block_on(run_reload_between_imports(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn pinned_call_uses_its_own_import_signatures() {
    block_on(run_pinned_import_signature(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn pinned_caller_imports_after_own_reload_drops_import() {
    block_on(run_pinned_caller_imports(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn in_flight_caller_rejects_links_from_reused_name() {
    block_on(run_name_reuse_during_call(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn host_sessions_reach_their_provider_across_a_gate() {
    block_on(run_session_signing(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn resource_handle_bound_to_issuing_provider_after_relink() {
    block_on(run_session_bound_to_issuer(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn refused_sessions_are_dropped_at_their_issuer() {
    block_on(run_session_refusals_drop_at_issuer(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn a_rerouted_result_of_another_type_traps_when_lowered_into_the_guest() {
    let error = block_on(run_rerouted_result_type(WasmtimeEngine::new().unwrap())).unwrap();

    assert_eq!(error.message(), "type mismatch: expected result, found u32");
    assert_eq!(error.trap_code(), None, "{error:?}");
    assert!(error.backtrace().is_some(), "{error:?}");
}

#[test]
fn a_rewritten_result_reaches_outer_middleware_and_both_callers() {
    block_on(run_rewritten_result(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn lent_borrow_stays_bound_to_its_issuer() {
    block_on(run_lent_borrow_bound_to_issuer(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn resource_cleanup_after_reload_or_unload_removes_the_link() {
    block_on(run_session_cleanup_after_link_removed(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn parked_hop_target_force_unloaded_before_instantiation() {
    block_on(run_parked_hop_to_unloaded_component(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn host_call_parked_in_middleware_then_force_unload() {
    block_on(run_parked_host_call_to_unloaded_component(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn many_parked_sync_calls_then_force_unload() {
    block_on(run_many_parked_sync_calls_then_unload(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn many_parked_async_calls_then_force_unload() {
    block_on(run_many_parked_async_calls_then_unload(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn reload_while_call_parked_before_instantiation() {
    block_on(run_reload_while_parked_before_instantiation(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn forced_reload_while_call_parked_before_instantiation() {
    block_on(run_forced_reload_while_parked_before_instantiation(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn nested_drop_order_with_reloaded_callee() {
    block_on(run_dropped_call_into_a_reloaded_component(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn stored_next_run_after_outer_drop() {
    block_on(run_stored_next_after_outer_drop(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn stored_next_run_after_outer_drop_and_unload() {
    block_on(run_stored_next_after_outer_drop_and_unload(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn stream_read_across_forced_unload_aborts() {
    let end = block_on(run_stream_across_forced_unload(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
    assert_eq!(end, ForcedUnloadEnd::Aborted);
}

#[test]
fn dropped_stream_reader_frees_the_replaced_version() {
    block_on(run_dropped_stream_reader_after_reload(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn parked_hop_keeps_its_link_across_a_relink() {
    block_on(run_parked_hop_keeps_its_link_across_a_relink(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn chain_relink_middle_while_in_flight() {
    block_on(run_chain_relink_then_unload(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn reload_all_is_atomic_on_signature_mismatch() {
    block_on(run_reload_all_atomicity(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn relink_closes_cycle_then_unload_needs_force() {
    block_on(run_cycle(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn dropped_reload_future_changes_nothing() {
    block_on(run_dropped_reload(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn typed_handles_across_reload_and_forced_break() {
    block_on(run_typed_handles(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn reload_changing_function_shape_is_refused_under_live_handles() {
    block_on(run_reload_function_shape_change(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn consumer_reload_signature_mismatch_is_atomic_and_silent() {
    block_on(run_consumer_reload_signature_mismatch(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn forced_break_then_heal_and_dangling_dependents() {
    block_on(run_forced_break_and_heal(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn failed_reload_leaves_old_version_and_emits_nothing() {
    let invalid = Component::from_bytes([
        0, 97, 115, 109, 13, 0, 1, 0, 1, 14, 0, 97, 115, 109, 1, 0, 0, 0, 5, 4, 1, 3, 0, 1,
    ])
    .unwrap();
    block_on(run_failed_reloads(
        WasmtimeEngine::new().unwrap(),
        invalid,
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn call_completes_while_reload_compiles_on_a_current_thread_runtime() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let greeter = runtime
        .block_on(
            app.load(
                "greeter",
                Component::from_bytes(reload_v1_component()).unwrap(),
            )
            .link(ReloadHost::default().provided())
            .into_future(),
        )
        .unwrap();

    let (sender, receiver) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = runtime.block_on(async {
            let reload = greeter
                .reload(Component::from_bytes(reload_v2_component()).unwrap())
                .into_future();
            let mut reload = std::pin::pin!(reload);
            poll_fn(|context| match reload.as_mut().poll(context) {
                Poll::Pending => Poll::Ready(()),
                Poll::Ready(result) => panic!("reload did not suspend: {result:?}"),
            })
            .await;
            let output = greeter
                .call(RELOAD_GREETER, "greet", vec![Val::from("Ada")])
                .await
                .map_err(|error| error.to_string())?;
            reload.await.map_err(|error| error.to_string())?;
            Ok::<_, String>(output)
        });
        sender.send(result).unwrap();
    });
    let output = receiver
        .recv_timeout(DEADLOCK_TIMEOUT)
        .expect("concurrent reload deadlocked")
        .unwrap();
    worker.join().unwrap();
    assert_eq!(output, [Val::from("v1: hello, Ada")]);
}

#[derive(Clone)]
struct TrackingEngine {
    inner: WasmtimeEngine,
    compiled: Arc<Mutex<Vec<Weak<dyn CompiledComponent>>>>,
}

impl TrackingEngine {
    fn new() -> Self {
        Self {
            inner: WasmtimeEngine::new().unwrap(),
            compiled: Arc::default(),
        }
    }

    fn compilation(&self, index: usize) -> Weak<dyn CompiledComponent> {
        self.compiled.lock().unwrap()[index].clone()
    }
}

impl Engine for TrackingEngine {
    fn provider_interfaces(&self, provider: &str) -> Option<&'static [&'static str]> {
        self.inner.provider_interfaces(provider)
    }

    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
        Box::pin(async move {
            let compiled = self.inner.compile(bytes).await?;
            self.compiled
                .lock()
                .unwrap()
                .push(Arc::downgrade(&compiled));
            Ok(compiled)
        })
    }
}

async fn park_slow_call<'a>(
    greeter: &'a ReloadGreeter,
    host: &ReloadHost,
    name: &'a str,
) -> Pin<Box<dyn Future<Output = Result<String, CallError>> + 'a>> {
    let mut call = Box::pin(greeter.greet_slow(name));
    poll_fn(|context| match call.as_mut().poll(context) {
        Poll::Pending if host.entered() => Poll::Ready(()),
        Poll::Pending => Poll::Pending,
        Poll::Ready(result) => panic!("slow call ended early: {result:?}"),
    })
    .await;
    call
}

#[test]
fn repeated_reloads_with_calls_pinned_to_each() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let engine = TrackingEngine::new();
    let (sender, receiver) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let generations = runtime.block_on(async {
            let first_host = ReloadHost::default();
            let second_host = ReloadHost::default();
            let third_host = ReloadHost::default();
            let trace = Trace::default();
            let app = App::builder()
                .__custom_engine(engine.clone())
                .middleware(trace.clone())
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
            loaded.relink(third_host.provided()).unwrap();
            loaded
                .reload(Component::from_bytes(reload_v3_component()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                loaded
                    .call(RELOAD_GREETER, "greet", vec![Val::from("Cy")])
                    .await
                    .unwrap(),
                [Val::from("v3: hello, Cy")]
            );

            let first_generation = engine.compilation(0);
            let second_generation = engine.compilation(1);
            assert!(first_generation.upgrade().is_some());
            assert!(second_generation.upgrade().is_some());
            second_host.release();
            assert_eq!(second.await.unwrap(), "v2: hello, Bob");
            assert!(second_generation.upgrade().is_none());
            first_host.release();
            assert_eq!(first.await.unwrap(), "v1: hello, Ada");
            assert!(first_generation.upgrade().is_none());

            for index in 0..50 {
                let bytes = if index % 2 == 0 {
                    reload_v1_component()
                } else {
                    reload_v2_component()
                };
                loaded
                    .reload(Component::from_bytes(bytes).unwrap())
                    .await
                    .unwrap();
            }
            let generations = (0..53)
                .map(|index| engine.compilation(index))
                .collect::<Vec<_>>();
            assert!(
                generations[..52]
                    .iter()
                    .all(|weak| weak.upgrade().is_none())
            );
            assert!(generations[52].upgrade().is_some());
            let entries = trace.entries();
            assert_eq!(
                entries
                    .iter()
                    .filter(|entry| entry.as_str() == "invocation start greeter")
                    .count(),
                3
            );
            assert_eq!(
                entries
                    .iter()
                    .filter(|entry| entry.as_str() == "invocation end greeter")
                    .count(),
                3
            );
            generations
        });
        sender.send(generations).unwrap();
    });
    let generations = receiver
        .recv_timeout(DEADLOCK_TIMEOUT)
        .expect("generation retirement deadlocked");
    worker.join().unwrap();
    assert!(generations.iter().all(|weak| weak.upgrade().is_none()));
}

#[test]
fn host_resource_calls_cross_middleware_and_the_engine() {
    block_on(run_resources(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn typed_calls_give_host_values_to_guests() {
    block_on(run_given_host_values(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn host_values_a_call_never_consumes_are_dropped_once() {
    block_on(run_unconsumed_host_values(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn host_values_of_calls_that_fail_before_the_guest_are_dropped() {
    block_on(run_host_values_of_failed_calls(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn typed_calls_lend_host_values_for_one_call() {
    block_on(run_lent_host_values(WasmtimeEngine::new().unwrap(), true)).unwrap();
}

#[test]
fn typed_calls_take_returned_host_values_back() {
    block_on(run_returned_host_values(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn host_value_results_come_back_from_their_issuer() {
    block_on(run_host_value_results_by_issuer(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn export_handles_middleware_strands_are_dropped_within_the_call() {
    block_on(run_settled_export_handles(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn hosts_can_lend_owned_resources_to_another_component() {
    block_on(run_host_owned_resource_lending(
        WasmtimeEngine::new().unwrap(),
    ))
    .unwrap();
}

#[test]
fn guests_cannot_use_resource_handles_they_do_not_hold() {
    block_on(run_guest_resource_forgery(WasmtimeEngine::new().unwrap())).unwrap();
}

#[test]
fn completed_invocation_cleans_up_retained_host_resources() {
    let host = ResourceHost::default();
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let component = Component::from_bytes(resource_component()).unwrap();
    let component = block_on(
        app.load("resource-client", component)
            .link(host.clone().provided()),
    )
    .unwrap();
    let result = block_on(component.call(RESOURCE_CLIENT, "retain", Vec::new())).unwrap();
    assert_eq!(result, [Val::from("profile:Grace")]);
    assert_eq!(host.active_resources(), 0);
}

#[test]
fn resources_cross_guest_exports_as_borrows_and_owned_values() {
    let host = ResourceHost::default();
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let component = Component::from_bytes(resource_component()).unwrap();
    let component = block_on(
        app.load("resource-client", component)
            .link(host.clone().provided()),
    )
    .unwrap();

    let owned = one_resource(&call_resource_host(
        &component,
        "[constructor]session",
        vec![Val::from("Lin")],
    ));
    let borrowed = owned.borrow();
    let inspected =
        block_on(component.call(RESOURCE_CLIENT, "inspect", vec![Val::Resource(borrowed)]))
            .unwrap();
    assert_eq!(inspected, [Val::from("profile:Lin")]);
    assert_eq!(host.active_resources(), 1);

    let borrowed = owned.borrow();
    let error =
        block_on(component.call(RESOURCE_CLIENT, "round-trip", vec![Val::Resource(borrowed)]))
            .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert!(error.to_string().contains("requires Own"), "{error}");
    assert_eq!(host.active_resources(), 1);

    let returned =
        block_on(component.call(RESOURCE_CLIENT, "round-trip", vec![Val::Resource(owned)]))
            .unwrap();
    let [Val::Resource(returned)] = returned.as_slice() else {
        panic!("guest did not return the owned session");
    };
    assert_eq!(host.active_resources(), 1);
    drop_host_resource(&component, returned.clone());
    assert_eq!(host.active_resources(), 0);

    let file = one_resource(&call_resource_host(
        &component,
        "open-file",
        vec![Val::from("notes.txt")],
    ));
    let error = block_on(component.call(RESOURCE_CLIENT, "round-trip", vec![Val::Resource(file)]))
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert!(
        error
            .to_string()
            .contains("does not match the resource type"),
        "{error}"
    );
    assert_eq!(host.active_resources(), 0);
}

#[test]
fn in_flight_resource_calls_never_reach_a_reused_name() {
    let gate = ConsentGate::new(RESOURCE_HOST, "[constructor]session");
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(gate.clone())
        .build()
        .unwrap();
    let load = |host: &ResourceHost| {
        block_on(
            app.load(
                "resource-client",
                Component::from_bytes(resource_component()).unwrap(),
            )
            .link(host.clone().provided()),
        )
        .unwrap()
    };
    let alice = ResourceHost::default();
    let bob = ResourceHost::default();
    let old = load(&alice);

    gate.park_next().unwrap();
    let calling = old.clone();
    let run = std::thread::spawn(move || {
        block_on(calling.call(RESOURCE_CLIENT, "run", vec![Val::Bool(false)]))
    });
    block_on(gate.wait_until_entered());
    block_on(old.unload().force()).unwrap();
    let newcomer = load(&bob);
    gate.release();

    let error = run.join().unwrap().unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(error.to_string().contains("was unloaded"), "{error}");
    assert_eq!((bob.active_resources(), bob.profile_calls()), (0, 0));
    assert_eq!(
        block_on(newcomer.call(RESOURCE_CLIENT, "run", vec![Val::Bool(false)])).unwrap(),
        [Val::from("profile:Ada")]
    );
    assert_eq!((bob.active_resources(), bob.profile_calls()), (0, 1));
}

#[test]
fn guest_created_resources_return_normally() {
    let host = ResourceHost::default();
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let component = Component::from_bytes(resource_component()).unwrap();
    let component = block_on(
        app.load("resource-client", component)
            .link(host.clone().provided()),
    )
    .unwrap();

    let output = block_on(component.call(RESOURCE_CLIENT, "return-sessions", Vec::new())).unwrap();
    let [Val::List(values)] = output.as_slice() else {
        panic!("guest did not return its sessions");
    };
    assert_eq!(values.len(), 2);
    assert_eq!(host.active_resources(), 2);
    for value in values {
        let Val::Resource(resource) = value else {
            panic!("guest returned a non-resource session");
        };
        drop_host_resource(&component, resource.clone());
    }
    assert_eq!(host.active_resources(), 0);
}

struct DuplicateResourceResults;

impl Provider for DuplicateResourceResults {
    fn call<'a>(
        &'a self,
        _context: &'a CallContext,
        call: Call,
    ) -> BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move {
            match call.function() {
                "[constructor]session" => Ok(call.respond_with(Some(Val::Resource(
                    Resource::__owned(RESOURCE_HOST, "session", 0),
                )))?),
                function => Err(CallError::unavailable(format!(
                    "duplicate resource host has no `{function}` function"
                ))),
            }
        })
    }
}

#[test]
fn duplicate_owned_resource_results_are_refused() {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let component = Component::from_bytes(resource_component()).unwrap();
    let component = block_on(
        app.load("resource-client", component)
            .link(provided(RESOURCE_HOST, DuplicateResourceResults)),
    )
    .unwrap();

    let error =
        block_on(component.call(RESOURCE_CLIENT, "return-sessions", Vec::new())).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert!(error.to_string().contains("is no longer owned"), "{error}");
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
                    Resource::__owned(RESOURCE_HOST, "file", 0),
                )))?),
                function => Err(CallError::unavailable(format!(
                    "wrong resource host has no `{function}` function"
                ))),
            }
        })
    }
}

#[test]
fn provider_resource_results_match_the_import_signature() {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let component = Component::from_bytes(resource_component()).unwrap();
    let component = block_on(
        app.load("resource-client", component)
            .link(provided(RESOURCE_HOST, WrongResourceResult)),
    )
    .unwrap();

    let error =
        block_on(component.call(RESOURCE_CLIENT, "run", vec![Val::Bool(false)])).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Trap);
    assert_eq!(
        error.to_string(),
        "example:resources/host@1.0.0.[constructor]session: result: resource `example:resources/host@1.0.0/file` does not match `example:resources/host@1.0.0/session`"
    );
}

#[test]
fn routed_calls_use_fresh_callee_instances() {
    let engine = WasmtimeEngine::new().unwrap();
    let fixture = block_on(RoutedFixture::new(engine.clone())).unwrap();
    assert_eq!(
        block_on(fixture.write("write", "one")).unwrap(),
        "host[session=42, hop=writer-to-translator]: one #1"
    );
    assert_eq!(
        block_on(fixture.write("write", "two")).unwrap(),
        "host[session=42, hop=writer-to-translator]: two #1"
    );
    assert_eq!(wasm_junction_wasmtime::__engine::instantiations(&engine), 4);
}

#[test]
fn every_call_uses_a_fresh_store() {
    let engine = WasmtimeEngine::new().unwrap();
    let fixture = loaded(&engine);
    let output = block_on(fixture.call("echo", vec![sample_note()])).unwrap();
    assert_eq!(output, [sample_note()]);
    block_on(fixture.call("echo", vec![sample_note()])).unwrap();
    assert_eq!(wasm_junction_wasmtime::__engine::instantiations(&engine), 2);
    assert_eq!(fixture.host().normalizations(), 2);
}

#[cfg(feature = "wasi")]
struct EnvironmentBehavior(Arc<Mutex<Vec<Call>>>);

#[cfg(feature = "wasi")]
impl Middleware for EnvironmentBehavior {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == WALL_CLOCK && call.function() == "now" {
            self.0.lock().unwrap().push(call.clone());
            let mut response = next.run(call).await?;
            response.set(Val::Record(vec![
                ("seconds".to_owned(), Val::U64(1_700_000_000)),
                ("nanoseconds".to_owned(), Val::U32(123_456_789)),
            ]))?;
            return Ok(response);
        }
        if call.interface() == MONOTONIC_CLOCK && call.function() == "now" {
            self.0.lock().unwrap().push(call.clone());
            let mut response = next.run(call).await?;
            response.set(Val::U64(987_654_321))?;
            return Ok(response);
        }
        if call.interface() == MONOTONIC_CLOCK && call.function() == "subscribe-duration" {
            self.0.lock().unwrap().push(call.clone());
            return next.run(call).await;
        }
        if call.interface() != WASI_ENVIRONMENT {
            return next.run(call).await;
        }
        let number = {
            let mut calls = self.0.lock().unwrap();
            calls.push(call.clone());
            calls.len()
        };
        match number {
            3 => Err(CallError::refused("environment refused")),
            4 => {
                let mut response = next.run(call).await?;
                response.set(Val::List(vec![Val::Tuple(vec![
                    Val::from("GREETING"),
                    Val::from("fixed"),
                ])]))?;
                Ok(response)
            }
            _ => next.run(call).await,
        }
    }
}

#[test]
#[cfg(feature = "wasi")]
fn wasi_imports_are_missing_without_the_provider() {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let component = Component::from_bytes(WASI_COMPONENT).unwrap();
    let mut expected = component.imports().to_vec();
    expected.sort();

    let error = block_on(app.load("wasi", component)).unwrap_err();
    let LifecycleError::MissingImports(missing) = error else {
        panic!("expected missing imports")
    };
    assert_eq!(missing, expected);
}

#[test]
#[cfg(feature = "wasi")]
fn component_wasi_link_executes_without_an_app_wide_provider() {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let linked = block_on(
        app.load("linked", Component::from_bytes(WASI_COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider().env("GREETING", "component link")),
    )
    .unwrap();

    assert_eq!(
        block_on(linked.call(ENVIRONMENT, "read", vec![Val::from("GREETING")])).unwrap(),
        [Val::Option(Some(Box::new(Val::from("component link"))))]
    );

    let error =
        block_on(app.load("unlinked", Component::from_bytes(WASI_COMPONENT).unwrap())).unwrap_err();
    assert!(matches!(error, LifecycleError::MissingImports(_)));
}

#[test]
#[cfg(feature = "wasi")]
fn cloned_wasi_providers_have_independent_configuration() {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let provider = wasm_junction::wasi::provider();
    let first = block_on(
        app.load("first", Component::from_bytes(WASI_COMPONENT).unwrap())
            .link(provider.clone().env("GREETING", "one")),
    )
    .unwrap();
    let second = block_on(
        app.load("second", Component::from_bytes(WASI_COMPONENT).unwrap())
            .link(provider.env("GREETING", "two")),
    )
    .unwrap();

    let read = |component: &Loaded| {
        block_on(component.call(ENVIRONMENT, "read", vec![Val::from("GREETING")])).unwrap()
    };
    assert_eq!(
        read(&first),
        [Val::Option(Some(Box::new(Val::from("one"))))]
    );
    assert_eq!(
        read(&second),
        [Val::Option(Some(Box::new(Val::from("two"))))]
    );
}

#[test]
#[cfg(feature = "wasi")]
fn wasi_links_are_isolated_empty_by_default_and_live() {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let provider = wasm_junction::wasi::provider();
    let first = block_on(
        app.load("first", Component::from_bytes(WASI_COMPONENT).unwrap())
            .link(provider.clone().env("GREETING", "one").arg("alpha")),
    )
    .unwrap();
    let second = block_on(
        app.load("second", Component::from_bytes(WASI_COMPONENT).unwrap())
            .link(provider),
    )
    .unwrap();
    let read = |component: &Loaded| {
        block_on(component.call(ENVIRONMENT, "read", vec![Val::from("GREETING")])).unwrap()
    };
    assert_eq!(
        read(&first),
        [Val::Option(Some(Box::new(Val::from("one"))))]
    );
    assert_eq!(read(&second), [Val::Option(None)]);
    assert_eq!(
        block_on(first.call(ENVIRONMENT, "arguments", Vec::new())).unwrap(),
        [Val::List(vec![Val::from("alpha")])]
    );

    first
        .relink(wasm_junction::wasi::provider().env("GREETING", "two"))
        .unwrap();
    assert_eq!(
        read(&first),
        [Val::Option(Some(Box::new(Val::from("two"))))]
    );
    assert_eq!(read(&second), [Val::Option(None)]);
}

#[test]
#[cfg(feature = "wasi")]
fn relinking_does_not_change_an_in_flight_invocation() {
    #[derive(Clone)]
    struct PauseFirstCall {
        first: Arc<AtomicBool>,
        barrier: Arc<Barrier>,
    }

    impl Middleware for PauseFirstCall {
        async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
            if self.first.swap(false, Ordering::Relaxed) {
                self.barrier.wait();
                self.barrier.wait();
            }
            next.run(call).await
        }
    }

    let pause = PauseFirstCall {
        first: Arc::new(AtomicBool::new(true)),
        barrier: Arc::new(Barrier::new(2)),
    };
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(pause.clone())
        .build()
        .unwrap();
    let component = block_on(
        app.load("live", Component::from_bytes(WASI_COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider().env("GREETING", "old")),
    )
    .unwrap();
    let in_flight = component.clone();
    let call = std::thread::spawn(move || {
        block_on(in_flight.call(ENVIRONMENT, "read", vec![Val::from("GREETING")])).unwrap()
    });
    pause.barrier.wait();
    component
        .relink(wasm_junction::wasi::provider().env("GREETING", "new"))
        .unwrap();
    pause.barrier.wait();

    assert_eq!(
        call.join().unwrap(),
        [Val::Option(Some(Box::new(Val::from("old"))))]
    );
    assert_eq!(
        block_on(component.call(ENVIRONMENT, "read", vec![Val::from("GREETING")])).unwrap(),
        [Val::Option(Some(Box::new(Val::from("new"))))]
    );
}

#[test]
#[cfg(feature = "wasi")]
fn unloaded_wasi_caller_rejects_reused_name_settings() {
    #[derive(Clone)]
    struct PauseFirstCall {
        first: Arc<AtomicBool>,
        barrier: Arc<Barrier>,
    }

    impl Middleware for PauseFirstCall {
        async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
            if self.first.swap(false, Ordering::Relaxed) {
                self.barrier.wait();
                self.barrier.wait();
            }
            next.run(call).await
        }
    }

    let pause = PauseFirstCall {
        first: Arc::new(AtomicBool::new(true)),
        barrier: Arc::new(Barrier::new(2)),
    };
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(pause.clone())
        .build()
        .unwrap();
    let old = block_on(
        app.load("live", Component::from_bytes(WASI_COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider().env("GREETING", "alice")),
    )
    .unwrap();
    let calling = old.clone();
    let call = std::thread::spawn(move || {
        block_on(calling.call(ENVIRONMENT, "read", vec![Val::from("GREETING")]))
    });
    pause.barrier.wait();
    block_on(old.unload().force()).unwrap();
    let replacement = block_on(
        app.load("live", Component::from_bytes(WASI_COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider().env("GREETING", "bob")),
    )
    .unwrap();
    pause.barrier.wait();

    let error = call.join().unwrap().unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(error.to_string().contains("was unloaded"));
    assert_eq!(
        block_on(replacement.call(ENVIRONMENT, "read", vec![Val::from("GREETING")])).unwrap(),
        [Val::Option(Some(Box::new(Val::from("bob"))))]
    );
}

#[test]
#[cfg(feature = "wasi")]
fn wasi_relink_captured_per_hop() {
    let gate = ConsentGate::new(ROUTE_GATE, "wait");
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(gate.clone())
        .build()
        .unwrap();
    let analyzer = block_on(
        app.load("analyzer", Component::from_bytes(WASI_COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider().env("SIGNING_KEY", "old")),
    )
    .unwrap();
    let agent = block_on(
        app.load(
            "agent",
            Component::from_bytes(WASI_ROUTE_COMPONENT).unwrap(),
        )
        .link(provided(ROUTE_GATE, OpenGateProvider))
        .link_component(&analyzer),
    )
    .unwrap();
    gate.park_next().unwrap();
    let calling = agent.clone();
    let call = std::thread::spawn(move || {
        block_on(calling.call(ROUTE_AGENT, "analyze", vec![Val::from("SIGNING_KEY")])).unwrap()
    });
    block_on(gate.wait_until_entered());
    analyzer
        .relink(wasm_junction::wasi::provider().env("SIGNING_KEY", "rotated"))
        .unwrap();
    gate.release();

    assert_eq!(call.join().unwrap(), [Val::from("old,rotated")]);

    let first_directory = TestDirectory::with_contents("wasi-route-first", "first note");
    let second_directory = TestDirectory::with_contents("wasi-route-second", "second note");
    analyzer
        .relink(wasm_junction::wasi::provider().preopen(
            first_directory.as_ref(),
            "/notes",
            wasm_junction::wasi::Access::ReadOnly,
        ))
        .unwrap();
    gate.park_next().unwrap();
    let calling = agent.clone();
    let note_call = std::thread::spawn(move || {
        block_on(calling.call(ROUTE_AGENT, "analyze-note", Vec::new())).unwrap()
    });
    block_on(gate.wait_until_entered());
    analyzer
        .relink(wasm_junction::wasi::provider().preopen(
            second_directory.as_ref(),
            "/notes",
            wasm_junction::wasi::Access::ReadOnly,
        ))
        .unwrap();
    gate.release();
    assert_eq!(
        note_call.join().unwrap(),
        [Val::from("first note,second note")]
    );
}

#[test]
#[cfg(feature = "wasi")]
fn environment_gate_traces_refuses_and_rewrites() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(EnvironmentBehavior(calls.clone()))
        .build()
        .unwrap();
    let component = block_on(
        app.load("wasi", Component::from_bytes(WASI_COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider().env("GREETING", "hello from WASI")),
    )
    .unwrap();

    let configured =
        block_on(component.call(ENVIRONMENT, "read", vec![Val::from("GREETING")])).unwrap();
    let absent = block_on(component.call(ENVIRONMENT, "read", vec![Val::from("PATH")])).unwrap();
    let refused =
        block_on(component.call(ENVIRONMENT, "read", vec![Val::from("GREETING")])).unwrap_err();
    let rewritten =
        block_on(component.call(ENVIRONMENT, "read", vec![Val::from("GREETING")])).unwrap();
    let arguments = block_on(component.call(ENVIRONMENT, "arguments", Vec::new())).unwrap();
    let current_directory =
        block_on(component.call(ENVIRONMENT, "current-directory", Vec::new())).unwrap();
    let wall_time = block_on(component.call(ENVIRONMENT, "wall-time", Vec::new())).unwrap();
    let monotonic_time =
        block_on(component.call(ENVIRONMENT, "monotonic-time", Vec::new())).unwrap();
    let timer = block_on(component.call(ENVIRONMENT, "start-timer", Vec::new())).unwrap();

    assert_eq!(
        configured,
        [Val::Option(Some(Box::new(Val::from("hello from WASI"))))]
    );
    assert_eq!(absent, [Val::Option(None)]);
    assert_eq!(refused.kind(), CallErrorKind::Refused);
    assert_eq!(rewritten, [Val::Option(Some(Box::new(Val::from("fixed"))))]);
    assert_eq!(arguments, [Val::List(Vec::new())]);
    assert_eq!(current_directory, [Val::Option(None)]);
    assert_eq!(
        wall_time,
        [Val::Tuple(vec![
            Val::U64(1_700_000_000),
            Val::U32(123_456_789)
        ])]
    );
    assert_eq!(monotonic_time, [Val::U64(987_654_321)]);
    assert!(timer.is_empty());
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 9);
    assert_eq!(calls[0].caller(), &Caller::Component(Arc::from("wasi")));
    assert_eq!(calls[0].function(), "get-environment");
    assert!(
        calls[0]
            .args()
            .iter()
            .map(|(_, value)| value)
            .next()
            .is_none()
    );
    assert_eq!(calls[4].function(), "get-arguments");
    assert_eq!(calls[5].function(), "initial-cwd");
    assert_eq!(calls[6].interface(), WALL_CLOCK);
    assert_eq!(calls[7].interface(), MONOTONIC_CLOCK);
    assert_eq!(calls[8].function(), "subscribe-duration");
    assert!(
        calls[8]
            .args()
            .iter()
            .map(|(_, value)| value)
            .eq([&Val::U64(0)])
    );
}

#[test]
fn wit_error_provider_refusal_and_guest_trap_remain_distinct() {
    let fixture = loaded(&WasmtimeEngine::new().unwrap());
    let refusal = block_on(fixture.call("summarize", vec![Val::from("private")])).unwrap();
    assert_eq!(
        refusal,
        [Val::Result(Err(Some(Box::new(Val::from(
            "permission denied"
        )))))]
    );

    let provider_refusal =
        block_on(fixture.call("summarize", vec![Val::from("provider-refusal")])).unwrap_err();
    assert_eq!(provider_refusal.kind(), CallErrorKind::Refused);
    assert_eq!(
        provider_refusal.to_string(),
        "notes provider refused the call"
    );

    let trap = block_on(fixture.call("crash", Vec::new())).unwrap_err();
    assert_eq!(trap.kind(), CallErrorKind::Trap);
    assert_eq!(
        trap.to_string(),
        "wasm trap: unreachable instruction executed"
    );
    assert_eq!(trap.trap_code(), Some(TrapCode::Unreachable));
    let backtrace = trap.backtrace().unwrap();
    assert!(
        backtrace.frames().iter().any(|frame| frame
            .function()
            .is_some_and(|name| name.contains("example:notes/summarizer@0.1.0#crash"))),
        "{backtrace}"
    );
}

#[test]
fn common_guest_traps_have_portable_codes() {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let component = block_on(app.load(
        "trap-probe",
        Component::from_bytes(trap_component()).unwrap(),
    ))
    .unwrap();

    for (function, code, message) in [
        (
            "out-of-bounds",
            TrapCode::MemoryOutOfBounds,
            "wasm trap: out of bounds memory access",
        ),
        (
            "stack-overflow",
            TrapCode::StackOverflow,
            "wasm trap: call stack exhausted",
        ),
    ] {
        let error = block_on(component.call(TRAP_PROBE, function, Vec::new())).unwrap_err();
        assert_eq!(error.trap_code(), Some(code));
        assert_eq!(error.to_string(), message);
    }
}

#[test]
fn repeatedly_importing_after_a_refusal_terminates_at_the_next_import() {
    let fixture = loaded(&WasmtimeEngine::new().unwrap());
    let error = block_on(fixture.call("repeat-after-refusal", Vec::new())).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.to_string(), "notes provider refused the call");
    assert_eq!(fixture.host().reads(), 1);
}

#[test]
fn malformed_component_has_a_typed_compilation_error() {
    let engine = WasmtimeEngine::new().unwrap();
    let result = block_on(engine.compile(Arc::from(&b"not a component"[..])));
    let Err(error) = result else {
        panic!("malformed bytes compiled");
    };
    assert!(!error.to_string().is_empty());
}

struct AwaitTimer(Arc<AtomicBool>);

impl Middleware for AwaitTimer {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() == "normalize" {
            timer(Duration::from_millis(10)).await;
            self.0.store(true, Ordering::Release);
        }
        next.run(call).await
    }
}

#[cfg(feature = "wasi")]
struct AwaitTokioTimer(Arc<AtomicUsize>);

#[cfg(feature = "wasi")]
impl Middleware for AwaitTokioTimer {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if (call.interface() == WALL_CLOCK && call.function() == "now")
            || (call.interface() == WASI_ENVIRONMENT && call.function() == "initial-cwd")
            || (call.interface() == MONOTONIC_CLOCK && call.function() == "subscribe-duration")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        next.run(call).await
    }
}

struct AwaitRoutedCall;

impl Middleware for AwaitRoutedCall {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.callee() == "translator" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        next.run(call).await
    }
}

struct RecordCalls(Arc<Mutex<Vec<String>>>);

impl Middleware for RecordCalls {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        self.0.lock().unwrap().push(call.interface().to_owned());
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
struct CycleBack(Arc<Mutex<Option<CycleA>>>);

impl Provider for CycleBack {
    fn call<'a>(
        &'a self,
        context: &'a CallContext,
        call: Call,
    ) -> BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move {
            let handle = self
                .0
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| CallError::unavailable("cycle target is not loaded"))?;
            let result = handle
                .0
                .within(context)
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

struct RefuseDecoration(Arc<AtomicUsize>);

impl Middleware for RefuseDecoration {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == DECORATION {
            self.0.fetch_add(1, Ordering::Relaxed);
            Err(CallError::refused("decoration refused"))
        } else {
            next.run(call).await
        }
    }
}

#[test]
fn nested_routed_call_can_await_on_a_current_thread_tokio_runtime() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(AwaitRoutedCall)
        .build()
        .unwrap();
    let translator = Component::from_bytes(translator_component()).unwrap();
    let writer = Component::from_bytes(writer_component()).unwrap();
    let translator = runtime
        .block_on(
            app.load("translator", translator)
                .link(RoutedHost::default().provided())
                .into_future(),
        )
        .unwrap();
    let writer = runtime
        .block_on(
            app.load("writer", writer)
                .link_component(&translator)
                .into_future(),
        )
        .unwrap();

    let (sender, receiver) = mpsc::channel();
    let _worker = std::thread::spawn(move || {
        let result = runtime.block_on(writer.call(WRITER, "write-async", vec![Val::from("async")]));
        sender.send(result).unwrap();
    });

    let result = receiver
        .recv_timeout(DEADLOCK_TIMEOUT)
        .expect("nested routed call deadlocked the current-thread Tokio runtime");
    assert_eq!(result.unwrap(), [Val::from("host: async #1")]);
}

#[test]
fn refusal_in_a_routed_callee_stops_its_later_import() {
    let refusals = Arc::new(AtomicUsize::new(0));
    let host = RoutedHost::default();
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(RefuseDecoration(refusals.clone()))
        .build()
        .unwrap();
    let translator = Component::from_bytes(translator_component()).unwrap();
    let writer = Component::from_bytes(writer_component()).unwrap();
    let translator = block_on(
        app.load("translator", translator)
            .link(host.clone().provided()),
    )
    .unwrap();
    let writer = block_on(app.load("writer", writer).link_component(&translator)).unwrap();

    let error =
        block_on(writer.call(WRITER, "write-twice", vec![Val::from("blocked")])).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.to_string(), "decoration refused");
    assert_eq!(refusals.load(Ordering::Relaxed), 1);
    assert!(host.callers().is_empty());
}

#[test]
fn cyclic_routed_calls_stop_at_the_depth_limit() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let cycle_back = CycleBack::default();
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .max_call_depth(3)
        .middleware(RecordCalls(calls.clone()))
        .build()
        .unwrap();
    let b = Component::from_bytes(cycle_b_component()).unwrap();
    let b = block_on(app.load("b", b).link(provided(CYCLE_A, cycle_back.clone()))).unwrap();
    let a = Component::from_bytes(cycle_a_component()).unwrap();
    let a = block_on(app.load("a", a).link_component(&b)).unwrap();
    *cycle_back.0.lock().unwrap() = Some(a.get::<CycleA>().unwrap());

    let error =
        block_on(a.call(CYCLE_A, "recurse", vec![Val::U32(0), Val::U32(u32::MAX)])).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert!(
        error
            .to_string()
            .ends_with("maximum call depth of 3 exceeded"),
        "{error}"
    );
    assert_eq!(
        *calls.lock().unwrap(),
        [CYCLE_A, CYCLE_B, CYCLE_A, CYCLE_A, CYCLE_B, CYCLE_A]
    );
}

#[test]
#[cfg(feature = "wasi")]
fn wasi_gate_can_await_on_a_current_thread_tokio_runtime() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let awaits = Arc::new(AtomicUsize::new(0));
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(AwaitTokioTimer(awaits.clone()))
        .build()
        .unwrap();
    let component = runtime
        .block_on(
            app.load("wasi", Component::from_bytes(WASI_COMPONENT).unwrap())
                .link(wasm_junction::wasi::provider())
                .into_future(),
        )
        .unwrap();

    let (sender, receiver) = mpsc::channel();
    let _worker = std::thread::spawn(move || {
        let result = runtime.block_on(async {
            component
                .call(ENVIRONMENT, "current-directory", Vec::new())
                .await?;
            component
                .call(ENVIRONMENT, "start-timer", Vec::new())
                .await?;
            component.call(ENVIRONMENT, "wall-time", Vec::new()).await
        });
        sender.send(result).unwrap();
    });

    let result = receiver
        .recv_timeout(DEADLOCK_TIMEOUT)
        .expect("WASI middleware deadlocked the current-thread Tokio runtime");
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(awaits.load(Ordering::Relaxed), 3);
}

#[test]
#[cfg(feature = "wasi")]
fn guest_thread_sleep_uses_a_gated_pollable() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let component = runtime
        .block_on(
            app.load("wasi", Component::from_bytes(WASI_COMPONENT).unwrap())
                .link(wasm_junction::wasi::provider())
                .into_future(),
        )
        .unwrap();

    let result = runtime.block_on(component.call(ENVIRONMENT, "sleep", Vec::new()));
    assert_eq!(result.unwrap(), []);
}

async fn timer(duration: Duration) {
    let state = Arc::new(Mutex::new((false, None::<Waker>)));
    let thread_state = state.clone();
    std::thread::spawn(move || {
        std::thread::sleep(duration);
        let (ready, waker) = &mut *thread_state.lock().unwrap();
        *ready = true;
        if let Some(waker) = waker.take() {
            waker.wake();
        }
    });
    poll_fn(|context| {
        let (ready, waker) = &mut *state.lock().unwrap();
        if *ready {
            Poll::Ready(())
        } else {
            *waker = Some(context.waker().clone());
            Poll::Pending
        }
    })
    .await;
}

#[test]
fn middleware_can_await_a_timer_during_a_plain_import() {
    let waited = Arc::new(AtomicBool::new(false));
    let host = FixtureHost::default();
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(AwaitTimer(waited.clone()))
        .build()
        .unwrap();
    let summarizer = block_on(
        app.load("summarizer", Component::from_bytes(component()).unwrap())
            .link(host.provided()),
    )
    .unwrap();
    let values = block_on(summarizer.call(SUMMARIZER, "echo", vec![sample_note()])).unwrap();
    assert_eq!(values, [sample_note()]);
    assert!(waited.load(Ordering::Acquire));
}

#[test]
fn concurrent_calls_reloads_and_relinks_stress() {
    let tolerated = block_on(wasm_junction_conformance::run_lifecycle_stress(
        WasmtimeEngine::new().unwrap(),
        LifecycleStressShape::new(32, 200, 50),
    ))
    .unwrap();
    assert_eq!(tolerated, 0);
}
