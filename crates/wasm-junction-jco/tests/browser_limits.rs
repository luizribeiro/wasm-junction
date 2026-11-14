//! Browser tests of the limits on calls in flight and call depth, and of instantiation failures.

#![cfg(target_family = "wasm")]

mod support;

use std::future::{Future, poll_fn};
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::task::Poll;

use wasm_bindgen::prelude::*;
use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};
use wasm_junction::__private::provided;
use wasm_junction::{App, CallError, CallErrorKind, Component, InputStream, Loaded, Val, Vals};
use wasm_junction_conformance::{
    CYCLE_A, FixtureHost, LifecycleStressShape, RoutedHost, STREAM_HOST, STREAM_PROBE, SUMMARIZER,
    StreamHost, WRITER, cycle_a_component, cycle_b_component, sample_summary, stream_component,
    translator_component, writer_component,
};
use wasm_junction_jco::JcoEngine;

use support::{
    CycleA, CycleBack, DEFAULT_MAX_CALLS_IN_FLIGHT, HoldImport, PendingCall, UnfinishedChunks,
    attempted_instantiations, calls_in_flight, echo, fail_instantiations, failed_attempts_span,
    finish_or_hold, held_summarizer, ran_out_of_memory, restore_instantiations, summarize,
};

wasm_bindgen_test_configure!(run_in_dedicated_worker);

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

#[wasm_bindgen_test]
async fn calls_over_the_limit_are_refused_before_reaching_the_guest() {
    let host = FixtureHost::default();
    let engine =
        wasm_junction::jco::JcoEngine::new().max_calls_in_flight(NonZeroUsize::new(3).unwrap());
    let (hold, summarizer) = held_summarizer(engine, host.clone()).await;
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

/// The adapter stops retrying once 500 ms have passed since the first failed attempt, but the
/// pause before its last retry, at most 256 ms, may start just before that deadline.
const RETRY_WINDOW_MILLISECONDS: f64 = 500.0 + 256.0;

#[wasm_bindgen_test]
async fn instantiation_retries_are_bounded() {
    let error = summarize_while_instantiations_fail(u32::MAX, JsValue::from_str("out of memory"))
        .await
        .unwrap_err();
    let retrying = failed_attempts_span();

    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(
        attempted_instantiations() <= 11,
        "{}",
        attempted_instantiations()
    );
    assert!(retrying <= RETRY_WINDOW_MILLISECONDS, "{retrying} ms");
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
