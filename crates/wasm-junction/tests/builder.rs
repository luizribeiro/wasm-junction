//! Application builder tests.

mod support;

use std::sync::Arc;
#[cfg(feature = "wasi")]
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(feature = "wasi")]
use support::CountingEngine;
#[cfg(feature = "wasi")]
use support::block_on;
#[cfg(feature = "wasi")]
use support::component_bytes_from;
use support::{NOTES, UnusedHost, journal_bindings};
#[cfg(feature = "wasi")]
use wasm_junction::__engine::WASI_PROVIDER_NAME;
use wasm_junction::__engine::{CompiledComponent, Engine, ImportDispatcher};
#[cfg(all(feature = "wasi", feature = "wasmtime", not(target_family = "wasm")))]
use wasm_junction::__private::{Provider, provided};
use wasm_junction::{App, BoxFuture, EngineError, LookupError, WasiSettings};
#[cfg(all(feature = "wasi", feature = "wasmtime", not(target_family = "wasm")))]
use wasm_junction::{Call, CallContext, CallError, Vals};
#[cfg(feature = "wasi")]
use wasm_junction::{Component, LifecycleError};

#[cfg(all(feature = "wasi", feature = "wasmtime", not(target_family = "wasm")))]
struct ConflictingProvider;

#[cfg(all(feature = "wasi", feature = "wasmtime", not(target_family = "wasm")))]
impl Provider for ConflictingProvider {
    fn call<'a>(
        &'a self,
        _cx: &'a CallContext,
        _call: Call,
    ) -> BoxFuture<'a, Result<Vals, CallError>> {
        Box::pin(async { Err(CallError::trap("unused provider")) })
    }
}

struct FakeEngine;

impl Engine for FakeEngine {
    fn compile(
        &self,
        _bytes: Arc<[u8]>,
    ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
        Box::pin(async { Err(EngineError::new("unused engine")) })
    }
}

fn add_engine(builder: wasm_junction::AppBuilder) -> wasm_junction::AppBuilder {
    builder.engine(FakeEngine)
}

#[test]
fn engine_and_builder_transform_are_accepted() {
    App::builder().apply(add_engine).build().unwrap();
}

#[test]
fn wasi_settings_require_the_wasi_provider() {
    let app = App::builder().engine(FakeEngine).build().unwrap();

    let error = app
        .configure_wasi("guest", WasiSettings::new().env("TOKEN", "secret"))
        .unwrap_err();
    assert_eq!(
        error,
        LookupError::ProviderNotRegistered { provider: "WASI" }
    );
    assert_eq!(
        error.to_string(),
        "WASI settings require the WASI provider to be registered"
    );
}

#[cfg(feature = "wasi-http")]
#[test]
fn outgoing_http_provider_requires_engine_support() {
    let error = App::builder()
        .engine(FakeEngine)
        .provide(wasm_junction::wasi::http::provider())
        .build()
        .err()
        .unwrap();

    assert_eq!(
        error,
        wasm_junction::BuildError::UnsupportedEngineProvider {
            provider: "WASI HTTP"
        }
    );
}

#[cfg(feature = "wasi")]
#[test]
fn load_rejects_a_wasi_link_the_engine_cannot_serve() {
    let bytes = component_bytes_from(
        &[
            (
                "cli.wit",
                "package wasi:cli@0.2.12; interface environment { get-environment: func() -> list<tuple<string, string>>; }",
            ),
            (
                "fixture.wit",
                "package test:client@1.0.0; world plugin { import wasi:cli/environment@0.2.12; }",
            ),
        ],
        "test:client/plugin@1.0.0",
    );
    let compiles = Arc::new(AtomicUsize::new(0));
    let app = App::builder()
        .engine(CountingEngine(compiles.clone()))
        .build()
        .unwrap();

    let error = block_on(
        app.load("client", Component::from_bytes(bytes).unwrap())
            .link(wasm_junction::wasi::provider()),
    )
    .unwrap_err();
    assert_eq!(
        error,
        LifecycleError::UnsupportedLink {
            provider: WASI_PROVIDER_NAME,
        }
    );
    assert_eq!(
        error.to_string(),
        "selected engine cannot serve linked provider `WASI`"
    );
    assert_eq!(compiles.load(Ordering::Relaxed), 0);
}

#[cfg(not(any(
    all(feature = "wasmtime", not(target_family = "wasm")),
    all(feature = "jco", target_family = "wasm", target_os = "unknown")
)))]
#[test]
fn build_reports_when_the_target_has_no_default_engine() {
    let error = App::builder().build().err().unwrap();
    let message = error.to_string();
    assert!(message.contains(env!("WASM_JUNCTION_TARGET")));
    assert!(message.contains("call `.engine(…)`"));
}

#[cfg(all(feature = "jco", target_family = "wasm", target_os = "unknown"))]
#[test]
fn build_uses_the_browser_default_engine() {
    App::builder().build().unwrap();
}

#[cfg(all(feature = "wasmtime", not(target_family = "wasm")))]
#[test]
fn build_uses_the_native_default_engine() {
    App::builder().build().unwrap();
}

#[test]
fn duplicate_provider_error_names_both_registration_sites() {
    let first = journal_bindings::notes::provider(UnusedHost);
    let first_line = line!() + 1;
    let builder = App::builder().engine(FakeEngine).provide(first);
    let second = journal_bindings::notes::provider(UnusedHost);
    let second_line = line!() + 1;
    let error = builder.provide(second).build().err().unwrap();
    let text = error.to_string();

    assert!(text.contains(NOTES));
    assert!(text.contains(&format!("{}:{first_line}", file!())));
    assert!(text.contains(&format!("{}:{second_line}", file!())));
}

#[cfg(all(feature = "wasi", feature = "wasmtime", not(target_family = "wasm")))]
#[test]
fn wasi_provider_conflicts_with_an_app_provider() {
    let duplicate = App::builder()
        .provide(wasm_junction::wasi::provider())
        .provide(wasm_junction::wasi::provider())
        .build()
        .err()
        .unwrap();
    assert!(duplicate.to_string().contains("wasi:cli/environment"));

    let first = wasm_junction::wasi::provider();
    let first_line = line!() + 1;
    let builder = App::builder().provide(first);
    let second = provided("wasi:cli/environment@0.2.12", ConflictingProvider);
    let second_line = line!() + 1;
    let error = builder.provide(second).build().err().unwrap();
    let text = error.to_string();

    assert!(text.contains("wasi:cli/environment@0.2.12"));
    assert!(text.contains(&format!("{}:{first_line}", file!())));
    assert!(text.contains(&format!("{}:{second_line}", file!())));
}

#[cfg(all(
    feature = "wasi-http",
    feature = "wasmtime",
    not(target_family = "wasm")
))]
fn http_client_component() -> Component {
    let bytes = component_bytes_from(
        &[
            ("http.wit", "package wasi:http@0.2.12; interface types {}"),
            (
                "fixture.wit",
                "package test:client@1.0.0; world plugin { import wasi:http/types@0.2.12; }",
            ),
        ],
        "test:client/plugin@1.0.0",
    );
    Component::from_bytes(bytes).unwrap()
}

#[cfg(all(
    feature = "wasi-http",
    feature = "wasmtime",
    not(target_family = "wasm")
))]
#[test]
fn outgoing_http_provider_is_supported_by_wasmtime() {
    let app = App::builder().build().unwrap();
    block_on(
        app.load("http-client", http_client_component())
            .link(wasm_junction::wasi::http::provider()),
    )
    .unwrap();
}

#[cfg(all(
    feature = "wasi-http",
    feature = "wasmtime",
    not(target_family = "wasm")
))]
#[test]
fn outgoing_http_provider_accepts_wasi_settings() {
    let app = App::builder().build().unwrap();
    block_on(
        app.load("http-client", http_client_component())
            .link(wasm_junction::wasi::http::provider()),
    )
    .unwrap();

    app.configure_wasi("http-client", WasiSettings::new().network(true))
        .unwrap();
}

#[cfg(all(feature = "wasi", feature = "wasmtime", not(target_family = "wasm")))]
#[test]
fn wasi_preview_three_import_is_missing_with_the_provider() {
    let bytes = component_bytes_from(
        &[
            (
                "wasi-http.wit",
                "package wasi:http@0.3.0; interface client { send: func(); }",
            ),
            (
                "fixture.wit",
                "package test:client@1.0.0; world plugin { import wasi:http/client@0.3.0; }",
            ),
        ],
        "test:client/plugin@1.0.0",
    );
    let app = App::builder().build().unwrap();

    let error = block_on(
        app.load("client", Component::from_bytes(bytes).unwrap())
            .link(wasm_junction::wasi::provider()),
    )
    .unwrap_err();
    let LifecycleError::MissingImports(missing) = error else {
        panic!("expected missing imports")
    };
    assert_eq!(missing, ["wasi:http/client@0.3.0"]);
}

#[cfg(all(feature = "wasi", feature = "wasmtime", not(target_family = "wasm")))]
#[test]
fn filesystem_and_sockets_load_with_the_wasi_provider() {
    let filesystem = component_bytes_from(
        &[
            (
                "filesystem.wit",
                "package wasi:filesystem@0.2.12; interface types {}",
            ),
            (
                "fixture.wit",
                "package test:filesystem@1.0.0; world plugin { import wasi:filesystem/types@0.2.12; }",
            ),
        ],
        "test:filesystem/plugin@1.0.0",
    );
    let bytes = component_bytes_from(
        &[
            (
                "filesystem.wit",
                "package wasi:filesystem@0.2.12; interface types {}",
            ),
            (
                "sockets.wit",
                "package wasi:sockets@0.2.12; interface network {}",
            ),
            (
                "fixture.wit",
                "package test:client@1.0.0; world plugin { import wasi:filesystem/types@0.2.12; import wasi:sockets/network@0.2.12; }",
            ),
        ],
        "test:client/plugin@1.0.0",
    );
    let app = App::builder().build().unwrap();
    let provider = wasm_junction::wasi::provider();

    block_on(
        app.load("filesystem", Component::from_bytes(filesystem).unwrap())
            .link(provider.clone()),
    )
    .unwrap();
    block_on(
        app.load("client", Component::from_bytes(bytes).unwrap())
            .link(provider),
    )
    .unwrap();
}

fn _engine_contract_is_object_safe(
    engine: &dyn Engine,
    compiled: &dyn CompiledComponent,
    imports: &dyn ImportDispatcher,
) {
    let _ = (engine, compiled, imports);
}
