//! WASI Preview 3 feature and gate behavior.

#![cfg(feature = "wasi")]

#[cfg(feature = "wasi-p3")]
#[path = "support/test_directory.rs"]
mod test_directory;

use std::future::IntoFuture;
#[cfg(feature = "wasi-p3")]
use std::io::{Read, Write};
#[cfg(feature = "wasi-p3")]
use std::net::UdpSocket as StdUdpSocket;
#[cfg(feature = "wasi-p3")]
use std::net::{Shutdown, TcpStream};
#[cfg(feature = "wasi-p3")]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
#[cfg(feature = "wasi-p3")]
use std::sync::{Arc, Mutex};
#[cfg(feature = "wasi-p3")]
use std::{collections::BTreeSet, path::Path, process::Command};

#[cfg(feature = "wasi-p3")]
use test_directory::TestDirectory;
#[cfg(feature = "wasi-p3")]
use tokio::sync::Notify;
use wasm_junction::LifecycleError;
#[cfg(feature = "wasi-p3")]
use wasm_junction::Loaded;
#[cfg(feature = "wasi-p3")]
use wasm_junction::wasi::Access;
#[cfg(feature = "wasi-p3")]
use wasm_junction::wasi::sockets::{Address, Addresses};
use wasm_junction::{App, Component};
#[cfg(feature = "wasi-p3")]
use wasm_junction::{
    Call, CallError, CallErrorKind, ChannelDirection, Event, InputStream, Middleware, Next,
    OutputStream, OutputStreamWriter, Resource, Response, StreamHandle, Val, Vals,
};
#[cfg(feature = "wasi-p3")]
use wasm_junction_conformance::ConsentGate;
#[cfg(feature = "wasi-p3")]
use wasm_junction_wasmtime::__engine::WASI_INTERFACES;
use wasm_junction_wasmtime::WasmtimeEngine;
#[cfg(feature = "wasi-p3")]
use wit_component::{ComponentEncoder, StringEncoding, dummy_module, embed_component_metadata};
#[cfg(feature = "wasi-p3")]
use wit_parser::{ManglingAndAbi, Resolve};

const COMPONENT: &[u8] = wasm_junction_test_guests::WASI_P3_TEST;
#[cfg(feature = "wasi-p3")]
const EXPORT: &str = "test:wasi-p3/probe@0.1.0";
#[cfg(feature = "wasi-p3")]
const P2_COMPONENT: &[u8] = wasm_junction_test_guests::WASI_TEST;
#[cfg(feature = "wasi-p3")]
const P2_EXPORT: &str = "test:wasi/environment@0.1.0";

fn block_on<F: IntoFuture>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .unwrap()
        .block_on(future.into_future())
}

#[test]
#[cfg(not(feature = "wasi-p3"))]
fn p3_imports_are_missing_when_the_feature_is_disabled() {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let component = Component::from_bytes(COMPONENT).unwrap();
    let mut expected = component.imports().to_vec();
    expected.sort();

    let LifecycleError::MissingImports(missing) = block_on(
        app.load("p3", component)
            .link(wasm_junction::wasi::provider()),
    )
    .unwrap_err() else {
        panic!("expected missing p3 imports");
    };
    assert_eq!(missing, expected);
}

#[cfg(feature = "wasi-p3")]
struct WaitBehavior {
    refuse: bool,
    calls: Arc<AtomicUsize>,
}

#[cfg(feature = "wasi-p3")]
impl Middleware for WaitBehavior {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        let wait = call.interface() == "wasi:clocks/monotonic-clock@0.3.0"
            && matches!(call.function(), "wait-for" | "wait-until");
        if wait {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.refuse && call.function() == "wait-for" {
                return Err(CallError::refused("p3 wait denied"));
            }
            let parameter = if call.function() == "wait-for" {
                "how-long"
            } else {
                "when"
            };
            call.args_mut().set(parameter, Val::U64(0))?;
        }
        next.run(call).await
    }
}

#[cfg(feature = "wasi-p3")]
fn p3_app(middleware: impl Middleware + 'static) -> Loaded {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(middleware)
        .build()
        .unwrap();
    block_on(
        app.load("p3", Component::from_bytes(COMPONENT).unwrap())
            .link(
                wasm_junction::wasi::provider()
                    .env("GREETING", "hello")
                    .arg("alpha"),
            ),
    )
    .unwrap()
}

#[cfg(feature = "wasi-p3")]
struct Pass;

#[cfg(feature = "wasi-p3")]
impl Middleware for Pass {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        next.run(call).await
    }
}

#[cfg(feature = "wasi-p3")]
fn filesystem_app(middleware: impl Middleware + 'static, directory: &TestDirectory) -> Loaded {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(middleware)
        .build()
        .unwrap();
    block_on(
        app.load("p3", Component::from_bytes(COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider().preopen(
                &directory.0,
                "/data",
                Access::ReadWrite,
            )),
    )
    .unwrap()
}

#[test]
#[cfg(feature = "wasi-p3")]
#[allow(clippy::too_many_lines)]
fn wasi_narrowing_relink_in_flight_vs_next_call() {
    let directory = TestDirectory::new("p3-narrowing");
    let file_gate = ConsentGate::new(
        "wasi:filesystem/types@0.3.0",
        "[method]descriptor.write-via-stream",
    );
    let socket_gate = ConsentGate::new("wasi:sockets/types@0.3.0", "[static]tcp-socket.create");
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(file_gate.clone())
        .middleware(socket_gate.clone())
        .build()
        .unwrap();
    let component = block_on(
        app.load("p3-narrowing", Component::from_bytes(COMPONENT).unwrap())
            .link(
                wasm_junction::wasi::provider()
                    .preopen(&directory.0, "/data", Access::ReadWrite)
                    .sockets(true),
            ),
    )
    .unwrap();

    block_on(async {
        file_gate.park_next().unwrap();
        let (write, ()) = tokio::join!(component.call(EXPORT, "write-file", Vec::new()), async {
            file_gate.wait_until_entered().await;
            component
                .relink(
                    wasm_junction::wasi::provider()
                        .preopen(&directory.0, "/data", Access::ReadOnly)
                        .sockets(false),
                )
                .unwrap();
            file_gate.release();
        });
        assert_in_flight_write_succeeded(&write.unwrap());
        assert_eq!(
            std::fs::read_to_string(directory.0.join("narrowing.txt")).unwrap(),
            "written"
        );
        assert!(matches!(
            component
                .call(EXPORT, "write-file", Vec::new())
                .await
                .unwrap()
                .as_slice(),
            [Val::Result(Err(Some(_)))]
        ));

        component
            .relink(
                wasm_junction::wasi::provider()
                    .preopen(&directory.0, "/data", Access::ReadWrite)
                    .sockets(true),
            )
            .unwrap();
        socket_gate.park_next().unwrap();
        let (socket, ()) = tokio::join!(
            component.call(EXPORT, "tcp-echo", vec![Val::U8(0)]),
            async {
                socket_gate.wait_until_entered().await;
                component
                    .relink(
                        wasm_junction::wasi::provider()
                            .preopen(&directory.0, "/data", Access::ReadOnly)
                            .sockets(false),
                    )
                    .unwrap();
                socket_gate.release();
            }
        );
        assert_in_flight_socket_succeeded(&socket.unwrap());
        assert!(matches!(
            component
                .call(EXPORT, "tcp-echo", vec![Val::U8(0)])
                .await
                .unwrap()
                .as_slice(),
            [Val::Result(Err(Some(_)))]
        ));

        component.relink(wasm_junction::wasi::provider()).unwrap();
        assert_eq!(
            component
                .call(EXPORT, "write-file", Vec::new())
                .await
                .unwrap(),
            [Val::Result(Err(Some(Box::new(Val::from(
                "no /data preopen"
            )))))]
        );
    });
}

#[cfg(feature = "wasi-p3")]
fn assert_in_flight_write_succeeded(values: &Vals) {
    assert_eq!(values.as_slice(), [Val::Result(Ok(None))]);
}

#[cfg(feature = "wasi-p3")]
fn assert_in_flight_socket_succeeded(values: &Vals) {
    assert!(matches!(
        values.as_slice(),
        [Val::Result(Ok(Some(value)))] if **value == Val::List(Vec::new())
    ));
}

#[cfg(feature = "wasi-p3")]
fn sockets_app(middleware: impl Middleware + 'static) -> Loaded {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(middleware)
        .build()
        .unwrap();
    block_on(
        app.load("p3", Component::from_bytes(COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider().sockets(true)),
    )
    .unwrap()
}

#[cfg(feature = "wasi-p3")]
fn socket_port(call: &Call) -> Option<u16> {
    call.facts()
        .get::<Addresses>()?
        .values
        .iter()
        .find_map(|address| match address {
            Address::Ip(address) => Some(address.port()),
            Address::Name(_) => None,
        })
}

#[cfg(feature = "wasi-p3")]
struct AnnounceListener(Mutex<Option<std::sync::mpsc::Sender<u16>>>);

#[cfg(feature = "wasi-p3")]
impl Middleware for AnnounceListener {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let port = (call.interface() == "wasi:sockets/types@0.3.0"
            && call.function() == "[method]tcp-socket.listen")
            .then(|| socket_port(&call))
            .flatten();
        if let Some(port) = port
            && let Some(sender) = self.0.lock().unwrap().take()
        {
            sender.send(port).unwrap();
        }
        next.run(call).await
    }
}

#[cfg(feature = "wasi-p3")]
fn tcp_request(port: u16, request: &[u8]) -> Vec<u8> {
    let mut client = tcp_connect(port);
    client.write_all(request).unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    let mut response = Vec::new();
    client.read_to_end(&mut response).unwrap();
    response
}

#[cfg(feature = "wasi-p3")]
fn tcp_connect(port: u16) -> TcpStream {
    loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(client) => return client,
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(1)),
        }
    }
}

#[test]
#[cfg(feature = "wasi-p3")]
fn tcp_accept_stream_echoes_two_complete_requests() {
    let (sender, receiver) = std::sync::mpsc::channel();
    let clients = std::thread::spawn(move || {
        let port = receiver.recv().unwrap();
        [
            tcp_request(port, b"first request"),
            tcp_request(port, b"second request"),
        ]
    });
    let app = sockets_app(AnnounceListener(Mutex::new(Some(sender))));

    let result = block_on(app.call(EXPORT, "tcp-echo", vec![Val::U8(2)])).unwrap();
    assert_eq!(
        result,
        [Val::Result(Ok(Some(Box::new(Val::List(vec![
            Val::from("first request"),
            Val::from("second request"),
        ])))))]
    );
    assert_eq!(
        clients.join().unwrap(),
        [b"first request".to_vec(), b"second request".to_vec()]
    );
}

#[cfg(feature = "wasi-p3")]
fn accept_stream(response: &Response) -> Result<StreamHandle, CallError> {
    let Some(Val::Result(Ok(Some(value)))) = response.get()? else {
        panic!("listen returned the wrong shape")
    };
    let Val::Stream(stream) = value.as_ref() else {
        panic!("listen returned no stream")
    };
    Ok(stream.clone())
}

#[cfg(feature = "wasi-p3")]
fn set_accept_stream(response: &mut Response, stream: StreamHandle) -> Result<(), CallError> {
    Ok(response.set(Val::Result(Ok(Some(Box::new(Val::Stream(stream))))))?)
}

#[cfg(feature = "wasi-p3")]
struct FilterAccepted {
    sender: Mutex<Option<std::sync::mpsc::Sender<u16>>>,
    accepted: Arc<AtomicUsize>,
    filtered: Arc<Mutex<BTreeSet<u32>>>,
    dropped: Arc<AtomicUsize>,
}

#[cfg(feature = "wasi-p3")]
impl Middleware for FilterAccepted {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let listen = call.interface() == "wasi:sockets/types@0.3.0"
            && call.function() == "[method]tcp-socket.listen";
        if listen
            && let Some(port) = socket_port(&call)
            && let Some(sender) = self.sender.lock().unwrap().take()
        {
            sender.send(port).unwrap();
        }
        let mut response = next.run(call).await?;
        if listen {
            let accepted = self.accepted.clone();
            let filtered = self.filtered.clone();
            let stream = accept_stream(&response)?.filter_items(move |item| {
                let keep = matches!(accepted.fetch_add(1, Ordering::Relaxed), 0 | 4..);
                if !keep && let Val::Resource(resource) = item {
                    filtered.lock().unwrap().insert(resource.id());
                }
                keep
            });
            set_accept_stream(&mut response, stream)?;
        }
        Ok(response)
    }

    fn event(&self, event: &Event) {
        if matches!(
            event,
            Event::ResourceDrop { interface, resource, id, .. }
                if interface.as_ref() == "wasi:sockets/types@0.3.0"
                    && resource.as_ref() == "tcp-socket"
                    && self.filtered.lock().unwrap().contains(id)
        ) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(feature = "wasi-p3")]
fn discarded_request(port: u16, request: &'static [u8]) -> std::thread::JoinHandle<bool> {
    let mut client = tcp_connect(port);
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .unwrap();
    std::thread::spawn(move || {
        let refused = |error: &std::io::Error| {
            matches!(
                error.kind(),
                std::io::ErrorKind::NotConnected
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
            )
        };
        if let Err(error) = client.write_all(request) {
            return refused(&error);
        }
        if let Err(error) = client.shutdown(Shutdown::Write) {
            return refused(&error);
        }
        let mut response = Vec::new();
        match client.read_to_end(&mut response) {
            Ok(_) => response.is_empty(),
            Err(error) => error.kind() == std::io::ErrorKind::ConnectionReset,
        }
    })
}

#[cfg(feature = "wasi-p3")]
fn wait_for_accept(accepted: &AtomicUsize, count: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while accepted.load(Ordering::Relaxed) < count {
        assert!(std::time::Instant::now() < deadline, "accept timed out");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[test]
#[cfg(feature = "wasi-p3")]
fn middleware_can_drop_an_accepted_socket() {
    let (port_sender, port_receiver) = std::sync::mpsc::channel();
    let accepted = Arc::new(AtomicUsize::new(0));
    let client_accepted = accepted.clone();
    let clients = std::thread::spawn(move || {
        let port = port_receiver.recv().unwrap();
        let first = tcp_request(port, b"first");
        let mut discarded = Vec::new();
        for (index, request) in [
            b"discarded one".as_slice(),
            b"discarded two",
            b"discarded three",
        ]
        .into_iter()
        .enumerate()
        {
            discarded.push(discarded_request(port, request));
            wait_for_accept(&client_accepted, index + 2);
        }
        let last = tcp_request(port, b"last");
        let discarded = discarded
            .into_iter()
            .map(|client| client.join().unwrap())
            .collect::<Vec<_>>();
        (first, discarded, last)
    });
    let dropped = Arc::new(AtomicUsize::new(0));
    let app = sockets_app(FilterAccepted {
        sender: Mutex::new(Some(port_sender)),
        accepted: accepted.clone(),
        filtered: Arc::new(Mutex::new(BTreeSet::new())),
        dropped: dropped.clone(),
    });

    let result = block_on(app.call(EXPORT, "tcp-echo", vec![Val::U8(2)])).unwrap();
    assert_eq!(
        result,
        [Val::Result(Ok(Some(Box::new(Val::List(vec![
            Val::from("first"),
            Val::from("last"),
        ])))))]
    );
    assert_eq!(
        clients.join().unwrap(),
        (b"first".to_vec(), vec![true; 3], b"last".to_vec())
    );
    assert_eq!(accepted.load(Ordering::Relaxed), 5);
    assert_eq!(dropped.load(Ordering::Relaxed), 3);
}

#[cfg(feature = "wasi-p3")]
struct ForeignAccepted {
    sender: std::sync::mpsc::Sender<u16>,
    saved: Arc<Mutex<Option<wasm_junction::Resource>>>,
    accepted: Arc<Mutex<BTreeSet<u32>>>,
    dropped: Arc<AtomicUsize>,
}

#[cfg(feature = "wasi-p3")]
impl Middleware for ForeignAccepted {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let listen = call.interface() == "wasi:sockets/types@0.3.0"
            && call.function() == "[method]tcp-socket.listen";
        if listen && let Some(port) = socket_port(&call) {
            self.sender.send(port).unwrap();
        }
        let mut response = next.run(call).await?;
        if listen {
            let mut stream = accept_stream(&response)?;
            let foreign = self.saved.lock().unwrap().clone();
            if let Some(foreign) = foreign {
                let mut input = InputStream::<Resource>::from_handle(stream.take())?;
                let (writer, output) = OutputStream::<Resource>::channel();
                let accepted = self.accepted.clone();
                tokio::spawn(async move {
                    let mut items = Vec::new();
                    while items.len() < 2 {
                        items.extend(input.read().await.unwrap().unwrap());
                    }
                    accepted
                        .lock()
                        .unwrap()
                        .extend(items.iter().map(Resource::id));
                    items.push(foreign);
                    writer.write(items).await.unwrap();
                });
                stream = output.into();
            } else {
                let saved = self.saved.clone();
                stream = stream.take().map_items(move |item| {
                    if let Val::Resource(current) = &item {
                        *saved.lock().unwrap() = Some(current.clone());
                    }
                    item
                });
            }
            set_accept_stream(&mut response, stream)?;
        }
        Ok(response)
    }

    fn event(&self, event: &Event) {
        if matches!(
            event,
            Event::ResourceDrop { id, .. }
                if self.accepted.lock().unwrap().contains(id)
        ) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[test]
#[cfg(feature = "wasi-p3")]
fn foreign_socket_in_an_accept_stream_is_refused() {
    let (sender, receiver) = std::sync::mpsc::channel();
    let clients = std::thread::spawn(move || {
        let first_port = receiver.recv().unwrap();
        let first = tcp_request(first_port, b"first");
        let second_port = receiver.recv().unwrap();
        let discarded = [
            discarded_request(second_port, b"discarded one"),
            discarded_request(second_port, b"discarded two"),
        ]
        .into_iter()
        .map(|client| client.join().unwrap())
        .collect::<Vec<_>>();
        (first, discarded)
    });
    let saved = Arc::new(Mutex::new(None));
    let dropped = Arc::new(AtomicUsize::new(0));
    let app = sockets_app(ForeignAccepted {
        sender,
        saved: saved.clone(),
        accepted: Arc::new(Mutex::new(BTreeSet::new())),
        dropped: dropped.clone(),
    });

    let first = block_on(app.call(EXPORT, "tcp-echo", vec![Val::U8(1)])).unwrap();
    assert_eq!(
        first,
        [Val::Result(Ok(Some(Box::new(Val::List(vec![Val::from(
            "first"
        )])))))]
    );
    let error = block_on(app.call(EXPORT, "tcp-accept-batch", vec![Val::U8(3)])).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert!(
        error
            .to_string()
            .contains("does not belong to this invocation")
    );
    assert_eq!(clients.join().unwrap(), (b"first".to_vec(), vec![true; 2]));
    assert_eq!(dropped.load(Ordering::Relaxed), 2);
    assert!(saved.lock().unwrap().is_some());
    let next = block_on(app.call(EXPORT, "lookup-localhost", Vec::new())).unwrap();
    let [Val::Result(Ok(Some(addresses)))] = next.as_slice() else {
        panic!("lookup returned the wrong shape")
    };
    assert!(matches!(addresses.as_ref(), Val::U32(count) if *count > 0));
}

#[test]
#[cfg(feature = "wasi-p3")]
fn tcp_stream_failures_reach_the_guest() {
    let app = sockets_app(Pass);

    let result = block_on(app.call(EXPORT, "tcp-stream-failures", Vec::new())).unwrap();
    assert_eq!(
        result,
        [Val::List(vec![
            Val::from("ErrorCode::InvalidState"),
            Val::from("ErrorCode::InvalidState")
        ])]
    );
}

#[cfg(feature = "wasi-p3")]
struct DropListener {
    events: ChannelEvents,
}

#[cfg(feature = "wasi-p3")]
impl Middleware for DropListener {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        next.run(call).await
    }

    fn event(&self, event: &Event) {
        record_channel_event(&self.events, event);
    }
}

#[test]
#[cfg(feature = "wasi-p3")]
fn dropping_accept_stream_stops_its_pump_and_preserves_the_next_call() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = sockets_app(DropListener {
        events: events.clone(),
    });

    let dropped = block_on(app.call(EXPORT, "drop-accept-stream", Vec::new())).unwrap();
    assert!(dropped.is_empty());
    let next = block_on(app.call(EXPORT, "lookup-localhost", Vec::new())).unwrap();
    let [Val::Result(Ok(Some(addresses)))] = next.as_slice() else {
        panic!("lookup returned the wrong shape")
    };
    assert!(matches!(addresses.as_ref(), Val::U32(count) if *count > 0));
    let events = events.lock().unwrap();
    let opens = events
        .iter()
        .filter(|event| event.0 && event.3 == ChannelDirection::HostToGuest)
        .count();
    let closes = events
        .iter()
        .filter(|event| !event.0 && event.3 == ChannelDirection::HostToGuest)
        .count();
    assert!(opens > 0);
    assert_eq!(opens, closes);
}

#[cfg(feature = "wasi-p3")]
type ObservedSocketCalls = Arc<Mutex<Vec<(String, Vals, Vec<Address>)>>>;

#[cfg(feature = "wasi-p3")]
struct ObserveUdp {
    sender: Mutex<Option<std::sync::mpsc::Sender<u16>>>,
    calls: ObservedSocketCalls,
}

#[cfg(feature = "wasi-p3")]
impl Middleware for ObserveUdp {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let observed = (call.interface() == "wasi:sockets/types@0.3.0"
            && matches!(
                call.function(),
                "[method]udp-socket.send" | "[method]udp-socket.receive"
            ))
            || call.interface() == "wasi:sockets/ip-name-lookup@0.3.0";
        if observed {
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
        if call.function() == "[method]udp-socket.receive"
            && let Some(port) = socket_port(&call)
            && let Some(sender) = self.sender.lock().unwrap().take()
        {
            sender.send(port).unwrap();
        }
        next.run(call).await
    }
}

#[test]
#[cfg(feature = "wasi-p3")]
fn udp_and_lookup_cross_middleware_with_socket_context() {
    let (sender, receiver) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || {
        let socket = StdUdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let port = receiver.recv().unwrap();
        socket.send_to(b"datagram", ("127.0.0.1", port)).unwrap();
        let mut bytes = [0; 32];
        let (length, _) = socket.recv_from(&mut bytes).unwrap();
        bytes[..length].to_vec()
    });
    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = sockets_app(ObserveUdp {
        sender: Mutex::new(Some(sender)),
        calls: calls.clone(),
    });

    let result = block_on(app.call(EXPORT, "udp-receive", Vec::new())).unwrap();
    assert_eq!(
        result,
        [Val::Result(Ok(Some(Box::new(Val::from("datagram")))))]
    );
    assert_eq!(peer.join().unwrap(), b"datagram");
    let lookup = block_on(app.call(EXPORT, "lookup-localhost", Vec::new())).unwrap();
    assert!(matches!(
        lookup.as_slice(),
        [Val::Result(Ok(Some(value)))] if matches!(value.as_ref(), Val::U32(count) if *count > 0)
    ));

    let calls = calls.lock().unwrap();
    for function in ["[method]udp-socket.receive", "[method]udp-socket.send"] {
        let (_, _, facts) = calls
            .iter()
            .find(|(observed, _, _)| observed == function)
            .unwrap();
        assert!(
            facts
                .iter()
                .any(|address| { matches!(address, Address::Ip(address) if address.port() > 0) })
        );
    }
    assert!(calls.iter().any(|(function, args, _)| {
        function == "resolve-addresses" && args.first() == Some(&Val::from("localhost"))
    }));
}

#[test]
#[cfg(feature = "wasi-p3")]
fn filesystem_streams_write_append_read_and_list() {
    let directory = TestDirectory::new("streams");
    std::fs::write(directory.0.join("first.txt"), b"first").unwrap();
    std::fs::write(directory.0.join("second.txt"), b"second").unwrap();
    let app = filesystem_app(Pass, &directory);

    let result = block_on(app.call(EXPORT, "filesystem", Vec::new())).unwrap();
    let [Val::String(result)] = result.as_slice() else {
        panic!("filesystem probe returned the wrong shape")
    };
    let expected = std::fs::read_dir(&directory.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(result, &format!("hello world|{expected}"));
    assert_eq!(
        std::fs::read(directory.0.join("note.txt")).unwrap(),
        b"hello world"
    );
}

#[cfg(feature = "wasi-p3")]
type ObservedFilesystemCalls = Arc<Mutex<Vec<(String, Vals, Vec<String>)>>>;

#[cfg(feature = "wasi-p3")]
struct ObserveFilesystemPaths(ObservedFilesystemCalls);

#[cfg(feature = "wasi-p3")]
impl Middleware for ObserveFilesystemPaths {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == "wasi:filesystem/types@0.3.0"
            && matches!(
                call.function(),
                "[method]descriptor.open-at"
                    | "[method]descriptor.stat"
                    | "[method]descriptor.read-directory"
                    | "[drop]descriptor"
            )
        {
            self.0.lock().unwrap().push((
                call.function().to_owned(),
                call.args()
                    .iter()
                    .map(|(_, value)| value)
                    .cloned()
                    .collect(),
                call.facts()
                    .get::<wasm_junction::wasi::filesystem::Preopen>()
                    .map_or_else(Vec::new, |fact| fact.guest_paths.clone()),
            ));
        }
        next.run(call).await
    }
}

#[test]
#[cfg(feature = "wasi-p3")]
fn derived_p3_descriptors_carry_their_lexical_guest_paths() {
    let directory = TestDirectory::new("descriptor-paths");
    std::fs::create_dir_all(directory.0.join("private/nested")).unwrap();
    std::fs::write(directory.0.join("private/passwords.md"), b"secret").unwrap();
    std::fs::write(directory.0.join("private/nested/diary.md"), b"private").unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = filesystem_app(ObserveFilesystemPaths(seen.clone()), &directory);

    block_on(app.call(EXPORT, "descriptor-paths", Vec::new())).unwrap();

    let seen = seen.lock().unwrap();
    let open_context = |path: &str| {
        seen.iter()
            .find(|(function, args, _)| {
                function == "[method]descriptor.open-at" && args.get(2) == Some(&Val::from(path))
            })
            .and_then(|(_, _, paths)| paths.first())
    };
    assert_eq!(open_context("private").map(String::as_str), Some("/data"));
    assert_eq!(
        open_context("passwords.md").map(String::as_str),
        Some("/data/private")
    );
    assert_eq!(
        open_context("./nested").map(String::as_str),
        Some("/data/private")
    );
    assert_eq!(
        open_context("diary.md").map(String::as_str),
        Some("/data/private/nested")
    );
    assert!(seen.iter().any(|(function, _, paths)| {
        function == "[method]descriptor.read-directory" && paths == &["/data/private"]
    }));
    assert!(seen.iter().any(|(function, args, paths)| {
        function == "[drop]descriptor" && args.len() == 1 && !paths.is_empty()
    }));
    for path in [
        "/data",
        "/data/private/passwords.md",
        "/data/private/nested/diary.md",
    ] {
        assert!(seen.iter().any(|(function, _, paths)| {
            function == "[method]descriptor.stat" && paths == &[path]
        }));
    }
}

#[cfg(feature = "wasi-p3")]
struct HideEntry;

#[cfg(feature = "wasi-p3")]
impl Middleware for HideEntry {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let hide = call.interface() == "wasi:filesystem/types@0.3.0"
            && call.function() == "[method]descriptor.read-directory";
        let mut response = next.run(call).await?;
        if hide {
            let Some(Val::Tuple(mut pair)) = response.get()?.cloned() else {
                return Err(CallError::trap("directory read returned the wrong shape"));
            };
            let Some(Val::Stream(stream)) = pair.first_mut() else {
                return Err(CallError::trap("directory read returned no stream"));
            };
            *stream = stream.take().filter_items(|item| {
                let Val::Record(fields) = item else {
                    return true;
                };
                !fields.iter().any(|(name, value)| {
                    name == "name" && value == &Val::String("hidden.txt".to_owned())
                })
            });
            response.set(Val::Tuple(pair))?;
        }
        Ok(response)
    }
}

#[test]
#[cfg(feature = "wasi-p3")]
fn middleware_filters_directory_entries_before_the_guest_reads_them() {
    let directory = TestDirectory::new("filter");
    std::fs::write(directory.0.join("visible.txt"), b"visible").unwrap();
    std::fs::write(directory.0.join("hidden.txt"), b"hidden").unwrap();
    let app = filesystem_app(HideEntry, &directory);

    let result = block_on(app.call(EXPORT, "list-directory", Vec::new())).unwrap();
    assert_eq!(
        result,
        [Val::Result(Ok(Some(Box::new(Val::List(vec![Val::from(
            "visible.txt"
        )])))))]
    );
}

#[cfg(feature = "wasi-p3")]
struct RefuseDirectoryOnce(AtomicBool);

#[cfg(feature = "wasi-p3")]
impl Middleware for RefuseDirectoryOnce {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() == "[method]descriptor.read-directory"
            && !self.0.swap(true, Ordering::Relaxed)
        {
            Err(CallError::refused("directory listing denied"))
        } else {
            next.run(call).await
        }
    }
}

#[test]
#[cfg(feature = "wasi-p3")]
fn refused_directory_read_returns_access_and_the_next_call_works() {
    let directory = TestDirectory::new("refusal");
    std::fs::write(directory.0.join("visible.txt"), b"visible").unwrap();
    let app = filesystem_app(RefuseDirectoryOnce(AtomicBool::new(false)), &directory);

    let refused = block_on(app.call(EXPORT, "list-directory", Vec::new())).unwrap();
    assert_eq!(
        refused,
        [Val::Result(Err(Some(Box::new(Val::from(
            "ErrorCode::Access"
        )))))]
    );
    let allowed = block_on(app.call(EXPORT, "list-directory", Vec::new())).unwrap();
    assert_eq!(
        allowed,
        [Val::Result(Ok(Some(Box::new(Val::List(vec![Val::from(
            "visible.txt"
        )])))))]
    );
}

#[test]
// macOS rejects this filename before the guest can read the directory.
#[cfg(all(feature = "wasi-p3", unix, not(target_os = "macos")))]
fn directory_stream_failure_reaches_the_guest() {
    use std::os::unix::ffi::OsStringExt;

    let directory = TestDirectory::new("failure");
    let invalid = std::ffi::OsString::from_vec(vec![0xff]);
    std::fs::write(directory.0.join(invalid), b"invalid name").unwrap();
    let app = filesystem_app(Pass, &directory);

    let result = block_on(app.call(EXPORT, "list-directory", Vec::new())).unwrap();
    assert_eq!(
        result,
        [Val::Result(Err(Some(Box::new(Val::from(
            "ErrorCode::IllegalByteSequence"
        )))))]
    );
}

#[cfg(feature = "wasi-p3")]
struct DirectoryEvents(ChannelEvents);

#[cfg(feature = "wasi-p3")]
impl Middleware for DirectoryEvents {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        next.run(call).await
    }

    fn event(&self, event: &Event) {
        record_channel_event(&self.0, event);
    }
}

#[test]
#[cfg(feature = "wasi-p3")]
fn dropping_directory_listing_stops_its_pump_and_preserves_the_next_call() {
    let directory = TestDirectory::new("drop");
    std::fs::write(directory.0.join("visible.txt"), b"visible").unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = filesystem_app(DirectoryEvents(events.clone()), &directory);

    let result = block_on(app.call(EXPORT, "drop-directory-listing", Vec::new())).unwrap();
    assert_eq!(result, [Val::List(vec![Val::from("visible.txt")])]);
    let events = events.lock().unwrap();
    assert_eq!(events.iter().filter(|event| event.0).count(), 4);
    assert_eq!(events.iter().filter(|event| !event.0).count(), 4);
}

#[test]
#[cfg(feature = "wasi-p3")]
fn preview_3_environment_and_arguments_match_preview_2() {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let provider = wasm_junction::wasi::provider()
        .env("GREETING", "hello")
        .arg("alpha");
    let p2 = block_on(
        app.load("p2", Component::from_bytes(P2_COMPONENT).unwrap())
            .link(provider.clone()),
    )
    .unwrap();
    let p3 = block_on(
        app.load("p3", Component::from_bytes(COMPONENT).unwrap())
            .link(provider),
    )
    .unwrap();
    let environment = block_on(p2.call(P2_EXPORT, "read", vec![Val::from("GREETING")])).unwrap();
    let [Val::Option(Some(environment))] = environment.as_slice() else {
        panic!("Preview 2 environment returned the wrong shape")
    };
    let Val::String(environment) = environment.as_ref() else {
        panic!("Preview 2 environment value was not a string")
    };
    let arguments = block_on(p2.call(P2_EXPORT, "arguments", Vec::new())).unwrap();
    let [Val::List(arguments)] = arguments.as_slice() else {
        panic!("Preview 2 arguments returned the wrong shape")
    };
    let arguments: Vec<_> = arguments
        .iter()
        .map(|argument| match argument {
            Val::String(argument) => argument.as_str(),
            _ => panic!("Preview 2 argument was not a string"),
        })
        .collect();

    let result = block_on(p3.call(EXPORT, "cli", Vec::new())).unwrap();
    let [Val::String(result)] = result.as_slice() else {
        panic!("Preview 3 CLI probe returned the wrong shape")
    };
    let expected = format!("[(\"GREETING\", \"{environment}\")]|{arguments:?}|");
    assert!(result.starts_with(&expected), "{result}");
}

#[cfg(feature = "wasi-p3")]
type ChannelEvents = Arc<Mutex<Vec<(bool, wasm_junction::InvocationId, u64, ChannelDirection)>>>;
#[cfg(feature = "wasi-p3")]
type CapturedBytes = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

#[cfg(feature = "wasi-p3")]
fn record_channel_event(events: &ChannelEvents, event: &Event) {
    let observation = match event {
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
    if let Some(observation) = observation {
        events.lock().unwrap().push(observation);
    }
}

#[cfg(feature = "wasi-p3")]
fn assert_channel_closed(
    events: &ChannelEvents,
    invocation: wasm_junction::InvocationId,
    direction: ChannelDirection,
) {
    let events: Vec<_> = events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| event.1 == invocation && event.3 == direction)
        .copied()
        .collect();
    assert_eq!(events.len(), 2);
    assert!(events[0].0);
    assert_eq!(events[1], (false, invocation, events[0].2, direction));
}

#[cfg(feature = "wasi-p3")]
struct StdioPolicy {
    refuse_stdout: bool,
    bytes: CapturedBytes,
    calls: Arc<Mutex<Vec<wasm_junction::InvocationId>>>,
    events: ChannelEvents,
}

#[cfg(feature = "wasi-p3")]
impl Middleware for StdioPolicy {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() != "write-via-stream" {
            return next.run(call).await;
        }
        self.calls.lock().unwrap().push(call.invocation_id());
        let Val::Stream(stream) = call.args().get("data")?.clone() else {
            return Err(CallError::trap("stdio did not carry a byte stream"));
        };
        let bytes = InputStream::try_from(stream)
            .map_err(|error| CallError::trap(error.to_string()))?
            .read_all()
            .await
            .map_err(|error| CallError::trap(error.to_string()))?;
        self.bytes
            .lock()
            .unwrap()
            .push((call.interface().to_owned(), bytes.clone()));
        if self.refuse_stdout && call.interface() == "wasi:cli/stdout@0.3.0" {
            return Err(CallError::refused("stdout denied"));
        }
        call.args_mut().set(
            "data",
            Val::Stream(StreamHandle::from(OutputStream::from_bytes(bytes))),
        )?;
        next.run(call).await
    }

    fn event(&self, event: &Event) {
        record_channel_event(&self.events, event);
    }
}

#[test]
#[cfg(feature = "wasi-p3")]
fn output_bytes_and_completion_cross_middleware() {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = p3_app(StdioPolicy {
        refuse_stdout: false,
        bytes: bytes.clone(),
        calls: calls.clone(),
        events: events.clone(),
    });
    let result = block_on(app.call(EXPORT, "cli", Vec::new())).unwrap();
    let [Val::String(result)] = result.as_slice() else {
        panic!("CLI probe returned the wrong shape")
    };
    assert!(result.contains("|0|ok|true|true|"));
    assert_eq!(
        *bytes.lock().unwrap(),
        [
            ("wasi:cli/stdout@0.3.0".to_owned(), b"stdout".to_vec()),
            ("wasi:cli/stderr@0.3.0".to_owned(), b"stderr".to_vec()),
        ]
    );

    let calls = calls.lock().unwrap();
    let events = events.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(events.len(), 6);
    for (open, invocation, stream, direction) in events.iter().filter(|event| event.0) {
        assert!(*open);
        assert!(calls.contains(invocation));
        assert!(events.contains(&(false, *invocation, *stream, *direction)));
    }
}

#[test]
#[cfg(feature = "wasi-p3")]
fn output_refusal_resolves_to_the_cli_error() {
    let app = p3_app(StdioPolicy {
        refuse_stdout: true,
        bytes: Arc::new(Mutex::new(Vec::new())),
        calls: Arc::new(Mutex::new(Vec::new())),
        events: Arc::new(Mutex::new(Vec::new())),
    });
    let result = block_on(app.call(EXPORT, "cli", Vec::new())).unwrap();
    let [Val::String(result)] = result.as_slice() else {
        panic!("CLI probe returned the wrong shape")
    };
    assert!(result.contains("|0|ok|false|true|"));
}

#[cfg(feature = "wasi-p3")]
struct RefuseStdin {
    invocation: Arc<Mutex<Option<wasm_junction::InvocationId>>>,
    events: ChannelEvents,
}

#[cfg(feature = "wasi-p3")]
impl Middleware for RefuseStdin {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == "wasi:cli/stdin@0.3.0" {
            *self.invocation.lock().unwrap() = Some(call.invocation_id());
            Err(CallError::refused("stdin denied"))
        } else {
            next.run(call).await
        }
    }

    fn event(&self, event: &Event) {
        record_channel_event(&self.events, event);
    }
}

#[test]
#[cfg(feature = "wasi-p3")]
fn stdin_refusal_returns_a_closed_stream_and_io_completion() {
    let invocation = Arc::new(Mutex::new(None));
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = p3_app(RefuseStdin {
        invocation: invocation.clone(),
        events: events.clone(),
    });
    let result = block_on(app.call(EXPORT, "cli", Vec::new())).unwrap();
    let [Val::String(result)] = result.as_slice() else {
        panic!("CLI probe returned the wrong shape")
    };
    assert!(result.contains("|0|io|true|true|"));
    assert_channel_closed(
        &events,
        invocation.lock().unwrap().unwrap(),
        ChannelDirection::HostToGuest,
    );
}

#[cfg(feature = "wasi-p3")]
struct BlockOutputNext {
    claimed: AtomicBool,
    opened: AtomicBool,
    hold_guest: AtomicBool,
    state: Arc<OutputDropState>,
}

#[cfg(feature = "wasi-p3")]
#[derive(Default)]
struct OutputDropState {
    entered: Notify,
    progressed: Notify,
    waiting: Notify,
    writer: Mutex<Option<OutputStreamWriter>>,
    invocation: Mutex<Option<wasm_junction::InvocationId>>,
    events: ChannelEvents,
}

#[cfg(feature = "wasi-p3")]
impl Middleware for BlockOutputNext {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        let progressed = self.opened.load(Ordering::Relaxed)
            && call.interface() == "wasi:cli/environment@0.3.0"
            && call.function() == "get-arguments";
        if progressed {
            self.state.progressed.notify_one();
        }
        let hold = self.opened.load(Ordering::Relaxed)
            && call.interface() == "wasi:clocks/monotonic-clock@0.3.0"
            && call.function() == "wait-for";
        if hold && self.hold_guest.swap(false, Ordering::Relaxed) {
            self.state.waiting.notify_one();
            return std::future::pending().await;
        }
        let block = call.interface() == "wasi:cli/stdout@0.3.0"
            && !self.claimed.swap(true, Ordering::Relaxed);
        if !block {
            return next.run(call).await;
        }
        *self.state.invocation.lock().unwrap() = Some(call.invocation_id());
        let (writer, stream) = OutputStream::channel();
        *self.state.writer.lock().unwrap() = Some(writer);
        call.args_mut()
            .set("data", Val::Stream(StreamHandle::from(stream)))?;
        self.state.entered.notify_one();
        next.run(call).await
    }

    fn event(&self, event: &Event) {
        if matches!(
            event,
            Event::ChannelOpen {
                direction: ChannelDirection::GuestToHost,
                ..
            }
        ) {
            self.opened.store(true, Ordering::Relaxed);
        }
        record_channel_event(&self.state.events, event);
    }
}

#[cfg(feature = "wasi-p3")]
async fn assert_store_usable(app: &Loaded) {
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        app.call(EXPORT, "cli", Vec::new()),
    )
    .await
    .unwrap()
    .unwrap();
}

#[test]
#[cfg(feature = "wasi-p3")]
fn dropping_output_completion_finishes_cleanly() {
    let state = Arc::new(OutputDropState::default());
    let app = p3_app(BlockOutputNext {
        claimed: AtomicBool::new(false),
        opened: AtomicBool::new(false),
        hold_guest: AtomicBool::new(false),
        state: state.clone(),
    });
    block_on(async {
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut call = Box::pin(app.call(EXPORT, "drop-output-completion", Vec::new()));
            let ready = async {
                tokio::join!(state.entered.notified(), state.progressed.notified());
            };
            tokio::pin!(ready);
            tokio::select! {
                biased;
                () = &mut ready => {}
                result = &mut call => panic!("output call resolved before guest progress: {result:?}"),
            }
            state.writer.lock().unwrap().take();
            call.await
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result, [Val::List(vec![Val::from("alpha")])]);
        let invocation = state.invocation.lock().unwrap().unwrap();
        assert_channel_closed(&state.events, invocation, ChannelDirection::GuestToHost);
        assert_store_usable(&app).await;
    });
}

#[test]
#[cfg(feature = "wasi-p3")]
fn canceling_invocation_inside_output_next_closes_the_channel() {
    let state = Arc::new(OutputDropState::default());
    let app = p3_app(BlockOutputNext {
        claimed: AtomicBool::new(false),
        opened: AtomicBool::new(false),
        hold_guest: AtomicBool::new(true),
        state: state.clone(),
    });
    block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut call = Box::pin(app.call(EXPORT, "drop-output-completion", Vec::new()));
            let ready = async {
                tokio::join!(state.entered.notified(), state.waiting.notified());
            };
            tokio::pin!(ready);
            tokio::select! {
                biased;
                () = &mut ready => {}
                result = &mut call => panic!("blocked output call returned: {result:?}"),
            }
            drop(call);
            state.writer.lock().unwrap().take();
            let invocation = state.invocation.lock().unwrap().unwrap();
            loop {
                let closed = state.events.lock().unwrap().iter().any(|event| {
                    !event.0 && event.1 == invocation && event.3 == ChannelDirection::GuestToHost
                });
                if closed {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert_channel_closed(&state.events, invocation, ChannelDirection::GuestToHost);
        })
        .await
        .unwrap();
        assert_store_usable(&app).await;
    });
}

#[cfg(feature = "wasi-p3")]
struct RefuseExit(Arc<Mutex<Option<(String, Vals)>>>);

#[cfg(feature = "wasi-p3")]
impl Middleware for RefuseExit {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == "wasi:cli/exit@0.3.0" {
            *self.0.lock().unwrap() = Some((
                call.function().to_owned(),
                call.args()
                    .iter()
                    .map(|(_, value)| value)
                    .cloned()
                    .collect(),
            ));
            Err(CallError::refused("Preview 3 exit denied"))
        } else {
            next.run(call).await
        }
    }
}

#[test]
#[cfg(feature = "wasi-p3")]
fn refused_exit_is_observed_and_ends_the_invocation() {
    let seen = Arc::new(Mutex::new(None));
    let app = p3_app(RefuseExit(seen.clone()));
    let error = block_on(app.call(EXPORT, "exit-code", Vec::new())).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.to_string(), "Preview 3 exit denied");
    assert_eq!(
        *seen.lock().unwrap(),
        Some(("exit-with-code".to_owned(), vec![Val::U8(7)]))
    );
}

#[cfg(feature = "wasi-p3")]
enum RewriteTerminalInput {
    Foreign(Mutex<Option<wasm_junction::Resource>>),
    Mistyped,
    Unscoped,
}

#[cfg(feature = "wasi-p3")]
impl Middleware for RewriteTerminalInput {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == "wasi:cli/terminal-input@0.3.0"
            && call.function() == "[drop]terminal-input"
        {
            let Some(Val::Resource(current)) = call.args().iter().map(|(_, value)| value).next()
            else {
                panic!("terminal drop did not receive a resource");
            };
            let replacement = match self {
                Self::Foreign(saved) => {
                    let mut saved = saved.lock().unwrap();
                    if let Some(foreign) = saved.as_ref() {
                        foreign.clone()
                    } else {
                        *saved = Some(current.clone());
                        return Ok(call.respond_with(None)?);
                    }
                }
                Self::Mistyped => wasm_junction::Resource::__owned_for_invocation(
                    "wasi:cli/terminal-output@0.3.0",
                    "terminal-output",
                    current.id(),
                    call.invocation_id(),
                ),
                Self::Unscoped => wasm_junction::Resource::__owned(
                    current.interface(),
                    current.name(),
                    current.id(),
                ),
            };
            call.args_mut().set("self", Val::Resource(replacement))?;
        }
        let invocation = call.invocation_id();
        let terminal_stdin = call.interface() == "wasi:cli/terminal-stdin@0.3.0"
            && call.function() == "get-terminal-stdin";
        let mut response = next.run(call).await?;
        if terminal_stdin {
            response.set(Val::Option(Some(Box::new(Val::Resource(
                wasm_junction::Resource::__owned_for_invocation(
                    "wasi:cli/terminal-input@0.3.0",
                    "terminal-input",
                    23,
                    invocation,
                ),
            )))))?;
        }
        Ok(response)
    }
}

#[cfg(feature = "wasi-p3")]
fn assert_invalid_terminal_handle(
    middleware: RewriteTerminalInput,
    kind: CallErrorKind,
    expected: &str,
) {
    let app = p3_app(middleware);
    let error = block_on(app.call(EXPORT, "cli", Vec::new())).unwrap_err();
    assert_eq!(error.kind(), kind);
    assert!(error.to_string().contains(expected));
}

#[test]
#[cfg(feature = "wasi-p3")]
fn foreign_terminal_handle_is_refused() {
    let app = p3_app(RewriteTerminalInput::Foreign(Mutex::new(None)));
    block_on(app.call(EXPORT, "cli", Vec::new())).unwrap();
    let error = block_on(app.call(EXPORT, "cli", Vec::new())).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert!(
        error
            .to_string()
            .contains("does not belong to this invocation")
    );
}

#[test]
#[cfg(feature = "wasi-p3")]
fn mistyped_terminal_handle_is_refused() {
    assert_invalid_terminal_handle(
        RewriteTerminalInput::Mistyped,
        CallErrorKind::Trap,
        "does not match",
    );
}

#[test]
#[cfg(feature = "wasi-p3")]
fn unscoped_terminal_handle_is_refused() {
    assert_invalid_terminal_handle(
        RewriteTerminalInput::Unscoped,
        CallErrorKind::Refused,
        "does not belong to this invocation",
    );
}

#[cfg(feature = "wasi-p3")]
struct RecordTerminalDrops(Arc<Mutex<Vec<String>>>);

#[cfg(feature = "wasi-p3")]
impl Middleware for RecordTerminalDrops {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if matches!(
            call.function(),
            "[drop]terminal-input" | "[drop]terminal-output"
        ) {
            self.0.lock().unwrap().push(call.function().to_owned());
            return Ok(call.respond_with(None)?);
        }
        let invocation = call.invocation_id();
        let terminal = match call.interface() {
            "wasi:cli/terminal-stdin@0.3.0" => {
                Some(("wasi:cli/terminal-input@0.3.0", "terminal-input", 31))
            }
            "wasi:cli/terminal-stdout@0.3.0" | "wasi:cli/terminal-stderr@0.3.0" => {
                Some(("wasi:cli/terminal-output@0.3.0", "terminal-output", 32))
            }
            _ => None,
        };
        let mut response = next.run(call).await?;
        if let Some((interface, name, id)) = terminal {
            response.set(Val::Option(Some(Box::new(Val::Resource(
                wasm_junction::Resource::__owned_for_invocation(interface, name, id, invocation),
            )))))?;
        }
        Ok(response)
    }
}

#[test]
#[cfg(feature = "wasi-p3")]
fn every_terminal_resource_drop_crosses_middleware() {
    let drops = Arc::new(Mutex::new(Vec::new()));
    let app = p3_app(RecordTerminalDrops(drops.clone()));
    let result = block_on(app.call(EXPORT, "cli", Vec::new())).unwrap();
    let [Val::String(result)] = result.as_slice() else {
        panic!("CLI probe returned the wrong shape")
    };
    assert!(result.ends_with("(true, true, true)"));
    let mut drops = drops.lock().unwrap().clone();
    drops.sort();
    assert_eq!(
        drops,
        [
            "[drop]terminal-input",
            "[drop]terminal-output",
            "[drop]terminal-output",
        ]
    );
}

#[test]
#[cfg(feature = "wasi-p3")]
fn p3_clock_waits_can_await_middleware_and_be_rewritten() {
    let calls = Arc::new(AtomicUsize::new(0));
    let app = p3_app(WaitBehavior {
        refuse: false,
        calls: calls.clone(),
    });
    let values = block_on(app.call(EXPORT, "coverage", Vec::new())).unwrap();
    assert_eq!(values, [Val::from("true|true|4|5|true|true")]);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

#[cfg(feature = "wasi-p3")]
type PendingCall<'a> = std::pin::Pin<Box<dyn Future<Output = Result<Vals, CallError>> + 'a>>;

/// Parks the call that `gate` selects in a Preview 3 or Preview 2 probe, then completes a call
/// into the same component and one into the other while it waits, all on one thread.
#[cfg(feature = "wasi-p3")]
fn calls_complete_while_a_wasi_import_waits(gate: &ConsentGate, parked_in_p3: bool) {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(gate.clone())
        .build()
        .unwrap();
    block_on(async {
        let p2 = app
            .load("p2", Component::from_bytes(P2_COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider())
            .await
            .unwrap();
        let p3 = app
            .load("p3", Component::from_bytes(COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider())
            .await
            .unwrap();
        let probe = |in_p3: bool| -> PendingCall<'_> {
            if in_p3 {
                Box::pin(p3.call(EXPORT, "coverage", Vec::new()))
            } else {
                Box::pin(p2.call(P2_EXPORT, "current-directory", Vec::new()))
            }
        };
        gate.park_next().unwrap();
        let mut waiting = probe(parked_in_p3);
        std::future::poll_fn(|context| {
            assert!(waiting.as_mut().poll(context).is_pending());
            if gate.is_parked() {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;

        probe(parked_in_p3).await.unwrap();
        probe(!parked_in_p3).await.unwrap();
        assert!(gate.is_parked());
        gate.release();
        waiting.await.unwrap();
    });
}

#[test]
#[cfg(feature = "wasi-p3")]
fn calls_complete_while_a_p3_import_waits_in_middleware() {
    let gate = ConsentGate::new("wasi:clocks/monotonic-clock@0.3.0", "wait-for");
    calls_complete_while_a_wasi_import_waits(&gate, true);
}

#[test]
#[cfg(feature = "wasi-p3")]
fn calls_complete_while_a_p2_import_waits_in_middleware() {
    let gate = ConsentGate::new("wasi:cli/environment@0.2.12", "initial-cwd");
    calls_complete_while_a_wasi_import_waits(&gate, false);
}

#[test]
#[cfg(feature = "wasi-p3")]
fn refusal_of_a_p3_function_without_an_error_result_traps() {
    let app = p3_app(WaitBehavior {
        refuse: true,
        calls: Arc::new(AtomicUsize::new(0)),
    });
    let error = block_on(app.call(EXPORT, "coverage", Vec::new())).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.to_string(), "p3 wait denied");
}

#[cfg(feature = "wasi-p3")]
struct RecordGates(Arc<Mutex<BTreeSet<(String, String)>>>);

#[cfg(feature = "wasi-p3")]
impl Middleware for RecordGates {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface().starts_with("wasi:") {
            self.0
                .lock()
                .unwrap()
                .insert((call.interface().to_owned(), call.function().to_owned()));
        }
        next.run(call).await
    }
}

#[test]
#[cfg(feature = "wasi-p3")]
fn every_function_in_each_gated_p3_interface_has_a_gate() {
    let seen = Arc::new(Mutex::new(BTreeSet::new()));
    let app = p3_app(RecordGates(seen.clone()));
    block_on(app.call(EXPORT, "coverage", Vec::new())).unwrap();
    block_on(app.call(EXPORT, "exit-success", Vec::new())).unwrap_err();
    block_on(app.call(EXPORT, "exit-code", Vec::new())).unwrap_err();
    let directory = TestDirectory::new("coverage");
    let filesystem = filesystem_app(RecordGates(seen.clone()), &directory);
    block_on(filesystem.call(EXPORT, "filesystem-coverage", Vec::new())).unwrap();
    let sockets = sockets_app(RecordGates(seen.clone()));
    block_on(sockets.call(EXPORT, "sockets-coverage", Vec::new())).unwrap();

    let mut expected = p3_wit_functions();
    expected.insert((
        "wasi:filesystem/types@0.3.0".to_owned(),
        "[drop]descriptor".to_owned(),
    ));
    expected.insert((
        "wasi:sockets/types@0.3.0".to_owned(),
        "[drop]tcp-socket".to_owned(),
    ));
    expected.insert((
        "wasi:sockets/types@0.3.0".to_owned(),
        "[drop]udp-socket".to_owned(),
    ));
    assert_eq!(*seen.lock().unwrap(), expected);
}

#[cfg(feature = "wasi-p3")]
fn p3_wit_functions() -> BTreeSet<(String, String)> {
    let output = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--locked"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    assert!(output.status.success(), "cargo metadata failed");
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let manifests: Vec<_> = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|package| package["name"] == "wasmtime-wasi")
        .map(|package| package["manifest_path"].as_str().unwrap())
        .collect();
    assert_eq!(manifests.len(), 1, "expected one resolved wasmtime-wasi");
    let wit = Path::new(manifests[0]).parent().unwrap().join("src/p3/wit");
    let mut resolve = wit_parser::Resolve::default();
    resolve.push_dir(wit).unwrap();

    resolve
        .packages
        .iter()
        .flat_map(|(_, package)| {
            package.interfaces.iter().filter_map(|(name, interface)| {
                let name = package.name.interface_id(name);
                WASI_INTERFACES
                    .contains(&name.as_str())
                    .then_some((name, &resolve.interfaces[*interface]))
            })
        })
        .flat_map(|(interface, definition)| {
            definition
                .functions
                .keys()
                .map(move |function| (interface.clone(), function.clone()))
        })
        .collect()
}

#[test]
#[cfg(feature = "wasi-p3")]
fn ungated_p3_interfaces_remain_missing() {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();

    let name = "wasi:http/types@0.3.0";
    let component = Component::from_bytes(component_importing("http", "types")).unwrap();
    let LifecycleError::MissingImports(missing) = block_on(
        app.load("http", component)
            .link(wasm_junction::wasi::provider()),
    )
    .unwrap_err() else {
        panic!("expected {name} to remain missing");
    };
    assert_eq!(missing, [name]);
}

#[cfg(feature = "wasi-p3")]
fn component_importing(package: &str, interface: &str) -> Vec<u8> {
    let wit = format!(
        "package wasi:{package}@0.3.0; interface {interface} {{ probe: func(); }} world fixture {{ import {interface}; }}"
    );
    let mut resolve = Resolve::default();
    let package = resolve.push_str("fixture.wit", &wit).unwrap();
    let world = resolve.select_world(&[package], Some("fixture")).unwrap();
    let mut module = dummy_module(&resolve, world, ManglingAndAbi::Standard32);
    embed_component_metadata(&mut module, &resolve, world, StringEncoding::UTF8).unwrap();
    ComponentEncoder::default()
        .module(&module)
        .unwrap()
        .validate(true)
        .encode()
        .unwrap()
}
