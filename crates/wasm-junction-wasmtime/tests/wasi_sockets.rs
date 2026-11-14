//! WASI Preview 2 socket behavior.

#![cfg(feature = "wasi")]

#[path = "support/loopback.rs"]
mod loopback;

use std::sync::{Arc, Mutex};

use wasm_junction::{
    App, Call, CallError, ChannelDirection, Component, Event, InvocationId, Loaded, Middleware,
    Next, Response, Val,
};

use loopback::LoopbackPeer;

const COMPONENT: &[u8] = wasm_junction_test_guests::WASI_TEST;
const EXPORT: &str = "test:wasi/environment@0.1.0";

fn block_on<F: IntoFuture>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future.into_future())
}

fn load(sockets: bool) -> Loaded {
    let app = App::builder()
        .__custom_engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    block_on(
        app.load("sockets", Component::from_bytes(COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider().sockets(sockets)),
    )
    .unwrap()
}

fn assert_sockets_denied(app: &Loaded) {
    let result = block_on(app.call(EXPORT, "sockets-denied", Vec::new())).unwrap();

    assert_eq!(
        result,
        [Val::Tuple(vec![
            Val::from("access-denied"),
            Val::from("access-denied")
        ])]
    );
}

#[test]
fn sockets_and_name_lookup_are_denied_by_default() {
    let app = load(false);
    assert_sockets_denied(&app);
}

#[test]
#[cfg(feature = "wasi-http")]
fn http_link_does_not_enable_raw_sockets() {
    let app = App::builder()
        .__custom_engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let component = block_on(
        app.load(
            "http-without-sockets",
            Component::from_bytes(COMPONENT).unwrap(),
        )
        .link(wasm_junction::wasi::provider())
        .link(wasm_junction::wasi::http::provider()),
    )
    .unwrap();

    assert_sockets_denied(&component);
}

#[test]
fn enabled_tcp_and_udp_sockets_reach_loopback_peers() {
    let tcp_port = LoopbackPeer::tcp_echo().port;
    let udp_port = LoopbackPeer::udp_echo().port;
    let app = load(true);

    for (function, port, expected) in [("tcp-echo", tcp_port, "tcp"), ("udp-echo", udp_port, "udp")]
    {
        let result = block_on(app.call(EXPORT, function, vec![Val::U16(port)])).unwrap();
        assert_eq!(
            result,
            [Val::Result(Ok(Some(Box::new(Val::from(expected)))))]
        );
    }
}

type ChannelEvent = (bool, InvocationId, u64, ChannelDirection);

struct RecordSocketChannels {
    calls: Arc<Mutex<Vec<(String, InvocationId, ChannelDirection)>>>,
    events: Arc<Mutex<Vec<ChannelEvent>>>,
}

impl Middleware for RecordSocketChannels {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let creates_channels = matches!(
            call.function(),
            "[method]tcp-socket.finish-connect" | "[method]udp-socket.stream"
        );
        let function = call.function().to_owned();
        let invocation = call.invocation_id();
        let response = next.run(call).await?;
        if creates_channels && matches!(response.get()?, Some(Val::Result(Ok(_)))) {
            for direction in [ChannelDirection::HostToGuest, ChannelDirection::GuestToHost] {
                self.calls
                    .lock()
                    .unwrap()
                    .push((function.clone(), invocation, direction));
            }
        }
        Ok(response)
    }

    fn event(&self, event: &Event) {
        let observed = match event {
            Event::ChannelOpen {
                invocation,
                stream,
                direction,
                ..
            } => Some((true, *invocation, *stream, *direction)),
            Event::ChannelClose {
                invocation,
                stream,
                direction,
                ..
            } => Some((false, *invocation, *stream, *direction)),
            _ => None,
        };
        if let Some(observed) = observed {
            self.events.lock().unwrap().push(observed);
        }
    }
}

#[test]
fn tcp_and_udp_streams_open_and_close_invocation_channels() {
    let tcp_port = LoopbackPeer::tcp_echo().port;
    let udp_port = LoopbackPeer::udp_echo().port;
    let calls = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .middleware(RecordSocketChannels {
            calls: calls.clone(),
            events: events.clone(),
        })
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let component = runtime
        .block_on(
            app.load("channels", Component::from_bytes(COMPONENT).unwrap())
                .link(wasm_junction::wasi::provider().sockets(true))
                .into_future(),
        )
        .unwrap();
    for (function, port) in [("tcp-echo", tcp_port), ("udp-echo", udp_port)] {
        runtime
            .block_on(component.call(EXPORT, function, vec![Val::U16(port)]))
            .unwrap();
    }

    let calls = calls.lock().unwrap();
    let events = events.lock().unwrap();
    assert!(
        calls
            .iter()
            .any(|call| call.0 == "[method]tcp-socket.finish-connect")
    );
    assert!(
        calls
            .iter()
            .any(|call| call.0 == "[method]udp-socket.stream")
    );
    assert_eq!(events.len(), calls.len() * 2);
    for (_, invocation, direction) in calls.iter() {
        let matching = events
            .iter()
            .filter(|event| event.1 == *invocation && event.3 == *direction)
            .collect::<Vec<_>>();
        assert!(matching.iter().any(|event| event.0));
        assert!(matching.iter().any(|event| !event.0));
    }
    for opened in events.iter().filter(|event| event.0) {
        assert!(events.iter().any(|closed| {
            !closed.0 && closed.1 == opened.1 && closed.2 == opened.2 && closed.3 == opened.3
        }));
    }
}
