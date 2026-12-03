//! A link's timeout ceiling bounds how long its HTTP requests can hang.

#![cfg(feature = "wasi-http")]

mod support;

use std::time::Duration;

use support::tls::{HttpsServer, TestCa};
use support::{HttpServer, TcpProbeServer};
use wasm_junction::wasi::http::HttpProvider;
use wasm_junction::{App, Component, Loaded, Val, Vals, wasi};
use wasm_junction_wasmtime::WasmtimeEngine;

/// A component that fetches a URL, and the export that does it.
type Guest = (&'static [u8], &'static str);

const P2_GUEST: Guest = (
    wasm_junction_test_guests::WASI_HTTP_P2_TEST,
    "test:wasi-http-p2/probe@0.1.0",
);
#[cfg(feature = "wasi-p3")]
const P3_GUEST: Guest = (
    wasm_junction_test_guests::WASI_HTTP_TEST,
    "test:wasi-http/probe@0.1.0",
);
const SHORT: Duration = Duration::from_millis(300);
/// How long a test waits for a call that a short timeout should end, far below the engine's
/// default timeout and [`LONG`].
const PATIENCE: Duration = Duration::from_secs(20);
const LONG: Duration = Duration::from_secs(120);
/// A ceiling that a local HTTPS round trip fits in, even on a busy machine.
const ROOMY: Duration = Duration::from_secs(3);

fn guests() -> Vec<Guest> {
    vec![
        P2_GUEST,
        #[cfg(feature = "wasi-p3")]
        P3_GUEST,
    ]
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn app() -> App {
    App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap()
}

fn load(app: &App, name: &str, (component, _): Guest, http: HttpProvider) -> Loaded {
    runtime()
        .block_on(
            app.load(name, Component::from_bytes(component).unwrap())
                .link(wasi::provider())
                .link(http)
                .into_future(),
        )
        .unwrap()
}

/// Posts to `/notes`, reads the whole response, and returns the guest's `status:body` or error.
async fn fetch_notes(
    loaded: &Loaded,
    (_, export): Guest,
    authority: String,
    secure: bool,
    guest_timeout: Option<Duration>,
) -> String {
    let guest_timeout = guest_timeout
        .map(|timeout| Box::new(Val::from(u64::try_from(timeout.as_nanos()).unwrap())));
    let result: Vals = loaded
        .call(
            export,
            "request-with-options",
            vec![
                Val::from(authority),
                Val::from("/notes"),
                Val::from(secure),
                Val::Option(guest_timeout),
            ],
        )
        .await
        .unwrap();
    match &result[..] {
        [Val::String(answer)] => answer.clone(),
        other => panic!("unexpected guest answer: {other:?}"),
    }
}

/// Fetches with [`fetch_notes`], failing the test if no timeout ends the call in time.
fn fetch_within_patience(
    loaded: &Loaded,
    guest: Guest,
    authority: String,
    guest_timeout: Option<Duration>,
) -> String {
    runtime().block_on(async {
        tokio::time::timeout(
            PATIENCE,
            fetch_notes(loaded, guest, authority, false, guest_timeout),
        )
        .await
        .expect("no timeout ended the request")
    })
}

/// Fetches from a server that sends the response headers and then never sends the body.
fn fetch_stalled_notes(loaded: &Loaded, guest: Guest, guest_timeout: Option<Duration>) -> String {
    let server = HttpServer::stall_after_headers();
    let answer = fetch_within_patience(loaded, guest, server.authority(), guest_timeout);
    assert!(server.finish().starts_with("POST /notes HTTP/1.1\r\n"));
    answer
}

#[test]
fn a_stalled_response_body_is_cut_off_at_the_ceiling() {
    let app = app();
    let http = wasi::http::provider().timeout_ceiling(SHORT);

    for (index, guest) in guests().into_iter().enumerate() {
        let loaded = load(&app, &format!("client-{index}"), guest, http.clone());
        let answer = fetch_stalled_notes(&loaded, guest, None);
        assert!(answer.contains("ConnectionReadTimeout"), "{answer}");
    }
}

#[test]
fn an_unanswered_request_is_cut_off_at_the_ceiling() {
    let app = app();
    let http = wasi::http::provider().timeout_ceiling(SHORT);

    for (index, guest) in guests().into_iter().enumerate() {
        let server = TcpProbeServer::hold_after_prefix();
        let loaded = load(&app, &format!("client-{index}"), guest, http.clone());
        let answer = fetch_within_patience(&loaded, guest, server.authority(), None);
        assert!(answer.contains("ConnectionReadTimeout"), "{answer}");
        assert_eq!(server.finish(), b"POST ");
    }
}

#[test]
fn a_longer_guest_timeout_is_clamped_to_the_ceiling() {
    let app = app();
    let loaded = load(
        &app,
        "client",
        P2_GUEST,
        wasi::http::provider().timeout_ceiling(SHORT),
    );

    let answer = fetch_stalled_notes(&loaded, P2_GUEST, Some(LONG));

    assert!(answer.contains("ConnectionReadTimeout"), "{answer}");
}

#[test]
fn a_shorter_guest_timeout_still_applies() {
    let app = app();
    let loaded = load(
        &app,
        "client",
        P2_GUEST,
        wasi::http::provider().timeout_ceiling(LONG),
    );

    let answer = fetch_stalled_notes(&loaded, P2_GUEST, Some(SHORT));

    assert!(answer.contains("ConnectionReadTimeout"), "{answer}");
}

/// Waits until `server` has sent its headers, then long enough for a [`ROOMY`] ceiling to fire.
async fn outlast_the_ceiling_after_headers(server: &HttpServer) {
    while !server.has_sent_headers() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(ROOMY * 2).await;
}

#[test]
fn a_ceiling_added_to_a_cloned_provider_stays_on_that_link() {
    let ca = TestCa::new();
    let https = HttpsServer::start(&ca, "127.0.0.1", b"meeting notes");
    let template = wasi::http::provider().trust_root_der(ca.der()).unwrap();
    let app = app();
    let capped = load(
        &app,
        "capped",
        P2_GUEST,
        template.clone().timeout_ceiling(ROOMY),
    );
    let uncapped = load(&app, "uncapped", P2_GUEST, template);
    let capped_server = HttpServer::stall_after_headers();
    let uncapped_server = HttpServer::stall_after_headers();

    runtime().block_on(async {
        for loaded in [&capped, &uncapped] {
            let answer = fetch_notes(loaded, P2_GUEST, https.authority(), true, None).await;
            assert_eq!(answer, "200:meeting notes");
        }
        let mut uncapped_call = Box::pin(fetch_notes(
            &uncapped,
            P2_GUEST,
            uncapped_server.authority(),
            false,
            None,
        ));
        let capped_call = fetch_notes(&capped, P2_GUEST, capped_server.authority(), false, None);
        let capped_answer = tokio::select! {
            answer = capped_call => answer,
            answer = &mut uncapped_call => panic!("the uncapped link was cut off: {answer}"),
            () = tokio::time::sleep(PATIENCE) => panic!("the capped link was not cut off"),
        };
        assert!(
            capped_answer.contains("ConnectionReadTimeout"),
            "{capped_answer}"
        );
        tokio::select! {
            answer = &mut uncapped_call => panic!("the uncapped link was cut off: {answer}"),
            () = outlast_the_ceiling_after_headers(&uncapped_server) => {}
        }
    });

    assert!(
        capped_server
            .finish()
            .starts_with("POST /notes HTTP/1.1\r\n")
    );
    assert!(
        uncapped_server
            .finish()
            .starts_with("POST /notes HTTP/1.1\r\n")
    );
}

#[test]
fn relinking_applies_a_ceiling_from_the_next_call() {
    let app = app();
    let loaded = load(&app, "client", P2_GUEST, wasi::http::provider());

    loaded
        .relink(wasi::http::provider().timeout_ceiling(SHORT))
        .unwrap();
    let answer = fetch_stalled_notes(&loaded, P2_GUEST, None);

    assert!(answer.contains("ConnectionReadTimeout"), "{answer}");
}
