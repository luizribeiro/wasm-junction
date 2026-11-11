//! Tests for generated typed call views.

#![forbid(unsafe_code)]

mod support;

use std::sync::Arc;

use wasm_junction::{
    App, Call, CallContext, CallError, CallErrorKind, Caller, Component, LifecycleError,
    Middleware, Next, TypedCall, Vals,
};

wasm_junction::bindgen!({ path: "tests/fixtures/host/wit" });

struct Journal;

const SUMMARIES: &str = "example:journal/summaries@0.1.0";
const PLUGIN_WIT: &str = r"
    package example:journal@0.1.0;
    interface notes {
      record note { title: string, body: option<string> }
      enum access-error { missing, denied }
      read: func(name: string) -> result<note, access-error>;
      search: async func(query: string, limit: u32) -> list<note>;
      clear: func();
    }
    interface summaries {
      use notes.{note, access-error};
      summarize: func(name: string) -> result<note, access-error>;
      search: async func(query: string, limit: u32) -> list<note>;
      clear: func();
    }
    world plugin { import notes; export summaries; }
";
const MISMATCHED_NOTES_WIT: &str = r"
    package example:journal@0.1.0;
    interface notes {
      record note { title: string, body: option<string> }
      enum access-error { missing, denied }
      read: func(name: u32) -> result<note, access-error>;
      search: async func(query: string, limit: u32) -> list<note>;
      clear: func();
    }
    world plugin { import notes; }
";

impl notes::Host for Journal {
    fn read(
        &self,
        _cx: &CallContext,
        name: String,
    ) -> Result<Result<notes::Note, notes::AccessError>, CallError> {
        if name == "provider-refusal" {
            return Err(CallError::refused("journal is unavailable"));
        }
        Ok(Ok(notes::Note {
            title: name,
            body: Some("contents".into()),
        }))
    }

    async fn search(
        &self,
        _cx: &CallContext,
        query: String,
        limit: u32,
    ) -> Result<Vec<notes::Note>, CallError> {
        std::future::ready(()).await;
        if query == "provider-trap" {
            return Err(CallError::trap("journal search failed"));
        }
        Ok(vec![notes::Note {
            title: format!("{query}:{limit}"),
            body: None,
        }])
    }

    fn clear(&self, _cx: &CallContext) -> Result<(), CallError> {
        Ok(())
    }
}

struct DenySecrets;
struct WrongResult;

impl Middleware for DenySecrets {
    async fn call(&self, call: Call, next: Next) -> Result<Vals, CallError> {
        if let Some(read) = call.view::<notes::call::Read>()?
            && read.name == "secret"
        {
            return Ok(notes::call::Read::output(Err(notes::AccessError::Denied)));
        }
        next.run(call).await
    }
}

impl Middleware for WrongResult {
    fn call(
        &self,
        _call: Call,
        _next: Next,
    ) -> impl std::future::Future<Output = Result<Vals, CallError>> {
        std::future::ready(Ok(vec![wasm_junction::Val::U32(7)]))
    }
}

#[test]
fn typed_views_round_trip_arguments_and_results() {
    let call = Call::new(
        Caller::Host,
        "journal",
        Arc::new(notes::call::Search::signature()),
        notes::call::Search {
            query: "rust".into(),
            limit: 2,
        }
        .into_vals(),
    );
    let search = call.view::<notes::call::Search>().unwrap().unwrap();
    assert_eq!((search.query.as_str(), search.limit), ("rust", 2));

    let result = Err(notes::AccessError::Denied);
    assert_eq!(
        notes::call::Read::decode_output(&notes::call::Read::output(result.clone())).unwrap(),
        result
    );
    assert!(notes::call::Search::from_vals(&[]).is_err());
    notes::call::Clear::decode_output(&notes::call::Clear::output(())).unwrap();
}

#[test]
fn generated_views_expose_named_signatures() {
    let signature = notes::call::Read::signature();
    assert_eq!(signature.interface(), notes::INTERFACE);
    assert_eq!(signature.function(), "read");
    assert_eq!(signature.params()[0].0.as_ref(), "name");
    assert_eq!(signature.params()[0].1, wasm_junction::ValType::String);
    assert!(matches!(
        signature.result(),
        Some(wasm_junction::ValType::Result { .. })
    ));
    assert!(!signature.is_async());
    assert!(notes::call::Search::signature().is_async());
}

#[test]
fn mismatched_generated_provider_is_refused_at_load() {
    let builder = App::builder();
    #[cfg(not(feature = "wasmtime"))]
    let builder = builder.engine(support::FakeEngine);
    let app = builder.build().unwrap();
    let component =
        Component::from_bytes(support::component_bytes(MISMATCHED_NOTES_WIT, "plugin")).unwrap();
    let error = support::block_on(app.load("plugin", component).link(notes::provider(Journal)))
        .unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::SignatureMismatch {
            ref interface,
            ref function,
            ref parameter,
            ..
        } if interface == notes::INTERFACE && function == "read" && parameter == "name"
    ));
    assert!(error.to_string().contains("expected name: u32"));
}

#[test]
fn final_result_is_checked_against_the_signature() {
    let app = App::builder()
        .engine(support::FakeEngine)
        .middleware(WrongResult)
        .build()
        .unwrap();
    let component = Component::from_bytes(support::component_bytes(PLUGIN_WIT, "plugin")).unwrap();
    let loaded =
        support::block_on(app.load("plugin", component).link(notes::provider(Journal))).unwrap();

    let error =
        support::block_on(loaded.call(SUMMARIES, "summarize", vec!["draft".into()])).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Trap);
    assert_eq!(
        error.to_string(),
        "example:journal/summaries@0.1.0.summarize: result: expected result<record { title: string, body: option<string> }, enum { missing, denied }>, found u32"
    );
}

#[test]
fn arc_hosts_forward_plain_and_async_methods() {
    let host = Arc::new(Journal);
    let context = CallContext::for_test("summarizer");
    let note = notes::Host::read(&host, &context, "daily".into())
        .unwrap()
        .unwrap();
    assert_eq!(note.title, "daily");
    let found = support::block_on(notes::Host::search(&host, &context, "rust".into(), 3)).unwrap();
    assert_eq!(found[0].title, "rust:3");
}

#[test]
fn provider_calls_and_typed_refusals_cross_the_app() {
    let app = App::builder()
        .engine(support::FakeEngine)
        .middleware(DenySecrets)
        .build()
        .unwrap();
    let component = Component::from_bytes(support::component_bytes(PLUGIN_WIT, "plugin")).unwrap();
    let component = support::block_on(
        app.load("summarizer", component)
            .link(notes::provider(Journal)),
    )
    .unwrap();

    let invoke = |name| {
        support::block_on(component.call(
            SUMMARIES,
            "summarize",
            notes::call::Read { name }.into_vals(),
        ))
    };
    let note = notes::call::Read::decode_output(&invoke("daily".into()).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(
        (note.title.as_str(), note.body.as_deref()),
        ("daily", Some("contents"))
    );
    assert_eq!(
        notes::call::Read::decode_output(&invoke("secret".into()).unwrap()).unwrap(),
        Err(notes::AccessError::Denied)
    );

    let error = invoke("provider-refusal".into()).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.to_string(), "journal is unavailable");
    let error = support::block_on(
        component.call(
            SUMMARIES,
            "search",
            notes::call::Search {
                query: "provider-trap".into(),
                limit: 1,
            }
            .into_vals(),
        ),
    )
    .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Trap);
    assert_eq!(error.to_string(), "journal search failed");

    let error = support::block_on(component.call(SUMMARIES, "unknown", Vec::new())).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(
        error.to_string(),
        "unknown component export `example:journal/summaries@0.1.0.unknown`"
    );
}

#[cfg(target_arch = "wasm32")]
const _: () = {
    struct BrowserHost(std::rc::Rc<()>);

    impl notes::Host for BrowserHost {
        fn read(
            &self,
            _: &CallContext,
            _: String,
        ) -> Result<Result<notes::Note, notes::AccessError>, CallError> {
            Ok(Err(notes::AccessError::Missing))
        }
        async fn search(
            &self,
            _: &CallContext,
            _: String,
            _: u32,
        ) -> Result<Vec<notes::Note>, CallError> {
            std::future::ready(()).await;
            let _ = self.0.clone();
            Ok(Vec::new())
        }
        fn clear(&self, _: &CallContext) -> Result<(), CallError> {
            Ok(())
        }
    }

    fn accepts_non_send_provider() {
        let _ = notes::provider(BrowserHost(std::rc::Rc::new(())));
    }

    let _ = accepts_non_send_provider as fn();
};
