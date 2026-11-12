//! Lifecycle event payload tests.

#![cfg(feature = "wasi-http")]

mod support;

use std::sync::{Arc, Mutex};

use support::{FakeEngine, block_on, component_bytes, component_bytes_from};
use wasm_junction::__engine::{
    CompiledComponent, Engine, WASI_HTTP_PROVIDER_NAME, WASI_PROVIDER_NAME,
};
use wasm_junction::__private::{Provider, provided};
use wasm_junction::{
    App, Call, CallContext, CallError, Component, Event, EventLink, LinkTarget, Middleware, Next,
    Val, Vals,
};

const NOTES: &str = "example:notes/notes@1.0.0";
const TRANSLATOR: &str = "example:translate/translator@1.0.0";
const WASI_ENVIRONMENT: &str = "wasi:cli/environment@0.2.12";
const WASI_HTTP: &str = "wasi:http/outgoing-handler@0.2.12";

const NOTES_WIT: &str = r"
    package example:notes@1.0.0;
    interface notes { read: func(name: string) -> string; }
";
const TRANSLATOR_WIT: &str = r"
    package example:translate@1.0.0;
    interface translator { translate: func(text: string) -> string; }
    world service { export translator; }
";
const WASI_ENVIRONMENT_WIT: &str = r"
    package wasi:cli@0.2.12;
    interface environment { get-environment: func() -> list<tuple<string, string>>; }
";
const WASI_HTTP_WIT: &str = r"
    package wasi:http@0.2.12;
    interface outgoing-handler { handle: func(); }
";
const AGENT_WIT: &str = r"
    package example:agent@1.0.0;
    interface run { run: func(); }
    world agent {
        import example:notes/notes@1.0.0;
        import example:translate/translator@1.0.0;
        import wasi:cli/environment@0.2.12;
        import wasi:http/outgoing-handler@0.2.12;
        export run;
    }
";

struct EventEngine;

struct NoopProvider;

struct EventLog(Arc<Mutex<Vec<Event>>>);

impl Engine for EventEngine {
    fn provider_interfaces(&self, provider: &str) -> Option<&'static [&'static str]> {
        match provider {
            WASI_PROVIDER_NAME => Some(&[WASI_ENVIRONMENT]),
            WASI_HTTP_PROVIDER_NAME => Some(&[WASI_HTTP]),
            _ => None,
        }
    }

    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> wasm_junction::BoxFuture<'_, Result<Arc<dyn CompiledComponent>, wasm_junction::EngineError>>
    {
        FakeEngine.compile(bytes)
    }
}

impl Provider for NoopProvider {
    fn call<'a>(
        &'a self,
        _cx: &'a CallContext,
        _call: Call,
    ) -> wasm_junction::BoxFuture<'a, Result<Vals, CallError>> {
        Box::pin(async { Ok(vec![Val::from("unused")]) })
    }
}

impl Middleware for EventLog {
    async fn call(&self, call: Call, next: Next) -> Result<Vals, CallError> {
        next.run(call).await
    }

    fn event(&self, event: &Event) {
        self.0.lock().unwrap().push(event.clone());
    }
}

#[test]
fn load_event_reports_import_links_without_secrets() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .engine(EventEngine)
        .middleware(EventLog(events.clone()))
        .build()
        .unwrap();
    let deepl = block_on(app.load("deepl", translator())).unwrap();
    block_on(
        app.load("agent", agent(AGENT_WIT))
            .link(provided(NOTES, NoopProvider))
            .link(wasm_junction::wasi::provider().env("OPENAI_KEY", "sk-secret"))
            .link(wasm_junction::wasi::http::provider())
            .link_component(&deepl),
    )
    .unwrap();

    let events = events.lock().unwrap();
    let load = events
        .iter()
        .find(
            |event| matches!(event, Event::Load { component, .. } if component.as_ref() == "agent"),
        )
        .unwrap();
    assert!(matches!(
        load,
        Event::Load { links, .. } if links == &[
            link(NOTES, LinkTarget::Host),
            link(TRANSLATOR, component_target("deepl")),
            link(WASI_ENVIRONMENT, built_in_target(WASI_PROVIDER_NAME)),
            link(WASI_HTTP, built_in_target(WASI_HTTP_PROVIDER_NAME)),
        ]
    ));
    assert!(!format!("{events:?}").contains("sk-secret"));
}

fn translator() -> Component {
    Component::from_bytes(component_bytes(TRANSLATOR_WIT, "service")).unwrap()
}

fn agent(world: &str) -> Component {
    Component::from_bytes(component_bytes_from(
        &[
            ("notes.wit", NOTES_WIT),
            ("translator.wit", TRANSLATOR_WIT),
            ("environment.wit", WASI_ENVIRONMENT_WIT),
            ("http.wit", WASI_HTTP_WIT),
            ("agent.wit", world),
        ],
        "example:agent/agent@1.0.0",
    ))
    .unwrap()
}

fn link(interface: &str, target: LinkTarget) -> EventLink {
    EventLink::new(interface, target)
}

fn component_target(component: &str) -> LinkTarget {
    LinkTarget::Component {
        component: Arc::from(component),
    }
}

fn built_in_target(provider: &str) -> LinkTarget {
    LinkTarget::BuiltIn {
        provider: Arc::from(provider),
    }
}
