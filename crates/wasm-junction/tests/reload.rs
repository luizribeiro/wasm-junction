//! Component lifecycle tests using an engine-neutral fake engine.

mod support;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use support::{
    CompileState, ConcurrentCompileEngine, FailingEngine, FakeEngine, GatedCompileEngine,
    GenerationEngine, GenerationState, RoutingGenerationEngine, block_on, component_bytes,
    component_bytes_from,
};
use wasm_junction::__engine::{CompiledComponent, Engine, ImportDispatcher, InvocationContext};
use wasm_junction::{
    App, Call, CallContext, CallError, CallErrorKind, Component, Event, InterfaceHandle,
    LifecycleError, LookupError, Middleware, Next, Val, Vals,
};

mod handles {
    wasm_junction::bindgen!({ path: "tests/fixtures/handles/wit" });
}

struct EventLog(Arc<Mutex<Vec<Event>>>);

struct CallLog(Arc<Mutex<Vec<Call>>>);

struct RelinkDuringCallEngine(AtomicUsize);

impl Engine for RelinkDuringCallEngine {
    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> wasm_junction::BoxFuture<'_, Result<Arc<dyn CompiledComponent>, wasm_junction::EngineError>>
    {
        if bytes
            .windows(b"example:writer/article".len())
            .any(|window| window == b"example:writer/article")
        {
            return Box::pin(async { Ok(Arc::new(DoubleWriter) as Arc<dyn CompiledComponent>) });
        }
        let value = if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            "old"
        } else {
            "new"
        };
        Box::pin(async move { Ok(Arc::new(FixedTranslator(value)) as Arc<dyn CompiledComponent>) })
    }
}

struct DoubleWriter;

impl CompiledComponent for DoubleWriter {
    fn call(
        &self,
        imports: Arc<dyn ImportDispatcher>,
        context: InvocationContext,
        component: Arc<str>,
        _interface: Arc<str>,
        _function: Arc<str>,
        args: Vals,
    ) -> wasm_junction::BoxFuture<'_, Result<Vals, CallError>> {
        Box::pin(async move {
            let first = imports
                .call(
                    context.clone(),
                    component.clone(),
                    Arc::from("example:translate/translator@0.1.0"),
                    Arc::from("translate"),
                    args.clone(),
                )
                .await?;
            let second = imports
                .call(
                    context,
                    component,
                    Arc::from("example:translate/translator@0.1.0"),
                    Arc::from("translate"),
                    args,
                )
                .await?;
            Ok(vec![Val::Tuple(vec![first[0].clone(), second[0].clone()])])
        })
    }
}

struct FixedTranslator(&'static str);

impl CompiledComponent for FixedTranslator {
    fn call(
        &self,
        _imports: Arc<dyn ImportDispatcher>,
        _context: InvocationContext,
        _component: Arc<str>,
        _interface: Arc<str>,
        _function: Arc<str>,
        _args: Vals,
    ) -> wasm_junction::BoxFuture<'_, Result<Vals, CallError>> {
        Box::pin(async move { Ok(vec![Val::from(self.0)]) })
    }
}

struct PauseFirstTranslation {
    first: AtomicBool,
    entered: SyncSender<()>,
    release: Mutex<Receiver<()>>,
}

impl Middleware for PauseFirstTranslation {
    async fn call(&self, call: Call, next: Next) -> Result<Vals, CallError> {
        if matches!(&call.caller, wasm_junction::Caller::Component(name) if name.as_ref() == "writer")
            && self.first.swap(false, Ordering::SeqCst)
        {
            self.entered
                .send(())
                .map_err(|_| CallError::trap("relink test stopped waiting for the call"))?;
            self.release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .map_err(|_| CallError::trap("relink test did not release the call"))?;
        }
        next.run(call).await
    }
}

struct ReleaseOnDrop(Option<std::sync::mpsc::Sender<()>>);

impl ReleaseOnDrop {
    fn release(mut self) {
        if let Some(sender) = self.0.take() {
            sender.send(()).unwrap();
        }
    }
}

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}

struct Export<const MARKER: bool>;

impl<const MARKER: bool> InterfaceHandle for Export<MARKER> {
    const INTERFACE: &'static str = if MARKER {
        "example:marker/marker@1.0.0"
    } else {
        TRANSLATOR
    };

    fn from_app(_app: App, _component: Arc<str>) -> Self {
        Self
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

impl Middleware for CallLog {
    async fn call(&self, call: Call, next: Next) -> Result<Vals, CallError> {
        self.0.lock().unwrap().push(call.clone());
        next.run(call).await
    }
}

const TRANSLATOR: &str = "example:translate/translator@1.0.0";
const TRANSLATOR_WIT: &str = r"
    package example:translate@1.0.0;
    interface translator { translate: func(text: string) -> string; }
    world service { export translator; }
";
const TRANSLATOR_V0_WIT: &str = r"
    package example:translate@0.1.7;
    interface translator { translate: func(text: string) -> string; }
    world service { export translator; }
";
const TRANSLATOR_V0_REPLACEMENT_WIT: &str = r"
    package example:translate@0.1.9;
    interface translator { translate: func(text: string) -> string; }
    world service { export translator; }
";
const TRANSLATOR_API_WIT: &str = r"
    package example:translate@0.1.0;
    interface translator { translate: func(text: string) -> string; }
";
const WRITER_WIT: &str = r"
    package example:writer@1.0.0;
    interface article { write: func(text: string) -> string; }
    world writer { import example:translate/translator@0.1.0; export article; }
";
const MARKER_WIT: &str = r"
    package example:marker@1.0.0;
    interface marker { mark: func(); }
    world service { export marker; }
";
const CYCLE_WIT: &str = r"
    package example:cycle@1.0.0;
    interface first-api { ping: func(); }
    world first-component { import second-api; export first-api; }
    interface second-api { ping: func(); }
    world second-component { import first-api; export second-api; }
";

fn component() -> Component {
    Component::from_bytes(component_bytes(TRANSLATOR_WIT, "service")).unwrap()
}

fn writer() -> Component {
    Component::from_bytes(component_bytes_from(
        &[
            ("translator.wit", TRANSLATOR_API_WIT),
            ("writer.wit", WRITER_WIT),
        ],
        "example:writer/writer@1.0.0",
    ))
    .unwrap()
}

struct Translator(wasm_junction::__private::Handle);

impl InterfaceHandle for Translator {
    const INTERFACE: &'static str = "example:translate/translator@0.1.0";

    fn from_app(app: App, component: Arc<str>) -> Self {
        Self(wasm_junction::__private::Handle::new(
            app,
            component,
            Self::INTERFACE,
        ))
    }
}

impl Translator {
    async fn translate(&self, text: &str) -> Result<Vals, CallError> {
        self.0
            .call(Self::INTERFACE, "translate", vec![Val::from(text)])
            .await
    }
}

#[test]
fn a_writer_in_flight_finishes_on_the_old_translator_generation() {
    let state = Arc::new(GenerationState::default());
    let app = App::builder()
        .engine(RoutingGenerationEngine(state.clone()))
        .build()
        .unwrap();
    block_on(app.load(
        "translator",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();
    block_on(app.load("writer", writer())).unwrap();

    let caller = app.clone();
    let in_flight = std::thread::spawn(move || {
        block_on(caller.call(
            "writer",
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("hello")],
        ))
        .unwrap()
    });
    state.wait_until_called();
    block_on(app.reload(
        "translator",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();
    let old = state.generation(0);
    assert!(old.upgrade().is_some());
    state.release();

    assert_eq!(in_flight.join().unwrap(), [Val::from("old")]);
    assert!(old.upgrade().is_none());
    assert_eq!(
        block_on(app.call(
            "writer",
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("hello")],
        ))
        .unwrap(),
        [Val::from("new")]
    );
}

#[test]
fn writer_relinks_between_translator_components() {
    let state = Arc::new(GenerationState::default());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .engine(RoutingGenerationEngine(state.clone()))
        .middleware(CallLog(calls.clone()))
        .build()
        .unwrap();
    let deepl = block_on(app.load(
        "deepl",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();
    let writer = block_on(app.load("writer", writer()).link_component(&deepl)).unwrap();
    let google = block_on(app.load(
        "google",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();
    state.release();

    assert_eq!(
        block_on(writer.call(
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("hello")],
        ))
        .unwrap(),
        [Val::from("old")]
    );
    writer.relink_component(&google).unwrap();
    assert_eq!(
        block_on(writer.call(
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("hello")],
        ))
        .unwrap(),
        [Val::from("new")]
    );
    assert!(calls.lock().unwrap().iter().any(|call| {
        call.caller == wasm_junction::Caller::Component(Arc::from("writer"))
            && call.callee.as_ref() == "google"
    }));
}

#[test]
fn later_import_in_an_in_flight_call_observes_component_relink() {
    let (entered_sender, entered) = std::sync::mpsc::sync_channel(0);
    let (release_sender, release) = std::sync::mpsc::channel();
    let app = App::builder()
        .engine(RelinkDuringCallEngine(AtomicUsize::new(0)))
        .middleware(PauseFirstTranslation {
            first: AtomicBool::new(true),
            entered: entered_sender,
            release: Mutex::new(release),
        })
        .build()
        .unwrap();
    let deepl = block_on(app.load(
        "deepl",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();
    let writer = block_on(app.load("writer", writer()).link_component(&deepl)).unwrap();
    let google = block_on(app.load(
        "google",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();

    let caller = writer.clone();
    let in_flight = std::thread::spawn(move || {
        block_on(caller.call(
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("hello")],
        ))
        .unwrap()
    });
    entered.recv_timeout(Duration::from_secs(10)).unwrap();
    let release = ReleaseOnDrop(Some(release_sender));
    writer.relink_component(&google).unwrap();
    release.release();

    assert_eq!(
        in_flight.join().unwrap(),
        [Val::Tuple(vec![Val::from("old"), Val::from("new")])]
    );
}

#[test]
fn component_link_follows_target_reload() {
    let state = Arc::new(GenerationState::default());
    let app = App::builder()
        .engine(RoutingGenerationEngine(state))
        .build()
        .unwrap();
    let deepl = block_on(app.load(
        "deepl",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();
    let writer = block_on(app.load("writer", writer()).link_component(&deepl)).unwrap();

    block_on(deepl.reload(
        Component::from_bytes(component_bytes(TRANSLATOR_V0_REPLACEMENT_WIT, "service")).unwrap(),
    ))
    .unwrap();
    assert_eq!(
        block_on(writer.call(
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("hello")],
        ))
        .unwrap(),
        [Val::from("new")]
    );
}

#[test]
fn reload_drops_component_links_for_removed_imports() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let deepl = block_on(app.load(
        "deepl",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();
    let writer = block_on(app.load("writer", writer()).link_component(&deepl)).unwrap();

    block_on(writer.reload(Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap()))
        .unwrap();
    block_on(deepl.unload()).unwrap();
}

#[test]
fn component_link_is_a_named_unload_dependent() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let deepl = block_on(app.load(
        "deepl",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();
    let writer = block_on(app.load("writer", writer()).link_component(&deepl)).unwrap();

    let expected = LifecycleError::InUse {
        component: "deepl".to_owned(),
        dependents: vec!["writer".to_owned()],
    };
    let incompatible = Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap();
    assert_eq!(block_on(deepl.reload(incompatible)).unwrap_err(), expected);
    let error = block_on(deepl.unload()).unwrap_err();
    assert_eq!(error, expected);
    block_on(deepl.unload().force()).unwrap();
    let error = block_on(writer.call(
        "example:writer/article@1.0.0",
        "write",
        vec![Val::from("hello")],
    ))
    .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(error.to_string().contains("deepl"));
}

#[test]
fn reload_builder_links_an_import_added_by_the_replacement() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let translator = block_on(app.load(
        "translator",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();
    let service = block_on(app.load(
        "service",
        Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap(),
    ))
    .unwrap();

    block_on(service.reload(writer()).link_component(&translator)).unwrap();
    assert!(service.get::<Export<true>>().is_err());
}

#[test]
fn compatible_reload_updates_linked_implicit_and_host_callers() {
    let state = Arc::new(GenerationState::default());
    let app = App::builder()
        .engine(RoutingGenerationEngine(state))
        .build()
        .unwrap();
    block_on(app.load(
        "translator",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();
    block_on(app.load("linked-writer", writer())).unwrap();
    block_on(app.load("implicit-writer", writer())).unwrap();
    app.link(
        "linked-writer",
        "example:translate/translator@0.1.0",
        "translator",
    )
    .unwrap();
    let handle = app.get::<Translator>("translator").unwrap();

    block_on(app.reload(
        "translator",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_REPLACEMENT_WIT, "service")).unwrap(),
    ))
    .unwrap();

    for writer in ["linked-writer", "implicit-writer"] {
        assert_eq!(
            block_on(app.call(
                writer,
                "example:writer/article@1.0.0",
                "write",
                vec![Val::from("hello")],
            ))
            .unwrap(),
            [Val::from("new")]
        );
    }
    assert_eq!(
        block_on(handle.translate("hello")).unwrap(),
        [Val::from("new")]
    );
}

#[test]
fn reload_refuses_unsatisfied_replacement_imports() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    block_on(app.load(
        "service",
        Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap(),
    ))
    .unwrap();
    assert!(matches!(
        block_on(app.reload("service", writer())).unwrap_err(),
        LifecycleError::MissingImports(_)
    ));
}

#[test]
fn reload_checks_imports_and_preserves_compatible_links() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    block_on(app.load(
        "one",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();
    block_on(app.load("writer", writer())).unwrap();
    app.link("writer", "example:translate/translator@0.1.0", "one")
        .unwrap();
    block_on(app.load(
        "two",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();

    block_on(app.reload("writer", writer())).unwrap();
    assert_eq!(
        block_on(app.call(
            "writer",
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("hello")],
        ))
        .unwrap(),
        [Val::from("translated: hello")]
    );
}

#[test]
fn reload_refuses_to_make_an_existing_import_ambiguous() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    block_on(app.load(
        "translator",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();
    block_on(app.load("writer", writer())).unwrap();
    block_on(app.load(
        "candidate",
        Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap(),
    ))
    .unwrap();

    let error = block_on(app.reload(
        "candidate",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap_err();
    let LifecycleError::WouldMakeAmbiguous { issues } = error else {
        panic!("expected an ambiguity");
    };
    assert_eq!(issues[0].component, "writer");
}

#[test]
fn breaking_reload_names_component_dependents_and_force_is_clear() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    block_on(app.load(
        "translator",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();
    block_on(app.load("linked-writer", writer())).unwrap();
    block_on(app.load("resolved-writer", writer())).unwrap();
    app.link(
        "linked-writer",
        "example:translate/translator@0.1.0",
        "translator",
    )
    .unwrap();

    let replacement = || Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap();
    let error = block_on(app.reload("translator", replacement())).unwrap_err();
    let unload_error = block_on(app.unload("translator")).unwrap_err();
    assert_eq!(error, unload_error);
    assert_eq!(
        error.to_string(),
        "component `translator` is in use; dependents: linked-writer links `example:translate/translator@0.1.0`, resolved-writer imports `example:translate/translator@0.1.0`"
    );
    let LifecycleError::InUse { dependents, .. } = &error else {
        panic!("expected a breaking reload");
    };
    assert!(dependents.iter().any(|item| item.contains("linked-writer")));
    assert!(
        dependents
            .iter()
            .any(|item| item.contains("resolved-writer"))
    );

    block_on(app.reload_force("translator", replacement())).unwrap();
    let error = block_on(app.call(
        "linked-writer",
        "example:writer/article@1.0.0",
        "write",
        vec![Val::from("hello")],
    ))
    .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(error.to_string().contains("translator"));
    assert!(error.to_string().contains("no longer exports"));
}

#[test]
fn derived_typed_handles_share_a_dependency_lease() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let component = Component::from_bytes(component_bytes(
        include_str!("fixtures/handles/wit/package.wit"),
        "plugin",
    ))
    .unwrap();
    block_on(app.load("journal", component)).unwrap();
    let handle = app.get::<handles::summaries::Summaries>("journal").unwrap();
    let with_data = handle.with(42_u32);
    let context = CallContext::for_test("writer");
    let within_call = handle.within(&context);
    drop(handle);

    let replacement = || Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap();
    let error = block_on(app.reload("journal", replacement())).unwrap_err();
    let LifecycleError::InUse { dependents, .. } = error else {
        panic!("expected the handle to prevent a breaking reload");
    };
    assert!(dependents[0].contains("host handle"));
    assert!(matches!(
        block_on(app.unload("journal")).unwrap_err(),
        LifecycleError::InUse { .. }
    ));

    drop(with_data);
    assert!(matches!(
        block_on(app.reload("journal", replacement())),
        Err(LifecycleError::InUse { .. })
    ));

    drop(within_call);
    block_on(app.reload("journal", replacement())).unwrap();
}

#[test]
fn unload_pins_an_in_flight_call_and_rejects_new_calls() {
    let state = Arc::new(GenerationState::default());
    let app = App::builder()
        .engine(GenerationEngine(state.clone()))
        .build()
        .unwrap();
    block_on(app.load("translator", component())).unwrap();

    let caller = app.clone();
    let in_flight = std::thread::spawn(move || {
        block_on(caller.call("translator", TRANSLATOR, "translate", Vec::new())).unwrap()
    });
    state.wait_until_called();
    block_on(app.unload("translator")).unwrap();
    let old = state.generation(0);
    assert!(old.upgrade().is_some());
    state.release();

    assert_eq!(in_flight.join().unwrap(), [Val::from("old")]);
    assert!(old.upgrade().is_none());
    let error = block_on(app.call("translator", TRANSLATOR, "translate", Vec::new())).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(error.to_string().contains("was unloaded"));
}

#[test]
fn loaded_handle_operations_refuse_after_unload_and_name_reuse() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let loaded = block_on(app.load("translator", component())).unwrap();

    block_on(loaded.unload()).unwrap();
    assert_eq!(
        loaded.get::<Export<false>>().err(),
        Some(LookupError::Unloaded)
    );
    assert_eq!(LookupError::Unloaded.to_string(), "component was unloaded");
    assert_eq!(
        block_on(loaded.reload(component())).unwrap_err(),
        LifecycleError::Unloaded
    );
    assert_eq!(
        block_on(loaded.unload()).unwrap_err(),
        LifecycleError::Unloaded
    );
    assert_eq!(
        LifecycleError::Unloaded.to_string(),
        "component was unloaded"
    );
    let call_error = block_on(loaded.call(TRANSLATOR, "translate", Vec::new())).unwrap_err();
    assert_eq!(call_error.kind(), CallErrorKind::Unavailable);

    let replacement = block_on(app.load("translator", component())).unwrap();
    assert_eq!(
        loaded.relink_component(&replacement).unwrap_err(),
        LifecycleError::Unloaded
    );
    assert_eq!(
        loaded.get::<Export<false>>().err(),
        Some(LookupError::Unloaded)
    );
    assert!(replacement.get::<Export<false>>().is_ok());
}

#[test]
fn forced_unload_names_the_provider_for_linked_and_implicit_imports() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    block_on(app.load(
        "translator",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();
    block_on(app.load("linked-writer", writer())).unwrap();
    block_on(app.load("implicit-writer", writer())).unwrap();
    app.link(
        "linked-writer",
        "example:translate/translator@0.1.0",
        "translator",
    )
    .unwrap();

    let error = block_on(app.unload("translator")).unwrap_err();
    assert!(error.to_string().contains("linked-writer"));
    assert!(error.to_string().contains("implicit-writer"));
    block_on(app.unload_force("translator")).unwrap();
    let issues = app.check();
    assert_eq!(issues.len(), 2);
    assert_eq!(issues[0].component, "implicit-writer");
    assert_eq!(
        issues[0].to_string(),
        "component `implicit-writer` has no provider for `example:translate/translator@0.1.0`"
    );
    for writer in ["linked-writer", "implicit-writer"] {
        let error = block_on(app.call(
            writer,
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("hello")],
        ))
        .unwrap_err();
        assert_eq!(error.kind(), CallErrorKind::Unavailable);
        assert!(error.to_string().contains("translator"));
        assert!(error.to_string().contains("was unloaded"));
    }
}

#[test]
fn reload_all_swaps_interdependent_components_or_changes_nothing() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    for name in ["first", "second"] {
        block_on(app.load(
            name,
            Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap(),
        ))
        .unwrap();
    }
    let cyclic = |world| Component::from_bytes(component_bytes(CYCLE_WIT, world)).unwrap();
    block_on(app.reload_all([
        ("first", cyclic("first-component")),
        ("second", cyclic("second-component")),
    ]))
    .unwrap();
    assert!(app.check().is_empty());

    let error = block_on(app.reload_all([
        (
            "missing",
            Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap(),
        ),
        (
            "first",
            Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap(),
        ),
    ]))
    .unwrap_err();
    assert_eq!(
        error,
        LifecycleError::UnknownComponent("missing".to_owned())
    );
    assert_eq!(error.to_string(), "component `missing` is not loaded");
    assert!(app.check().is_empty());
}

#[test]
fn reload_all_rejects_duplicate_targets() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    block_on(app.load("greeter", component())).unwrap();
    let error =
        block_on(app.reload_all([("greeter", component()), ("greeter", component())])).unwrap_err();

    assert_eq!(error, LifecycleError::DuplicateTarget("greeter".to_owned()));
    assert_eq!(
        error.to_string(),
        "component `greeter` appears more than once in reload_all"
    );
}

#[test]
fn reload_all_changes_nothing_when_a_later_compile_fails() {
    struct BatchExport<const MARKER: bool>;

    impl<const MARKER: bool> wasm_junction::InterfaceHandle for BatchExport<MARKER> {
        const INTERFACE: &'static str = if MARKER {
            "example:marker/marker@1.0.0"
        } else {
            TRANSLATOR
        };

        fn from_app(_app: App, _component: Arc<str>) -> Self {
            Self
        }
    }

    let app = App::builder()
        .engine(FailingEngine::after(3))
        .build()
        .unwrap();
    block_on(app.load("first", component())).unwrap();
    block_on(app.load("second", component())).unwrap();

    assert!(matches!(
        block_on(app.reload_all([
            (
                "first",
                Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap(),
            ),
            (
                "second",
                Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap(),
            ),
        ])),
        Err(LifecycleError::Compile(error)) if error.to_string() == "invalid adapter"
    ));
    for name in ["first", "second"] {
        assert!(app.has::<BatchExport<false>>(name));
        assert!(!app.has::<BatchExport<true>>(name));
    }
}

#[test]
fn reload_all_allows_a_consumer_and_provider_to_drop_their_dependency() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    block_on(app.load(
        "translator",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();
    block_on(app.load("writer", writer())).unwrap();
    let marker = || Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap();

    block_on(app.reload_all([("translator", marker()), ("writer", marker())])).unwrap();
    assert!(app.check().is_empty());
}

#[test]
fn middleware_observes_load_reload_and_unload_exports() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .engine(FakeEngine)
        .middleware(EventLog(events.clone()))
        .build()
        .unwrap();
    block_on(app.load("service", component())).unwrap();
    block_on(app.reload(
        "service",
        Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap(),
    ))
    .unwrap();
    block_on(app.unload("service")).unwrap();

    let events = events.lock().unwrap();
    assert!(matches!(
        events.as_slice(),
        [
            Event::Load { component, exports },
            Event::Reload { component: reloaded, old_exports, new_exports },
            Event::Unload { component: unloaded },
        ] if component.as_ref() == "service"
            && reloaded.as_ref() == "service"
            && unloaded.as_ref() == "service"
            && exports[0].as_ref() == TRANSLATOR
            && old_exports[0].as_ref() == TRANSLATOR
            && new_exports[0].as_ref() == "example:marker/marker@1.0.0"
    ));
}

#[test]
fn pending_compilation_does_not_lock_out_old_generation_calls() {
    let state = Arc::new(CompileState::default());
    let app = App::builder()
        .engine(GatedCompileEngine(state.clone()))
        .build()
        .unwrap();
    block_on(app.load("service", component())).unwrap();

    let reloader = app.clone();
    let reload = std::thread::spawn(move || block_on(reloader.reload("service", component())));
    state.wait_until_compiling();
    let caller = app.clone();
    let (sent, received) = std::sync::mpsc::channel();
    let call = std::thread::spawn(move || {
        sent.send(block_on(caller.call(
            "service",
            TRANSLATOR,
            "translate",
            Vec::new(),
        )))
        .unwrap();
    });
    let while_compiling = received.recv_timeout(Duration::from_secs(2));
    state.release();
    reload.join().unwrap().unwrap();
    call.join().unwrap();

    assert_eq!(while_compiling.unwrap().unwrap(), [Val::from("old")]);
}

#[test]
fn concurrent_reloads_leave_one_complete_generation() {
    let app = App::builder()
        .engine(ConcurrentCompileEngine::default())
        .build()
        .unwrap();
    block_on(app.load("service", component())).unwrap();
    let first = app.clone();
    let first = std::thread::spawn(move || block_on(first.reload("service", component())));
    let second = app.clone();
    let second = std::thread::spawn(move || {
        block_on(second.reload(
            "service",
            Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap(),
        ))
    });

    first.join().unwrap().unwrap();
    second.join().unwrap().unwrap();
    let translator = app.has::<Export<false>>("service");
    let marker = app.has::<Export<true>>("service");
    assert_ne!(translator, marker);
}
