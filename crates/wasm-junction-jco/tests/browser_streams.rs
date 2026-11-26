//! Browser tests of streams between hosts and guests, including across reloads and unloads.

#![cfg(target_family = "wasm")]

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};
use wasm_junction::__private::{Provider, provided};
use wasm_junction::{
    App, BoxFuture, Call, CallContext, CallError, CallErrorKind, Component, InputStream,
    Middleware, Next, OutputStream, Resource, Response, Val,
};
use wasm_junction_conformance::{
    ForcedUnloadEnd, NAMED_VALUE_STREAM_PROBE, PoisonHost, RESOURCE_CLIENT, RESOURCE_HOST,
    RetainHost, STREAM_PROBE, StreamHost, VALUE_STREAM_PROBE, ValueStreamHost,
    named_value_stream_component, resource_stream_component,
    run_dropped_stream_reader_after_reload, run_stream_across_forced_unload, run_streams,
    stream_component, value_stream_component,
};
use wasm_junction_jco::JcoEngine;

use support::TrackingEngine;

wasm_bindgen_test_configure!(run_in_dedicated_worker);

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
async fn old_generation_stays_alive_until_its_returned_stream_ends() {
    let engine = TrackingEngine::new();
    let app = App::builder()
        .__custom_engine(engine.clone())
        .build()
        .unwrap();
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

#[derive(Clone, Default)]
struct RetainEmptyStream(Arc<Mutex<Option<InputStream>>>);

impl Provider for RetainEmptyStream {
    fn call<'a>(
        &'a self,
        _context: &'a CallContext,
        call: Call,
    ) -> BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move {
            *self.0.lock().unwrap() =
                Some(InputStream::try_from(call.args().get("lines")?.clone())?);
            Ok(call.respond_with(None)?)
        })
    }
}

#[wasm_bindgen_test]
async fn an_empty_guest_stream_closes_without_waiting_for_another_write() {
    let host = RetainEmptyStream::default();
    let app = App::builder().engine(JcoEngine::new()).build().unwrap();
    let streams = app
        .load(
            "streams",
            Component::from_bytes(stream_component()).unwrap(),
        )
        .link(provided(
            wasm_junction_conformance::STREAM_HOST,
            host.clone(),
        ))
        .await
        .unwrap();
    streams
        .call(STREAM_PROBE, "leave-empty-open", Vec::new())
        .await
        .unwrap();
    let mut input = host.0.lock().unwrap().take().unwrap();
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
