//! A link's timeout ceiling bounds how long its HTTP requests can hang.

#![cfg(feature = "wasi-http")]

mod support;

use std::time::Duration;

use support::HttpServer;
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
/// default timeout.
const PATIENCE: Duration = Duration::from_secs(20);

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

/// Fetches from a server that sends the response headers and then never sends the body.
fn fetch_stalled_notes(loaded: &Loaded, guest: Guest, guest_timeout: Option<Duration>) -> String {
    let server = HttpServer::stall_after_headers();
    let answer = runtime().block_on(async {
        tokio::time::timeout(
            PATIENCE,
            fetch_notes(loaded, guest, server.authority(), false, guest_timeout),
        )
        .await
        .expect("the stalled response body was not cut off")
    });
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
