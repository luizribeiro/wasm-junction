//! Settings replacement at component call boundaries.

mod support;

use std::sync::{Arc, Mutex};

use support::{
    FakeEngine, SETTINGS_CALLER, SETTINGS_HOST, SETTINGS_TARGET, block_on, component_bytes,
};
use wasm_junction::__private::{Provider, provided};
use wasm_junction::{
    App, BoxFuture, Call, CallContext, CallError, Component, Event, InterfaceHandle, InvocationId,
    Middleware, Next, Val, Vals,
};

const SETTINGS_WIT: &str = r"
    package test:settings@1.0.0;
    interface host { read: func() -> string; }
    interface target { run: func() -> string; }
    interface caller { run: func() -> tuple<string, string>; }
    world target-component { import host; export target; }
    world caller-component { import host; import target; export caller; }
";

#[derive(Clone)]
struct Label(&'static str);

#[derive(Clone, Default)]
struct InvocationCalls(Arc<Mutex<Vec<(String, String, InvocationId)>>>);

#[derive(Clone, Default)]
struct InvocationEvents(Arc<Mutex<Vec<(bool, String, InvocationId)>>>);

impl Middleware for InvocationCalls {
    async fn call(&self, call: Call, next: Next) -> Result<Vals, CallError> {
        self.0.lock().unwrap().push((
            call.caller.to_string(),
            call.callee.to_string(),
            call.invocation_id(),
        ));
        next.run(call).await
    }
}

impl Middleware for InvocationEvents {
    async fn call(&self, call: Call, next: Next) -> Result<Vals, CallError> {
        next.run(call).await
    }

    fn event(&self, event: &Event) {
        match event {
            Event::InvocationStart {
                invocation,
                component,
            } => self
                .0
                .lock()
                .unwrap()
                .push((true, component.to_string(), *invocation)),
            Event::InvocationEnd {
                invocation,
                component,
            } => self
                .0
                .lock()
                .unwrap()
                .push((false, component.to_string(), *invocation)),
            _ => {}
        }
    }
}

#[derive(Clone)]
struct Target(wasm_junction::__private::Handle);

impl InterfaceHandle for Target {
    const INTERFACE: &'static str = SETTINGS_TARGET;

    fn from_app(app: App, component: Arc<str>) -> Self {
        Self(wasm_junction::__private::Handle::new(
            app,
            component,
            Self::INTERFACE,
        ))
    }
}

impl Target {
    async fn run(&self) -> Result<Vals, CallError> {
        self.0.call(Self::INTERFACE, "run", Vec::new()).await
    }

    fn within(&self, context: &CallContext) -> Self {
        Self(self.0.within(context))
    }
}

#[derive(Clone, Default)]
struct SettingsHost {
    nested: Arc<Mutex<Option<Target>>>,
}

impl Provider for SettingsHost {
    fn call<'a>(
        &'a self,
        cx: &'a CallContext,
        _call: Call,
    ) -> BoxFuture<'a, Result<Vals, CallError>> {
        Box::pin(async move {
            let label = cx.settings::<Label>().map_or("missing", |value| value.0);
            let nested = self.nested.lock().unwrap().clone();
            if cx.caller().to_string() == "within-caller" {
                return nested.unwrap().within(cx).run().await;
            }
            Ok(vec![Val::from(label)])
        })
    }
}

fn component(world: &str) -> Component {
    Component::from_bytes(component_bytes(SETTINGS_WIT, world)).unwrap()
}

#[test]
fn routed_components_use_their_own_settings() {
    let host = SettingsHost::default();
    let calls = InvocationCalls::default();
    let events = InvocationEvents::default();
    let app = App::builder()
        .engine(FakeEngine)
        .middleware(calls.clone())
        .middleware(events.clone())
        .build()
        .unwrap();
    app.configure("caller", Label("A"));
    app.configure("callee", Label("B"));
    let provider = provided(SETTINGS_HOST, host.clone());
    let target_component = block_on(
        app.load("callee", component("target-component"))
            .link(provider.clone()),
    )
    .unwrap();
    let caller_component = block_on(
        app.load("caller", component("caller-component"))
            .link(provider)
            .link_component(&target_component),
    )
    .unwrap();

    let result = block_on(caller_component.call(SETTINGS_CALLER, "run", Vec::new())).unwrap();
    assert_eq!(result, [Val::Tuple(vec![Val::from("A"), Val::from("B")])]);
    let recorded = calls.0.lock().unwrap();
    let [outer, own_import, routed, reached_import] = recorded.as_slice() else {
        panic!("unexpected routed calls: {recorded:?}")
    };
    assert_eq!(outer.2, own_import.2);
    assert_eq!(outer.2, routed.2);
    assert_ne!(routed.2, reached_import.2);
    assert_eq!(
        *events.0.lock().unwrap(),
        [
            (true, "caller".to_owned(), outer.2),
            (true, "callee".to_owned(), reached_import.2),
            (false, "callee".to_owned(), reached_import.2),
            (false, "caller".to_owned(), outer.2),
        ]
    );
    let first = outer.2;
    drop(recorded);

    block_on(caller_component.call(SETTINGS_CALLER, "run", Vec::new())).unwrap();
    assert_ne!(calls.0.lock().unwrap()[4].2, first);
}

#[test]
fn within_uses_the_reached_components_settings() {
    let host = SettingsHost::default();
    let calls = InvocationCalls::default();
    let app = App::builder()
        .engine(FakeEngine)
        .middleware(calls.clone())
        .build()
        .unwrap();
    let provider = provided(SETTINGS_HOST, host.clone());
    app.configure("within-caller", Label("A"));
    app.configure("callee", Label("B"));
    let caller_component = block_on(
        app.load("within-caller", component("target-component"))
            .link(provider.clone()),
    )
    .unwrap();
    let target_component = block_on(
        app.load("callee", component("target-component"))
            .link(provider),
    )
    .unwrap();
    *host.nested.lock().unwrap() = Some(target_component.get::<Target>().unwrap());

    let result = block_on(caller_component.call(SETTINGS_TARGET, "run", Vec::new())).unwrap();
    assert_eq!(result, [Val::from("B")]);
    let recorded = calls.0.lock().unwrap();
    let [outer, import, nested, nested_import] = recorded.as_slice() else {
        panic!("unexpected within calls: {recorded:?}")
    };
    assert_eq!(outer.2, import.2);
    assert_ne!(import.2, nested.2);
    assert_eq!(nested.2, nested_import.2);
}
