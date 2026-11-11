//! Application loading tests.

mod support;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

use support::{
    CONTEXT_TARGET, ContextMarker, CountingEngine, FailingEngine, FakeEngine, MiddlewareMarker,
    NOTES, UnusedHost, block_on, component_bytes, component_bytes_from, context_bindings,
    hosted_bindings, journal_bindings,
};
use wasm_junction::__engine::{
    CompiledComponent, Engine, ImportDispatcher, ImportTarget, InvocationContext,
};
use wasm_junction::{
    App, Call, CallContext, CallError, CallErrorKind, Caller, Candidate, Component, Event,
    InterfaceHandle, IssueKind, LifecycleError, Loaded, LookupError, Middleware, Next,
    OutputStream, Resource, Val, Vals,
};

const CLOCK: &str = "example:journal/clock@0.1.0";
const SUMMARIES: &str = "example:journal/summaries@0.1.9";
const PLUGIN_WIT: &str = include_str!("fixtures/app-journal/wit/package.wit");
const TYPES_WIT: &str = r"
    package example:shared@0.1.0;
    interface types { record note { text: string } }
";
const TYPES_PLUGIN_WIT: &str = r"
    package example:typed@0.1.0;
    interface summaries {
        use example:shared/types@0.1.0.{note};
        summarize: func(note: note) -> string;
    }
    world plugin { export summaries; }
";
const TRANSLATOR_WIT: &str = r"
    package example:translate@0.1.7;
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
    world writer {
        import example:translate/translator@0.1.0;
        export article;
    }
";
const CYCLE_WIT: &str = r"
    package example:cycle@1.0.0;
    interface first-api { ping: func(); }
    world first-component {
        import second-api;
        export first-api;
    }
    interface second-api { ping: func(); }
    world second-component {
        import first-api;
        export second-api;
    }
";
const CONTEXT_WIT: &str = include_str!("fixtures/app-context/wit/package.wit");
const RESOURCE_EXPORT_WIT: &str = r"
    package example:resources@1.0.0;
    interface sessions { resource session; open: func() -> session; }
    interface files { resource file; create: func() -> file; }
    world plugin { export sessions; export files; }
";
const RESOURCE_ALIAS_WIT: &str = include_str!("fixtures/app-hosted/wit/package.wit");
const RESOURCE_COLLISION_WIT: &str = r"
    package example:hosted@1.0.0;
    interface host { resource session; }
    interface client { resource session; round-trip: func(value: session) -> session; }
    world plugin { import host; export client; }
";
const NOTES_PROVIDER_WIT: &str = r"
    package example:journal@0.1.0;
    interface notes { read: func(name: string) -> string; }
    world provider { export notes; }
";

fn component(_name: &str) -> Component {
    Component::from_bytes(component_bytes(PLUGIN_WIT, "plugin")).unwrap()
}

fn wit_component(wit: &str, world: &str, _name: &str) -> Component {
    Component::from_bytes(component_bytes(wit, world)).unwrap()
}

fn writer_component(_name: &str) -> Component {
    Component::from_bytes(component_bytes_from(
        &[
            ("translator.wit", TRANSLATOR_API_WIT),
            ("writer.wit", WRITER_WIT),
        ],
        "example:writer/writer@1.0.0",
    ))
    .unwrap()
}

fn cyclic_component(world: &str, _name: &str) -> Component {
    Component::from_bytes(component_bytes(CYCLE_WIT, world)).unwrap()
}

#[derive(Clone)]
struct Summaries {
    app: App,
    component: Arc<str>,
}

impl InterfaceHandle for Summaries {
    const INTERFACE: &'static str = SUMMARIES;

    fn from_app(app: App, component: Arc<str>) -> Self {
        Self { app, component }
    }
}

impl Summaries {
    async fn summarize(&self, note: &str) -> Result<Vals, CallError> {
        self.app
            .call(&self.component, SUMMARIES, "summarize", vec![note.into()])
            .await
    }
}

struct Trace(Arc<Mutex<Vec<Call>>>);

struct EventTrace(Arc<Mutex<Vec<Event>>>);

struct PauseLinkedCall {
    first: Arc<AtomicBool>,
    entered: SyncSender<()>,
    release: Mutex<Receiver<()>>,
}

impl Middleware for PauseLinkedCall {
    async fn call(&self, call: Call, next: Next) -> Result<Vals, CallError> {
        if call.interface.as_ref() == NOTES && self.first.swap(false, Ordering::SeqCst) {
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

struct UndeclaredEngineImport;

impl Engine for UndeclaredEngineImport {
    fn compile(
        &self,
        _bytes: Arc<[u8]>,
    ) -> wasm_junction::BoxFuture<'_, Result<Arc<dyn CompiledComponent>, wasm_junction::EngineError>>
    {
        Box::pin(async { Ok(Arc::new(ImportsWithoutDeclaring) as Arc<dyn CompiledComponent>) })
    }
}

struct ImportsWithoutDeclaring;

impl CompiledComponent for ImportsWithoutDeclaring {
    fn call(
        &self,
        imports: Arc<dyn ImportDispatcher>,
        context: InvocationContext,
        component: Arc<str>,
        _interface: Arc<str>,
        _function: Arc<str>,
        _args: Vals,
    ) -> wasm_junction::BoxFuture<'_, Result<Vals, CallError>> {
        Box::pin(async move {
            imports
                .call_engine(
                    context,
                    component,
                    Arc::from("system:settings/config@1.0.0"),
                    Arc::from("read"),
                    Vec::new(),
                    Arc::new(UnusedEngineTarget),
                )
                .await
        })
    }
}

struct UnusedEngineTarget;

impl ImportTarget for UnusedEngineTarget {
    fn call(
        &self,
        _context: InvocationContext,
        _args: Vals,
    ) -> wasm_junction::BoxFuture<'static, Result<Vals, CallError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

impl Middleware for Trace {
    async fn call(&self, call: Call, next: Next) -> Result<Vals, CallError> {
        self.0.lock().unwrap().push(call.clone());
        next.run(call).await
    }
}

impl Middleware for EventTrace {
    async fn call(&self, call: Call, next: Next) -> Result<Vals, CallError> {
        next.run(call).await
    }

    fn event(&self, event: &Event) {
        self.0.lock().unwrap().push(event.clone());
    }
}

struct AttachInvocationData;

impl Middleware for AttachInvocationData {
    async fn call(&self, mut call: Call, next: Next) -> Result<Vals, CallError> {
        assert_eq!(
            call.extensions()
                .get::<ContextMarker>()
                .map(|marker| marker.0),
            Some(42)
        );
        if call.function.as_ref() == "attach" {
            call.extensions_mut().insert(MiddlewareMarker(7));
        }
        next.run(call).await
    }
}

struct ContextProvider;

impl context_bindings::target::Host for ContextProvider {
    fn attach(&self, cx: &CallContext) -> Result<u32, CallError> {
        let marker = cx.extensions().get::<MiddlewareMarker>().unwrap();
        Ok(marker.0)
    }
}

#[derive(Clone)]
struct NotesSettings(&'static str);

struct SettingsGate {
    first: AtomicBool,
    barrier: Barrier,
}

struct SettingsProvider {
    seen: Arc<Mutex<Vec<Option<&'static str>>>>,
    gate: Option<Arc<SettingsGate>>,
}

impl journal_bindings::notes::Host for SettingsProvider {
    fn read(&self, cx: &CallContext, _name: String) -> Result<String, CallError> {
        if let Some(gate) = &self.gate
            && gate.first.swap(false, Ordering::SeqCst)
        {
            gate.barrier.wait();
            gate.barrier.wait();
        }
        self.seen
            .lock()
            .unwrap()
            .push(cx.settings::<NotesSettings>().map(|value| value.0));
        Ok("note".to_owned())
    }
}

struct NotesProvider(Arc<Mutex<Vec<Caller>>>);

impl journal_bindings::notes::Host for NotesProvider {
    fn read(&self, cx: &CallContext, name: String) -> Result<String, CallError> {
        self.0.lock().unwrap().push(cx.caller().clone());
        Ok(format!("contents of {name}"))
    }
}

struct Notebook {
    name: &'static str,
    reads: Mutex<usize>,
}

impl Notebook {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            reads: Mutex::new(0),
        }
    }
}

impl journal_bindings::notes::Host for Notebook {
    fn read(&self, _cx: &CallContext, note: String) -> Result<String, CallError> {
        let mut reads = self.reads.lock().unwrap();
        *reads += 1;
        Ok(format!("{}:{note}:{}", self.name, *reads))
    }
}

struct Notes;

impl InterfaceHandle for Notes {
    const INTERFACE: &'static str = NOTES;

    fn from_app(_app: App, _component: Arc<str>) -> Self {
        Self
    }
}

#[test]
fn load_compiles_and_refuses_missing_imports_or_duplicate_names() {
    let missing = App::builder().engine(FakeEngine).build().unwrap();
    let error = block_on(
        missing
            .load("summarizer", component("summarizer"))
            .link(journal_bindings::notes::provider(UnusedHost)),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), format!("missing imports: {CLOCK}"));
    let LifecycleError::MissingImports(missing) = error else {
        panic!("expected missing imports");
    };
    assert_eq!(missing, [CLOCK]);

    let app = App::builder().engine(FakeEngine).build().unwrap();
    let notes = journal_bindings::notes::provider(UnusedHost);
    let clock = journal_bindings::clock::provider(UnusedHost);
    block_on(
        app.load("summarizer", component("summarizer"))
            .link(notes.clone())
            .link(clock.clone()),
    )
    .unwrap();
    let error = block_on(
        app.load("summarizer", component("summarizer"))
            .link(notes)
            .link(clock),
    )
    .unwrap_err();
    assert_eq!(
        error,
        LifecycleError::DuplicateName("summarizer".to_owned())
    );
    assert_eq!(
        error.to_string(),
        "component `summarizer` is already loaded"
    );
}

#[test]
fn undeclared_engine_import_is_unavailable_at_run_time() {
    let app = App::builder()
        .engine(UndeclaredEngineImport)
        .build()
        .unwrap();
    let translator = block_on(app.load(
        "translator",
        wit_component(TRANSLATOR_WIT, "service", "translator"),
    ))
    .unwrap();

    let error = block_on(translator.call(
        "example:translate/translator@0.1.0",
        "translate",
        Vec::new(),
    ))
    .unwrap_err();

    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert_eq!(
        error.to_string(),
        "no provider for `system:settings/config@1.0.0`"
    );
}

#[test]
fn load_builder_links_providers_and_applies_transforms() {
    fn link_clock(load: wasm_junction::Load<'_>) -> wasm_junction::Load<'_> {
        load.link(journal_bindings::clock::provider(UnusedHost))
    }

    let app = App::builder().engine(FakeEngine).build().unwrap();
    let loaded = block_on(
        app.load("summarizer", component("summarizer"))
            .link(journal_bindings::notes::provider(NotesProvider(
                Arc::default(),
            )))
            .link(context_bindings::target::provider(ContextProvider))
            .apply(link_clock),
    )
    .unwrap();

    assert_eq!(loaded.name(), "summarizer");
    let summaries = loaded.get::<Summaries>().unwrap();
    assert_eq!(
        block_on(summaries.summarize("today")).unwrap(),
        [Val::from("contents of today")]
    );
    assert_eq!(
        block_on(loaded.call(SUMMARIES, "summarize", vec![Val::from("tomorrow")])).unwrap(),
        [Val::from("contents of tomorrow")]
    );
    let retained = loaded.clone();
    drop(loaded);
    assert!(retained.get::<Summaries>().is_ok());
}

#[test]
fn loaded_reload_builder_links_new_imports() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let loaded = block_on(app.load(
        "service",
        wit_component(TRANSLATOR_WIT, "service", "translator"),
    ))
    .unwrap();

    block_on(
        loaded
            .reload(component("service"))
            .link(journal_bindings::notes::provider(NotesProvider(
                Arc::default(),
            )))
            .link(journal_bindings::clock::provider(UnusedHost)),
    )
    .unwrap();

    assert_eq!(
        block_on(loaded.get::<Summaries>().unwrap().summarize("today")).unwrap(),
        [Val::from("contents of today")]
    );
}

#[test]
fn reload_drops_provider_links_for_removed_imports() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let loaded = block_on(
        app.load("service", component("service"))
            .link(journal_bindings::notes::provider(Notebook::new("old")))
            .link(journal_bindings::clock::provider(UnusedHost)),
    )
    .unwrap();

    block_on(loaded.reload(wit_component(TRANSLATOR_WIT, "service", "service"))).unwrap();
    block_on(
        loaded
            .reload(component("service"))
            .link(journal_bindings::notes::provider(Notebook::new("new")))
            .link(journal_bindings::clock::provider(UnusedHost)),
    )
    .unwrap();

    assert_eq!(
        block_on(loaded.get::<Summaries>().unwrap().summarize("today")).unwrap(),
        [Val::from("new:today:1")]
    );
}

#[test]
fn load_builder_rejects_two_links_for_one_import() {
    let compiles = Arc::new(AtomicUsize::new(0));
    let app = App::builder()
        .engine(CountingEngine(compiles.clone()))
        .build()
        .unwrap();
    let error = block_on(
        app.load("summarizer", component("summarizer"))
            .link(journal_bindings::notes::provider(UnusedHost))
            .link(journal_bindings::notes::provider(UnusedHost)),
    )
    .unwrap_err();

    assert_eq!(
        error,
        LifecycleError::LinkConflict {
            interface: NOTES.to_owned(),
        }
    );
    assert_eq!(
        error.to_string(),
        format!("more than one link serves import `{NOTES}`")
    );
    assert_eq!(compiles.load(Ordering::Relaxed), 0);
}

#[test]
fn component_link_conflicts_with_a_host_link() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let notes = block_on(app.load(
        "notes",
        wit_component(NOTES_PROVIDER_WIT, "provider", "notes"),
    ))
    .unwrap();
    let error = block_on(
        app.load("tools", component("tools"))
            .link(journal_bindings::clock::provider(UnusedHost))
            .link(journal_bindings::notes::provider(UnusedHost))
            .link_component(&notes),
    )
    .unwrap_err();

    assert_eq!(
        error,
        LifecycleError::LinkConflict {
            interface: NOTES.to_owned(),
        }
    );
}

#[test]
fn two_component_links_for_one_import_conflict() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let first = block_on(app.load(
        "first-notes",
        wit_component(NOTES_PROVIDER_WIT, "provider", "first-notes"),
    ))
    .unwrap();
    let second = block_on(app.load(
        "second-notes",
        wit_component(NOTES_PROVIDER_WIT, "provider", "second-notes"),
    ))
    .unwrap();

    let error = block_on(
        app.load("tools", component("tools"))
            .link(journal_bindings::clock::provider(UnusedHost))
            .link_component(&first)
            .link_component(&second),
    )
    .unwrap_err();
    assert_eq!(
        error,
        LifecycleError::LinkConflict {
            interface: NOTES.to_owned(),
        }
    );
}

#[test]
fn loaded_component_cannot_link_to_itself() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let translator = block_on(app.load(
        "translator",
        wit_component(TRANSLATOR_WIT, "service", "translator"),
    ))
    .unwrap();

    let error = translator.relink_component(&translator).unwrap_err();
    assert_eq!(error, LifecycleError::SelfLink);
    assert_eq!(error.to_string(), "a component cannot link to itself");
}

#[test]
fn relink_component_refuses_a_target_without_matching_exports() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let translator = block_on(app.load(
        "translator",
        wit_component(TRANSLATOR_WIT, "service", "translator"),
    ))
    .unwrap();
    let writer = block_on(app.load("writer", writer_component("writer"))).unwrap();
    let notes = block_on(app.load(
        "notes",
        wit_component(NOTES_PROVIDER_WIT, "provider", "notes"),
    ))
    .unwrap();

    let error = writer.relink_component(&notes).unwrap_err();
    assert_eq!(
        error,
        LifecycleError::NoMatchingImports {
            component: "notes".to_owned(),
        }
    );
    assert!(error.to_string().contains("notes"));
    drop(translator);
}

#[test]
fn component_links_distinguish_foreign_apps_and_duplicate_names() {
    let first = App::builder().engine(FakeEngine).build().unwrap();
    let foreign = block_on(first.load(
        "translator",
        wit_component(TRANSLATOR_WIT, "service", "translator"),
    ))
    .unwrap();
    let second = App::builder().engine(FakeEngine).build().unwrap();

    let debug = format!(
        "{:?}",
        second
            .load("writer", writer_component("writer"))
            .link_component(&foreign)
    );
    assert!(debug.contains("component_link_count: 1"));

    let error = block_on(
        second
            .load("writer", writer_component("writer"))
            .link_component(&foreign),
    )
    .unwrap_err();
    assert_eq!(
        error,
        LifecycleError::ForeignApp {
            component: "translator".to_owned(),
        }
    );
    assert!(error.to_string().contains("different application"));
    let loaded =
        block_on(second.load("x", wit_component(TRANSLATOR_WIT, "service", "translator"))).unwrap();
    assert_eq!(
        block_on(
            second
                .load("x", writer_component("writer"))
                .link_component(&loaded),
        )
        .unwrap_err(),
        LifecycleError::DuplicateName("x".to_owned())
    );
}

#[test]
fn links_conflict_before_a_later_generation_imports_the_interface() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let component = wit_component(TRANSLATOR_WIT, "service", "translator");
    let error = block_on(
        app.load("typed", component)
            .link(journal_bindings::notes::provider(UnusedHost))
            .link(journal_bindings::notes::provider(UnusedHost)),
    )
    .unwrap_err();

    assert_eq!(
        error,
        LifecycleError::LinkConflict {
            interface: NOTES.to_owned(),
        }
    );
}

#[test]
fn unrelated_and_unused_links_preserve_missing_import_diagnostics() {
    let compiles = Arc::new(AtomicUsize::new(0));
    let app = App::builder()
        .engine(CountingEngine(compiles.clone()))
        .build()
        .unwrap();
    let error = block_on(
        app.load("summarizer", component("summarizer"))
            .link(journal_bindings::notes::provider(UnusedHost))
            .link(context_bindings::target::provider(ContextProvider)),
    )
    .unwrap_err();

    assert_eq!(
        error,
        LifecycleError::MissingImports(vec![CLOCK.to_owned()])
    );
    assert_eq!(compiles.load(Ordering::Relaxed), 0);
}

#[test]
fn load_refuses_interfaces_that_export_resources() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let component = wit_component(RESOURCE_EXPORT_WIT, "plugin", "resources");
    let error = block_on(app.load("resources", component)).unwrap_err();
    assert_eq!(
        error,
        LifecycleError::ResourceExports(vec![
            "example:resources/files@1.0.0".to_owned(),
            "example:resources/sessions@1.0.0".to_owned(),
        ])
    );
    assert_eq!(
        error.to_string(),
        "component exports unsupported resources in: example:resources/files@1.0.0, example:resources/sessions@1.0.0"
    );
}

#[test]
fn load_accepts_exports_that_only_reuse_a_host_resource() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let component = wit_component(RESOURCE_ALIAS_WIT, "plugin", "resource-client");
    block_on(
        app.load("resource-client", component)
            .link(hosted_bindings::host::provider(UnusedHost)),
    )
    .unwrap();
}

#[test]
fn load_refuses_a_local_resource_with_an_imported_resource_name() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let component = wit_component(RESOURCE_COLLISION_WIT, "plugin", "resource-client");
    assert_eq!(
        block_on(
            app.load("resource-client", component)
                .link(hosted_bindings::host::provider(UnusedHost)),
        )
        .unwrap_err(),
        LifecycleError::ResourceExports(vec!["example:hosted/client@1.0.0".to_owned()])
    );
}

#[test]
fn loaded_component_exports_satisfy_compatible_imports() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let translator = block_on(app.load(
        "translator",
        wit_component(TRANSLATOR_WIT, "service", "translator"),
    ))
    .unwrap();
    let writer = block_on(
        app.load("writer", writer_component("writer"))
            .link_component(&translator),
    )
    .unwrap();

    let error = block_on(writer.call(
        "example:writer/article@1.0.0",
        "write",
        vec![Val::Resource(Resource::__owned(
            "example:host/files@1.0.0",
            "file",
            0,
        ))],
    ))
    .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(
        error.to_string(),
        "only plain values can cross between components"
    );

    let error = block_on(writer.call(
        "example:writer/article@1.0.0",
        "write",
        vec![OutputStream::from_bytes(b"stream").into()],
    ))
    .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(
        error.to_string(),
        "only plain values can cross between components"
    );
}

#[test]
fn component_imports_route_through_middleware() {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .engine(FakeEngine)
        .middleware(Trace(trace.clone()))
        .build()
        .unwrap();
    let translator = block_on(app.load(
        "translator",
        wit_component(TRANSLATOR_WIT, "service", "translator"),
    ))
    .unwrap();
    let writer = block_on(
        app.load("writer", writer_component("writer"))
            .link_component(&translator),
    )
    .unwrap();

    let result = block_on(writer.call(
        "example:writer/article@1.0.0",
        "write",
        vec!["hello".into()],
    ))
    .unwrap();
    assert_eq!(result, [wasm_junction::Val::from("translated: hello")]);
    let calls = trace.lock().unwrap();
    assert_eq!(calls[1].caller, Caller::Component(Arc::from("writer")));
    assert_eq!(calls[1].callee.as_ref(), "translator");
}

#[test]
fn middleware_data_crosses_a_component_hop_without_leaking() {
    let app = App::builder()
        .engine(FakeEngine)
        .middleware(AttachInvocationData)
        .build()
        .unwrap();
    let callee = block_on(app.load(
        "callee",
        wit_component(CONTEXT_WIT, "target-component", "callee"),
    ))
    .unwrap();
    block_on(
        app.load(
            "caller",
            wit_component(CONTEXT_WIT, "caller-component", "caller"),
        )
        .link_component(&callee),
    )
    .unwrap();

    let context = InvocationContext::with(ContextMarker(42));
    let attached = block_on(ImportDispatcher::call(
        &app,
        context.clone(),
        Arc::from("caller"),
        Arc::from(CONTEXT_TARGET),
        Arc::from("attach"),
        Vec::new(),
    ))
    .unwrap();
    assert_eq!(attached, [Val::U32(42), Val::U32(7)]);

    let sibling = block_on(ImportDispatcher::call(
        &app,
        context.clone(),
        Arc::from("caller"),
        Arc::from(CONTEXT_TARGET),
        Arc::from("read"),
        Vec::new(),
    ))
    .unwrap();
    assert_eq!(sibling, [Val::U32(42), Val::U32(0)]);
    assert!(context.extensions().get::<MiddlewareMarker>().is_none());
}

#[test]
fn middleware_data_reaches_provider_context() {
    let app = App::builder()
        .engine(FakeEngine)
        .middleware(AttachInvocationData)
        .build()
        .unwrap();
    block_on(
        app.load(
            "caller",
            wit_component(CONTEXT_WIT, "caller-component", "caller"),
        )
        .link(context_bindings::target::provider(ContextProvider)),
    )
    .unwrap();

    let values = block_on(ImportDispatcher::call(
        &app,
        InvocationContext::with(ContextMarker(42)),
        Arc::from("caller"),
        Arc::from(CONTEXT_TARGET),
        Arc::from("attach"),
        Vec::new(),
    ))
    .unwrap();
    assert_eq!(values, [Val::U32(7)]);
}

#[test]
fn component_settings_are_type_indexed_per_name_and_replace_live() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let gate = Arc::new(SettingsGate {
        first: AtomicBool::new(true),
        barrier: Barrier::new(2),
    });
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let notes = journal_bindings::notes::provider(SettingsProvider {
        seen: seen.clone(),
        gate: Some(gate.clone()),
    });
    let clock = journal_bindings::clock::provider(UnusedHost);
    app.configure("alpha", NotesSettings("research"));
    let alpha = block_on(
        app.load("alpha", component("alpha"))
            .link(notes.clone())
            .link(clock.clone()),
    )
    .unwrap();
    let beta = block_on(app.load("beta", component("beta")).link(notes).link(clock)).unwrap();

    let summaries = alpha.get::<Summaries>().unwrap();
    let in_flight = std::thread::spawn(move || block_on(summaries.summarize("daily")).unwrap());
    gate.barrier.wait();
    app.configure("alpha", NotesSettings("drafts"));
    gate.barrier.wait();
    in_flight.join().unwrap();

    block_on(alpha.get::<Summaries>().unwrap().summarize("daily")).unwrap();
    block_on(beta.get::<Summaries>().unwrap().summarize("daily")).unwrap();
    app.configure("beta", NotesSettings("archive"));
    block_on(beta.get::<Summaries>().unwrap().summarize("daily")).unwrap();

    assert_eq!(
        *seen.lock().unwrap(),
        [Some("research"), Some("drafts"), None, Some("archive")]
    );
}

#[test]
fn explicit_link_selects_one_component_provider() {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .engine(FakeEngine)
        .middleware(Trace(trace.clone()))
        .build()
        .unwrap();
    block_on(app.load("deepl", wit_component(TRANSLATOR_WIT, "service", "deepl"))).unwrap();
    block_on(app.load("writer", writer_component("writer"))).unwrap();
    app.link("writer", "example:translate/translator@0.1.0", "deepl")
        .unwrap();
    block_on(app.load("google", wit_component(TRANSLATOR_WIT, "service", "google"))).unwrap();
    assert!(app.check().is_empty());
    block_on(app.call(
        "writer",
        "example:writer/article@1.0.0",
        "write",
        vec!["hello".into()],
    ))
    .unwrap();
    assert_eq!(trace.lock().unwrap()[1].callee.as_ref(), "deepl");
}

#[test]
fn load_refuses_to_make_an_existing_import_ambiguous() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    block_on(app.load("deepl", wit_component(TRANSLATOR_WIT, "service", "deepl"))).unwrap();
    block_on(app.load("writer", writer_component("writer"))).unwrap();

    let error = block_on(app.load("google", wit_component(TRANSLATOR_WIT, "service", "google")))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "operation would make imports ambiguous: component `writer` import `example:translate/translator@0.1.0` is ambiguous: `deepl`, `google`"
    );
    let LifecycleError::WouldMakeAmbiguous { issues } = error else {
        panic!("expected ambiguous load refusal");
    };
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].component, "writer");
    assert_eq!(issues[0].interface, "example:translate/translator@0.1.0");
    assert_eq!(
        issues[0].to_string(),
        "component `writer` import `example:translate/translator@0.1.0` is ambiguous: `deepl`, `google`"
    );
}

#[test]
fn cyclic_components_load_in_any_order_and_stop_at_the_depth_limit() {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .engine(FakeEngine)
        .middleware(Trace(trace.clone()))
        .max_call_depth(3)
        .build()
        .unwrap();
    let first = cyclic_component("first-component", "first");
    let second = cyclic_component("second-component", "second");
    block_on(app.load_all([("second", second), ("first", first)])).unwrap();
    assert!(app.check().is_empty());
    let error = block_on(app.call("first", "example:cycle/first-api@1.0.0", "ping", Vec::new()))
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.to_string(), "maximum call depth of 3 exceeded");
    let calls = trace.lock().unwrap();
    assert_eq!(calls.len(), 4);
    assert_eq!(
        calls
            .iter()
            .filter(|call| matches!(call.caller, Caller::Component(_)))
            .count(),
        3
    );
}

#[test]
fn load_all_inserts_nothing_when_validation_fails() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let translator = wit_component(TRANSLATOR_WIT, "service", "translator");
    assert!(
        block_on(app.load_all([("translator", translator), ("writer", component("writer")),]))
            .is_err()
    );
    let error = block_on(app.call(
        "translator",
        "example:translate/translator@0.1.7",
        "translate",
        vec!["hello".into()],
    ))
    .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
}

#[test]
fn load_all_refuses_batch_providers_that_ambiguate_an_existing_import() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    block_on(app.load("deepl", wit_component(TRANSLATOR_WIT, "service", "deepl"))).unwrap();
    block_on(app.load("writer", writer_component("writer"))).unwrap();

    let google = wit_component(TRANSLATOR_WIT, "service", "google");
    let local = wit_component(TRANSLATOR_WIT, "service", "local");
    let error = block_on(app.load_all([("google", google), ("local", local)])).unwrap_err();
    let LifecycleError::WouldMakeAmbiguous { issues } = error else {
        panic!("expected ambiguous load refusal");
    };
    let IssueKind::Ambiguous { candidates } = &issues[0].kind else {
        panic!("expected candidate list");
    };
    assert_eq!(issues[0].component, "writer");
    assert_eq!(
        candidates,
        &[
            Candidate::Component("deepl".into()),
            Candidate::Component("google".into()),
            Candidate::Component("local".into()),
        ]
    );
}

#[test]
fn load_all_refuses_batch_providers_that_ambiguate_a_batch_import() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let deepl = wit_component(TRANSLATOR_WIT, "service", "deepl");
    let google = wit_component(TRANSLATOR_WIT, "service", "google");

    let error = block_on(app.load_all([
        ("deepl", deepl),
        ("google", google),
        ("writer", writer_component("writer")),
    ]))
    .unwrap_err();
    let LifecycleError::WouldMakeAmbiguous { issues } = error else {
        panic!("expected ambiguous load refusal");
    };
    let IssueKind::Ambiguous { candidates } = &issues[0].kind else {
        panic!("expected candidate list");
    };
    assert_eq!(issues[0].component, "writer");
    assert_eq!(candidates.len(), 2);
}

#[test]
fn load_all_refuses_repeated_and_already_loaded_names() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let first = wit_component(TRANSLATOR_WIT, "service", "translator");
    let repeated = wit_component(TRANSLATOR_WIT, "service", "translator");
    assert!(matches!(
        block_on(app.load_all([("translator", first), ("translator", repeated)])),
        Err(LifecycleError::DuplicateName(name)) if name == "translator"
    ));

    block_on(app.load("loaded", wit_component(TRANSLATOR_WIT, "service", "loaded"))).unwrap();
    let duplicate = wit_component(TRANSLATOR_WIT, "service", "loaded");
    assert!(matches!(
        block_on(app.load_all([("loaded", duplicate)])),
        Err(LifecycleError::DuplicateName(name)) if name == "loaded"
    ));
}

#[test]
fn load_all_inserts_nothing_when_a_later_compile_fails() {
    let app = App::builder()
        .engine(FailingEngine::after(1))
        .build()
        .unwrap();
    let first = wit_component(TRANSLATOR_WIT, "service", "first");
    let second = wit_component(TRANSLATOR_WIT, "service", "second");

    let error = block_on(app.load_all([("first", first), ("second", second)])).unwrap_err();
    assert_eq!(
        error.to_string(),
        "component compilation failed: invalid adapter"
    );
    assert_eq!(
        std::error::Error::source(&error).map(ToString::to_string),
        Some("invalid adapter".to_owned())
    );
    for name in ["first", "second"] {
        let error = block_on(app.call(
            name,
            "example:translate/translator@0.1.7",
            "translate",
            vec!["hello".into()],
        ))
        .unwrap_err();
        assert_eq!(error.kind(), CallErrorKind::Unavailable);
    }
}

#[test]
fn typed_handle_queries_report_names_and_export_mismatches() {
    let app = App::builder()
        .engine(FakeEngine)
        .provide(journal_bindings::notes::provider(UnusedHost))
        .provide(journal_bindings::clock::provider(UnusedHost))
        .build()
        .unwrap();
    block_on(app.load("work", component("work"))).unwrap();
    block_on(app.load("home", component("home"))).unwrap();

    assert!(app.has::<Summaries>("work"));
    assert!(!app.has::<Notes>("work"));
    assert_eq!(
        app.all::<Summaries>()
            .into_iter()
            .map(|(component, _)| component.name().to_owned())
            .collect::<Vec<_>>(),
        ["home", "work"]
    );
    let Err(error) = app.get::<Summaries>("missing") else {
        panic!("expected an unknown component error");
    };
    assert_eq!(error, LookupError::UnknownComponent("missing".to_owned()));
    assert_eq!(error.to_string(), "component `missing` is not loaded");

    let error = app.link("missing", SUMMARIES, "work").unwrap_err();
    assert_eq!(error, LookupError::UnknownComponent("missing".to_owned()));
    assert_eq!(error.to_string(), "component `missing` is not loaded");

    let error = app.link("home", NOTES, "work").unwrap_err();
    assert_eq!(
        error,
        LookupError::MissingExport {
            component: "work".to_owned(),
            interface: NOTES.to_owned(),
        }
    );
    assert_eq!(
        error.to_string(),
        format!("component `work` does not export `{NOTES}`")
    );
}

#[test]
fn export_and_guest_import_calls_share_the_middleware_dispatcher() {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let callers = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .engine(FakeEngine)
        .middleware(Trace(trace.clone()))
        .build()
        .unwrap();
    let loaded = block_on(
        app.load("summarizer", component("summarizer"))
            .link(journal_bindings::notes::provider(NotesProvider(
                callers.clone(),
            )))
            .link(journal_bindings::clock::provider(UnusedHost)),
    )
    .unwrap();

    let summaries = loaded.get::<Summaries>().unwrap();
    assert_eq!(
        block_on(summaries.summarize("daily")).unwrap(),
        [wasm_junction::Val::from("contents of daily")]
    );
    let calls = trace.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].caller, Caller::Host);
    assert_eq!(
        calls[0].interface.as_ref(),
        "example:journal/summaries@0.1.0"
    );
    assert_eq!(calls[1].caller, Caller::Component(Arc::from("summarizer")));
    assert_eq!(
        *callers.lock().unwrap(),
        [Caller::Component(Arc::from("summarizer"))]
    );
}

fn linked_tools() -> (
    Loaded,
    Component,
    Summaries,
    Summaries,
    Arc<Mutex<Vec<Call>>>,
) {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .engine(FakeEngine)
        .middleware(Trace(trace.clone()))
        .build()
        .unwrap();
    let tools = component("tools");
    let clock = journal_bindings::clock::provider(UnusedHost);
    let work_tools = block_on(
        app.load("work-tools", tools.clone())
            .link(journal_bindings::notes::provider(Notebook::new("work")))
            .link(clock.clone()),
    )
    .unwrap();
    let home_tools = block_on(
        app.load("home-tools", tools.clone())
            .link(journal_bindings::notes::provider(Notebook::new("home")))
            .link(clock),
    )
    .unwrap();

    let work = work_tools.get::<Summaries>().unwrap();
    let home = home_tools.get::<Summaries>().unwrap();
    (work_tools, tools, work, home, trace)
}

#[test]
fn component_links_isolate_providers() {
    let (_app, _tools, work, home, _trace) = linked_tools();

    assert_eq!(
        block_on(work.summarize("today")).unwrap(),
        [Val::from("work:today:1")]
    );
    assert_eq!(
        block_on(home.summarize("today")).unwrap(),
        [Val::from("home:today:1")]
    );
}

#[test]
fn component_links_survive_reload() {
    let (loaded, tools, work, _home, _trace) = linked_tools();

    assert_eq!(
        block_on(work.summarize("today")).unwrap(),
        [Val::from("work:today:1")]
    );
    block_on(loaded.reload(tools)).unwrap();
    assert_eq!(
        block_on(work.summarize("tomorrow")).unwrap(),
        [Val::from("work:tomorrow:2")]
    );
}

#[test]
fn component_link_calls_run_middleware() {
    let (_app, _tools, work, home, trace) = linked_tools();

    block_on(work.summarize("today")).unwrap();
    block_on(home.summarize("today")).unwrap();

    let linked_calls = trace
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.interface.as_ref() == NOTES)
        .map(|call| (call.caller.clone(), call.callee.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        linked_calls,
        [
            (
                Caller::Component(Arc::from("work-tools")),
                Arc::from("host")
            ),
            (
                Caller::Component(Arc::from("home-tools")),
                Arc::from("host")
            ),
        ]
    );
}

#[test]
fn component_link_precedes_an_app_wide_provider() {
    let app = App::builder()
        .engine(FakeEngine)
        .provide(journal_bindings::notes::provider(Notebook::new("app")))
        .provide(journal_bindings::clock::provider(UnusedHost))
        .build()
        .unwrap();
    block_on(
        app.load("tools", component("tools"))
            .link(journal_bindings::notes::provider(Notebook::new("linked"))),
    )
    .unwrap();

    let tools = app.get::<Summaries>("tools").unwrap();
    assert_eq!(
        block_on(tools.summarize("today")).unwrap(),
        [Val::from("linked:today:1")]
    );
}

#[test]
fn component_link_precedes_an_implicit_guest_provider() {
    let app = App::builder()
        .engine(FakeEngine)
        .provide(journal_bindings::clock::provider(UnusedHost))
        .build()
        .unwrap();
    let guest = wit_component(NOTES_PROVIDER_WIT, "provider", "guest-notes");
    block_on(app.load("guest-notes", guest)).unwrap();
    block_on(
        app.load("tools", component("tools"))
            .link(journal_bindings::notes::provider(Notebook::new("linked"))),
    )
    .unwrap();

    let tools = app.get::<Summaries>("tools").unwrap();
    assert_eq!(
        block_on(tools.summarize("today")).unwrap(),
        [Val::from("linked:today:1")]
    );
}

#[test]
fn cloned_component_links_share_provider_state() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let tools = component("tools");
    let notes = journal_bindings::notes::provider(Notebook::new("shared"));
    let clock = journal_bindings::clock::provider(UnusedHost);
    let work_tools = block_on(
        app.load("work-tools", tools.clone())
            .link(notes.clone())
            .link(clock.clone()),
    )
    .unwrap();
    let home_tools = block_on(app.load("home-tools", tools).link(notes).link(clock)).unwrap();

    let work = work_tools.get::<Summaries>().unwrap();
    let home = home_tools.get::<Summaries>().unwrap();
    assert_eq!(
        block_on(work.summarize("today")).unwrap(),
        [Val::from("shared:today:1")]
    );
    assert_eq!(
        block_on(home.summarize("today")).unwrap(),
        [Val::from("shared:today:2")]
    );
}

#[test]
fn loaded_relink_switches_the_next_call() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .engine(FakeEngine)
        .middleware(EventTrace(events.clone()))
        .build()
        .unwrap();
    let loaded = block_on(
        app.load("tools", component("tools"))
            .link(journal_bindings::notes::provider(Notebook::new("work")))
            .link(journal_bindings::clock::provider(UnusedHost)),
    )
    .unwrap();
    let tools = loaded.get::<Summaries>().unwrap();

    assert_eq!(
        block_on(tools.summarize("today")).unwrap(),
        [Val::from("work:today:1")]
    );
    loaded
        .relink(journal_bindings::notes::provider(Notebook::new("home")))
        .unwrap();
    assert_eq!(
        block_on(tools.summarize("today")).unwrap(),
        [Val::from("home:today:1")]
    );
    assert!(matches!(
        events.lock().unwrap().iter().find(|event| matches!(event, Event::Relink { .. })),
        Some(Event::Relink { component, interfaces })
            if component.as_ref() == "tools" && interfaces == &[Arc::from(NOTES)]
    ));
}

#[test]
fn relink_keeps_the_provider_selected_by_an_in_flight_call() {
    let first = Arc::new(AtomicBool::new(true));
    let (entered_sender, entered) = std::sync::mpsc::sync_channel(0);
    let (release_sender, release) = std::sync::mpsc::channel();
    let app = App::builder()
        .engine(FakeEngine)
        .middleware(PauseLinkedCall {
            first,
            entered: entered_sender,
            release: Mutex::new(release),
        })
        .build()
        .unwrap();
    let loaded = block_on(
        app.load("tools", component("tools"))
            .link(journal_bindings::notes::provider(Notebook::new("old")))
            .link(journal_bindings::clock::provider(UnusedHost)),
    )
    .unwrap();
    let tools = loaded.get::<Summaries>().unwrap();
    let in_flight = std::thread::spawn(move || block_on(tools.summarize("today")).unwrap());
    entered.recv_timeout(Duration::from_secs(10)).unwrap();
    let release = ReleaseOnDrop(Some(release_sender));

    loaded
        .relink(journal_bindings::notes::provider(Notebook::new("new")))
        .unwrap();
    release.release();

    assert_eq!(in_flight.join().unwrap(), [Val::from("old:today:1")]);
    assert_eq!(
        block_on(loaded.get::<Summaries>().unwrap().summarize("today")).unwrap(),
        [Val::from("new:today:1")]
    );
}

#[test]
fn raw_calls_accept_function_names_built_at_runtime() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let loaded = block_on(
        app.load("summarizer", component("summarizer"))
            .link(journal_bindings::notes::provider(NotesProvider(
                Arc::default(),
            )))
            .link(journal_bindings::clock::provider(UnusedHost)),
    )
    .unwrap();

    let function = String::from("summarize");
    assert_eq!(
        block_on(loaded.call(SUMMARIES, function, vec!["daily".into()])).unwrap(),
        [wasm_junction::Val::from("contents of daily")]
    );
}

#[test]
fn calls_report_unavailable_components() {
    let app = App::builder().engine(FakeEngine).build().unwrap();
    let error = block_on(app.call("missing", SUMMARIES, "summarize", Vec::new())).unwrap_err();

    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert_eq!(error.to_string(), "component `missing` is not loaded");
}

#[test]
fn type_only_imports_do_not_require_providers() {
    let bytes = component_bytes_from(
        &[("types.wit", TYPES_WIT), ("plugin.wit", TYPES_PLUGIN_WIT)],
        "example:typed/plugin@0.1.0",
    );
    let component = Component::from_bytes(bytes).unwrap();
    assert!(component.imports().is_empty());
    assert_eq!(component.type_imports(), ["example:shared/types@0.1.0"]);

    let app = App::builder().engine(FakeEngine).build().unwrap();
    block_on(app.load("typed", component)).unwrap();
}

#[test]
fn engine_compilation_errors_are_distinct_from_call_traps() {
    let app = App::builder()
        .engine(FailingEngine::after(0))
        .build()
        .unwrap();

    let error = block_on(
        app.load("broken", component("broken"))
            .link(journal_bindings::notes::provider(UnusedHost))
            .link(journal_bindings::clock::provider(UnusedHost)),
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "component compilation failed: invalid adapter"
    );
    assert_eq!(
        std::error::Error::source(&error).map(ToString::to_string),
        Some("invalid adapter".to_owned())
    );
    assert!(matches!(error, LifecycleError::Compile(_)));
}
