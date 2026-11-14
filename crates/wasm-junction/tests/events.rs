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
    Response, Val,
};

const NOTES: &str = "example:notes/notes@1.0.0";
const TRANSLATOR: &str = "example:translate/translator@1.0.0";
const GLOSSARY: &str = "example:glossary/glossary@1.0.0";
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
const GLOSSARY_WIT: &str = r"
    package example:glossary@1.0.0;
    interface glossary { define: func(word: string) -> string; }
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
const AGENT_WITHOUT_HTTP_WIT: &str = r"
    package example:agent@1.0.0;
    interface run { run: func(); }
    world agent {
        import example:notes/notes@1.0.0;
        import example:translate/translator@1.0.0;
        import wasi:cli/environment@0.2.12;
        export run;
    }
";
const AGENT_WITH_GLOSSARY_WIT: &str = r"
    package example:agent@1.0.0;
    interface run { run: func(); }
    world agent {
        import example:notes/notes@1.0.0;
        import example:translate/translator@1.0.0;
        import example:glossary/glossary@1.0.0;
        import wasi:cli/environment@0.2.12;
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
        call: Call,
    ) -> wasm_junction::BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move { Ok(call.respond_with(Some(Val::from("unused")))?) })
    }
}

impl Middleware for EventLog {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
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
        .__custom_engine(EventEngine)
        .middleware(EventLog(events.clone()))
        .build()
        .unwrap();
    let deepl = block_on(app.load("deepl", translator())).unwrap();
    let google = block_on(app.load("google", translator())).unwrap();
    let loaded_agent = block_on(
        app.load("agent", agent(AGENT_WIT))
            .link(provided(NOTES, NoopProvider))
            .link(wasm_junction::wasi::provider().env("OPENAI_KEY", "sk-secret"))
            .link(wasm_junction::wasi::http::provider())
            .link_component(&deepl),
    )
    .unwrap();

    loaded_agent.relink_component(&google).unwrap();
    loaded_agent
        .relink(provided(TRANSLATOR, NoopProvider))
        .unwrap();
    loaded_agent
        .relink(wasm_junction::wasi::provider().env("OPENAI_KEY", "rotated-secret"))
        .unwrap();
    block_on(loaded_agent.reload(agent(AGENT_WITHOUT_HTTP_WIT))).unwrap();
    block_on(
        loaded_agent
            .reload(agent(AGENT_WITH_GLOSSARY_WIT))
            .link(provided(GLOSSARY, NoopProvider)),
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
    let relinks = events
        .iter()
        .filter_map(|event| match event {
            Event::Relink {
                component, target, ..
            } if component.as_ref() == "agent" => Some(target),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        relinks,
        [
            &component_target("google"),
            &LinkTarget::Host,
            &built_in_target(WASI_PROVIDER_NAME),
        ]
    );
    let reloads = events
        .iter()
        .filter(|event| matches!(event, Event::Reload { component, .. } if component.as_ref() == "agent"))
        .collect::<Vec<_>>();
    assert!(matches!(
        reloads.as_slice(),
        [
            Event::Reload { removed_links, added_links, .. },
            Event::Reload { removed_links: second_removed, added_links: second_added, .. },
        ] if removed_links == &[link(WASI_HTTP, built_in_target(WASI_HTTP_PROVIDER_NAME))]
            && added_links.is_empty()
            && second_removed.is_empty()
            && second_added == &[link(GLOSSARY, LinkTarget::Host)]
    ));
    let debug = format!("{events:?}");
    assert!(!debug.contains("sk-secret"));
    assert!(!debug.contains("rotated-secret"));
}

fn translator() -> Component {
    Component::from_bytes(component_bytes(TRANSLATOR_WIT, "service")).unwrap()
}

fn agent(world: &str) -> Component {
    Component::from_bytes(component_bytes_from(
        &[
            ("notes.wit", NOTES_WIT),
            ("translator.wit", TRANSLATOR_WIT),
            ("glossary.wit", GLOSSARY_WIT),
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
