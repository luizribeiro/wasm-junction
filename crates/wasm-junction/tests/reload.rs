//! Component lifecycle tests using an engine-neutral fake engine.

mod support;

use std::future::{Future, IntoFuture};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Barrier, Mutex, Weak};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use support::{
    CompileState, ConcurrentCompileEngine, DroppableCompileEngine, FailingEngine, FakeEngine,
    GatedCompileEngine, GenerationEngine, GenerationState, IndexedGatedCompileEngine,
    RoutingGenerationEngine, block_on, component_bytes, component_bytes_from, signed_component,
};
use wasm_junction::__engine::{CompiledComponent, Engine, ImportDispatcher, InvocationContext};
use wasm_junction::__private::{Provider, provided};
use wasm_junction::{
    App, Call, CallContext, CallError, CallErrorKind, Component, Event, InterfaceHandle,
    InvocationOutcome, LifecycleError, LinkTarget, LookupError, Middleware, Next, Response, Val,
    Vals,
};

mod handles {
    wasm_junction::bindgen!({ path: "tests/fixtures/handles/wit" });
}

struct EventLog(Arc<Mutex<Vec<Event>>>);

struct CallLog(Arc<Mutex<Vec<Call>>>);

#[derive(Clone)]
struct LifecycleEventGate(Arc<LifecycleEventGateState>);

struct LifecycleEventGateState {
    kind: LifecycleEventKind,
    first: AtomicBool,
    app: Mutex<Option<App>>,
    events: Mutex<Vec<Event>>,
    entered: SyncSender<()>,
    release: Mutex<Receiver<()>>,
}

struct ReentrantLifecycle {
    actions: Arc<Mutex<Option<LifecycleActions>>>,
    events: Arc<Mutex<Vec<Event>>>,
}

struct LifecycleActions {
    app: App,
    writer: wasm_junction::Loaded,
    google: wasm_junction::Loaded,
    service: wasm_junction::Loaded,
    unloading: wasm_junction::Loaded,
}

struct PanicFirstReload(Arc<AtomicBool>);

#[derive(Clone, Copy)]
enum LifecycleEventKind {
    Reload,
    Relink,
    Unload,
}

struct RelinkDuringCallEngine(AtomicUsize);

struct EmptySignatureEngine;

impl Engine for EmptySignatureEngine {
    fn compile(
        &self,
        _bytes: Arc<[u8]>,
    ) -> wasm_junction::BoxFuture<'_, Result<Arc<dyn CompiledComponent>, wasm_junction::EngineError>>
    {
        Box::pin(async { Ok(Arc::new(EmptySignatures) as Arc<dyn CompiledComponent>) })
    }
}

struct EmptySignatures;

struct CallbackProvider(App);

struct PanicProvider;

struct FixedProvider(&'static str);

struct CallbackGenerationEngine {
    compiled: AtomicUsize,
    state: Arc<CallbackGenerationState>,
}

#[derive(Default)]
struct CallbackGenerationState {
    app: Mutex<Option<App>>,
    drops: AtomicUsize,
}

struct CallbackGeneration(Arc<CallbackGenerationState>);

impl CompiledComponent for EmptySignatures {
    crate::empty_export_signatures!();

    fn call(
        &self,
        _imports: Arc<dyn ImportDispatcher>,
        _context: InvocationContext,
        _component: Arc<str>,
        _interface: Arc<str>,
        _function: Arc<str>,
        _args: Vals,
    ) -> wasm_junction::BoxFuture<'_, Result<Vals, CallError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

impl Provider for CallbackProvider {
    fn call<'a>(
        &'a self,
        _cx: &'a CallContext,
        call: Call,
    ) -> wasm_junction::BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move { Ok(call.respond_with(Some(Val::from("old")))?) })
    }
}

impl Drop for CallbackProvider {
    fn drop(&mut self) {
        drop(self.0.all::<Export<false>>());
    }
}

impl Provider for PanicProvider {
    fn call<'a>(
        &'a self,
        _cx: &'a CallContext,
        call: Call,
    ) -> wasm_junction::BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move { Ok(call.respond_with(Some(Val::from("old")))?) })
    }
}

impl Drop for PanicProvider {
    fn drop(&mut self) {
        panic!("old provider drop panicked");
    }
}

impl Provider for FixedProvider {
    fn call<'a>(
        &'a self,
        _cx: &'a CallContext,
        call: Call,
    ) -> wasm_junction::BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move { Ok(call.respond_with(Some(Val::from(self.0)))?) })
    }
}

impl Engine for CallbackGenerationEngine {
    fn compile(
        &self,
        _bytes: Arc<[u8]>,
    ) -> wasm_junction::BoxFuture<'_, Result<Arc<dyn CompiledComponent>, wasm_junction::EngineError>>
    {
        let compiled = self.compiled.fetch_add(1, Ordering::Relaxed);
        let state = self.state.clone();
        Box::pin(async move {
            if compiled == 0 {
                Ok(Arc::new(CallbackGeneration(state)) as Arc<dyn CompiledComponent>)
            } else {
                Ok(Arc::new(EmptySignatures) as Arc<dyn CompiledComponent>)
            }
        })
    }
}

impl CompiledComponent for CallbackGeneration {
    crate::empty_export_signatures!();

    fn call(
        &self,
        _imports: Arc<dyn ImportDispatcher>,
        _context: InvocationContext,
        _component: Arc<str>,
        _interface: Arc<str>,
        _function: Arc<str>,
        _args: Vals,
    ) -> wasm_junction::BoxFuture<'_, Result<Vals, CallError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

impl Drop for CallbackGeneration {
    fn drop(&mut self) {
        let app = self.0.app.lock().unwrap().clone().unwrap();
        drop(app.all::<Export<false>>());
        self.0.drops.fetch_add(1, Ordering::Relaxed);
    }
}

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
            return Box::pin(async move {
                Ok(signed_component(
                    &bytes,
                    Arc::new(DoubleWriter) as Arc<dyn CompiledComponent>,
                ))
            });
        }
        let value = if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            "old"
        } else {
            "new"
        };
        Box::pin(async move {
            Ok(signed_component(
                &bytes,
                Arc::new(FixedTranslator(value)) as Arc<dyn CompiledComponent>,
            ))
        })
    }
}

struct DoubleWriter;

impl CompiledComponent for DoubleWriter {
    crate::empty_export_signatures!();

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
            let (Val::String(first), Val::String(second)) = (&first[0], &second[0]) else {
                return Err(CallError::trap("translator returned a non-string value"));
            };
            Ok(vec![Val::from(format!("{first},{second}"))])
        })
    }
}

struct FixedTranslator(&'static str);

impl CompiledComponent for FixedTranslator {
    crate::empty_export_signatures!();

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

#[derive(Default)]
struct StressState {
    next: AtomicUsize,
    generations: Mutex<Vec<Weak<StressTranslator>>>,
}

impl StressState {
    fn generations(&self) -> Vec<Weak<StressTranslator>> {
        self.generations.lock().unwrap().clone()
    }
}

struct StressEngine(Arc<StressState>);

impl Engine for StressEngine {
    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> wasm_junction::BoxFuture<'_, Result<Arc<dyn CompiledComponent>, wasm_junction::EngineError>>
    {
        if bytes
            .windows(b"example:writer/article".len())
            .any(|window| window == b"example:writer/article")
        {
            return Box::pin(async move {
                Ok(signed_component(
                    &bytes,
                    Arc::new(DoubleWriter) as Arc<dyn CompiledComponent>,
                ))
            });
        }
        let component = Arc::new(StressTranslator {
            generation: self.0.next.fetch_add(1, Ordering::SeqCst),
        });
        self.0
            .generations
            .lock()
            .unwrap()
            .push(Arc::downgrade(&component));
        Box::pin(async move {
            Ok(signed_component(
                &bytes,
                component as Arc<dyn CompiledComponent>,
            ))
        })
    }
}

struct StressTranslator {
    generation: usize,
}

impl CompiledComponent for StressTranslator {
    crate::empty_export_signatures!();

    fn call(
        &self,
        _imports: Arc<dyn ImportDispatcher>,
        _context: InvocationContext,
        _component: Arc<str>,
        _interface: Arc<str>,
        _function: Arc<str>,
        _args: Vals,
    ) -> wasm_junction::BoxFuture<'_, Result<Vals, CallError>> {
        Box::pin(async move { Ok(vec![Val::from(self.generation.to_string())]) })
    }
}

struct PauseFirstTranslation {
    first: AtomicBool,
    entered: SyncSender<()>,
    release: Mutex<Receiver<()>>,
}

impl Middleware for PauseFirstTranslation {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if matches!(call.caller(), wasm_junction::Caller::Component(name) if name.as_ref() == "writer")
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

    fn from_loaded(_handle: wasm_junction::__private::Handle) -> Self {
        Self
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

impl Middleware for CallLog {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        self.0.lock().unwrap().push(call.clone());
        next.run(call).await
    }
}

impl LifecycleEventGate {
    fn new(kind: LifecycleEventKind) -> (Self, Receiver<()>, std::sync::mpsc::SyncSender<()>) {
        let (entered_send, entered) = std::sync::mpsc::sync_channel(0);
        let (release, release_receive) = std::sync::mpsc::sync_channel(0);
        (
            Self(Arc::new(LifecycleEventGateState {
                kind,
                first: AtomicBool::new(true),
                app: Mutex::new(None),
                events: Mutex::new(Vec::new()),
                entered: entered_send,
                release: Mutex::new(release_receive),
            })),
            entered,
            release,
        )
    }

    fn attach(&self, app: &App) {
        *self.0.app.lock().unwrap() = Some(app.clone());
    }

    fn events(&self) -> Vec<Event> {
        self.0.events.lock().unwrap().clone()
    }
}

impl Middleware for LifecycleEventGate {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        next.run(call).await
    }

    fn event(&self, event: &Event) {
        let matches = matches!(
            (self.0.kind, event),
            (LifecycleEventKind::Reload, Event::Reload { .. })
                | (LifecycleEventKind::Relink, Event::Relink { .. })
                | (LifecycleEventKind::Unload, Event::Unload { .. })
        );
        if !matches {
            return;
        }
        let app = self.0.app.lock().unwrap().clone().unwrap();
        drop(app.all::<Export<false>>());
        self.0.events.lock().unwrap().push(event.clone());
        if self.0.first.swap(false, Ordering::SeqCst) {
            self.0.entered.send(()).unwrap();
            self.0
                .release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }
    }
}

impl Middleware for ReentrantLifecycle {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        next.run(call).await
    }

    fn event(&self, event: &Event) {
        self.events.lock().unwrap().push(event.clone());
        let Event::Reload { component, .. } = event else {
            return;
        };
        if component.as_ref() != "trigger" {
            return;
        }
        let Some(actions) = self.actions.lock().unwrap().take() else {
            return;
        };
        actions.writer.relink_component(&actions.google).unwrap();
        block_on(actions.service.reload(marker_component())).unwrap();
        block_on(actions.unloading.unload()).unwrap();
        block_on(actions.app.load("nested", marker_component())).unwrap();
    }
}

impl Middleware for PanicFirstReload {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        next.run(call).await
    }

    fn event(&self, event: &Event) {
        let panics = matches!(event, Event::Reload { .. }) && self.0.swap(false, Ordering::SeqCst);
        assert!(!panics, "first reload event panicked");
    }
}

const TRANSLATOR: &str = "example:translate/translator@1.0.0";
const TRANSLATOR_V0: &str = "example:translate/translator@0.1.7";
const TRANSLATOR_IMPORT: &str = "example:translate/translator@0.1.0";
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
const TRANSLATOR_SHAPE_WIT: &str = r"
    package example:translate@0.1.8;
    interface translator { translate: func(text: string, max: u32) -> u32; }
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
const TRANSLATOR_SHAPE_API_WIT: &str = r"
    package example:translate@0.1.0;
    interface translator { translate: func(text: string, max: u32) -> u32; }
";
const WRITER_SHAPE_WIT: &str = r"
    package example:writer@1.0.1;
    interface article { write: func(text: string, max: u32) -> u32; }
    world writer { import example:translate/translator@0.1.0; export article; }
";
#[cfg(feature = "wasi")]
const WASI_ENVIRONMENT_WIT: &str = r"
    package wasi:cli@0.2.12;
    interface environment { get-environment: func() -> list<tuple<string, string>>; }
";
#[cfg(feature = "wasi")]
const NOTE_TRANSLATOR_WIT: &str = r"
    package example:translate@0.1.7;
    interface translator { translate: func(text: string) -> string; }
    world service { import wasi:cli/environment@0.2.12; export translator; }
";
const GLOSSARY: &str = "example:glossary/glossary@0.1.0";
const GLOSSARY_CLIENT: &str = "example:writer/client@1.0.0";
const GLOSSARY_WIT: &str = r"
    package example:glossary@0.1.0;
    interface glossary { define: func(word: string) -> string; }
    world provider { export glossary; }
";
const EMPTY_WRITER_WIT: &str = r"
    package example:writer@1.0.0;
    interface client { define: func(word: string) -> string; }
    world writer { export client; }
";
const GLOSSARY_WRITER_WIT: &str = r"
    package example:writer@1.0.0;
    interface client { define: func(word: string) -> string; }
    world writer { import example:glossary/glossary@0.1.0; export client; }
";
const MARKER_WIT: &str = r"
    package example:marker@1.0.0;
    interface marker { mark: func(); }
    world service { export marker; }
";
const HANDLE_SHAPE_WIT: &str = r"
    package test:handles@1.0.1;
    interface summaries { accepted: func() -> u32; }
    world plugin { export summaries; }
";
const RESOURCE_WIT: &str = r"
    package example:owned@1.0.0;
    interface sessions { resource session; open: func() -> session; }
    world service { export sessions; }
";
fn component() -> Component {
    Component::from_bytes(component_bytes(TRANSLATOR_WIT, "service")).unwrap()
}

fn v0_component() -> Component {
    Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap()
}

fn marker_component() -> Component {
    Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap()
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

fn shape_writer() -> Component {
    Component::from_bytes(component_bytes_from(
        &[
            ("translator.wit", TRANSLATOR_SHAPE_API_WIT),
            ("writer.wit", WRITER_SHAPE_WIT),
        ],
        "example:writer/writer@1.0.1",
    ))
    .unwrap()
}

fn glossary() -> Component {
    Component::from_bytes(component_bytes(GLOSSARY_WIT, "provider")).unwrap()
}

fn empty_writer() -> Component {
    Component::from_bytes(component_bytes(EMPTY_WRITER_WIT, "writer")).unwrap()
}

fn glossary_writer() -> Component {
    Component::from_bytes(component_bytes_from(
        &[
            ("glossary.wit", GLOSSARY_WIT),
            ("writer.wit", GLOSSARY_WRITER_WIT),
        ],
        "example:writer/writer@1.0.0",
    ))
    .unwrap()
}

fn glossary_batch(
    provider_component: Component,
    writer_component: Component,
    link_writer: bool,
) -> (
    App,
    wasm_junction::Loaded,
    wasm_junction::Loaded,
    Arc<Mutex<Vec<Event>>>,
) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(FakeEngine)
        .middleware(EventLog(events.clone()))
        .build()
        .unwrap();
    let provider = block_on(app.load("provider", provider_component)).unwrap();
    let writer = app.load("writer", writer_component);
    let writer = if link_writer {
        writer.link_component(&provider)
    } else {
        writer
    };
    let writer = block_on(writer).unwrap();
    events.lock().unwrap().clear();
    (app, provider, writer, events)
}

#[test]
fn a_writer_in_flight_finishes_on_the_old_translator_generation() {
    let state = Arc::new(GenerationState::default());
    let app = App::builder()
        .__custom_engine(RoutingGenerationEngine(state.clone()))
        .build()
        .unwrap();
    let translator = block_on(app.load(
        "translator",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();
    let loaded_writer = block_on(app.load("writer", writer()).link_component(&translator)).unwrap();

    let caller = loaded_writer.clone();
    let in_flight = std::thread::spawn(move || {
        block_on(caller.call(
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("hello")],
        ))
        .unwrap()
    });
    state.wait_until_called();
    block_on(
        translator
            .reload(Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap()),
    )
    .unwrap();
    let old = state.generation(0);
    assert!(old.upgrade().is_some());
    state.release();

    assert_eq!(in_flight.join().unwrap(), [Val::from("old")]);
    assert!(old.upgrade().is_none());
    assert_eq!(
        block_on(loaded_writer.call(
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
        .__custom_engine(RoutingGenerationEngine(state.clone()))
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
        call.caller() == &wasm_junction::Caller::Component(Arc::from("writer"))
            && call.callee() == "google"
    }));
}

#[test]
fn later_import_in_an_in_flight_call_observes_component_relink() {
    let (entered_sender, entered) = std::sync::mpsc::sync_channel(0);
    let (release_sender, release) = std::sync::mpsc::channel();
    let app = App::builder()
        .__custom_engine(RelinkDuringCallEngine(AtomicUsize::new(0)))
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

    assert_eq!(in_flight.join().unwrap(), [Val::from("old,new")]);
}

#[test]
fn in_flight_caller_never_uses_links_from_reused_name() {
    let (entered_sender, entered) = std::sync::mpsc::sync_channel(0);
    let (release_sender, release) = std::sync::mpsc::channel();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(RelinkDuringCallEngine(AtomicUsize::new(0)))
        .middleware(PauseFirstTranslation {
            first: AtomicBool::new(true),
            entered: entered_sender,
            release: Mutex::new(release),
        })
        .middleware(CallLog(calls.clone()))
        .build()
        .unwrap();
    let deepl = block_on(app.load(
        "deepl",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();
    let old_writer = block_on(app.load("writer", writer()).link_component(&deepl)).unwrap();
    let google = block_on(app.load(
        "google",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();

    let caller = old_writer.clone();
    let in_flight = std::thread::spawn(move || {
        block_on(caller.call(
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("secret")],
        ))
    });
    entered.recv_timeout(Duration::from_secs(10)).unwrap();
    let release = ReleaseOnDrop(Some(release_sender));
    block_on(old_writer.unload().force()).unwrap();
    let _replacement = block_on(app.load("writer", writer()).link_component(&google)).unwrap();
    release.release();

    let error = in_flight.join().unwrap().unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(error.to_string().contains("writer"));
    assert!(error.to_string().contains("was unloaded"));
    assert!(!calls.lock().unwrap().iter().any(|call| {
        call.caller() == &wasm_junction::Caller::Component(Arc::from("writer"))
            && call.callee() == "google"
    }));
}

#[test]
fn pinned_caller_reports_import_pruned_by_own_reload() {
    let (entered_sender, entered) = std::sync::mpsc::sync_channel(0);
    let (release_sender, release) = std::sync::mpsc::channel();
    let app = App::builder()
        .__custom_engine(RelinkDuringCallEngine(AtomicUsize::new(0)))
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

    let caller = writer.clone();
    let in_flight = std::thread::spawn(move || {
        block_on(caller.call(
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("draft")],
        ))
    });
    entered.recv_timeout(Duration::from_secs(10)).unwrap();
    let release = ReleaseOnDrop(Some(release_sender));
    block_on(writer.reload(empty_writer()).force()).unwrap();
    release.release();

    let error = in_flight.join().unwrap().unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(error.to_string().contains(TRANSLATOR_IMPORT));
    assert!(error.to_string().contains("reloaded without"));
    assert!(!error.to_string().contains("no provider"));
}

struct ParkedHop {
    translator: wasm_junction::Loaded,
    events: Arc<Mutex<Vec<Event>>>,
    release: ReleaseOnDrop,
    in_flight: std::thread::JoinHandle<Result<Vals, CallError>>,
}

/// Parks a writer's hop to a translator in middleware, before it reaches the translator.
///
/// `load` loads the translator into the app it is given.
fn park_writer_hop(
    engine: impl Engine + 'static,
    load: impl FnOnce(&App) -> wasm_junction::Loaded,
) -> ParkedHop {
    let (entered_sender, entered) = std::sync::mpsc::sync_channel(0);
    let (release_sender, release) = std::sync::mpsc::channel();
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(EventLog(events.clone()))
        .middleware(PauseFirstTranslation {
            first: AtomicBool::new(true),
            entered: entered_sender,
            release: Mutex::new(release),
        })
        .build()
        .unwrap();
    let translator = load(&app);
    let writer = block_on(app.load("writer", writer()).link_component(&translator)).unwrap();
    let in_flight = std::thread::spawn(move || {
        block_on(writer.call(
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("draft")],
        ))
    });
    entered.recv_timeout(Duration::from_secs(10)).unwrap();
    ParkedHop {
        translator,
        events,
        release: ReleaseOnDrop(Some(release_sender)),
        in_flight,
    }
}

/// Parks a writer's hop to a translator whose first version waits until `state` releases it.
fn parked_hop() -> (ParkedHop, Arc<GenerationState>) {
    let state = Arc::new(GenerationState::default());
    let parked = park_writer_hop(RoutingGenerationEngine(state.clone()), |app| {
        block_on(app.load(
            "translator",
            Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
        ))
        .unwrap()
    });
    (parked, state)
}

impl ParkedHop {
    fn finish(self) -> Result<Vals, CallError> {
        self.release.release();
        self.in_flight.join().unwrap()
    }
}

#[test]
fn a_hop_parked_across_a_reload_runs_the_new_generation() {
    let (parked, state) = parked_hop();
    block_on(
        parked
            .translator
            .reload(Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap()),
    )
    .unwrap();
    assert!(state.generation(0).upgrade().is_none());
    state.release();

    assert_eq!(parked.finish().unwrap(), [Val::from("new")]);
}

#[test]
fn a_hop_parked_across_a_forced_unload_never_instantiates_its_target() {
    let (parked, state) = parked_hop();
    block_on(parked.translator.unload().force()).unwrap();
    assert!(state.generation(0).upgrade().is_none());
    state.release();
    let events = parked.events.clone();

    let error = parked.finish().unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert_eq!(error.to_string(), "component `translator` was unloaded");
    let ends = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            Event::InvocationEnd {
                component, outcome, ..
            } => Some((component.to_string(), *outcome)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let unavailable = InvocationOutcome::Failed(CallErrorKind::Unavailable);
    assert_eq!(
        ends,
        [
            ("translator".to_owned(), unavailable),
            ("writer".to_owned(), unavailable)
        ]
    );
}

#[test]
fn a_hop_parked_across_a_reload_that_changes_its_function_is_refused() {
    let (parked, state) = parked_hop();
    block_on(
        parked
            .translator
            .reload(
                Component::from_bytes(component_bytes(TRANSLATOR_SHAPE_WIT, "service")).unwrap(),
            )
            .force(),
    )
    .unwrap();
    state.release();

    let error = parked.finish().unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert_eq!(
        error.to_string(),
        "function `example:translate/translator@0.1.8.translate` changed signature after reload"
    );
}

#[test]
fn a_hop_parked_across_a_reload_whose_target_no_longer_exports_it_is_refused() {
    let (parked, state) = parked_hop();
    block_on(parked.translator.reload(marker_component()).force()).unwrap();
    state.release();

    let error = parked.finish().unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert_eq!(
        error.to_string(),
        "component `translator` no longer exports function `example:translate/translator@0.1.7.translate`"
    );
}

/// An engine whose translators answer with the `NOTE` WASI variable of the call that reached them.
#[cfg(feature = "wasi")]
struct NoteEngine(RoutingGenerationEngine);

#[cfg(feature = "wasi")]
impl Engine for NoteEngine {
    fn provider_interfaces(&self, provider: &str) -> Option<&'static [&'static str]> {
        (provider == wasm_junction::__engine::WASI_PROVIDER_NAME)
            .then_some(&["wasi:cli/environment@0.2.12"])
    }

    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> wasm_junction::BoxFuture<'_, Result<Arc<dyn CompiledComponent>, wasm_junction::EngineError>>
    {
        if bytes
            .windows(b"example:writer/article".len())
            .any(|window| window == b"example:writer/article")
        {
            return self.0.compile(bytes);
        }
        Box::pin(async move {
            Ok(signed_component(
                &bytes,
                Arc::new(NoteTranslator) as Arc<dyn CompiledComponent>,
            ))
        })
    }
}

#[cfg(feature = "wasi")]
struct NoteTranslator;

#[cfg(feature = "wasi")]
impl CompiledComponent for NoteTranslator {
    crate::empty_export_signatures!();

    fn call(
        &self,
        _imports: Arc<dyn ImportDispatcher>,
        context: InvocationContext,
        _component: Arc<str>,
        _interface: Arc<str>,
        _function: Arc<str>,
        _args: Vals,
    ) -> wasm_junction::BoxFuture<'_, Result<Vals, CallError>> {
        let note = context
            .wasi()
            .environment()
            .find(|(name, _)| *name == "NOTE")
            .map_or_else(String::new, |(_, value)| value.to_owned());
        Box::pin(async move { Ok(vec![Val::from(note)]) })
    }
}

#[cfg(feature = "wasi")]
fn note_translator() -> Component {
    Component::from_bytes(component_bytes_from(
        &[
            ("environment.wit", WASI_ENVIRONMENT_WIT),
            ("translator.wit", NOTE_TRANSLATOR_WIT),
        ],
        "example:translate/service@0.1.7",
    ))
    .unwrap()
}

#[cfg(feature = "wasi")]
fn parked_note_hop() -> ParkedHop {
    park_writer_hop(NoteEngine(RoutingGenerationEngine(Arc::default())), |app| {
        block_on(
            app.load("translator", note_translator())
                .link(wasm_junction::wasi::provider().env("NOTE", "started")),
        )
        .unwrap()
    })
}

#[test]
#[cfg(feature = "wasi")]
fn a_parked_hop_keeps_its_wasi_settings_across_a_relink() {
    let parked = parked_note_hop();
    parked
        .translator
        .relink(wasm_junction::wasi::provider().env("NOTE", "relinked"))
        .unwrap();

    assert_eq!(parked.finish().unwrap(), [Val::from("started")]);
}

#[test]
#[cfg(feature = "wasi")]
fn a_parked_hop_takes_the_wasi_settings_of_the_version_it_reaches() {
    let parked = parked_note_hop();
    block_on(
        parked
            .translator
            .reload(note_translator())
            .link(wasm_junction::wasi::provider().env("NOTE", "reloaded")),
    )
    .unwrap();

    assert_eq!(parked.finish().unwrap(), [Val::from("reloaded")]);
}

#[test]
fn component_link_follows_target_reload() {
    let state = Arc::new(GenerationState::default());
    let app = App::builder()
        .__custom_engine(RoutingGenerationEngine(state))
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
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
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
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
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
fn reload_cannot_drop_a_linked_interface_without_function_signatures() {
    let app = App::builder()
        .__custom_engine(EmptySignatureEngine)
        .build()
        .unwrap();
    let provider = block_on(app.load("provider", v0_component())).unwrap();
    let _consumer = block_on(app.load("consumer", writer()).link_component(&provider)).unwrap();

    assert_eq!(
        block_on(provider.reload(marker_component())).unwrap_err(),
        LifecycleError::InUse {
            component: "provider".to_owned(),
            dependents: vec!["consumer".to_owned()],
        }
    );
}

#[test]
fn reload_builder_links_an_import_added_by_the_replacement() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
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
fn reload_component_link_replaces_a_retained_link() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(FakeEngine)
        .middleware(CallLog(calls.clone()))
        .build()
        .unwrap();
    let old = block_on(app.load("old", v0_component())).unwrap();
    let new = block_on(app.load("new", v0_component())).unwrap();
    let loaded_writer = block_on(app.load("writer", writer()).link_component(&old)).unwrap();

    block_on(loaded_writer.reload(writer()).link_component(&new)).unwrap();
    block_on(loaded_writer.call(
        "example:writer/article@1.0.0",
        "write",
        vec![Val::from("draft")],
    ))
    .unwrap();
    assert_eq!(calls.lock().unwrap().last().unwrap().callee(), "new");
}

#[test]
fn reload_refuses_unsatisfied_replacement_imports() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let service = block_on(app.load(
        "service",
        Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap(),
    ))
    .unwrap();
    assert!(matches!(
        block_on(service.reload(writer())).unwrap_err(),
        LifecycleError::MissingImports(_)
    ));
}

#[test]
fn failed_reload_leaves_old_version_and_emits_nothing() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(FailingEngine::after(1))
        .middleware(EventLog(events.clone()))
        .build()
        .unwrap();
    let service = block_on(app.load("service", component())).unwrap();
    events.lock().unwrap().clear();

    assert!(matches!(
        block_on(service.reload(component())),
        Err(LifecycleError::Compile(error)) if error.to_string() == "invalid adapter"
    ));
    assert_failed_reload_unchanged(&service, &events);

    assert!(matches!(
        block_on(service.reload(writer())),
        Err(LifecycleError::MissingImports(missing)) if missing == [TRANSLATOR_IMPORT]
    ));
    assert_failed_reload_unchanged(&service, &events);

    let resource = Component::from_bytes(component_bytes(RESOURCE_WIT, "service")).unwrap();
    assert!(matches!(
        block_on(service.reload(resource)),
        Err(LifecycleError::ResourceExports(exports))
            if exports == ["example:owned/sessions@1.0.0"]
    ));
    assert_failed_reload_unchanged(&service, &events);

    let foreign_app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let foreign = block_on(foreign_app.load("foreign", v0_component())).unwrap();
    assert!(matches!(
        block_on(service.reload(writer()).link_component(&foreign)),
        Err(LifecycleError::ForeignApp { component }) if component == "foreign"
    ));
    assert_failed_reload_unchanged(&service, &events);

    block_on(service.reload(component())).unwrap();
    assert_eq!(
        block_on(service.call(TRANSLATOR, "translate", vec![Val::from("note")])).unwrap(),
        [Val::from("translated: note")]
    );
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| matches!(event, Event::Reload { .. }))
            .count(),
        1
    );
}

fn assert_failed_reload_unchanged(service: &wasm_junction::Loaded, events: &Mutex<Vec<Event>>) {
    assert!(service.get::<Export<false>>().is_ok());
    assert_eq!(
        block_on(service.call(TRANSLATOR, "translate", vec![Val::from("note")])).unwrap(),
        [Val::from("translated: note")]
    );
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event, Event::Reload { .. }))
    );
}

#[test]
fn reload_checks_imports_and_preserves_compatible_links() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let translator = block_on(app.load(
        "one",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();
    let loaded_writer = block_on(app.load("writer", writer()).link_component(&translator)).unwrap();
    block_on(app.load(
        "two",
        Component::from_bytes(component_bytes(TRANSLATOR_V0_WIT, "service")).unwrap(),
    ))
    .unwrap();

    block_on(loaded_writer.reload(writer())).unwrap();
    assert_eq!(
        block_on(loaded_writer.call(
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("hello")],
        ))
        .unwrap(),
        [Val::from("translated: hello")]
    );
}

#[test]
fn derived_typed_handles_share_a_dependency_lease() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let component = Component::from_bytes(component_bytes(
        include_str!("fixtures/handles/wit/package.wit"),
        "plugin",
    ))
    .unwrap();
    let journal = block_on(app.load("journal", component)).unwrap();
    let handle = journal.get::<handles::summaries::Summaries>().unwrap();
    let with_data = handle.with(42_u32);
    let context = CallContext::for_test("writer");
    let within_call = handle.within(&context);
    let (_, discovered) = app.all::<handles::summaries::Summaries>().pop().unwrap();
    drop(handle);

    let replacement = || Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap();
    let error = block_on(journal.reload(replacement())).unwrap_err();
    let LifecycleError::InUse { dependents, .. } = error else {
        panic!("expected the handle to prevent a breaking reload");
    };
    assert!(dependents[0].contains("host handle"));
    assert!(matches!(
        block_on(journal.unload()).unwrap_err(),
        LifecycleError::InUse { .. }
    ));

    drop(with_data);
    assert!(matches!(
        block_on(journal.reload(replacement())),
        Err(LifecycleError::InUse { .. })
    ));

    drop(within_call);
    assert!(matches!(
        block_on(journal.reload(replacement())),
        Err(LifecycleError::InUse { .. })
    ));
    drop(discovered);
    block_on(journal.reload(replacement())).unwrap();
}

#[test]
fn reload_changing_function_shape_is_refused_under_live_handles() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let component = Component::from_bytes(component_bytes(
        include_str!("fixtures/handles/wit/package.wit"),
        "plugin",
    ))
    .unwrap();
    let journal = block_on(app.load("journal", component)).unwrap();
    let handle = journal.get::<handles::summaries::Summaries>().unwrap();
    let replacement =
        || Component::from_bytes(component_bytes(HANDLE_SHAPE_WIT, "plugin")).unwrap();

    assert!(matches!(
        block_on(journal.reload(replacement())),
        Err(LifecycleError::InUse { .. })
    ));
    block_on(journal.reload(replacement()).force()).unwrap();
    let error = block_on(handle.accepted()).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(error.to_string().contains("accepted"));
}

#[test]
fn unload_pins_an_in_flight_call_and_rejects_new_calls() {
    let state = Arc::new(GenerationState::default());
    let app = App::builder()
        .__custom_engine(GenerationEngine(state.clone()))
        .build()
        .unwrap();
    let translator = block_on(app.load("translator", component())).unwrap();

    let caller = translator.clone();
    let in_flight = std::thread::spawn(move || {
        block_on(caller.call(TRANSLATOR, "translate", Vec::new())).unwrap()
    });
    state.wait_until_called();
    block_on(translator.unload()).unwrap();
    let old = state.generation(0);
    assert!(old.upgrade().is_some());
    state.release();

    assert_eq!(in_flight.join().unwrap(), [Val::from("old")]);
    assert!(old.upgrade().is_none());
    let error = block_on(translator.call(TRANSLATOR, "translate", Vec::new())).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(error.to_string().contains("was unloaded"));
}

#[test]
fn loaded_handle_operations_refuse_after_unload_and_name_reuse() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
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
fn reload_all_rejects_duplicate_targets() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let greeter = block_on(app.load("greeter", component())).unwrap();
    let error =
        block_on(app.reload_all([greeter.reload(component()), greeter.reload(component())]))
            .unwrap_err();

    assert_eq!(error, LifecycleError::DuplicateTarget("greeter".to_owned()));
    assert_eq!(
        error.to_string(),
        "component `greeter` appears more than once in reload_all"
    );
}

#[test]
fn reload_all_is_atomic_on_signature_mismatch() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(FakeEngine)
        .middleware(EventLog(events.clone()))
        .build()
        .unwrap();
    let translator = block_on(app.load("translator", v0_component())).unwrap();
    let writer = block_on(app.load("writer", writer()).link_component(&translator)).unwrap();
    events.lock().unwrap().clear();
    let replacement =
        || Component::from_bytes(component_bytes(TRANSLATOR_SHAPE_WIT, "service")).unwrap();

    assert!(matches!(
        block_on(translator.reload(replacement())),
        Err(LifecycleError::InUse { ref dependents, .. }) if dependents == &["writer"]
    ));
    assert_eq!(
        block_on(writer.call(
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("draft")],
        ))
        .unwrap(),
        [Val::from("translated: draft")]
    );
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event, Event::Reload { .. }))
    );
    events.lock().unwrap().clear();

    let error = block_on(app.reload_all([
        translator.reload(v0_component()),
        writer.reload(shape_writer()),
    ]))
    .unwrap_err();
    assert!(
        matches!(error, LifecycleError::SignatureMismatch { .. }),
        "unexpected batch error: {error:?}"
    );
    assert_eq!(
        block_on(writer.call(
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("draft")],
        ))
        .unwrap(),
        [Val::from("translated: draft")]
    );
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event, Event::Reload { .. }))
    );

    block_on(app.reload_all([
        translator.reload(replacement()),
        writer.reload(shape_writer()),
    ]))
    .unwrap();
}

#[test]
fn reload_all_checks_the_batch_as_a_whole() {
    for provider_first in [true, false] {
        let (app, provider, writer, _events) =
            glossary_batch(marker_component(), empty_writer(), false);
        let provider_reload = provider.reload(glossary());
        let writer_reload = writer.reload(glossary_writer()).link_component(&provider);

        reload_batch(&app, provider_reload, writer_reload, provider_first).unwrap();
        assert!(provider.get::<GlossaryExport>().is_ok());
        assert_eq!(
            block_on(writer.call(GLOSSARY_CLIENT, "define", vec![Val::from("junction")])).unwrap(),
            [Val::from("defined: junction")]
        );
    }
}

#[test]
fn reload_all_swap_loop_does_not_recompute_links() {
    for provider_first in [true, false] {
        let (app, provider, writer, events) = glossary_batch(glossary(), empty_writer(), false);
        let provider_reload = provider.reload(marker_component()).force();
        let writer_reload = writer.reload(glossary_writer()).link_component(&provider);

        let error = reload_batch(&app, provider_reload, writer_reload, provider_first).unwrap_err();
        assert_eq!(
            error,
            LifecycleError::MissingImports(vec![GLOSSARY.to_owned()])
        );
        assert!(provider.get::<GlossaryExport>().is_ok());
        assert!(events.lock().unwrap().is_empty());
    }
}

#[test]
fn reload_all_drops_an_export_with_its_consumer_import() {
    for provider_first in [true, false] {
        let (app, provider, writer, events) = glossary_batch(glossary(), glossary_writer(), true);
        assert!(matches!(
            block_on(provider.reload(marker_component())),
            Err(LifecycleError::InUse { ref dependents, .. }) if dependents == &["writer"]
        ));
        assert!(events.lock().unwrap().is_empty());
        let provider_reload = provider.reload(marker_component());
        let writer_reload = writer.reload(empty_writer());

        reload_batch(&app, provider_reload, writer_reload, provider_first).unwrap();
        assert!(provider.get::<Export<true>>().is_ok());
        let error = block_on(writer.call(GLOSSARY_CLIENT, "define", vec![Val::from("junction")]))
            .unwrap_err();
        assert_eq!(error.kind(), CallErrorKind::Unavailable);
    }
}

fn reload_batch(
    app: &App,
    provider: wasm_junction::Reload,
    consumer: wasm_junction::Reload,
    provider_first: bool,
) -> Result<(), LifecycleError> {
    if provider_first {
        block_on(app.reload_all([provider, consumer]))
    } else {
        block_on(app.reload_all([consumer, provider]))
    }
}

#[test]
fn compatible_reload_all_refreshes_existing_component_links() {
    let state = Arc::new(GenerationState::default());
    let app = App::builder()
        .__custom_engine(RoutingGenerationEngine(state.clone()))
        .build()
        .unwrap();
    let translator = block_on(app.load("translator", v0_component())).unwrap();
    let writer = block_on(app.load("writer", writer()).link_component(&translator)).unwrap();
    let other = block_on(app.load("other", marker_component())).unwrap();
    state.release();

    block_on(
        app.reload_all([
            translator.reload(
                Component::from_bytes(component_bytes(TRANSLATOR_V0_REPLACEMENT_WIT, "service"))
                    .unwrap(),
            ),
            other.reload(marker_component()),
        ]),
    )
    .unwrap();
    assert_eq!(
        block_on(writer.call(
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("draft")],
        ))
        .unwrap(),
        [Val::from("new")]
    );
}

struct GlossaryExport;

impl InterfaceHandle for GlossaryExport {
    const INTERFACE: &'static str = GLOSSARY;

    fn from_loaded(_handle: wasm_junction::__private::Handle) -> Self {
        Self
    }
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

        fn from_loaded(_handle: wasm_junction::__private::Handle) -> Self {
            Self
        }
    }

    let app = App::builder()
        .__custom_engine(FailingEngine::after(3))
        .build()
        .unwrap();
    let first = block_on(app.load("first", component())).unwrap();
    let second = block_on(app.load("second", component())).unwrap();

    let marker = || Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap();

    assert!(matches!(
        block_on(app.reload_all([first.reload(marker()), second.reload(marker())])),
        Err(LifecycleError::Compile(error)) if error.to_string() == "invalid adapter"
    ));
    for component in [first, second] {
        assert!(component.get::<BatchExport<false>>().is_ok());
        assert!(component.get::<BatchExport<true>>().is_err());
    }
}

#[test]
fn dropped_reload_future_changes_nothing() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(DroppableCompileEngine::new(1))
        .middleware(EventLog(events.clone()))
        .build()
        .unwrap();
    let translator = block_on(app.load("translator", component())).unwrap();
    events.lock().unwrap().clear();

    let mut reload = Box::pin(translator.reload(component()).into_future());
    assert!(poll_once(reload.as_mut()).is_pending());
    drop(reload);
    assert_eq!(
        block_on(translator.call(TRANSLATOR, "translate", vec![Val::from("note")])).unwrap(),
        [Val::from("old")]
    );
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event, Event::Reload { .. }))
    );
    block_on(translator.reload(component())).unwrap();
    assert_eq!(
        block_on(translator.call(TRANSLATOR, "translate", vec![Val::from("note")])).unwrap(),
        [Val::from("new")]
    );

    let events = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(DroppableCompileEngine::new(3))
        .middleware(EventLog(events.clone()))
        .build()
        .unwrap();
    let first = block_on(app.load("first", component())).unwrap();
    let second = block_on(app.load("second", component())).unwrap();
    events.lock().unwrap().clear();
    let mut batch = Box::pin(
        app.reload_all([first.reload(component()), second.reload(component())])
            .into_future(),
    );
    assert!(poll_once(batch.as_mut()).is_pending());
    drop(batch);
    assert_eq!(
        block_on(first.call(TRANSLATOR, "translate", vec![Val::from("note")])).unwrap(),
        [Val::from("old")]
    );
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event, Event::Reload { .. }))
    );
    block_on(first.reload(component())).unwrap();
}

fn poll_once<F: Future>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
    let mut context = Context::from_waker(Waker::noop());
    future.poll(&mut context)
}

#[test]
fn relink_during_reload_compile_is_kept() {
    let state = Arc::new(CompileState::default());
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(IndexedGatedCompileEngine::new(state.clone(), 4))
        .middleware(EventLog(events.clone()))
        .build()
        .unwrap();
    let first = block_on(app.load("first", v0_component())).unwrap();
    let second = block_on(app.load("second", v0_component())).unwrap();
    let third = block_on(app.load("third", v0_component())).unwrap();
    let loaded_writer = block_on(app.load("writer", writer()).link_component(&first)).unwrap();
    events.lock().unwrap().clear();

    let reloading = loaded_writer.clone();
    let reload = std::thread::spawn(move || block_on(reloading.reload(writer())));
    state.wait_until_compiling();
    loaded_writer.relink_component(&second).unwrap();
    loaded_writer.relink_component(&third).unwrap();
    state.release();
    reload.join().unwrap().unwrap();

    let events = events.lock().unwrap();
    let relinks = events
        .iter()
        .enumerate()
        .filter(|(_, event)| matches!(event, Event::Relink { .. }))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let reload = events
        .iter()
        .position(|event| matches!(event, Event::Reload { .. }))
        .unwrap();
    assert_eq!(relinks.len(), 2);
    assert!(relinks.iter().all(|relink| *relink < reload));
    drop(events);
    block_on(second.unload()).unwrap();
    assert!(matches!(
        block_on(third.unload()),
        Err(LifecycleError::InUse { dependents, .. }) if dependents == ["writer"]
    ));

    let state = Arc::new(CompileState::default());
    let app = App::builder()
        .__custom_engine(IndexedGatedCompileEngine::new(state.clone(), 2))
        .build()
        .unwrap();
    let target = block_on(app.load("target", v0_component())).unwrap();
    let service = block_on(app.load("service", marker_component())).unwrap();
    let reloading = service.clone();
    let reload_target = target.clone();
    let reload = std::thread::spawn(move || {
        block_on(reloading.reload(writer()).link_component(&reload_target))
    });
    state.wait_until_compiling();
    block_on(target.unload().force()).unwrap();
    state.release();
    assert_eq!(
        reload.join().unwrap().unwrap_err(),
        LifecycleError::Unloaded
    );
    assert!(service.get::<Export<true>>().is_ok());
}

#[test]
fn dependent_linked_during_reload_compile() {
    let state = Arc::new(CompileState::default());
    let app = App::builder()
        .__custom_engine(IndexedGatedCompileEngine::new(state.clone(), 1))
        .build()
        .unwrap();
    let translator = block_on(app.load("translator", v0_component())).unwrap();
    let reloading = translator.clone();
    let reload = std::thread::spawn(move || block_on(reloading.reload(marker_component())));
    state.wait_until_compiling();
    let _writer = block_on(app.load("writer", writer()).link_component(&translator)).unwrap();
    state.release();
    assert!(matches!(
        reload.join().unwrap(),
        Err(LifecycleError::InUse { dependents, .. }) if dependents == ["writer"]
    ));
    assert_eq!(
        block_on(translator.call(TRANSLATOR_V0, "translate", vec![Val::from("note")])).unwrap(),
        [Val::from("old")]
    );

    let state = Arc::new(CompileState::default());
    let app = App::builder()
        .__custom_engine(IndexedGatedCompileEngine::new(state.clone(), 1))
        .build()
        .unwrap();
    let translator = block_on(app.load("translator", v0_component())).unwrap();
    let reloading = translator.clone();
    let reload = std::thread::spawn(move || block_on(reloading.reload(v0_component())));
    state.wait_until_compiling();
    block_on(translator.unload()).unwrap();
    state.release();
    assert_eq!(
        reload.join().unwrap().unwrap_err(),
        LifecycleError::Unloaded
    );
}

#[test]
fn load_compile_window_vs_target_unload_and_breaking_reload() {
    let (state, _app, target, first) = pending_writer_load();
    state.wait_until_compiling();
    block_on(target.unload()).unwrap();
    state.release();
    assert_eq!(first.join().unwrap().unwrap_err(), LifecycleError::Unloaded);

    let (state, _app, target, first) = pending_writer_load();
    state.wait_until_compiling();
    block_on(target.reload(marker_component())).unwrap();
    state.release();
    let outcome = first.join().unwrap();
    assert!(
        matches!(
            &outcome,
            Err(LifecycleError::MissingImports(missing)) if missing == &[TRANSLATOR_IMPORT]
        ),
        "unexpected load result: {outcome:?}"
    );

    let (state, app, target, first) = pending_writer_load();
    state.wait_until_compiling();
    let _winner = block_on(app.load("writer", writer()).link_component(&target)).unwrap();
    state.release();
    assert_eq!(
        first.join().unwrap().unwrap_err(),
        LifecycleError::DuplicateName("writer".to_owned())
    );
}

fn pending_writer_load() -> (
    Arc<CompileState>,
    App,
    wasm_junction::Loaded,
    std::thread::JoinHandle<Result<wasm_junction::Loaded, LifecycleError>>,
) {
    let state = Arc::new(CompileState::default());
    let app = App::builder()
        .__custom_engine(IndexedGatedCompileEngine::new(state.clone(), 1))
        .build()
        .unwrap();
    let target = block_on(app.load("translator", v0_component())).unwrap();
    let loading_app = app.clone();
    let loading_target = target.clone();
    let load = std::thread::spawn(move || {
        block_on(
            loading_app
                .load("writer", writer())
                .link_component(&loading_target),
        )
    });
    (state, app, target, load)
}

#[test]
fn middleware_observes_load_reload_and_unload_exports() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(FakeEngine)
        .middleware(EventLog(events.clone()))
        .build()
        .unwrap();
    let service = block_on(app.load("service", component())).unwrap();
    block_on(
        service.reload(Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap()),
    )
    .unwrap();
    block_on(service.unload()).unwrap();

    let events = events.lock().unwrap();
    assert!(matches!(
        events.as_slice(),
        [
            Event::Load { component, exports, .. },
            Event::Reload { component: reloaded, old_exports, new_exports, .. },
            Event::Unload { component: unloaded, .. },
        ] if component.as_ref() == "service"
            && reloaded.as_ref() == "service"
            && unloaded.as_ref() == "service"
            && exports[0].as_ref() == TRANSLATOR
            && old_exports[0].as_ref() == TRANSLATOR
            && new_exports[0].as_ref() == "example:marker/marker@1.0.0"
    ));
}

#[test]
fn lifecycle_events_follow_swap_order() {
    reload_events_follow_swap_order();
    relink_events_follow_swap_order();
    unload_events_follow_swap_order();
}

#[test]
fn lifecycle_hook_can_change_the_app() {
    let actions = Arc::new(Mutex::new(None));
    let events = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(FakeEngine)
        .middleware(ReentrantLifecycle {
            actions: actions.clone(),
            events: events.clone(),
        })
        .middleware(CallLog(calls.clone()))
        .build()
        .unwrap();
    let deepl = block_on(app.load("deepl", v0_component())).unwrap();
    let google = block_on(app.load("google", v0_component())).unwrap();
    let writer = block_on(app.load("writer", writer()).link_component(&deepl)).unwrap();
    let service = block_on(app.load("service", component())).unwrap();
    let unloading = block_on(app.load("unloading", component())).unwrap();
    let trigger = block_on(app.load("trigger", component())).unwrap();
    *actions.lock().unwrap() = Some(LifecycleActions {
        app: app.clone(),
        writer: writer.clone(),
        google,
        service: service.clone(),
        unloading: unloading.clone(),
    });
    events.lock().unwrap().clear();

    let (finished, outcome) = std::sync::mpsc::sync_channel(0);
    let thread = std::thread::spawn(move || {
        finished
            .send(block_on(trigger.reload(marker_component())))
            .unwrap();
    });
    outcome
        .recv_timeout(Duration::from_secs(10))
        .expect("lifecycle hook deadlocked")
        .unwrap();
    thread.join().unwrap();

    assert_writer_target(&writer, &calls, "google");
    assert!(service.get::<Export<true>>().is_ok());
    assert!(matches!(
        unloading.get::<Export<false>>(),
        Err(LookupError::Unloaded)
    ));
    assert!(
        app.all::<Export<true>>()
            .iter()
            .any(|(loaded, _)| loaded.name() == "nested")
    );
    assert!(matches!(
        events.lock().unwrap().as_slice(),
        [
            Event::Reload { component: trigger, .. },
            Event::Relink { component: writer, .. },
            Event::Reload { component: service, .. },
            Event::Unload { component: unloading, .. },
            Event::Load { component: nested, .. },
            ..
        ] if trigger.as_ref() == "trigger"
            && writer.as_ref() == "writer"
            && service.as_ref() == "service"
            && unloading.as_ref() == "unloading"
            && nested.as_ref() == "nested"
    ));
}

#[test]
fn panicking_batch_event_does_not_stop_lifecycle_delivery() {
    let panic_first = Arc::new(AtomicBool::new(false));
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(FakeEngine)
        .middleware(PanicFirstReload(panic_first.clone()))
        .middleware(EventLog(events.clone()))
        .build()
        .unwrap();
    let first = block_on(app.load("first", component())).unwrap();
    let second = block_on(app.load("second", component())).unwrap();
    let deepl = block_on(app.load("deepl", v0_component())).unwrap();
    let google = block_on(app.load("google", v0_component())).unwrap();
    let writer = block_on(app.load("writer", writer()).link_component(&deepl)).unwrap();
    events.lock().unwrap().clear();
    panic_first.store(true, Ordering::SeqCst);

    let reloading_app = app.clone();
    let (finished, outcome) = std::sync::mpsc::sync_channel(0);
    let batch = std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            block_on(reloading_app.reload_all([
                first.reload(marker_component()),
                second.reload(marker_component()),
            ]))
        }));
        finished.send(result.is_err()).unwrap();
    });
    assert!(
        outcome
            .recv_timeout(Duration::from_secs(10))
            .expect("panicking batch event stalled delivery")
    );
    batch.join().unwrap();

    let changing_app = app.clone();
    let (finished, outcome) = std::sync::mpsc::sync_channel(0);
    let change = std::thread::spawn(move || {
        let result = writer.relink_component(&google).and_then(|()| {
            block_on(changing_app.load("after-panic", marker_component())).map(drop)
        });
        finished.send(result).unwrap();
    });
    outcome
        .recv_timeout(Duration::from_secs(10))
        .expect("later lifecycle operation stalled")
        .unwrap();
    change.join().unwrap();

    let events = events.lock().unwrap();
    let reloads = events
        .iter()
        .filter_map(|event| match event {
            Event::Reload { component, .. } => Some(component.as_ref()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(reloads, ["first", "second"]);
    assert!(events.iter().any(
        |event| matches!(event, Event::Relink { component, .. } if component.as_ref() == "writer")
    ));
    assert!(events.iter().any(
        |event| matches!(event, Event::Load { component, .. } if component.as_ref() == "after-panic")
    ));
}

#[test]
fn old_provider_and_generation_dropped_outside_lock() {
    let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
    let writer = block_on(
        app.load("writer", writer())
            .link(provided(TRANSLATOR_IMPORT, CallbackProvider(app.clone()))),
    )
    .unwrap();
    let relinking = writer.clone();
    let (finished, outcome) = std::sync::mpsc::sync_channel(0);
    let thread = std::thread::spawn(move || {
        finished
            .send(relinking.relink(provided(TRANSLATOR_IMPORT, FixedProvider("new"))))
            .unwrap();
    });
    outcome
        .recv_timeout(Duration::from_secs(10))
        .expect("provider drop deadlocked")
        .unwrap();
    thread.join().unwrap();

    let state = Arc::new(CallbackGenerationState::default());
    let app = App::builder()
        .__custom_engine(CallbackGenerationEngine {
            compiled: AtomicUsize::new(0),
            state: state.clone(),
        })
        .build()
        .unwrap();
    *state.app.lock().unwrap() = Some(app.clone());
    let service = block_on(app.load("service", component())).unwrap();
    block_on(service.reload(component())).unwrap();
    assert_eq!(state.drops.load(Ordering::Relaxed), 1);
    state.app.lock().unwrap().take();
}

#[test]
fn provider_drop_panic_during_relink_leaves_links_consistent() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(FakeEngine)
        .middleware(EventLog(events.clone()))
        .build()
        .unwrap();
    let loaded_writer = block_on(
        app.load("writer", writer())
            .link(provided(TRANSLATOR_IMPORT, PanicProvider)),
    )
    .unwrap();
    events.lock().unwrap().clear();

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        loaded_writer.relink(provided(TRANSLATOR_IMPORT, FixedProvider("new")))
    }));
    assert!(outcome.is_err());
    assert!(matches!(
        events.lock().unwrap().as_slice(),
        [Event::Relink { component, .. }] if component.as_ref() == "writer"
    ));
    assert_eq!(
        block_on(loaded_writer.call(
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("draft")],
        ))
        .unwrap(),
        [Val::from("new")]
    );
    block_on(loaded_writer.reload(writer())).unwrap();
}

#[test]
fn provider_drop_panic_during_reload_leaves_generation_consistent() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(FakeEngine)
        .middleware(EventLog(events.clone()))
        .build()
        .unwrap();
    let loaded_writer = block_on(
        app.load("writer", writer())
            .link(provided(TRANSLATOR_IMPORT, PanicProvider)),
    )
    .unwrap();
    events.lock().unwrap().clear();

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        block_on(loaded_writer.reload(empty_writer()))
    }));
    assert!(outcome.is_err());
    assert!(matches!(
        events.lock().unwrap().as_slice(),
        [Event::Reload { component, .. }] if component.as_ref() == "writer"
    ));
    let error =
        block_on(loaded_writer.call(GLOSSARY_CLIENT, "define", vec![Val::from("junction")]))
            .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    block_on(loaded_writer.reload(marker_component())).unwrap();
    assert!(loaded_writer.get::<Export<true>>().is_ok());
}

fn reload_events_follow_swap_order() {
    let (gate, entered, release) = LifecycleEventGate::new(LifecycleEventKind::Reload);
    let app = App::builder()
        .__custom_engine(FakeEngine)
        .middleware(gate.clone())
        .build()
        .unwrap();
    gate.attach(&app);
    let service = block_on(app.load("service", component())).unwrap();
    let first = service.clone();
    let first = std::thread::spawn(move || block_on(first.reload(marker_component())));
    entered.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(service.get::<Export<true>>().is_ok());

    let second = service.clone();
    let second = std::thread::spawn(move || block_on(second.reload(component())));
    wait_until(|| service.get::<Export<false>>().is_ok());
    release.send(()).unwrap();
    first.join().unwrap().unwrap();
    second.join().unwrap().unwrap();

    assert!(matches!(
        gate.events().as_slice(),
        [
            Event::Reload { old_exports: first_old, new_exports: first_new, .. },
            Event::Reload { old_exports: second_old, new_exports: second_new, .. },
        ] if first_old == &[Arc::from(TRANSLATOR)]
            && first_new == &[Arc::from("example:marker/marker@1.0.0")]
            && second_old == first_new
            && second_new == &[Arc::from(TRANSLATOR)]
    ));
}

fn relink_events_follow_swap_order() {
    let (gate, entered, release) = LifecycleEventGate::new(LifecycleEventKind::Relink);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(FakeEngine)
        .middleware(gate.clone())
        .middleware(CallLog(calls.clone()))
        .build()
        .unwrap();
    gate.attach(&app);
    let deepl = block_on(app.load("deepl", v0_component())).unwrap();
    let google = block_on(app.load("google", v0_component())).unwrap();
    let writer = block_on(app.load("writer", writer()).link_component(&deepl)).unwrap();
    let first_writer = writer.clone();
    let first_target = google.clone();
    let first = std::thread::spawn(move || first_writer.relink_component(&first_target));
    entered.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_writer_target(&writer, &calls, "google");

    let second_writer = writer.clone();
    let second_target = deepl.clone();
    let second = std::thread::spawn(move || second_writer.relink_component(&second_target));
    wait_until(|| writer_targets(&writer, &calls, "deepl"));
    release.send(()).unwrap();
    first.join().unwrap().unwrap();
    second.join().unwrap().unwrap();
    assert!(matches!(
        gate.events().as_slice(),
        [
            Event::Relink { target: LinkTarget::Component { component: first }, .. },
            Event::Relink { target: LinkTarget::Component { component: second }, .. },
        ] if first.as_ref() == "google" && second.as_ref() == "deepl"
    ));
}

fn unload_events_follow_swap_order() {
    let (gate, entered, release) = LifecycleEventGate::new(LifecycleEventKind::Unload);
    let app = App::builder()
        .__custom_engine(FakeEngine)
        .middleware(gate.clone())
        .build()
        .unwrap();
    gate.attach(&app);
    let first = block_on(app.load("first", component())).unwrap();
    let second = block_on(app.load("second", component())).unwrap();
    let unload_first = std::thread::spawn(move || block_on(first.unload()));
    entered.recv_timeout(Duration::from_secs(10)).unwrap();

    let unload_second = std::thread::spawn(move || block_on(second.unload()));
    wait_until(|| app.all::<Export<false>>().is_empty());
    release.send(()).unwrap();
    unload_first.join().unwrap().unwrap();
    unload_second.join().unwrap().unwrap();
    assert!(matches!(
        gate.events().as_slice(),
        [Event::Unload { component: first, .. }, Event::Unload { component: second, .. }]
            if first.as_ref() == "first" && second.as_ref() == "second"
    ));
}

fn wait_until(mut predicate: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !predicate() {
        assert!(
            std::time::Instant::now() < deadline,
            "lifecycle change did not become visible"
        );
        std::thread::yield_now();
    }
}

fn assert_writer_target(writer: &wasm_junction::Loaded, calls: &Mutex<Vec<Call>>, target: &str) {
    assert!(writer_targets(writer, calls, target));
}

fn writer_targets(writer: &wasm_junction::Loaded, calls: &Mutex<Vec<Call>>, target: &str) -> bool {
    calls.lock().unwrap().clear();
    block_on(writer.call(
        "example:writer/article@1.0.0",
        "write",
        vec![Val::from("draft")],
    ))
    .unwrap();
    calls
        .lock()
        .unwrap()
        .last()
        .is_some_and(|call| call.callee() == target)
}

#[test]
fn pending_compilation_does_not_lock_out_old_generation_calls() {
    let state = Arc::new(CompileState::default());
    let app = App::builder()
        .__custom_engine(GatedCompileEngine(state.clone()))
        .build()
        .unwrap();
    let service = block_on(app.load("service", component())).unwrap();

    let reloader = service.clone();
    let reload = std::thread::spawn(move || block_on(reloader.reload(component())));
    state.wait_until_compiling();
    let caller = service.clone();
    let (sent, received) = std::sync::mpsc::channel();
    let call = std::thread::spawn(move || {
        sent.send(block_on(caller.call(TRANSLATOR, "translate", Vec::new())))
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
        .__custom_engine(ConcurrentCompileEngine::default())
        .build()
        .unwrap();
    let service = block_on(app.load("service", component())).unwrap();
    let first = service.clone();
    let first = std::thread::spawn(move || block_on(first.reload(component())));
    let second = service.clone();
    let second = std::thread::spawn(move || {
        block_on(
            second.reload(Component::from_bytes(component_bytes(MARKER_WIT, "service")).unwrap()),
        )
    });

    first.join().unwrap().unwrap();
    second.join().unwrap().unwrap();
    let translator = service.get::<Export<false>>().is_ok();
    let marker = service.get::<Export<true>>().is_ok();
    assert_ne!(translator, marker);
}

#[test]
fn relink_vs_unload_linearizable() {
    let provider = v0_component();
    let writer_component = writer();
    for _ in 0..1_000 {
        let app = App::builder().__custom_engine(FakeEngine).build().unwrap();
        let deepl = block_on(app.load("deepl", provider.clone())).unwrap();
        let google = block_on(app.load("google", provider.clone())).unwrap();
        let writer = block_on(
            app.load("writer", writer_component.clone())
                .link_component(&deepl),
        )
        .unwrap();
        let start = Arc::new(Barrier::new(4));

        let relink_start = start.clone();
        let relinking_writer = writer.clone();
        let relinking_google = google.clone();
        let relink = std::thread::spawn(move || {
            relink_start.wait();
            relinking_writer.relink_component(&relinking_google)
        });
        let unload_start = start.clone();
        let unloading_google = google.clone();
        let unload = std::thread::spawn(move || {
            unload_start.wait();
            block_on(unloading_google.unload())
        });
        let reload_start = start.clone();
        let reloading_google = google.clone();
        let replacement = provider.clone();
        let reload = std::thread::spawn(move || {
            reload_start.wait();
            block_on(reloading_google.reload(replacement))
        });
        start.wait();

        let relink = relink.join().unwrap();
        let unload = unload.join().unwrap();
        let reload = reload.join().unwrap();
        assert!(
            (relink.is_ok() && matches!(unload, Err(LifecycleError::InUse { .. })))
                || (relink == Err(LifecycleError::Unloaded) && unload.is_ok()),
            "non-linear relink/unload results: relink={relink:?}, unload={unload:?}"
        );
        assert!(
            reload.is_ok() || reload == Err(LifecycleError::Unloaded),
            "non-linear reload result: {reload:?}"
        );
        let output = block_on(writer.call(
            "example:writer/article@1.0.0",
            "write",
            vec![Val::from("draft")],
        ))
        .unwrap();
        assert_eq!(output, [Val::from("translated: draft")]);
        if relink.is_ok() {
            assert!(matches!(
                block_on(google.unload()),
                Err(LifecycleError::InUse { dependents, .. }) if dependents == ["writer"]
            ));
            block_on(deepl.unload()).unwrap();
        } else {
            assert!(matches!(
                block_on(deepl.unload()),
                Err(LifecycleError::InUse { dependents, .. }) if dependents == ["writer"]
            ));
            let error = block_on(google.call(TRANSLATOR_V0, "translate", vec![Val::from("draft")]))
                .unwrap_err();
            assert_eq!(error.kind(), CallErrorKind::Unavailable);
        }
    }
}

#[test]
fn concurrent_calls_reloads_and_relinks_stress() {
    const WORKERS: usize = 32;
    const CALLS: usize = 200;
    const CHANGES: usize = 50;

    let state = Arc::new(StressState::default());
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(StressEngine(state.clone()))
        .middleware(EventLog(events.clone()))
        .build()
        .unwrap();
    let deepl = block_on(app.load("deepl", v0_component())).unwrap();
    let google = block_on(app.load("google", v0_component())).unwrap();
    let writer = block_on(app.load("writer", writer()).link_component(&deepl)).unwrap();
    events.lock().unwrap().clear();
    let start = Arc::new(Barrier::new(WORKERS + 1));
    let (completed, outcomes) = std::sync::mpsc::channel();
    let workers = (0..WORKERS)
        .map(|_| {
            let start = start.clone();
            let writer = writer.clone();
            let completed = completed.clone();
            std::thread::spawn(move || {
                start.wait();
                let mut latest = [0; 2];
                for _ in 0..CALLS {
                    let values = block_on(writer.call(
                        "example:writer/article@1.0.0",
                        "write",
                        vec![Val::from("draft")],
                    ))
                    .unwrap();
                    let (first, second) = stress_generations(&values);
                    advance_stress_versions(&mut latest, first);
                    advance_stress_versions(&mut latest, second);
                }
                completed.send(()).unwrap();
            })
        })
        .collect::<Vec<_>>();
    drop(completed);
    start.wait();
    for change in 0..CHANGES {
        let target = if change % 2 == 0 { &deepl } else { &google };
        block_on(target.reload(v0_component())).unwrap();
        writer.relink_component(target).unwrap();
    }
    for _ in 0..WORKERS {
        outcomes
            .recv_timeout(Duration::from_secs(30))
            .expect("lifecycle stress worker deadlocked");
    }
    for worker in workers {
        worker.join().unwrap();
    }

    block_on(app.reload_all([deepl.reload(v0_component()), google.reload(v0_component())]))
        .unwrap();
    writer.relink_component(&deepl).unwrap();
    assert_eq!(stress_generations(&stress_call(&writer)), (52, 52));
    writer.relink_component(&google).unwrap();
    assert_eq!(stress_generations(&stress_call(&writer)), (53, 53));

    let events = events.lock().unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::Reload { .. }))
            .count(),
        CHANGES + 2
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::Relink { .. }))
            .count(),
        CHANGES + 2
    );
    drop(events);
    let generations = state.generations();
    assert_eq!(generations.len(), CHANGES + 4);
    assert!(
        generations[..CHANGES + 2]
            .iter()
            .all(|generation| generation.upgrade().is_none())
    );
    assert!(
        generations[CHANGES + 2..]
            .iter()
            .all(|generation| generation.upgrade().is_some())
    );
    drop(writer);
    drop(deepl);
    drop(google);
    drop(app);
    assert!(
        generations
            .iter()
            .all(|generation| generation.upgrade().is_none())
    );
}

fn stress_call(writer: &wasm_junction::Loaded) -> Vals {
    block_on(writer.call(
        "example:writer/article@1.0.0",
        "write",
        vec![Val::from("draft")],
    ))
    .unwrap()
}

/// Records `version` as the latest seen of its component, refusing one that went backwards.
///
/// deepl and google are reloaded in turn, so deepl's versions are even and google's odd.
fn advance_stress_versions(latest: &mut [usize; 2], version: usize) {
    let component = version % 2;
    assert!(
        version >= latest[component],
        "a component's versions went backwards"
    );
    latest[component] = version;
}

fn stress_generations(values: &[Val]) -> (usize, usize) {
    let [Val::String(values)] = values else {
        panic!("stress call returned the wrong shape: {values:?}");
    };
    let (first, second) = values.split_once(',').unwrap();
    (first.parse().unwrap(), second.parse().unwrap())
}
