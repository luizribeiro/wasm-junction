//! Applications built on an engine configured through the facade.

#![cfg(all(feature = "wasmtime", not(target_family = "wasm")))]

mod support;

use wasm_junction::wasmtime::WasmtimeEngine;
use wasm_junction::{App, AppBuilder, CallContext, CallError, Component, LifecycleError, Loaded};
use wasm_junction_test_guests::{GREETER, block_on};

wasm_junction::bindgen!({ path: "tests/fixtures/greeter/wit" });

struct Users;

impl users::Host for Users {
    fn lookup(&self, _cx: &CallContext, id: u32) -> Result<Option<users::User>, CallError> {
        Ok((id == 2).then(|| users::User {
            name: "Luiz".to_owned(),
            language: "pt".to_owned(),
        }))
    }
}

#[test]
fn an_app_runs_components_on_a_wasmtime_engine_it_was_given() {
    let app = App::builder()
        .engine(WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let plugin = block_on(
        app.load("greeter", Component::from_bytes(GREETER).unwrap())
            .link(users::provider(Users)),
    )
    .unwrap();
    let greeter = plugin.get::<greeter::Greeter>().unwrap();

    assert_eq!(
        block_on(greeter.greet(2)).unwrap(),
        Ok("Olá, Luiz!".to_owned())
    );
    assert_eq!(
        block_on(greeter.greet(7)).unwrap(),
        Err("user 7 not found".to_owned())
    );
}

fn load_greeter(builder: AppBuilder) -> Result<Loaded, LifecycleError> {
    let app = builder.build().unwrap();
    block_on(
        app.load("greeter", Component::from_bytes(GREETER).unwrap())
            .link(users::provider(Users)),
    )
}

#[test]
fn a_configured_engine_replaces_an_earlier_one() {
    let plugin = load_greeter(
        App::builder()
            .__custom_engine(support::FailingEngine::after(0))
            .engine(WasmtimeEngine::new().unwrap()),
    )
    .unwrap();

    assert_eq!(
        block_on(plugin.get::<greeter::Greeter>().unwrap().greet(2)).unwrap(),
        Ok("Olá, Luiz!".to_owned())
    );
}

#[test]
fn a_later_engine_replaces_a_configured_one() {
    let error = load_greeter(
        App::builder()
            .engine(WasmtimeEngine::new().unwrap())
            .__custom_engine(support::FailingEngine::after(0)),
    )
    .unwrap_err();

    assert!(matches!(error, LifecycleError::Compile(_)), "{error}");
}
