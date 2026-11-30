//! Tests for generated component handles.

#![forbid(unsafe_code)]

mod support;

use wasm_junction::{App, CallContext, Component, InterfaceHandle, LookupError};

wasm_junction::bindgen!({ path: "tests/fixtures/handles/wit" });

#[test]
fn handles_encode_borrowed_arguments_and_decode_every_result_shape() {
    let app = App::builder()
        .__custom_engine(support::FakeEngine)
        .build()
        .unwrap();
    let component = Component::from_bytes(support::component_bytes(
        include_str!("fixtures/handles/wit/package.wit"),
        "plugin",
    ))
    .unwrap();
    let component = support::block_on(app.load("journal", component)).unwrap();

    let handle = component.get::<summaries::Summaries>().unwrap();
    let attached = handle
        .with(support::ContextMarker(1))
        .with(support::ContextMarker(42));
    assert_eq!(support::block_on(attached.context()).unwrap(), 42);
    assert_eq!(support::block_on(handle.context()).unwrap(), 0);
    let context = CallContext::for_test("writer").with(support::ContextMarker(7));
    assert_eq!(
        support::block_on(handle.within(&context).context()).unwrap(),
        7
    );
    let note = summaries::Note {
        title: "project".into(),
    };
    let selection = summaries::Selection::One("open".into());
    assert_eq!(
        support::block_on(handle.summarize("today", &note, &selection, &[2, 4], 10)).unwrap(),
        "summary"
    );
    assert_eq!(
        support::block_on(handle.accepted()).unwrap(),
        Ok("saved".into())
    );
    assert_eq!(
        support::block_on(handle.rejected()).unwrap(),
        Err("denied".into())
    );
    assert_eq!(
        support::block_on(handle.f(Some("hi"))).unwrap(),
        Some("hi".into())
    );
    assert_eq!(support::block_on(handle.f(None)).unwrap(), None);
    let strings = vec!["a".to_owned(), "b".to_owned()];
    let strs = vec!["a", "b"];
    for joined in [
        support::block_on(handle.g(&["a", "b"])).unwrap(),
        support::block_on(handle.g(&strings)).unwrap(),
        support::block_on(handle.g(&strs)).unwrap(),
    ] {
        assert_eq!(joined, strings);
    }
    let outcome = Ok("done".to_owned());
    let pair = ("pair".to_owned(), 7);
    support::block_on(handle.inspect(&outcome, &pair)).unwrap();
    let handle = handle.clone();
    assert_eq!(support::block_on(handle.clone_("copy")).unwrap(), "copy");
    assert_eq!(
        support::block_on(handle.from_loaded_("constructor")).unwrap(),
        "constructor"
    );
    assert_eq!(support::block_on(handle.with_("value")).unwrap(), "value");
    assert_eq!(support::block_on(handle.within_("scope")).unwrap(), "scope");
}

#[test]
fn lookups_leave_out_a_component_whose_function_changed_shape() {
    let app = App::builder()
        .__custom_engine(support::FakeEngine)
        .build()
        .unwrap();
    let wit = include_str!("fixtures/handles/wit/package.wit")
        .replace("context: func() -> u32", "context: func() -> string");
    let component = Component::from_bytes(support::component_bytes(&wit, "plugin")).unwrap();
    let component = support::block_on(app.load("journal", component)).unwrap();

    let error = component.get::<summaries::Summaries>().unwrap_err();

    assert_eq!(
        error,
        LookupError::MissingFunction {
            component: "journal".to_owned(),
            interface: summaries::INTERFACE.to_owned(),
            function: "context".to_owned(),
        }
    );
    assert_eq!(
        error.to_string(),
        "component `journal` does not export `test:handles/summaries@1.0.0.context` with a compatible signature"
    );

    let current = Component::from_bytes(support::component_bytes(
        include_str!("fixtures/handles/wit/package.wit"),
        "plugin",
    ))
    .unwrap();
    support::block_on(app.load("diary", current)).unwrap();
    let served = app
        .all::<summaries::Summaries>()
        .into_iter()
        .map(|(loaded, _)| loaded.name().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(served, ["diary"]);
}

#[test]
fn handles_declare_the_signature_of_every_function_they_call() {
    let signatures = <summaries::Summaries as InterfaceHandle>::__signatures();

    let functions = signatures
        .iter()
        .map(wasm_junction::Signature::function)
        .collect::<Vec<_>>();
    assert_eq!(
        functions,
        [
            "summarize",
            "accepted",
            "rejected",
            "f",
            "g",
            "inspect",
            "context",
            "clone",
            "from-loaded",
            "with",
            "within",
        ]
    );
    assert!(
        signatures
            .iter()
            .all(|signature| signature.interface() == summaries::INTERFACE)
    );
    assert_eq!(signatures[0].params().len(), 5);
}
