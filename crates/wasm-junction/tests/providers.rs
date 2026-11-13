//! Host provider tests.

mod support;

use std::collections::HashMap;
use std::sync::Arc;

use support::{NOTES, Read, block_on, read_call};
use wasm_junction::__private::{Provider, provided};
use wasm_junction::{BoxFuture, Call, CallContext, CallError, Caller, Resource, Response};

struct NotesProvider {
    notes: HashMap<String, String>,
}

impl Provider for NotesProvider {
    fn call<'a>(
        &'a self,
        cx: &'a CallContext,
        call: Call,
    ) -> BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move {
            if cx.caller() != &Caller::Component(Arc::from("summarizer")) {
                return Err(CallError::refused("caller may not read notes"));
            }
            let read = call
                .view::<Read>()?
                .ok_or_else(|| CallError::trap("notes provider received another function"))?;
            let text = self
                .notes
                .get(&read.name)
                .ok_or_else(|| CallError::trap(format!("note `{}` was not found", read.name)))?;
            Ok(call.respond::<Read>(text.clone())?)
        })
    }
}

fn provider() -> NotesProvider {
    NotesProvider {
        notes: HashMap::from([(String::from("daily"), String::from("buy tea"))]),
    }
}

#[test]
fn provider_is_called_with_an_engine_free_context() {
    let provider = provider();
    let context = CallContext::for_test("summarizer");
    let response = block_on(provider.call(&context, read_call("daily"))).unwrap();

    assert_eq!(response.view::<Read>().unwrap().as_deref(), Some("buy tea"));
}

#[test]
fn provider_failures_become_traps() {
    let provider = provider();
    let context = CallContext::for_test("summarizer");
    let error = block_on(provider.call(&context, read_call("missing"))).unwrap_err();

    assert_eq!(error.to_string(), "note `missing` was not found");
}

#[test]
fn provider_future_can_be_dropped_before_polling() {
    let provider = provider();
    let context = CallContext::for_test("summarizer");
    drop(provider.call(&context, read_call("daily")));
}

#[test]
fn provided_value_names_its_interface() {
    let registration = provided(NOTES, provider());
    assert!(format!("{registration:?}").contains(NOTES));
}

#[test]
fn providers_without_resources_refuse_drops() {
    let resource = Resource::__owned(NOTES, "session", 3);
    let error = provider()
        .drop_resource(&CallContext::for_test("summarizer"), resource)
        .unwrap_err();
    assert!(error.to_string().contains("cannot drop resource"));
}
