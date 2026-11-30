//! WASI Preview 2 outgoing HTTP behavior.

#![cfg(feature = "wasi-http")]

mod support;

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use support::{HttpServer, TcpProbeServer};
use wasm_junction::wasi::http::{Method, OutgoingRequest};
use wasm_junction::{
    App, Call, CallError, CallErrorKind, ChannelDirection, Component, Event, LifecycleError,
    Loaded, Middleware, Next, Resource, Response, Val, Vals,
};
use wasm_junction_wasmtime::WasmtimeEngine;

const COMPONENT: &[u8] = wasm_junction_test_guests::WASI_HTTP_P2_TEST;
const NON_HTTP_COMPONENT: &[u8] = wasm_junction_test_guests::WASI_TEST;
const EXPORT: &str = "test:wasi-http-p2/probe@0.1.0";
#[cfg(feature = "wasi-p3")]
const P3_COMPONENT: &[u8] = wasm_junction_test_guests::WASI_HTTP_TEST;
#[cfg(feature = "wasi-p3")]
const P3_EXPORT: &str = "test:wasi-http/probe@0.1.0";

fn block_on<F: IntoFuture>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future.into_future())
}

fn load(middleware: impl Middleware + 'static) -> Loaded {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(middleware)
        .build()
        .unwrap();
    block_on(
        app.load("http-p2", Component::from_bytes(COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider())
            .link(wasm_junction::wasi::http::provider()),
    )
    .unwrap()
}

#[test]
fn http_imports_are_missing_without_the_http_provider() {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let error = block_on(
        app.load("http-p2", Component::from_bytes(COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider().sockets(true)),
    )
    .unwrap_err();
    let LifecycleError::MissingImports(missing) = error else {
        panic!("expected missing HTTP imports")
    };
    assert_eq!(
        missing,
        [
            "wasi:http/outgoing-handler@0.2.12",
            "wasi:http/types@0.2.12"
        ]
    );
}

#[test]
fn http_grant_across_reload() {
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let loaded = block_on(
        app.load("http-p2", Component::from_bytes(COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider())
            .link(wasm_junction::wasi::http::provider()),
    )
    .unwrap();

    block_on(
        loaded
            .reload(Component::from_bytes(NON_HTTP_COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider()),
    )
    .unwrap();
    let error = block_on(
        loaded
            .reload(Component::from_bytes(COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider()),
    )
    .unwrap_err();
    let LifecycleError::MissingImports(missing) = error else {
        panic!("expected the removed HTTP grant to stay removed")
    };
    assert_eq!(
        missing,
        [
            "wasi:http/outgoing-handler@0.2.12",
            "wasi:http/types@0.2.12"
        ]
    );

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
        request(&loaded, server.authority(), "/restored"),
        [Val::from("200:restored")]
    );
    server.finish();
}

fn request(app: &Loaded, authority: String, path: &str) -> Vals {
    request_result(app, authority, path).unwrap()
}

fn request_result(app: &Loaded, authority: String, path: &str) -> Result<Vals, CallError> {
    block_on(app.call(
        EXPORT,
        "request",
        vec![Val::from(authority), Val::from(path)],
    ))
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

struct Policy {
    deny: bool,
    seen: Arc<Mutex<Option<(Vals, OutgoingRequest)>>>,
}

impl Middleware for Policy {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() != "wasi:http/outgoing-handler@0.2.12" || call.function() != "handle" {
            return next.run(call).await;
        }
        *self.seen.lock().unwrap() = Some((
            call.args()
                .iter()
                .map(|(_, value)| value)
                .cloned()
                .collect(),
            call.facts().get::<OutgoingRequest>().unwrap().clone(),
        ));
        if self.deny {
            return Err(CallError::refused("origin denied"));
        }
        next.run(call).await
    }
}

#[test]
fn request_context_is_visible_and_the_request_reaches_the_wire() {
    let server = HttpServer::start(b"server-body");
    let authority = server.authority();
    let seen = Arc::new(Mutex::new(None));
    let app = load(Policy {
        deny: false,
        seen: seen.clone(),
    });

    assert_eq!(
        request(&app, authority.clone(), "/notes?id=7"),
        [Val::from("200:server-body")]
    );
    let wire = server.finish().to_ascii_lowercase();
    assert!(wire.starts_with("post /notes?id=7 http/1.1\r\n"));
    assert!(!wire.contains("x-secret:"));
    assert!(wire.contains("guest-body"));
    let (args, request) = seen.lock().unwrap().clone().unwrap();
    assert!(matches!(&args[0], Val::Resource(resource)
        if resource.name() == "outgoing-request"));
    assert_eq!(args[1], Val::Option(None));
    assert_eq!(request.method, Method::Post);
    assert_eq!(request.authority, Some(authority));
    assert_eq!(request.path_with_query.as_deref(), Some("/notes?id=7"));
    assert_eq!(request.headers.len(), 1);
}

struct AddPolicyHeader;

impl Middleware for AddPolicyHeader {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == "wasi:http/outgoing-handler@0.2.12" && call.function() == "handle" {
            call.fact_mut::<OutgoingRequest>()
                .unwrap()
                .headers
                .push(("x-policy".to_owned(), b"edited".to_vec()));
        }
        next.run(call).await
    }
}

struct ObservePolicyHeader(Arc<Mutex<bool>>);

impl Middleware for ObservePolicyHeader {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == "wasi:http/outgoing-handler@0.2.12" && call.function() == "handle" {
            *self.0.lock().unwrap() = call
                .facts()
                .get::<OutgoingRequest>()
                .unwrap()
                .headers
                .iter()
                .any(|(name, value)| name == "x-policy" && value == b"edited");
        }
        next.run(call).await
    }
}

#[test]
fn p2_header_edits_reach_later_middleware_and_the_wire() {
    let observed = Arc::new(Mutex::new(false));
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(AddPolicyHeader)
        .middleware(ObservePolicyHeader(observed.clone()))
        .build()
        .unwrap();
    let app = block_on(
        app.load("http-p2", Component::from_bytes(COMPONENT).unwrap())
            .link(wasm_junction::wasi::provider())
            .link(wasm_junction::wasi::http::provider()),
    )
    .unwrap();
    let server = HttpServer::start(b"edited");

    assert_eq!(
        request(&app, server.authority(), "/edited"),
        [Val::from("200:edited")]
    );
    assert!(*observed.lock().unwrap());
    assert!(
        server
            .finish()
            .to_ascii_lowercase()
            .contains("x-policy: edited\r\n")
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
        if call.interface() != "wasi:http/outgoing-handler@0.2.12" || call.function() != "handle" {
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
fn invalid_p2_edits_are_atomic_and_refused_before_io() {
    for edit in [
        InvalidRequestEdit::HeaderName,
        InvalidRequestEdit::HeaderValue,
        InvalidRequestEdit::Authority,
        InvalidRequestEdit::Method,
        InvalidRequestEdit::Path,
    ] {
        let server = HttpServer::start(b"original");
        let app = load(RetryInvalidEdit(edit));

        let result = request_result(&app, server.authority(), "/original").unwrap();

        assert_eq!(result, [Val::from("200:original")]);
        let wire = server.finish().to_ascii_lowercase();
        assert!(wire.starts_with("post /original http/1.1\r\n"));
        assert!(!wire.contains("partially-edited"));
    }
}

#[test]
#[ignore = "Wasmtime Preview 2 aborts uploads when an unread response body is dropped"]
fn early_response_does_not_silently_truncate_request_body() {
    const BODY_SIZE: usize = 512 * 1024;

    let server = HttpServer::respond_before_request_body();
    let app = load(Policy {
        deny: false,
        seen: Arc::new(Mutex::new(None)),
    });

    let result = block_on(app.call(
        EXPORT,
        "large-request",
        vec![Val::from(server.authority()), Val::from("/large")],
    ))
    .unwrap();
    let request = server.finish();
    let body = request.split_once("\r\n\r\n").unwrap().1.as_bytes();

    assert_eq!(result, [Val::from("sent")]);
    assert_eq!(body, vec![b'x'; BODY_SIZE]);
}

#[test]
fn dropping_response_closes_its_connection() {
    let server = HttpServer::stall_after_headers();
    let app = load(Policy {
        deny: false,
        seen: Arc::new(Mutex::new(None)),
    });

    let result = block_on(app.call(
        EXPORT,
        "drop-response",
        vec![Val::from(server.authority()), Val::from("/drop")],
    ))
    .unwrap();

    assert_eq!(result, [Val::from("dropped")]);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !server.connection_closed() {
        assert!(Instant::now() < deadline, "connection remained open");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(server.finish().starts_with("POST /drop HTTP/1.1\r\n"));
}

#[test]
fn https_send_reaches_the_wire_as_tls() {
    // This is scheme-preservation coverage, not a regression test for the stall.
    let server = TcpProbeServer::close_after_prefix();
    let app = load(Policy {
        deny: false,
        seen: Arc::new(Mutex::new(None)),
    });

    let result =
        request_with_options(&app, server.authority(), true, Duration::from_millis(500)).unwrap();

    assert!(matches!(&result[..], [Val::String(message)] if message.starts_with("error: ")));
    assert_eq!(&server.finish()[..3], &[0x16, 0x03, 0x01]);
}

#[test]
fn https_handshake_obeys_request_timeouts() {
    let server = TcpProbeServer::hold_after_prefix();
    let app = load(Policy {
        deny: false,
        seen: Arc::new(Mutex::new(None)),
    });
    let started = Instant::now();

    let result = request_with_options(&app, server.authority(), true, Duration::from_millis(500))
        .expect("HTTPS request ignored its timeout");

    assert!(started.elapsed() < Duration::from_secs(4));
    assert!(
        matches!(&result[..], [Val::String(message)] if message.contains("ConnectionTimeout")),
        "{result:?}"
    );
    assert_eq!(&server.finish()[..2], &[0x16, 0x03]);
}

#[test]
fn unanswered_request_obeys_the_first_byte_timeout() {
    let server = TcpProbeServer::hold_after_prefix();
    let app = load(Policy {
        deny: false,
        seen: Arc::new(Mutex::new(None)),
    });

    let result = request_with_options(&app, server.authority(), false, Duration::from_millis(500))
        .expect("HTTP request ignored its first-byte timeout");

    assert!(
        matches!(&result[..], [Val::String(message)] if message.contains("ConnectionReadTimeout")),
        "{result:?}"
    );
    assert_eq!(server.finish(), b"POST ");
}

#[test]
fn middleware_refusal_returns_http_request_denied() {
    let denied = load(Policy {
        deny: true,
        seen: Arc::new(Mutex::new(None)),
    });
    assert_eq!(
        request(&denied, "127.0.0.1:9".into(), "/denied"),
        [Val::from("denied")]
    );
}

type BodyContexts = Arc<Mutex<Vec<(String, OutgoingRequest)>>>;
type ChannelEvents = Arc<Mutex<Vec<(bool, ChannelDirection)>>>;

struct ObserveBodies {
    contexts: BodyContexts,
    events: ChannelEvents,
}

impl Middleware for ObserveBodies {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if matches!(
            call.function(),
            "[method]outgoing-body.write" | "[method]incoming-body.stream"
        ) {
            self.contexts.lock().unwrap().push((
                call.function().to_owned(),
                call.facts().get::<OutgoingRequest>().unwrap().clone(),
            ));
        }
        next.run(call).await
    }

    fn event(&self, event: &Event) {
        let observed = match event {
            Event::ChannelOpen { direction, .. } => Some((true, *direction)),
            Event::ChannelClose { direction, .. } => Some((false, *direction)),
            _ => None,
        };
        if let Some(observed) = observed {
            self.events.lock().unwrap().push(observed);
        }
    }
}

#[test]
fn body_streams_carry_request_context_and_channel_lifecycle() {
    let server = HttpServer::start(b"body");
    let contexts = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = load(ObserveBodies {
        contexts: contexts.clone(),
        events: events.clone(),
    });
    assert_eq!(
        request(&app, server.authority(), "/channels"),
        [Val::from("200:body")]
    );
    server.finish();

    let contexts = contexts.lock().unwrap();
    assert_eq!(contexts.len(), 2);
    for (_, context) in contexts.iter() {
        assert_eq!(context.method, Method::Post);
        assert_eq!(context.path_with_query.as_deref(), Some("/channels"));
    }
    let events = events.lock().unwrap();
    for direction in [ChannelDirection::GuestToHost, ChannelDirection::HostToGuest] {
        assert!(events.contains(&(true, direction)));
        assert!(events.contains(&(false, direction)));
    }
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
        if call.interface() != "wasi:http/outgoing-handler@0.2.12" || call.function() != "handle" {
            return next.run(call).await;
        }
        let Some(Val::Resource(current)) = call.args().iter().map(|(_, value)| value).next() else {
            return Err(CallError::trap("request handle had the wrong shape"));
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
fn invalid_preview_2_http_handles_are_refused() {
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
            assert_eq!(
                request(&app, "127.0.0.1:9".into(), "/saved"),
                [Val::from("denied")]
            );
        }
        if matches!(fault, HandleFault::Mistyped) {
            let error = request_result(&app, "127.0.0.1:9".into(), "/invalid").unwrap_err();
            assert_eq!(error.kind(), CallErrorKind::Trap);
            assert!(error.to_string().contains("does not match"));
        } else {
            assert_eq!(
                request(&app, "127.0.0.1:9".into(), "/invalid"),
                [Val::from("denied")]
            );
        }
    }
}

#[cfg(feature = "wasi-p3")]
struct RefuseHttpVersions(Arc<Mutex<std::collections::BTreeSet<String>>>);

#[cfg(feature = "wasi-p3")]
impl Middleware for RefuseHttpVersions {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if (call.interface() == "wasi:http/outgoing-handler@0.2.12" && call.function() == "handle")
            || (call.interface() == "wasi:http/client@0.3.0" && call.function() == "send")
        {
            self.0.lock().unwrap().insert(call.interface().to_owned());
            return Err(CallError::refused("origin denied"));
        }
        next.run(call).await
    }
}

#[test]
#[cfg(feature = "wasi-p3")]
fn one_middleware_refuses_both_http_versions() {
    let seen = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(RefuseHttpVersions(seen.clone()))
        .build()
        .unwrap();
    let wasi = wasm_junction::wasi::provider();
    let http = wasm_junction::wasi::http::provider();
    let p2 = block_on(
        app.load("http-p2", Component::from_bytes(COMPONENT).unwrap())
            .link(wasi.clone())
            .link(http.clone()),
    )
    .unwrap();
    let p3 = block_on(
        app.load("http-p3", Component::from_bytes(P3_COMPONENT).unwrap())
            .link(wasi)
            .link(http),
    )
    .unwrap();
    assert_eq!(
        request(&p2, "example.invalid".into(), "/p2"),
        [Val::from("denied")]
    );
    assert_eq!(
        block_on(p3.call(
            P3_EXPORT,
            "request",
            vec![Val::from("example.invalid"), Val::from("/p3")],
        ))
        .unwrap(),
        [Val::from("denied")]
    );
    assert_eq!(
        *seen.lock().unwrap(),
        std::collections::BTreeSet::from([
            "wasi:http/client@0.3.0".into(),
            "wasi:http/outgoing-handler@0.2.12".into(),
        ])
    );
}

#[test]
fn every_stable_function_in_the_resolved_preview_2_http_wit_has_a_gate() {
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
    let wit = Path::new(manifests[0]).parent().unwrap().join("wit");
    let mut resolve = wit_parser::Resolve::default();
    resolve.push_dir(wit).unwrap();

    let gates = concat!(
        include_str!("../src/wasi/gates/http_p2.rs"),
        include_str!("../src/wasi/gates/http_p2/bodies.rs"),
        include_str!("../src/wasi/gates/http_p2/outgoing.rs"),
        include_str!("../src/wasi/gates/http_p2/outgoing_responses.rs"),
        include_str!("../src/wasi/gates/http_p2/requests.rs"),
        include_str!("../src/wasi/gates/http_p2/responses.rs"),
    );
    let mut missing = Vec::new();
    for (_, package) in &resolve.packages {
        for (name, interface) in &package.interfaces {
            let interface_name = package.name.interface_id(name);
            if !matches!(
                interface_name.as_str(),
                "wasi:http/types@0.2.12" | "wasi:http/outgoing-handler@0.2.12"
            ) {
                continue;
            }
            let definition = &resolve.interfaces[*interface];
            for function in definition.functions.keys() {
                if !gates.contains(&format!("\"{function}\"")) {
                    missing.push((interface_name.clone(), function.clone()));
                }
            }
            for (resource, type_id) in &definition.types {
                if matches!(
                    resolve.types[*type_id].kind,
                    wit_parser::TypeDefKind::Resource
                ) && !gates.contains(&format!("\"{resource}\""))
                {
                    missing.push((interface_name.clone(), format!("[drop]{resource}")));
                }
            }
        }
    }
    assert!(
        missing.is_empty(),
        "HTTP functions without gates: {missing:?}"
    );
}
