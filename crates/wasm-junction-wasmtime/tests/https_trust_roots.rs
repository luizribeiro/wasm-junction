//! HTTPS requests trust the extra roots of the component's own HTTP link.

#![cfg(feature = "wasi-http")]

mod support;

use std::time::Duration;

use support::tls::{HttpsServer, TestCa};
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

/// Fetches `/notes` over HTTPS and returns the guest's `status:body` or its error.
fn fetch_notes(loaded: &Loaded, (_, export): Guest, server: &HttpsServer) -> String {
    let result: Vals = runtime().block_on(async {
        tokio::time::timeout(
            Duration::from_secs(60),
            loaded.call(
                export,
                "request-with-options",
                vec![
                    Val::from(server.authority()),
                    Val::from("/notes"),
                    Val::from(true),
                    Val::Option(None),
                ],
            ),
        )
        .await
        .expect("the HTTPS request did not finish")
        .unwrap()
    });
    match &result[..] {
        [Val::String(answer)] => answer.clone(),
        other => panic!("unexpected guest answer: {other:?}"),
    }
}

#[test]
fn a_server_signed_by_an_unknown_ca_is_refused() {
    let ca = TestCa::new();
    let server = HttpsServer::start(&ca, "127.0.0.1", b"meeting notes");
    let app = app();

    for (index, guest) in guests().into_iter().enumerate() {
        let loaded = load(
            &app,
            &format!("client-{index}"),
            guest,
            wasi::http::provider(),
        );
        let answer = fetch_notes(&loaded, guest, &server);
        assert!(answer.contains("TlsCertificateError"), "{answer}");
    }
}
