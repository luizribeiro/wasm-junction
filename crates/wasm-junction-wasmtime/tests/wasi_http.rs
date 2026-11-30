//! WASI Preview 3 outgoing HTTP behavior.

#![cfg(all(feature = "wasi-http", feature = "wasi-p3"))]

mod support;

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use support::{HttpServer, TcpProbeServer};
use wasm_junction::wasi::http::{Method, OutgoingRequest, Scheme};
use wasm_junction::{
    App, Call, CallError, CallErrorKind, Component, LifecycleError, Loaded, Middleware, Next,
    Resource, Response, Val, Vals,
};
use wasm_junction_conformance::ConsentGate;
use wasm_junction_wasmtime::__engine::WASI_HTTP_INTERFACES;
use wasm_junction_wasmtime::WasmtimeEngine;

const COMPONENT: &[u8] = wasm_junction_test_guests::WASI_HTTP_TEST;
const NON_HTTP_COMPONENT: &[u8] = wasm_junction_test_guests::WASI_TEST;
const EXPORT: &str = "test:wasi-http/probe@0.1.0";
const WASI_EXPORT: &str = "test:wasi/environment@0.1.0";

fn block_on<F: IntoFuture>(future: F) -> F::Output {
    runtime().block_on(future.into_future())
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

async fn connection_closes(server: &HttpServer) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !server.connection_closed() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok()
}

fn load(middleware: impl Middleware + 'static) -> Loaded {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(middleware)
        .build()
        .unwrap();
    block_on(
        app.load("http", Component::from_bytes(COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider())
            .link(wasm_junction::wasi::http::provider()),
    )
    .unwrap()
}

fn request_with_options(
    app: &Loaded,
    authority: String,
    secure: bool,
    timeout: Duration,
) -> Result<Vals, tokio::time::error::Elapsed> {
    block_on(async {
        tokio::time::timeout(
            Duration::from_secs(5),
            app.call(
                EXPORT,
                "request-with-options",
                vec![
                    Val::from(authority),
                    Val::from("/"),
                    Val::from(secure),
                    Val::Option(Some(Box::new(Val::from(
                        u64::try_from(timeout.as_nanos()).unwrap(),
                    )))),
                ],
            ),
        )
        .await
    })
    .map(|result| result.unwrap())
}

fn empty_request(
    app: &Loaded,
    authority: String,
    timeout: Option<Duration>,
) -> Result<Vals, tokio::time::error::Elapsed> {
    block_on(async {
        tokio::time::timeout(
            Duration::from_secs(5),
            app.call(
                EXPORT,
                "empty-request",
                vec![
                    Val::from(authority),
                    Val::from("/empty"),
                    timeout.map_or(Val::Option(None), |timeout| {
                        Val::Option(Some(Box::new(Val::from(
                            u64::try_from(timeout.as_nanos()).unwrap(),
                        ))))
                    }),
                ],
            ),
        )
        .await
    })
    .map(|result| result.unwrap())
}

struct RecordSend(Arc<Mutex<Option<(Vals, OutgoingRequest)>>>);

impl Middleware for RecordSend {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == "wasi:http/client@0.3.0" && call.function() == "send" {
            call.fact_mut::<OutgoingRequest>()
                .unwrap()
                .headers
                .push(("x-policy".to_owned(), b"edited".to_vec()));
            *self.0.lock().unwrap() = Some((
                call.args()
                    .iter()
                    .map(|(_, value)| value)
                    .cloned()
                    .collect(),
                call.facts().get::<OutgoingRequest>().unwrap().clone(),
            ));
        }
        next.run(call).await
    }
}

#[test]
fn send_exposes_policy_context_and_preserves_the_request() {
    let server = HttpServer::start(b"server-body");
    let authority = server.authority();
    let seen = Arc::new(Mutex::new(None));
    let app = load(RecordSend(seen.clone()));

    let result = block_on(app.call(
        EXPORT,
        "request",
        vec![Val::from(authority.clone()), Val::from("/notes?id=7")],
    ))
    .unwrap();

    assert_eq!(result, [Val::from("200:server-body")]);
    let request = server.finish().to_ascii_lowercase();
    assert!(request.starts_with("post /notes?id=7 http/1.1\r\n"));
    assert!(request.contains("x-client: visible\r\n"));
    assert!(request.contains("x-policy: edited\r\n"));
    assert!(request.contains("guest-body"));
    let (args, request) = seen.lock().unwrap().clone().unwrap();
    assert!(matches!(&args[0], Val::Resource(resource) if resource.name() == "request"));
    assert_eq!(request.method, Method::Post);
    assert_eq!(request.scheme, Some(Scheme::Http));
    assert_eq!(request.authority, Some(authority));
    assert_eq!(request.path_with_query.as_deref(), Some("/notes?id=7"));
    assert_eq!(
        request.headers,
        [
            ("x-client".to_owned(), b"visible".to_vec()),
            ("x-policy".to_owned(), b"edited".to_vec()),
        ]
    );
}

#[derive(Clone, Copy)]
enum InvalidRequestEdit {
    HeaderName,
    HeaderValue,
    Authority,
    Method,
    Path,
}

struct RetryInvalidEdit(InvalidRequestEdit);

impl Middleware for RetryInvalidEdit {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() != "wasi:http/client@0.3.0" || call.function() != "send" {
            return next.run(call).await;
        }
        let original = call.clone();
        let mut invalid = call;
        let request = invalid.fact_mut::<OutgoingRequest>().unwrap();
        request.path_with_query = Some("/partially-edited".to_owned());
        match self.0 {
            InvalidRequestEdit::HeaderName => request
                .headers
                .push(("bad name".to_owned(), b"value".to_vec())),
            InvalidRequestEdit::HeaderValue => request
                .headers
                .push(("x-bad".to_owned(), b"bad\nvalue".to_vec())),
            InvalidRequestEdit::Authority => request.authority = Some("bad host".to_owned()),
            InvalidRequestEdit::Method => {
                request.method = Method::Other("bad method\n".to_owned());
            }
            InvalidRequestEdit::Path => request.path_with_query = Some("relative".to_owned()),
        }
        let error = next.clone().run(invalid).await.unwrap_err();
        assert_eq!(error.kind(), CallErrorKind::Refused);
        next.run(original).await
    }
}

#[test]
fn invalid_p3_edits_are_atomic_and_refused_before_io() {
    for edit in [
        InvalidRequestEdit::HeaderName,
        InvalidRequestEdit::HeaderValue,
        InvalidRequestEdit::Authority,
        InvalidRequestEdit::Method,
        InvalidRequestEdit::Path,
    ] {
        let server = HttpServer::start(b"original");
        let app = load(RetryInvalidEdit(edit));

        let result = block_on(app.call(
            EXPORT,
            "request",
            vec![Val::from(server.authority()), Val::from("/original")],
        ))
        .unwrap();

        assert_eq!(result, [Val::from("200:original")]);
        let wire = server.finish().to_ascii_lowercase();
        assert!(wire.starts_with("post /original http/1.1\r\n"));
        assert!(!wire.contains("partially-edited"));
    }
}

#[test]
fn empty_get_completes() {
    let server = HttpServer::start(b"empty-body-response");
    let app = load(SendPolicy { deny: false });

    let result = empty_request(&app, server.authority(), None).expect("empty GET did not complete");

    assert_eq!(result, [Val::from("200:empty-body-response")]);
    assert!(server.finish().starts_with("GET /empty HTTP/1.1\r\n"));
}

#[test]
fn empty_get_observes_response_body_timeout() {
    let server = HttpServer::stall_after_headers();
    let app = load(SendPolicy { deny: false });

    let result = empty_request(&app, server.authority(), Some(Duration::from_millis(500)))
        .expect("empty GET hung before observing its response-body timeout");

    assert!(matches!(
        &result[..],
        [Val::String(message)] if message.contains("ConnectionReadTimeout")
    ));
    assert!(server.finish().starts_with("GET /empty HTTP/1.1\r\n"));
}

/// Approves each send a day after the guest made it, in paused time, as a consent prompt
/// answered the next morning would.
struct ApproveNextDay;

impl Middleware for ApproveNextDay {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == "wasi:http/client@0.3.0" && call.function() == "send" {
            let request_timeout = tokio::time::Instant::now() + Duration::from_secs(1);
            tokio::time::pause();
            tokio::time::sleep(Duration::from_hours(24)).await;
            tokio::time::resume();
            assert!(
                tokio::time::Instant::now() > request_timeout,
                "the paused clock never jumped past the request's timeouts"
            );
        }
        next.run(call).await
    }
}

#[test]
fn send_approved_a_day_later_starts_its_timeouts_on_approval() {
    let server = HttpServer::start(b"approved");
    let app = load(ApproveNextDay);
    let timeout = u64::try_from(Duration::from_secs(1).as_nanos()).unwrap();

    let result = block_on(app.call(
        EXPORT,
        "empty-request",
        vec![
            Val::from(server.authority()),
            Val::from("/empty"),
            Val::Option(Some(Box::new(Val::from(timeout)))),
        ],
    ))
    .unwrap();

    assert_eq!(result, [Val::from("200:approved")]);
    assert!(server.finish().starts_with("GET /empty HTTP/1.1\r\n"));
}

#[test]
fn early_response_does_not_silently_truncate_request_body() {
    const BODY_SIZE: usize = 512 * 1024;

    let server = HttpServer::respond_before_request_body();
    let app = load(SendPolicy { deny: false });

    let result = block_on(app.call(
        EXPORT,
        "large-request",
        vec![Val::from(server.authority()), Val::from("/large")],
    ))
    .unwrap();
    let request = server.finish();
    let body = request.split_once("\r\n\r\n").unwrap().1.as_bytes();

    assert!(
        result == [Val::from("sent")] && body == vec![b'x'; BODY_SIZE]
            || matches!(&result[..], [Val::String(message)] if message.contains("ConnectionTerminated"))
    );
}

#[test]
fn dropping_response_closes_its_connection() {
    let server = HttpServer::stall_after_headers();
    let app = load(SendPolicy { deny: false });
    let runtime = runtime();

    let result = runtime
        .block_on(app.call(
            EXPORT,
            "drop-response",
            vec![Val::from(server.authority()), Val::from("/drop")],
        ))
        .unwrap();

    assert_eq!(result, [Val::from("dropped")]);
    assert!(runtime.block_on(connection_closes(&server)));
    assert!(server.finish().starts_with("GET /drop HTTP/1.1\r\n"));
}

#[test]
fn dropping_store_closes_an_in_flight_response() {
    let server = HttpServer::stall_after_headers();
    let app = load(SendPolicy { deny: false });
    let runtime = runtime();

    let result = runtime
        .block_on(app.call(
            EXPORT,
            "leak-response",
            vec![Val::from(server.authority()), Val::from("/leak")],
        ))
        .unwrap();

    assert_eq!(result, [Val::from("leaked")]);
    assert!(runtime.block_on(connection_closes(&server)));
    assert!(server.finish().starts_with("GET /leak HTTP/1.1\r\n"));
}

#[test]
fn cancelling_call_closes_its_connection() {
    let server = HttpServer::stall_after_headers();
    let app = load(SendPolicy { deny: false });

    let runtime = runtime();
    runtime.block_on(async {
        let mut call = Box::pin(app.call(EXPORT,
            "hold-response",
            vec![Val::from(server.authority()), Val::from("/hold")],
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !server.has_sent_headers() {
                tokio::select! {
                    result = &mut call => panic!("call completed while waiting for headers: {result:?}"),
                    () = tokio::time::sleep(Duration::from_millis(10)) => {}
                }
            }
            tokio::select! {
                result = &mut call => panic!("call completed while holding the response: {result:?}"),
                () = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        })
        .await
        .expect("guest did not receive the response headers");
        drop(call);
        assert!(connection_closes(&server).await);
    });

    assert!(server.finish().starts_with("GET /hold HTTP/1.1\r\n"));
}

#[test]
fn cancelling_call_during_tls_closes_its_connection() {
    let server = TcpProbeServer::hold_after_prefix();
    let app = load(SendPolicy { deny: false });
    let runtime = runtime();

    runtime.block_on(async {
        let mut call = Box::pin(app.call(
            EXPORT,
            "request-with-options",
            vec![
                Val::from(server.authority()),
                Val::from("/"),
                Val::from(true),
                Val::Option(Some(Box::new(Val::from(60_000_000_000_u64)))),
            ],
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !server.has_received_prefix() {
                tokio::select! {
                    result = &mut call => panic!("call completed during TLS setup: {result:?}"),
                    () = tokio::time::sleep(Duration::from_millis(10)) => {}
                }
            }
        })
        .await
        .expect("TLS handshake did not reach the peer");
        drop(call);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !server.connection_closed() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("TLS connection remained open after cancellation");
    });

    assert_eq!(&server.finish()[..2], &[0x16, 0x03]);
}

#[test]
fn https_send_reaches_the_wire_as_tls() {
    // This is scheme-preservation coverage, not a regression test for the stall.
    let server = TcpProbeServer::close_after_prefix();
    let app = load(SendPolicy { deny: false });

    let result =
        request_with_options(&app, server.authority(), true, Duration::from_millis(500)).unwrap();

    assert!(matches!(&result[..], [Val::String(message)] if message.starts_with("error: ")));
    assert_eq!(&server.finish()[..3], &[0x16, 0x03, 0x01]);
}

#[test]
fn https_handshake_obeys_request_timeouts() {
    let server = TcpProbeServer::hold_after_prefix();
    let app = load(SendPolicy { deny: false });
    let started = Instant::now();

    let result = request_with_options(&app, server.authority(), true, Duration::from_millis(500))
        .expect("HTTPS request ignored its timeout");

    assert!(started.elapsed() < Duration::from_secs(4));
    assert!(matches!(&result[..], [Val::String(message)] if message.starts_with("error: ")));
    assert_eq!(&server.finish()[..2], &[0x16, 0x03]);
}

struct SendPolicy {
    deny: bool,
}

impl Middleware for SendPolicy {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if self.deny && call.interface() == "wasi:http/client@0.3.0" && call.function() == "send" {
            return Err(CallError::refused("origin denied"));
        }
        next.run(call).await
    }
}

fn request(app: &Loaded) -> Vals {
    request_result(app).unwrap()
}

fn request_result(app: &Loaded) -> Result<Vals, CallError> {
    block_on(app.call(
        EXPORT,
        "request",
        vec![Val::from("127.0.0.1:9"), Val::from("/denied")],
    ))
}

#[test]
fn middleware_refusal_becomes_the_http_denied_error() {
    let app = load(SendPolicy { deny: true });
    assert_eq!(request(&app), [Val::from("denied")]);
}

#[test]
fn http_link_grants_network() {
    let server = HttpServer::start(b"linked");
    let app = load(SendPolicy { deny: false });

    let result = block_on(app.call(
        EXPORT,
        "request",
        vec![Val::from(server.authority()), Val::from("/linked")],
    ))
    .unwrap();

    assert_eq!(result, [Val::from("200:linked")]);
    assert!(server.finish().starts_with("POST /linked HTTP/1.1\r\n"));
}

#[derive(Clone, Copy)]
enum HandleFault {
    Foreign,
    Mistyped,
    Unscoped,
}

struct CorruptHandle {
    fault: HandleFault,
    previous: Mutex<Option<Resource>>,
}

impl Middleware for CorruptHandle {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() != "wasi:http/client@0.3.0" || call.function() != "send" {
            return next.run(call).await;
        }
        let Some(Val::Resource(current)) = call.args().iter().map(|(_, value)| value).next() else {
            return Err(CallError::trap("send request had the wrong shape"));
        };
        let replacement = match self.fault {
            HandleFault::Foreign => {
                let mut previous = self.previous.lock().unwrap();
                let Some(resource) = previous.clone() else {
                    *previous = Some(current.clone());
                    return Err(CallError::refused("saved for another invocation"));
                };
                resource
            }
            HandleFault::Mistyped => Resource::__owned(current.interface(), "fields", current.id()),
            HandleFault::Unscoped => {
                Resource::__owned(current.interface(), current.name(), current.id())
            }
        };
        call.args_mut().set("request", Val::Resource(replacement))?;
        next.run(call).await
    }
}

#[test]
fn invalid_http_handles_are_refused() {
    for fault in [
        HandleFault::Foreign,
        HandleFault::Mistyped,
        HandleFault::Unscoped,
    ] {
        let app = load(CorruptHandle {
            fault,
            previous: Mutex::new(None),
        });
        if matches!(fault, HandleFault::Foreign) {
            assert_eq!(request(&app), [Val::from("denied")]);
        }
        if matches!(fault, HandleFault::Mistyped) {
            let error = request_result(&app).unwrap_err();
            assert_eq!(error.kind(), CallErrorKind::Trap);
            assert!(error.to_string().contains("does not match"));
        } else {
            assert_eq!(request(&app), [Val::from("denied")]);
        }
    }
}

struct ReuseTrailerFuture(Mutex<Option<Val>>);

impl Middleware for ReuseTrailerFuture {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() != "wasi:http/types@0.3.0" || call.function() != "[static]request.new" {
            return next.run(call).await;
        }
        {
            let mut previous = self.0.lock().unwrap();
            if let Some(stale) = previous.take() {
                call.args_mut().set("trailers", stale)?;
            } else {
                *previous = Some(call.args().get("trailers")?.clone());
            }
        }
        next.run(call).await
    }
}

#[test]
fn trailer_future_cannot_be_reused_after_its_invocation() {
    let app = load(ReuseTrailerFuture(Mutex::new(None)));
    let server = HttpServer::start(b"fresh");
    let authority = server.authority();
    let first = block_on(app.call(
        EXPORT,
        "request",
        vec![Val::from(authority.clone()), Val::from("/fresh")],
    ))
    .unwrap();
    assert_eq!(first, [Val::from("200:fresh")]);
    assert!(server.finish().starts_with("POST /fresh HTTP/1.1\r\n"));

    let error = block_on(app.call(
        EXPORT,
        "request",
        vec![Val::from(authority), Val::from("/stale")],
    ))
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("does not belong to this invocation"),
        "{error:#}"
    );
}

#[test]
fn http_imports_are_missing_without_the_http_provider() {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let error = block_on(
        app.load("http", Component::from_bytes(COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider()),
    )
    .unwrap_err();
    let LifecycleError::MissingImports(missing) = error else {
        panic!("expected missing HTTP imports")
    };
    assert_eq!(missing, ["wasi:http/client@0.3.0", "wasi:http/types@0.3.0"]);
}

#[test]
fn http_grant_across_reload() {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let loaded = block_on(
        app.load("agent", Component::from_bytes(COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider())
            .link(wasm_junction::wasi::http::provider()),
    )
    .unwrap();

    block_on(loaded.reload(Component::from_bytes(NON_HTTP_COMPONENT).unwrap())).unwrap();
    assert_eq!(
        block_on(loaded.call(WASI_EXPORT, "read", vec![Val::from("HTTP_ONLY")])).unwrap(),
        [Val::Option(None)]
    );
    let error = block_on(
        loaded
            .reload(Component::from_bytes(COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider()),
    )
    .unwrap_err();
    let LifecycleError::MissingImports(missing) = error else {
        panic!("expected the removed HTTP grant to stay removed")
    };
    assert_eq!(missing, ["wasi:http/client@0.3.0", "wasi:http/types@0.3.0"]);

    let error = block_on(
        app.load(
            "http-only-wasi",
            Component::from_bytes(NON_HTTP_COMPONENT).unwrap(),
        )
        .link(wasm_junction::wasi::http::provider()),
    )
    .unwrap_err();
    let LifecycleError::MissingImports(missing) = error else {
        panic!("expected the HTTP link not to supply WASI settings")
    };
    assert!(
        missing
            .iter()
            .any(|import| import.starts_with("wasi:cli/environment@"))
    );
    assert!(
        missing
            .iter()
            .any(|import| import.starts_with("wasi:filesystem/preopens@"))
    );

    block_on(
        loaded
            .reload(Component::from_bytes(COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider())
            .link(wasm_junction::wasi::http::provider()),
    )
    .unwrap();
    let server = HttpServer::start(b"restored");
    assert_eq!(
        block_on(loaded.call(
            EXPORT,
            "request",
            vec![Val::from(server.authority()), Val::from("/restored")],
        ))
        .unwrap(),
        [Val::from("200:restored")]
    );
    server.finish();
}

fn http_agent(app: &App) -> Loaded {
    block_on(
        app.load("agent", Component::from_bytes(COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider())
            .link(wasm_junction::wasi::http::provider()),
    )
    .unwrap()
}

fn gated_app() -> (App, ConsentGate) {
    let gate = ConsentGate::new("wasi:http/types@0.3.0", "[static]fields.from-list");
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(gate.clone())
        .build()
        .unwrap();
    (app, gate)
}

fn request_across(
    agent: &Loaded,
    gate: &ConsentGate,
    authority: String,
    change: impl FnOnce(),
) -> Result<Vals, CallError> {
    gate.park_next().unwrap();
    let calling = agent.clone();
    let request = std::thread::spawn(move || {
        block_on(calling.call(
            EXPORT,
            "request",
            vec![Val::from(authority), Val::from("/parked")],
        ))
    });
    block_on(gate.wait_until_entered());
    change();
    gate.release();
    request.join().unwrap()
}

#[test]
fn in_flight_request_never_uses_a_reused_name_grant() {
    let server = HttpServer::start(b"granted");
    let (app, gate) = gated_app();
    let old = http_agent(&app);

    let mut newcomer = None;
    let error = request_across(&old, &gate, server.authority(), || {
        block_on(old.unload().force()).unwrap();
        newcomer = Some(http_agent(&app));
    })
    .unwrap_err();

    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(error.to_string().contains("was unloaded"), "{error}");
    let newcomer = newcomer.unwrap();
    assert_eq!(
        block_on(newcomer.call(
            EXPORT,
            "request",
            vec![Val::from(server.authority()), Val::from("/newcomer")],
        ))
        .unwrap(),
        [Val::from("200:granted")]
    );
    assert!(server.finish().starts_with("POST /newcomer HTTP/1.1\r\n"));
}

#[test]
fn pinned_request_after_reload_without_http_is_unavailable() {
    let (app, gate) = gated_app();
    let agent = http_agent(&app);

    let error = request_across(&agent, &gate, "127.0.0.1:9".to_owned(), || {
        block_on(agent.reload(Component::from_bytes(NON_HTTP_COMPONENT).unwrap())).unwrap();
    })
    .unwrap_err();

    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(
        error
            .to_string()
            .contains("reloaded without `wasi:http/types@0.3.0`"),
        "{error}"
    );
}

#[test]
fn every_http_type_shape_completes() {
    let app = load(SendPolicy { deny: false });
    let result = block_on(app.call(EXPORT, "coverage", Vec::new())).unwrap();
    assert_eq!(result, [Val::from("ok")]);
}

struct RecordHttp(Arc<Mutex<BTreeSet<(String, String)>>>);

impl Middleware for RecordHttp {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface().starts_with("wasi:http/") {
            self.0
                .lock()
                .unwrap()
                .insert((call.interface().to_owned(), call.function().to_owned()));
        }
        next.run(call).await
    }
}

#[test]
fn every_function_in_the_resolved_http_wit_has_a_gate() {
    let seen = Arc::new(Mutex::new(BTreeSet::new()));
    let app = load(RecordHttp(seen.clone()));
    block_on(app.call(EXPORT, "coverage", Vec::new())).unwrap();
    let server = HttpServer::start(b"coverage");
    block_on(app.call(
        EXPORT,
        "request",
        vec![Val::from(server.authority()), Val::from("/coverage")],
    ))
    .unwrap();
    server.finish();

    assert_eq!(*seen.lock().unwrap(), http_wit_functions());
}

fn http_wit_functions() -> BTreeSet<(String, String)> {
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
        .filter(|package| package["name"] == "wasmtime-wasi-http")
        .map(|package| package["manifest_path"].as_str().unwrap())
        .collect();
    assert_eq!(manifests.len(), 1, "expected one resolved HTTP package");
    let wit = Path::new(manifests[0]).parent().unwrap().join("src/p3/wit");
    let mut resolve = wit_parser::Resolve::default();
    resolve.push_dir(wit).unwrap();
    let mut functions = BTreeSet::new();
    for (_, package) in &resolve.packages {
        for (name, interface) in &package.interfaces {
            let interface_name = package.name.interface_id(name);
            if !WASI_HTTP_INTERFACES.contains(&interface_name.as_str()) {
                continue;
            }
            let definition = &resolve.interfaces[*interface];
            for function in definition.functions.keys() {
                functions.insert((interface_name.clone(), function.clone()));
            }
            for (name, type_id) in &definition.types {
                if matches!(
                    resolve.types[*type_id].kind,
                    wit_parser::TypeDefKind::Resource
                ) {
                    functions.insert((interface_name.clone(), format!("[drop]{name}")));
                }
            }
        }
    }
    functions
}
