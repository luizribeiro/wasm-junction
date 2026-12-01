//! Application loading tests.

mod support;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use support::{
    CONTEXT_TARGET, ContextMarker, CountingEngine, FailingEngine, FakeEngine, MiddlewareMarker,
    NOTES, UnusedHost, block_on, component_bytes, component_bytes_from, context_bindings,
    hosted_bindings, journal_bindings,
};
use wasm_junction::__engine::{
    CompiledComponent, Engine, EngineCall, EngineFacts, EngineTargetCall, ImportDispatcher,
    ImportTarget, InvocationContext, import_dispatcher,
};
use wasm_junction::__private::{Provider, provided};
use wasm_junction::{
    App, Call, CallContext, CallError, CallErrorKind, Caller, Component, Event, InterfaceHandle,
    LifecycleError, Loaded, Middleware, Next, OutputStream, Resource, Response, Val, Vals,
};

const CLOCK: &str = "example:journal/clock@0.1.0";
const SUMMARIES: &str = "example:journal/summaries@0.1.9";
const TRANSLATOR_IMPORT: &str = "example:translate/translator@0.1.0";
const GLOSSARY_IMPORT: &str = "example:translate/glossary@0.1.0";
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
const TRANSLATOR_014_WIT: &str = r"
    package example:translate@0.1.4;
    interface translator { translate: func(text: string) -> string; }
    world service { export translator; }
";
const TRANSLATOR_010_WIT: &str = r"
    package example:translate@0.1.0;
    interface translator { translate: func(text: string) -> string; }
    world service { export translator; }
";
const TRANSLATOR_MISMATCH_WIT: &str = r"
    package example:translate@0.1.5;
    interface translator { translate: func(text: string) -> u32; }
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
const TRANSLATE_APIS_WIT: &str = r"
    package example:translate@0.1.0;
    interface translator { translate: func(text: string) -> string; }
    interface glossary { lookup: func(term: string) -> string; }
";
const DUAL_WRITER_WIT: &str = r"
    package example:writer@1.0.0;
    interface article { write: func(text: string) -> string; }
    world writer {
        import example:translate/translator@0.1.0;
        import example:translate/glossary@0.1.0;
        export article;
    }
";
const DEEPL_WIT: &str = r"
    package example:translate@0.1.7;
    interface translator { translate: func(text: string) -> string; }
    interface glossary { lookup: func(term: string) -> string; }
    world service { export translator; export glossary; }
";
const GOOGLE_WIT: &str = r"
    package example:translate@0.1.9;
    interface translator { translate: func(text: string) -> string; }
    world service { export translator; }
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
const NOTES_RELEASE: &str = "example:journal/notes@0.1.5";
const NOTES_RELEASE_PROVIDER_WIT: &str = r"
    package example:journal@0.1.5;
    interface notes { read: func(name: string) -> string; }
    world provider { export notes; }
";
const CYCLE_WIT: &str = r"
    package example:cycle@1.0.0;
    interface first-api { run: func(); }
    interface second-api { run: func(); }
    world first { import second-api; export first-api; }
    world second { import first-api; export second-api; }
";
const FIRST_API: &str = "example:cycle/first-api@1.0.0";
const SECOND_API: &str = "example:cycle/second-api@1.0.0";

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

fn dual_writer_component() -> Component {
    Component::from_bytes(component_bytes_from(
        &[
            ("translation.wit", TRANSLATE_APIS_WIT),
            ("writer.wit", DUAL_WRITER_WIT),
        ],
        "example:writer/writer@1.0.0",
    ))
    .unwrap()
}

#[derive(Clone)]
struct Summaries(wasm_junction::__private::Handle);

impl InterfaceHandle for Summaries {
    const INTERFACE: &'static str = SUMMARIES;

    fn from_loaded(handle: wasm_junction::__private::Handle) -> Self {
        Self(handle)
    }
}

impl Summaries {
    async fn summarize(&self, note: &str) -> Result<Vals, CallError> {
        self.0
            .call(Self::INTERFACE, "summarize", vec![note.into()])
            .await
    }
}

struct Trace(Arc<Mutex<Vec<Call>>>);

struct EventTrace(Arc<Mutex<Vec<Event>>>);

struct TemporaryCycleHost;

struct OfflineStub;

impl Provider for OfflineStub {
    fn call<'a>(
        &'a self,
        _context: &'a CallContext,
        call: Call,
    ) -> wasm_junction::BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move { Ok(call.respond_with(Some(Val::from("offline")))?) })
    }
}

impl wasm_junction::__private::Provider for TemporaryCycleHost {
    fn call<'a>(
        &'a self,
        _cx: &'a CallContext,
        call: Call,
    ) -> wasm_junction::BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move { Ok(call.respond_with(None)?) })
    }
}

struct PauseLinkedCall {
    first: Arc<AtomicBool>,
    entered: SyncSender<()>,
    release: Mutex<Receiver<()>>,
}

impl Middleware for PauseLinkedCall {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == NOTES && self.first.swap(false, Ordering::SeqCst) {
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
        bytes: Arc<[u8]>,
    ) -> wasm_junction::BoxFuture<'_, Result<Arc<dyn CompiledComponent>, wasm_junction::EngineError>>
    {
        Box::pin(async move {
            Ok(support::signed_component(
                &bytes,
                Arc::new(ImportsWithoutDeclaring) as Arc<dyn CompiledComponent>,
            ))
        })
    }
}

struct ImportsWithoutDeclaring;

impl CompiledComponent for ImportsWithoutDeclaring {
    crate::empty_export_signatures!();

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
                .call_engine(EngineCall::new(
                    context,
                    component,
                    Arc::from("system:settings/config@1.0.0"),
                    Arc::from("read"),
                    Vec::new(),
                    EngineFacts::none(),
                    Arc::new(UnusedEngineTarget),
                ))
                .await
        })
    }
}

struct CallCountingEngine(Arc<AtomicUsize>);

impl Engine for CallCountingEngine {
    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> wasm_junction::BoxFuture<'_, Result<Arc<dyn CompiledComponent>, wasm_junction::EngineError>>
    {
        let calls = Arc::clone(&self.0);
        Box::pin(async move {
            Ok(support::signed_component(
                &bytes,
                Arc::new(CallCounter(calls)) as Arc<dyn CompiledComponent>,
            ))
        })
    }
}

struct CallCounter(Arc<AtomicUsize>);

impl CompiledComponent for CallCounter {
    crate::empty_export_signatures!();

    fn call(
        &self,
        imports: Arc<dyn ImportDispatcher>,
        context: InvocationContext,
        component: Arc<str>,
        interface: Arc<str>,
        _function: Arc<str>,
        args: Vals,
    ) -> wasm_junction::BoxFuture<'_, Result<Vals, CallError>> {
        let calls = Arc::clone(&self.0);
        Box::pin(async move {
            if interface.as_ref() == "example:writer/article@1.0.0" {
                return imports
                    .call(
                        context,
                        component,
                        Arc::from("example:translate/translator@0.1.0"),
                        Arc::from("translate"),
                        args,
                    )
                    .await;
            }
            calls.fetch_add(1, Ordering::Relaxed);
            Err(CallError::trap("unexpected provider engine call"))
        })
    }
}

struct UnusedEngineTarget;

impl ImportTarget for UnusedEngineTarget {
    fn call(
        &self,
        _call: EngineTargetCall,
    ) -> wasm_junction::BoxFuture<'static, Result<Vals, CallError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

impl Middleware for Trace {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        self.0.lock().unwrap().push(call.clone());
        next.run(call).await
    }
}

impl Middleware for EventTrace {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        next.run(call).await
    }

    fn event(&self, event: &Event) {
        self.0.lock().unwrap().push(event.clone());
    }
}

struct AttachInvocationData;

impl Middleware for AttachInvocationData {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        assert_eq!(
            call.extensions()
                .get::<ContextMarker>()
                .map(|marker| marker.0),
            Some(42)
        );
        if call.function() == "attach" {
            call.extensions_mut().insert(MiddlewareMarker(7));
        }
        next.run(call).await
    }
}

struct ContextProvider;

impl context_bindings::target::Host for ContextProvider {
    fn attach(&self, cx: &CallContext) -> Result<(u32, u32), CallError> {
        let marker = cx.extensions().get::<MiddlewareMarker>().unwrap();
        Ok((marker.0, marker.0))
    }

    fn read(&self, _cx: &CallContext) -> Result<(u32, u32), CallError> {
        Ok((0, 0))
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

#[test]
fn load_compiles_and_refuses_missing_imports_or_duplicate_names() {
    let missing = App::builder().__custom_engine(FakeEngine).build().unwrap();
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

    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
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
        .__custom_engine(UndeclaredEngineImport)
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

    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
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
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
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
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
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
fn reload_prunes_stale_component_link_before_merging_a_host_link() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let notes = block_on(app.load(
        "notes",
        wit_component(NOTES_PROVIDER_WIT, "provider", "notes"),
    ))
    .unwrap();
    let loaded = block_on(
        app.load("service", component("service"))
            .link(journal_bindings::clock::provider(UnusedHost))
            .link_component(&notes),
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
fn reload_host_link_replaces_a_retained_component_link() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let notes = block_on(app.load(
        "notes",
        wit_component(NOTES_PROVIDER_WIT, "provider", "notes"),
    ))
    .unwrap();
    let loaded = block_on(
        app.load("service", component("service"))
            .link(journal_bindings::clock::provider(UnusedHost))
            .link_component(&notes),
    )
    .unwrap();

    block_on(
        loaded
            .reload(component("service"))
            .link(journal_bindings::notes::provider(Notebook::new(
                "replacement",
            ))),
    )
    .unwrap();

    assert_eq!(
        block_on(loaded.get::<Summaries>().unwrap().summarize("today")).unwrap(),
        [Val::from("replacement:today:1")]
    );
}

#[test]
fn reload_refuses_link_to_force_unloaded_target() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let notes = block_on(app.load(
        "notes",
        wit_component(NOTES_PROVIDER_WIT, "provider", "notes"),
    ))
    .unwrap();
    let loaded = block_on(
        app.load("service", component("service"))
            .link(journal_bindings::clock::provider(UnusedHost))
            .link_component(&notes),
    )
    .unwrap();

    block_on(notes.unload().force()).unwrap();
    let replacement = block_on(app.load(
        "notes",
        wit_component(NOTES_PROVIDER_WIT, "provider", "replacement"),
    ))
    .unwrap();
    assert_eq!(
        block_on(loaded.reload(component("service"))).unwrap_err(),
        LifecycleError::MissingImports(vec![NOTES.to_owned()])
    );

    loaded.relink_component(&replacement).unwrap();
    block_on(loaded.reload(component("service"))).unwrap();
}

#[test]
fn dangling_link_does_not_block_an_unrelated_reload() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let notes = block_on(app.load(
        "notes",
        wit_component(NOTES_PROVIDER_WIT, "provider", "notes"),
    ))
    .unwrap();
    let _service = block_on(
        app.load("service", component("service"))
            .link(journal_bindings::clock::provider(UnusedHost))
            .link_component(&notes),
    )
    .unwrap();
    let other =
        block_on(app.load("other", wit_component(TRANSLATOR_WIT, "service", "other"))).unwrap();

    block_on(notes.unload().force()).unwrap();
    block_on(other.reload(wit_component(TRANSLATOR_WIT, "service", "replacement"))).unwrap();
}

#[test]
fn reload_keeps_extra_links_for_later_imports() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let loaded = block_on(app.load(
        "service",
        wit_component(TRANSLATOR_WIT, "service", "service"),
    ))
    .unwrap();

    block_on(
        loaded
            .reload(wit_component(TRANSLATOR_WIT, "service", "service"))
            .link(journal_bindings::notes::provider(Notebook::new("kept")))
            .link(journal_bindings::clock::provider(UnusedHost)),
    )
    .unwrap();
    block_on(loaded.reload(component("service"))).unwrap();

    assert_eq!(
        block_on(loaded.get::<Summaries>().unwrap().summarize("today")).unwrap(),
        [Val::from("kept:today:1")]
    );
}

#[test]
fn load_builder_rejects_two_links_for_one_import() {
    let compiles = Arc::new(AtomicUsize::new(0));
    let app = App::builder()
        .__custom_engine(CountingEngine(compiles.clone()))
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
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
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
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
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
fn a_host_link_for_a_compatible_release_conflicts_with_one_already_linked() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let error = block_on(
        app.load("summarizer", component("summarizer"))
            .link(journal_bindings::notes::provider(UnusedHost))
            .link(provided(NOTES_RELEASE, OfflineStub)),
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
fn a_component_link_for_a_compatible_release_conflicts_with_a_host_link() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let notes = block_on(app.load(
        "notes",
        wit_component(NOTES_RELEASE_PROVIDER_WIT, "provider", "notes"),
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
fn relinking_a_compatible_release_replaces_the_linked_one() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let loaded = block_on(
        app.load("service", component("service"))
            .link(journal_bindings::notes::provider(Notebook::new("old")))
            .link(journal_bindings::clock::provider(UnusedHost)),
    )
    .unwrap();

    loaded.relink(provided(NOTES_RELEASE, OfflineStub)).unwrap();

    assert_eq!(
        block_on(loaded.get::<Summaries>().unwrap().summarize("today")).unwrap(),
        [Val::from("offline")]
    );
}

#[test]
fn loaded_component_cannot_link_to_itself() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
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
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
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
fn relink_with_incompatible_version_is_refused() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let writer = block_on(
        app.load("writer", writer_component("writer"))
            .link(provided(TRANSLATOR_IMPORT, OfflineStub)),
    )
    .unwrap();

    writer
        .relink(provided("example:translate/translator@0.1.4", OfflineStub))
        .unwrap();

    let error = writer
        .relink(provided("example:translate/translator@0.2.0", OfflineStub))
        .unwrap_err();
    assert!(matches!(error, LifecycleError::NoMatchingImports { .. }));
}

#[test]
fn component_link_signature_mismatch() {
    let calls = Arc::new(AtomicUsize::new(0));
    let app = App::builder()
        .__custom_engine(CallCountingEngine(Arc::clone(&calls)))
        .build()
        .unwrap();
    let current = block_on(app.load(
        "current",
        wit_component(TRANSLATOR_WIT, "service", "current"),
    ))
    .unwrap();
    let mismatch = block_on(app.load(
        "mismatch",
        wit_component(TRANSLATOR_MISMATCH_WIT, "service", "mismatch"),
    ))
    .unwrap();

    let load_error = block_on(
        app.load("rejected", writer_component("rejected"))
            .link_component(&mismatch),
    )
    .unwrap_err();
    assert!(matches!(
        load_error,
        LifecycleError::SignatureMismatch { ref function, .. } if function == "translate"
    ));

    let writer = block_on(
        app.load("writer", writer_component("writer"))
            .link_component(&current),
    )
    .unwrap();
    let relink_error = writer.relink_component(&mismatch).unwrap_err();
    assert!(matches!(
        relink_error,
        LifecycleError::SignatureMismatch { ref function, .. } if function == "translate"
    ));

    let reload_error = block_on(current.reload(wit_component(
        TRANSLATOR_MISMATCH_WIT,
        "service",
        "replacement",
    )))
    .unwrap_err();
    assert!(matches!(
        reload_error,
        LifecycleError::InUse { ref dependents, .. } if dependents == &["writer"]
    ));

    block_on(
        current
            .reload(wit_component(
                TRANSLATOR_MISMATCH_WIT,
                "service",
                "replacement",
            ))
            .force(),
    )
    .unwrap();
    let call_error = block_on(writer.call(
        "example:writer/article@1.0.0",
        "write",
        vec![Val::from("draft")],
    ))
    .unwrap_err();
    assert_eq!(call_error.kind(), CallErrorKind::Unavailable);
    assert!(call_error.to_string().contains("translate"));
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}

#[test]
fn component_links_distinguish_foreign_apps_and_duplicate_names() {
    let first = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let foreign = block_on(first.load(
        "translator",
        wit_component(TRANSLATOR_WIT, "service", "translator"),
    ))
    .unwrap();
    let second = App::builder().__custom_engine(FakeEngine).build().unwrap();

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
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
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
        .__custom_engine(CountingEngine(compiles.clone()))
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
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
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
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let component = wit_component(RESOURCE_ALIAS_WIT, "plugin", "resource-client");
    block_on(
        app.load("resource-client", component)
            .link(hosted_bindings::host::provider(UnusedHost)),
    )
    .unwrap();
}

#[test]
fn load_refuses_a_local_resource_with_an_imported_resource_name() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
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
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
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
fn relink_component_partial_coverage_and_kind_swaps() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(FakeEngine)
        .middleware(EventTrace(events.clone()))
        .middleware(Trace(calls.clone()))
        .build()
        .unwrap();
    let deepl = block_on(app.load("deepl", wit_component(DEEPL_WIT, "service", "deepl"))).unwrap();
    let writer = block_on(
        app.load("writer", dual_writer_component())
            .link_component(&deepl),
    )
    .unwrap();
    let google =
        block_on(app.load("google", wit_component(GOOGLE_WIT, "service", "google"))).unwrap();

    writer.relink_component(&google).unwrap();
    calls.lock().unwrap().clear();
    assert_eq!(
        block_on(writer.call(
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("draft")],
        ))
        .unwrap(),
        [Val::from("translated: draft")]
    );
    assert_eq!(calls.lock().unwrap().last().unwrap().callee(), "google");
    assert_eq!(
        block_on(deepl.unload()).unwrap_err(),
        LifecycleError::InUse {
            component: "deepl".to_owned(),
            dependents: vec!["writer".to_owned()],
        }
    );
    assert!(matches!(
        events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|event| matches!(event, Event::Relink { .. })),
        Some(Event::Relink {
            component,
            interfaces,
            ..
        })
            if component.as_ref() == "writer"
                && interfaces == &[Arc::from(TRANSLATOR_IMPORT)]
    ));

    writer
        .relink(provided(TRANSLATOR_IMPORT, OfflineStub))
        .unwrap();
    writer
        .relink(provided(GLOSSARY_IMPORT, OfflineStub))
        .unwrap();
    block_on(deepl.unload()).unwrap();
    block_on(writer.call(
        "example:writer/article@1.0.0",
        "write",
        vec![Val::from("draft")],
    ))
    .unwrap();
    assert_eq!(calls.lock().unwrap().last().unwrap().callee(), "host");

    let deepl = block_on(app.load("deepl", wit_component(DEEPL_WIT, "service", "deepl"))).unwrap();
    writer.relink_component(&deepl).unwrap();
    assert!(matches!(
        block_on(deepl.unload()),
        Err(LifecycleError::InUse { dependents, .. }) if dependents == ["writer"]
    ));
}

#[test]
fn relink_component_to_unloaded_or_reused_name_target() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let deepl = block_on(app.load("deepl", wit_component(DEEPL_WIT, "service", "deepl"))).unwrap();
    let writer = block_on(
        app.load("writer", dual_writer_component())
            .link_component(&deepl),
    )
    .unwrap();
    let old_google =
        block_on(app.load("google", wit_component(GOOGLE_WIT, "service", "google"))).unwrap();
    block_on(old_google.unload()).unwrap();
    let _new_google =
        block_on(app.load("google", wit_component(GOOGLE_WIT, "service", "google"))).unwrap();

    assert_eq!(
        writer.relink_component(&old_google).unwrap_err(),
        LifecycleError::Unloaded
    );
    block_on(deepl.unload().force()).unwrap();
    let _new_deepl =
        block_on(app.load("deepl", wit_component(DEEPL_WIT, "service", "deepl"))).unwrap();
    let error = block_on(writer.call(
        "example:writer/article@1.0.0",
        "write",
        vec![Val::from("draft")],
    ))
    .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert_eq!(error.to_string(), "component `deepl` was unloaded");
}

#[test]
fn stale_typed_handle_does_not_bind_or_lease_reused_name() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let load = || {
        app.load("summarizer", component("summarizer"))
            .link(journal_bindings::notes::provider(UnusedHost))
            .link(journal_bindings::clock::provider(UnusedHost))
    };
    let old = block_on(load()).unwrap();
    let stale = old.get::<Summaries>().unwrap();

    block_on(old.unload().force()).unwrap();
    let replacement = block_on(load()).unwrap();
    let error = block_on(stale.summarize("private")).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(error.to_string().contains("was unloaded"));

    block_on(replacement.reload(component("replacement"))).unwrap();
    block_on(replacement.unload()).unwrap();
}

#[test]
fn stale_loaded_component_has_no_import_dispatcher() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let load = || {
        app.load("summarizer", component("summarizer"))
            .link(journal_bindings::notes::provider(UnusedHost))
            .link(journal_bindings::clock::provider(UnusedHost))
    };
    let old = block_on(load()).unwrap();
    assert!(import_dispatcher(&old).is_ok());

    block_on(old.unload().force()).unwrap();
    let _replacement = block_on(load()).unwrap();
    assert_eq!(
        import_dispatcher(&old).err(),
        Some(wasm_junction::LookupError::Unloaded)
    );
}

#[test]
fn component_name_host_is_reserved() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let error = block_on(app.load(
        "host",
        wit_component(TRANSLATOR_WIT, "service", "translator"),
    ))
    .unwrap_err();

    assert_eq!(error, LifecycleError::DuplicateName("host".to_owned()));
}

#[test]
fn relink_semver_compatible_replacement() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(FakeEngine)
        .middleware(EventTrace(events.clone()))
        .middleware(Trace(calls.clone()))
        .build()
        .unwrap();
    let old =
        block_on(app.load("old", wit_component(TRANSLATOR_010_WIT, "service", "old"))).unwrap();
    let writer = block_on(
        app.load("writer", writer_component("writer"))
            .link_component(&old),
    )
    .unwrap();
    let newer = block_on(app.load(
        "newer",
        wit_component(TRANSLATOR_014_WIT, "service", "newer"),
    ))
    .unwrap();

    writer.relink_component(&newer).unwrap();
    block_on(writer.call(
        "example:writer/article@1.0.0",
        "write",
        vec![Val::from("newer")],
    ))
    .unwrap();
    assert_eq!(calls.lock().unwrap().last().unwrap().callee(), "newer");
    writer.relink_component(&old).unwrap();
    block_on(writer.call(
        "example:writer/article@1.0.0",
        "write",
        vec![Val::from("old")],
    ))
    .unwrap();
    assert_eq!(calls.lock().unwrap().last().unwrap().callee(), "old");
    block_on(writer.reload(writer_component("writer"))).unwrap();
    let relinks = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            Event::Relink { interfaces, .. } => Some(interfaces.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        relinks,
        [
            vec![Arc::from("example:translate/translator@0.1.0")],
            vec![Arc::from("example:translate/translator@0.1.0")],
        ]
    );
}

#[test]
fn relinking_closes_a_component_cycle_with_depth_and_caller_tracking() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(FakeEngine)
        .middleware(Trace(calls.clone()))
        .max_call_depth(3)
        .build()
        .unwrap();
    let first = block_on(
        app.load("first", wit_component(CYCLE_WIT, "first", "first"))
            .link(provided(SECOND_API, TemporaryCycleHost)),
    )
    .unwrap();
    let second = block_on(
        app.load("second", wit_component(CYCLE_WIT, "second", "second"))
            .link_component(&first),
    )
    .unwrap();
    first.relink_component(&second).unwrap();

    let error = block_on(first.call(FIRST_API, "run", Vec::new())).unwrap_err();

    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.to_string(), "maximum call depth of 3 exceeded");
    let calls = calls.lock().unwrap();
    assert_eq!(calls[0].caller(), &Caller::Host);
    assert_eq!(calls[1].caller(), &Caller::Component(Arc::from("first")));
    assert_eq!(calls[2].caller(), &Caller::Component(Arc::from("second")));
}

#[test]
fn component_imports_route_through_middleware() {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(FakeEngine)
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
    assert_eq!(calls[1].caller(), &Caller::Component(Arc::from("writer")));
    assert_eq!(calls[1].callee(), "translator");
}

#[test]
fn middleware_data_crosses_a_component_hop_without_leaking() {
    let app = App::builder()
        .__custom_engine(FakeEngine)
        .middleware(AttachInvocationData)
        .build()
        .unwrap();
    let callee = block_on(app.load(
        "callee",
        wit_component(CONTEXT_WIT, "target-component", "callee"),
    ))
    .unwrap();
    let calling = block_on(
        app.load(
            "caller",
            wit_component(CONTEXT_WIT, "caller-component", "caller"),
        )
        .link_component(&callee),
    )
    .unwrap();
    let imports = import_dispatcher(&calling).unwrap();

    let context = InvocationContext::with(ContextMarker(42));
    let attached = block_on(ImportDispatcher::call(
        &*imports,
        context.clone(),
        Arc::from("caller"),
        Arc::from(CONTEXT_TARGET),
        Arc::from("attach"),
        Vec::new(),
    ))
    .unwrap();
    assert_eq!(attached, [Val::Tuple(vec![Val::U32(42), Val::U32(7)])]);

    let sibling = block_on(ImportDispatcher::call(
        &*imports,
        context.clone(),
        Arc::from("caller"),
        Arc::from(CONTEXT_TARGET),
        Arc::from("read"),
        Vec::new(),
    ))
    .unwrap();
    assert_eq!(sibling, [Val::Tuple(vec![Val::U32(42), Val::U32(0)])]);
    assert!(context.extensions().get::<MiddlewareMarker>().is_none());
}

#[test]
fn middleware_data_reaches_provider_context() {
    let app = App::builder()
        .__custom_engine(FakeEngine)
        .middleware(AttachInvocationData)
        .build()
        .unwrap();
    let calling = block_on(
        app.load(
            "caller",
            wit_component(CONTEXT_WIT, "caller-component", "caller"),
        )
        .link(context_bindings::target::provider(ContextProvider)),
    )
    .unwrap();
    let imports = import_dispatcher(&calling).unwrap();

    let values = block_on(ImportDispatcher::call(
        &*imports,
        InvocationContext::with(ContextMarker(42)),
        Arc::from("caller"),
        Arc::from(CONTEXT_TARGET),
        Arc::from("attach"),
        Vec::new(),
    ))
    .unwrap();
    assert_eq!(values, [Val::Tuple(vec![Val::U32(7), Val::U32(7)])]);
}

#[test]
fn export_and_guest_import_calls_share_the_middleware_dispatcher() {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let callers = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(FakeEngine)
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
    assert_eq!(calls[0].caller(), &Caller::Host);
    assert_eq!(calls[0].interface(), "example:journal/summaries@0.1.0");
    assert_eq!(
        calls[1].caller(),
        &Caller::Component(Arc::from("summarizer"))
    );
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
        .__custom_engine(FakeEngine)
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
        .filter(|call| call.interface() == NOTES)
        .map(|call| (call.caller().clone(), Arc::<str>::from(call.callee())))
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
fn cloned_component_links_share_provider_state() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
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
        .__custom_engine(FakeEngine)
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
        Some(Event::Relink {
            component,
            interfaces,
            ..
        })
            if component.as_ref() == "tools" && interfaces == &[Arc::from(NOTES)]
    ));
}

#[test]
fn relink_keeps_the_provider_selected_by_an_in_flight_call() {
    let first = Arc::new(AtomicBool::new(true));
    let (entered_sender, entered) = std::sync::mpsc::sync_channel(0);
    let (release_sender, release) = std::sync::mpsc::channel();
    let app = App::builder()
        .__custom_engine(FakeEngine)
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
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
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
fn type_only_imports_do_not_require_providers() {
    let bytes = component_bytes_from(
        &[("types.wit", TYPES_WIT), ("plugin.wit", TYPES_PLUGIN_WIT)],
        "example:typed/plugin@0.1.0",
    );
    let component = Component::from_bytes(bytes).unwrap();
    assert!(component.imports().is_empty());
    assert_eq!(
        wasm_junction::__engine::component_type_imports(&component),
        ["example:shared/types@0.1.0"]
    );

    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    block_on(app.load("typed", component)).unwrap();
}

#[test]
fn engine_compilation_errors_are_distinct_from_call_traps() {
    let app = App::builder()
        .__custom_engine(FailingEngine::after(0))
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
