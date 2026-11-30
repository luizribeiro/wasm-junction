//! Browser tests of dropped calls and cancelled imports.

#![cfg(target_family = "wasm")]

mod support;

use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::task::Poll;

use wasm_bindgen_futures::JsFuture;
use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};
use wasm_junction::__private::provided;
use wasm_junction::{App, CallErrorKind, Component, Val};
use wasm_junction_conformance::{
    ABANDONER, ConsentGate, FixtureHost, NOTES, PoisonHost, ReadJournal, STREAM_HOST, STREAM_PROBE,
    abandoner_component, run_dropped_call, run_dropped_call_awaited_by_a_provider,
    run_dropped_call_cancelling_a_kept_nested_call, run_dropped_call_into_a_reloaded_component,
    run_dropped_nested_call, run_dropped_session_holder, run_dropped_sessions_in_flight,
    run_dropped_stream_transfer, run_guest_abandoned_import, run_many_parked_async_calls,
    run_many_parked_sync_calls, run_stored_next_after_outer_drop,
    run_stored_next_after_outer_drop_and_unload, stream_component,
};
use wasm_junction_jco::JcoEngine;

use support::{
    UnfinishedChunks, calls_in_flight, delay, echo, finish_or_hold, held_summarizer, summarize,
};

wasm_bindgen_test_configure!(run_in_dedicated_worker);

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
async fn a_dropped_call_cancels_the_call_its_provider_awaits_first() {
    run_dropped_call_awaited_by_a_provider(JcoEngine::new())
        .await
        .unwrap();
}

#[wasm_bindgen_test]
async fn a_dropped_call_cancels_the_nested_call_its_provider_kept() {
    run_dropped_call_cancelling_a_kept_nested_call(JcoEngine::new())
        .await
        .unwrap();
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
