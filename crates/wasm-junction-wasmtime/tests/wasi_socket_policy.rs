//! Socket middleware policy and context behavior.

#![cfg(feature = "wasi")]

#[path = "support/loopback.rs"]
mod loopback;

use std::sync::{Arc, Mutex};

use wasm_junction::wasi::sockets::{Address, Addresses};
use wasm_junction::{App, Call, CallError, Component, Middleware, Next, Response, Val, Vals};

use loopback::LoopbackPeer;

const COMPONENT: &[u8] = wasm_junction_test_guests::WASI_TEST;
const EXPORT: &str = "test:wasi/environment@0.1.0";

fn address(port: u16) -> Val {
    Val::Variant {
        case: "ipv4".to_owned(),
        value: Some(Box::new(Val::Record(vec![
            ("port".to_owned(), Val::U16(port)),
            (
                "address".to_owned(),
                Val::Tuple(vec![Val::U8(127), Val::U8(0), Val::U8(0), Val::U8(1)]),
            ),
        ]))),
    }
}

type ObservedCalls = Arc<Mutex<Vec<(String, Vals, Vec<Address>)>>>;

struct SocketPolicy {
    blocked_port: u16,
    calls: ObservedCalls,
}

impl Middleware for SocketPolicy {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let relevant = call.interface() == "wasi:sockets/tcp@0.2.12"
            && call.function() == "[method]tcp-socket.start-connect"
            || call.interface() == "wasi:sockets/ip-name-lookup@0.2.12"
                && call.function() == "resolve-addresses"
            || call.interface() == "wasi:io/streams@0.2.12";
        if relevant {
            self.calls.lock().unwrap().push((
                call.function().to_owned(),
                call.args()
                    .iter()
                    .map(|(_, value)| value)
                    .cloned()
                    .collect(),
                call.facts()
                    .get::<Addresses>()
                    .map_or_else(Vec::new, |fact| fact.values.clone()),
            ));
        }
        if call.function() == "[method]tcp-socket.start-connect"
            && call.args().get("remote-address")? == &address(self.blocked_port)
        {
            Err(CallError::refused("destination denied"))
        } else {
            next.run(call).await
        }
    }
}

#[test]
fn middleware_can_filter_destinations_and_observe_stream_context() {
    let port = LoopbackPeer::tcp_echo().port;
    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .middleware(SocketPolicy {
            blocked_port: 1,
            calls: calls.clone(),
        })
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let component = runtime
        .block_on(
            app.load("socket-policy", Component::from_bytes(COMPONENT).unwrap())
                .link(wasm_junction::wasi::provider().sockets(true))
                .into_future(),
        )
        .unwrap();

    let denied = runtime
        .block_on(component.call(EXPORT, "tcp-echo", vec![Val::U16(1)]))
        .unwrap();
    assert_eq!(
        denied,
        [Val::Result(Err(Some(Box::new(Val::from(
            "PermissionDenied"
        )))))]
    );
    let allowed = runtime
        .block_on(component.call(EXPORT, "tcp-echo", vec![Val::U16(port)]))
        .unwrap();
    assert_eq!(allowed, [Val::Result(Ok(Some(Box::new(Val::from("tcp")))))]);
    let dns = runtime
        .block_on(component.call(EXPORT, "dns-probe", vec![Val::from("localhost")]))
        .unwrap();
    assert_eq!(dns, [Val::from("started")]);

    let calls = calls.lock().unwrap();
    assert!(calls.iter().any(|(name, args, _)| {
        name == "resolve-addresses" && args.get(1) == Some(&Val::from("localhost"))
    }));
    assert!(calls.iter().any(|(name, _, facts)| {
        name.contains("read")
            && facts == &[Address::Ip(format!("127.0.0.1:{port}").parse().unwrap())]
    }));
    assert!(calls.iter().any(|(name, _, facts)| {
        name.contains("write")
            && facts == &[Address::Ip(format!("127.0.0.1:{port}").parse().unwrap())]
    }));
}
