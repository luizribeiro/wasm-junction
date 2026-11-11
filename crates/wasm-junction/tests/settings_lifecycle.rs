//! Component settings lifecycle tests using an engine-neutral fake engine.

mod support;

use support::{FakeEngine, SETTINGS_HOST, SETTINGS_TARGET, block_on, component_bytes};
use wasm_junction::__private::{Provider, provided};
use wasm_junction::{App, BoxFuture, Call, CallContext, CallError, Component, Loaded, Val, Vals};

const SETTINGS_WIT: &str = r"
    package test:settings@1.0.0;
    interface host { read: func() -> string; }
    interface target { run: func() -> string; }
    world component { import host; export target; }
";

#[derive(Clone)]
struct Label(&'static str);

struct SettingsHost;

impl Provider for SettingsHost {
    fn call<'a>(
        &'a self,
        cx: &'a CallContext,
        _call: Call,
    ) -> BoxFuture<'a, Result<Vals, CallError>> {
        Box::pin(async move {
            Ok(vec![Val::from(
                cx.settings::<Label>().map_or("missing", |value| value.0),
            )])
        })
    }
}

fn component() -> Component {
    Component::from_bytes(component_bytes(SETTINGS_WIT, "component")).unwrap()
}

fn call(component: &Loaded) -> Vals {
    block_on(component.call(SETTINGS_TARGET, "run", Vec::new())).unwrap()
}

#[test]
fn one_component_loaded_under_two_names_keeps_instances_separate() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let provider = provided(SETTINGS_HOST, SettingsHost);
    let notes = component();
    app.configure("work", Label("work notes"));
    app.configure("home", Label("home notes"));

    let work = block_on(app.load("work", notes.clone()).link(provider.clone())).unwrap();
    let home = block_on(app.load("home", notes).link(provider)).unwrap();
    assert_eq!(call(&work), [Val::from("work notes")]);
    assert_eq!(call(&home), [Val::from("home notes")]);

    app.configure("work", Label("updated work notes"));
    assert_eq!(call(&work), [Val::from("updated work notes")]);
    assert_eq!(call(&home), [Val::from("home notes")]);

    block_on(work.unload()).unwrap();
    assert_eq!(call(&home), [Val::from("home notes")]);
}

#[test]
fn reloads_keep_settings_and_unloads_clear_them() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let provider = provided(SETTINGS_HOST, SettingsHost);
    let reusable = component();
    app.configure("alpha", Label("A"));
    app.configure("beta", Label("B"));
    let alpha = block_on(app.load("alpha", reusable.clone()).link(provider.clone())).unwrap();
    let beta = block_on(app.load("beta", reusable).link(provider.clone())).unwrap();

    assert_eq!(call(&alpha), [Val::from("A")]);
    assert_eq!(call(&beta), [Val::from("B")]);

    block_on(alpha.reload(component())).unwrap();
    block_on(alpha.reload(component())).unwrap();
    block_on(beta.reload(component())).unwrap();
    assert_eq!(call(&alpha), [Val::from("A")]);
    assert_eq!(call(&beta), [Val::from("B")]);

    block_on(alpha.unload()).unwrap();
    block_on(beta.unload().force()).unwrap();
    for name in ["alpha", "beta"] {
        let loaded = block_on(app.load(name, component()).link(provider.clone())).unwrap();
        assert_eq!(call(&loaded), [Val::from("missing")]);
    }
}
