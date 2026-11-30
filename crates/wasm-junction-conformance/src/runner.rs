#[cfg(target_family = "wasm")]
use std::cell::RefCell;
use std::error::Error;
use std::fmt::{self, Display};
use std::future::{Future, poll_fn};
#[cfg(target_family = "wasm")]
use std::rc::Rc;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Poll, Waker};

use wasm_junction::__engine::{
    CompiledComponent, Engine, ImportDispatcher, InvocationContext, import_dispatcher,
};
use wasm_junction::{
    App, Call, CallError, CallErrorKind, Component, LifecycleError, Loaded, Middleware, Next,
    Provided, Resource, Response, Val, ValType, Vals,
};

use crate::host::summary;
use crate::relink::{RecordingStore, mismatched_store, store_signature};
use crate::{
    CYCLE_A, CYCLE_B, ConsentGate, EXPECTED_RELOAD_TRACE, EXPECTED_RESOURCE_REFUSAL_TRACE,
    EXPECTED_RESOURCE_TRACE, EXPECTED_ROUTED_TRACE, EXPECTED_STREAM_TRACE, EXPECTED_TRACE,
    FixtureHost, KEY_GATE, KEY_STORE, KEY_SUMMARIES, KeyStore, OpenGate, RELOAD_GREETER,
    RELOAD_WRITER, RESOURCE_CLIENT, RESOURCE_FORGER, RESOURCE_HOST, ReloadGreeter, ReloadHost,
    ResourceHost, RoutedHost, SESSION_CLIENT, STREAM_PROBE, SUMMARIZER, SessionId, SessionKeys,
    StreamHost, Trace, WRITER, component, cycle_a_component, cycle_a_v2_component,
    cycle_b_component, relink_summariser_component, relink_summariser_v2_component,
    reload_breaking_component, reload_shape_component, reload_shape_writer_component,
    reload_v1_component, reload_v2_component, reload_writer_component, resource_component,
    resource_forger_component, session_signer_component, stream_component, summarizer,
    translator_component, translator_v2_component, writer, writer_component,
};

struct CycleStub;

struct LifecycleTrackingEngine<E> {
    inner: E,
    compiled: CompiledGenerations,
}

#[derive(Clone, Default)]
struct CompiledGenerations {
    #[cfg(not(target_family = "wasm"))]
    inner: Arc<Mutex<Vec<Weak<dyn CompiledComponent>>>>,
    #[cfg(target_family = "wasm")]
    inner: Rc<RefCell<Vec<Weak<dyn CompiledComponent>>>>,
}

impl CompiledGenerations {
    fn track(&self, compiled: &Arc<dyn CompiledComponent>) {
        #[cfg(not(target_family = "wasm"))]
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Arc::downgrade(compiled));
        #[cfg(target_family = "wasm")]
        self.inner.borrow_mut().push(Arc::downgrade(compiled));
    }

    fn retained(&self) -> Vec<usize> {
        #[cfg(not(target_family = "wasm"))]
        let compiled = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        #[cfg(target_family = "wasm")]
        let compiled = self.inner.borrow();
        compiled
            .iter()
            .enumerate()
            .filter_map(|(index, weak)| weak.upgrade().is_some().then_some(index))
            .collect()
    }
}

struct LifecycleStress {
    deepl: Loaded,
    google: Loaded,
    writer: Loaded,
    summarizer: Loaded,
    first_notes: FixtureHost,
    second_notes: FixtureHost,
}

/// Controls the amount of concurrency and lifecycle churn in a stress run.
#[derive(Clone, Copy, Debug)]
pub struct LifecycleStressShape {
    workers: usize,
    rounds: usize,
    changes: usize,
    tolerated: Option<fn(&CallError) -> bool>,
}

impl LifecycleStressShape {
    /// Creates a stress shape with concurrent callers, total rounds, and changing rounds.
    #[must_use]
    pub const fn new(workers: usize, rounds: usize, changes: usize) -> Self {
        Self {
            workers,
            rounds,
            changes,
            tolerated: None,
        }
    }

    /// Lets a concurrent call fail with an error `tolerated` accepts, such as an engine's
    /// documented transient refusal; the run counts those failures instead of stopping.
    #[must_use]
    pub const fn tolerating(mut self, tolerated: fn(&CallError) -> bool) -> Self {
        self.tolerated = Some(tolerated);
        self
    }

    fn tolerates(&self, error: &CallError) -> bool {
        self.tolerated.is_some_and(|tolerated| tolerated(error))
    }
}

#[derive(Clone, Default)]
struct ConcurrentCallGate(Arc<Mutex<ConcurrentCallState>>);

#[derive(Default)]
struct ConcurrentCallState {
    armed: bool,
    phase: u64,
    entered: usize,
    call_wakers: Vec<Waker>,
    observer: Option<Waker>,
}

impl ConcurrentCallGate {
    fn arm(&self) {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.armed = true;
        state.entered = 0;
    }

    async fn wait_until_entered(&self, expected: usize) {
        poll_fn(|context| {
            let mut state = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.entered == expected {
                Poll::Ready(())
            } else {
                state.observer = Some(context.waker().clone());
                Poll::Pending
            }
        })
        .await;
    }

    fn release(&self) {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.armed = false;
        state.phase += 1;
        state.entered = 0;
        for waker in state.call_wakers.drain(..) {
            waker.wake();
        }
    }
}

impl Middleware for ConcurrentCallGate {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.caller() == &wasm_junction::Caller::Host
            && call.interface() == WRITER
            && call.function() == "write-twice"
        {
            let phase = {
                let mut state = self
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.armed {
                    let phase = state.phase;
                    state.entered += 1;
                    if let Some(waker) = state.observer.take() {
                        waker.wake();
                    }
                    Some(phase)
                } else {
                    None
                }
            };
            if let Some(phase) = phase {
                poll_fn(|context| {
                    let mut state = self
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if state.phase > phase {
                        Poll::Ready(())
                    } else {
                        state.call_wakers.push(context.waker().clone());
                        Poll::Pending
                    }
                })
                .await;
            }
        }
        next.run(call).await
    }
}

impl<E: Engine> Engine for LifecycleTrackingEngine<E> {
    fn provider_interfaces(&self, provider: &str) -> Option<&'static [&'static str]> {
        self.inner.provider_interfaces(provider)
    }

    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> wasm_junction::BoxFuture<'_, Result<Arc<dyn CompiledComponent>, wasm_junction::EngineError>>
    {
        Box::pin(async move {
            let compiled = self.inner.compile(bytes).await?;
            self.compiled.track(&compiled);
            Ok(compiled)
        })
    }
}

impl crate::cycle_b::Host for CycleStub {
    fn recurse(
        &self,
        _context: &wasm_junction::CallContext,
        _depth: u32,
        _max: u32,
    ) -> Result<String, CallError> {
        Ok("stub".to_owned())
    }
}

/// A loaded conformance fixture available for additional engine assertions.
#[derive(Debug)]
pub struct Fixture {
    component: Loaded,
    host: FixtureHost,
    trace: Trace,
}

/// A loaded pair of components for routed-call assertions.
#[derive(Debug)]
pub struct RoutedFixture {
    writer: writer::Writer,
    host: RoutedHost,
    trace: Trace,
}

/// A loaded host-resource component and its provider.
#[derive(Debug)]
pub struct ResourceFixture {
    component: Loaded,
    host: ResourceHost,
    trace: Trace,
}

/// A loaded byte-stream component and its hand-written provider.
#[derive(Debug)]
pub struct StreamFixture {
    component: Loaded,
    host: StreamHost,
    trace: Trace,
}

struct FlushMotd;

impl Middleware for FlushMotd {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let flushes = call.interface() == crate::STREAM_HOST && call.function() == "motd";
        let mut response = next.run(call).await?;
        if flushes && let Some(Val::Stream(stream)) = response.get()?.cloned() {
            response.set(Val::Stream(
                stream.map_chunks_with_flush(|chunk| chunk, || b" Stay curious.".to_vec()),
            ))?;
        }
        Ok(response)
    }
}

impl StreamFixture {
    /// Builds and loads the stream guest with its host and tracer.
    ///
    /// # Errors
    ///
    /// Returns [`FixtureError`] if application construction, inspection, or loading fails.
    pub async fn new(engine: impl Engine + 'static) -> Result<Self, FixtureError> {
        let host = StreamHost::default();
        let trace = Trace::default();
        let app = App::builder()
            .__custom_engine(engine)
            .middleware(trace.clone())
            .middleware(FlushMotd)
            .build()
            .map_err(FixtureError::source)?;
        let component = app
            .load(
                "streams",
                Component::from_bytes(stream_component()).map_err(FixtureError::source)?,
            )
            .link(host.clone().provided())
            .await
            .map_err(FixtureError::source)?;
        Ok(Self {
            component,
            host,
            trace,
        })
    }

    /// Invokes one exported stream fixture function.
    ///
    /// # Errors
    ///
    /// Returns [`CallError`] when middleware, the guest, or its host import traps.
    pub async fn call(&self, function: &str, args: Vals) -> Result<Vals, CallError> {
        self.component.call(STREAM_PROBE, function, args).await
    }
}

impl ResourceFixture {
    /// Builds and loads the resource guest with its host and tracer.
    ///
    /// # Errors
    ///
    /// Returns [`FixtureError`] if application construction, inspection, or loading fails.
    pub async fn new(engine: impl Engine + 'static) -> Result<Self, FixtureError> {
        let host = ResourceHost::default();
        let trace = Trace::default();
        let app = App::builder()
            .__custom_engine(engine)
            .middleware(trace.clone())
            .build()
            .map_err(FixtureError::source)?;
        let component =
            Component::from_bytes(resource_component()).map_err(FixtureError::source)?;
        let component = app
            .load("resource-client", component)
            .link(host.clone().provided())
            .await
            .map_err(FixtureError::source)?;
        Ok(Self {
            component,
            host,
            trace,
        })
    }

    /// Invokes the guest's resource lifecycle scenario.
    ///
    /// # Errors
    ///
    /// Returns [`CallError`] when middleware, the guest, or its host import traps.
    pub async fn run(&self, trap: bool) -> Result<Vals, CallError> {
        self.component
            .call(RESOURCE_CLIENT, "run", vec![Val::Bool(trap)])
            .await
    }

    async fn profile_dropped(&self, id: u32) -> Result<Vals, CallError> {
        let imports = import_dispatcher(&self.component)
            .map_err(|error| CallError::unavailable(error.to_string()))?;
        ImportDispatcher::call(
            &*imports,
            InvocationContext::default(),
            Arc::from("resource-client"),
            Arc::from(RESOURCE_HOST),
            Arc::from("[method]session.profile"),
            vec![Val::Resource(Resource::__borrowed(
                RESOURCE_HOST,
                "session",
                id,
            ))],
        )
        .await
    }
}

impl RoutedFixture {
    /// Builds and loads the writer and translator with their host and tracer.
    ///
    /// # Errors
    ///
    /// Returns [`FixtureError`] if application construction, inspection, or loading fails.
    pub async fn new(engine: impl Engine + 'static) -> Result<Self, FixtureError> {
        let host = RoutedHost::default();
        let trace = Trace::default();
        let app = App::builder()
            .__custom_engine(engine)
            .middleware(trace.clone())
            .build()
            .map_err(FixtureError::source)?;
        let translator =
            Component::from_bytes(translator_component()).map_err(FixtureError::source)?;
        let translator = app
            .load("translator", translator)
            .link(host.clone().provided())
            .await
            .map_err(FixtureError::source)?;
        let writer = app
            .load(
                "writer",
                Component::from_bytes(writer_component()).map_err(FixtureError::source)?,
            )
            .link_component(&translator)
            .await
            .map_err(FixtureError::source)?
            .get::<writer::Writer>()
            .map_err(FixtureError::source)?;
        Ok(Self {
            writer,
            host,
            trace,
        })
    }

    /// Invokes the writer's plain or async function.
    ///
    /// # Errors
    ///
    /// Returns [`CallError`] when middleware or any hop fails.
    pub async fn write(&self, function: &str, text: &str) -> Result<String, CallError> {
        let writer = self.writer.with(SessionId(42));
        match function {
            "write" => writer.write(text).await,
            "write-async" => writer.write_async(text).await,
            _ => Err(CallError::unavailable(format!(
                "writer has no `{function}` function"
            ))),
        }
    }

    /// Returns the host provider called by the translator.
    #[must_use]
    pub const fn host(&self) -> &RoutedHost {
        &self.host
    }

    /// Returns the fixture's tracing middleware.
    #[must_use]
    pub const fn trace(&self) -> &Trace {
        &self.trace
    }
}

impl Fixture {
    /// Builds and loads the notes-summary component with its host and tracer.
    ///
    /// # Errors
    ///
    /// Returns [`FixtureError`] if application construction, component inspection, or loading
    /// fails.
    pub async fn new(engine: impl Engine + 'static) -> Result<Self, FixtureError> {
        Self::build(App::builder().__custom_engine(engine)).await
    }

    /// Builds and loads the notes-summary component with the target's default engine.
    ///
    /// # Errors
    ///
    /// Returns [`FixtureError`] if no default engine is enabled or setup and loading fail.
    pub async fn with_default_engine() -> Result<Self, FixtureError> {
        Self::build(App::builder()).await
    }

    async fn build(builder: wasm_junction::AppBuilder) -> Result<Self, FixtureError> {
        let host = FixtureHost::default();
        let trace = Trace::default();
        let app = builder
            .middleware(trace.clone())
            .build()
            .map_err(FixtureError::source)?;
        let component = Component::from_bytes(component()).map_err(FixtureError::source)?;
        let component = app
            .load("summarizer", component)
            .link(host.clone().provided())
            .await
            .map_err(FixtureError::source)?;
        Ok(Self {
            component,
            host,
            trace,
        })
    }

    /// Invokes a fixture export through the application dispatcher.
    ///
    /// # Errors
    ///
    /// Returns [`CallError`] when middleware, the guest, or its host import traps.
    pub async fn call(&self, function: &str, args: Vals) -> Result<Vals, CallError> {
        self.component.call(SUMMARIZER, function, args).await
    }

    /// Returns the host used by this fixture.
    #[must_use]
    pub const fn host(&self) -> &FixtureHost {
        &self.host
    }

    /// Returns the fixture's tracing middleware.
    #[must_use]
    pub const fn trace(&self) -> &Trace {
        &self.trace
    }
}

/// Runs the successful notes-summary scenario and checks its result and exact trace.
///
/// Engine crates call this from their conformance test, then use the returned fixture for
/// engine-specific assertions.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup, invocation, output, or tracing differs from the contract.
pub async fn run(engine: impl Engine + 'static) -> Result<Fixture, FixtureError> {
    check_fixture(Fixture::new(engine).await?).await
}

/// Runs the notes-summary scenario with the target's default engine.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup, invocation, output, or tracing differs from the contract.
pub async fn run_default() -> Result<Fixture, FixtureError> {
    check_fixture(Fixture::with_default_engine().await?).await
}

/// Checks that a consent gate releases the selected call before it reaches its provider.
///
/// # Errors
///
/// Returns [`FixtureError`] if the provider runs before release or the call does not resume.
pub async fn run_consent_gate(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let gate = ConsentGate::new(crate::NOTES, "read");
    let host = FixtureHost::default();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(gate.clone())
        .build()
        .map_err(FixtureError::source)?;
    let summarizer = app
        .load("summarizer", reload_component(component())?)
        .link(host.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    gate.park_next().map_err(FixtureError::source)?;
    let call = summarizer.call(SUMMARIZER, "summarize", vec![Val::from("daily")]);
    let mut call = std::pin::pin!(call);
    expect_pending(call.as_mut(), "consent release").await?;
    gate.wait_until_entered().await;
    if host.reads() != 0 {
        return Err(FixtureError::new("provider ran before consent release"));
    }
    gate.release();
    call.await.map_err(FixtureError::source)?;
    if host.reads() != 1 {
        return Err(FixtureError::new(
            "released call did not reach its provider",
        ));
    }
    Ok(())
}

async fn check_fixture(fixture: Fixture) -> Result<Fixture, FixtureError> {
    let handle = fixture
        .component
        .get::<summarizer::Summarizer>()
        .map_err(FixtureError::source)?;
    let result = handle
        .summarize("daily")
        .await
        .map_err(FixtureError::source)?;
    if result != Ok(summary()) {
        return Err(FixtureError::new(format!(
            "unexpected summary result: {result:?}"
        )));
    }
    let expected = EXPECTED_TRACE
        .iter()
        .map(|entry| (*entry).to_owned())
        .collect::<Vec<_>>();
    if fixture.trace.entries() != expected {
        return Err(FixtureError::new(format!(
            "unexpected trace: {:#?}",
            fixture.trace.entries()
        )));
    }
    Ok(fixture)
}

/// Runs plain and async calls through two components and checks their exact trace.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup, invocation, output, caller, or tracing differs.
pub async fn run_routed(engine: impl Engine + 'static) -> Result<RoutedFixture, FixtureError> {
    let fixture = RoutedFixture::new(engine).await?;
    for (function, expected) in [
        (
            "write",
            "host[session=42, hop=writer-to-translator]: hello #1",
        ),
        (
            "write-async",
            "host[session=42, hop=writer-to-translator]: async #1",
        ),
    ] {
        let input = function.strip_prefix("write-").unwrap_or("hello");
        let output = fixture
            .write(function, input)
            .await
            .map_err(FixtureError::source)?;
        if output != expected {
            return Err(FixtureError::new(format!("unexpected output: {output}")));
        }
    }
    let callers = fixture.host.callers();
    let translator = wasm_junction::Caller::Component(Arc::from("translator"));
    if callers != [translator.clone(), translator] {
        return Err(FixtureError::new(format!(
            "unexpected callers: {callers:?}"
        )));
    }
    let expected = EXPECTED_ROUTED_TRACE
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    if fixture.trace.entries() != expected {
        return Err(FixtureError::new(format!(
            "unexpected routed trace: {:#?}",
            fixture.trace.entries()
        )));
    }
    Ok(fixture)
}

/// Checks exact host-resource calls and drop events, then cleanup after a guest trap.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup, invocation, tracing, or resource cleanup differs.
pub async fn run_resources(engine: impl Engine + 'static) -> Result<ResourceFixture, FixtureError> {
    let fixture = ResourceFixture::new(engine).await?;
    let output = fixture.run(false).await.map_err(FixtureError::source)?;
    if output != [Val::from("profile:Ada")] {
        return Err(FixtureError::new(format!(
            "unexpected resource output: {output:?}"
        )));
    }
    if fixture.host.active_resources() != 0 {
        return Err(FixtureError::new("normal resource invocation leaked"));
    }
    if fixture.trace.entries() != EXPECTED_RESOURCE_TRACE {
        return Err(FixtureError::new(format!(
            "unexpected resource trace: {:#?}",
            fixture.trace.entries()
        )));
    }
    if fixture.profile_dropped(0).await.is_ok() {
        return Err(FixtureError::new("normal resource invocation leaked"));
    }

    fixture.trace.clear();
    let error = match fixture.run(true).await {
        Ok(output) => {
            return Err(FixtureError::new(format!(
                "resource trap scenario returned {output:?}"
            )));
        }
        Err(error) => error,
    };
    if error.kind() != CallErrorKind::Trap {
        return Err(FixtureError::new(format!(
            "unexpected resource failure: {error}"
        )));
    }
    if fixture.host.active_resources() != 0 {
        return Err(FixtureError::new("trapped resource invocation leaked"));
    }
    if fixture.profile_dropped(1).await.is_ok() {
        return Err(FixtureError::new("trapped resource invocation leaked"));
    }
    Ok(fixture)
}

/// Checks that a failed import defers an owned resource drop to invocation cleanup.
///
/// # Errors
///
/// Returns [`FixtureError`] if the refusal, cleanup, or exact lifecycle trace differs.
pub async fn run_resource_refusal(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let fixture = ResourceFixture::new(engine).await?;
    let error = match fixture
        .component
        .call(RESOURCE_CLIENT, "drop-after-refusal", Vec::new())
        .await
    {
        Ok(output) => {
            return Err(FixtureError::new(format!(
                "resource refusal scenario returned {output:?}"
            )));
        }
        Err(error) => error,
    };
    if error.kind() != CallErrorKind::Refused || error.to_string() != "resource profile refused" {
        return Err(FixtureError::new(format!(
            "unexpected resource refusal: {error}"
        )));
    }
    if fixture.host.active_resources() != 0 {
        return Err(FixtureError::new("refused resource invocation leaked"));
    }
    if fixture.trace.entries() != EXPECTED_RESOURCE_REFUSAL_TRACE {
        return Err(FixtureError::new(format!(
            "unexpected refused resource trace: {:#?}",
            fixture.trace.entries()
        )));
    }
    Ok(())
}

/// Checks that a host can lend an owned resource to another component.
///
/// # Errors
///
/// Returns [`FixtureError`] if the second component cannot use the host-owned resource.
pub async fn run_host_owned_resource_lending(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let (component_a, component_b, host) = shared_resource_app(engine).await?;
    let output = component_a
        .call(RESOURCE_CLIENT, "return-sessions", Vec::new())
        .await
        .map_err(FixtureError::source)?;
    let [Val::List(resources)] = output.as_slice() else {
        return Err(FixtureError::new("component A returned no resource list"));
    };
    let Some(Val::Resource(resource)) = resources.first() else {
        return Err(FixtureError::new("component A returned no resource"));
    };
    let borrowed = resource.borrow();
    let output = component_b
        .call(RESOURCE_CLIENT, "inspect", vec![Val::Resource(borrowed)])
        .await
        .map_err(FixtureError::source)?;
    if output != [Val::from("profile:Ada")] || host.active_resources() != 2 {
        return Err(FixtureError::new(format!(
            "unexpected host-owned resource lending result: {output:?}"
        )));
    }
    Ok(())
}

/// Checks that a guest cannot use a resource handle it was never given.
///
/// Wasmtime executes this assertion; jco only compile-checks the fixture.
///
/// # Errors
///
/// Returns [`FixtureError`] if an unheld guest handle reaches the provider.
pub async fn run_guest_resource_forgery(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let (app, host, provider) = app_with_resource_host(engine)?;
    let component =
        Component::from_bytes(resource_forger_component()).map_err(FixtureError::source)?;
    let component = app
        .load("resource-forger", component)
        .link(provider)
        .await
        .map_err(FixtureError::source)?;
    expect_engine_rejection(
        component.call(RESOURCE_FORGER, "forge", Vec::new()).await,
        "guest method call with an unheld resource handle",
    )?;
    if host.profile_calls() != 0 || host.active_resources() != 0 {
        return Err(FixtureError::new(format!(
            "forged resource call reached the provider: {} profile calls, {} active resources",
            host.profile_calls(),
            host.active_resources()
        )));
    }
    Ok(())
}

async fn shared_resource_app(
    engine: impl Engine + 'static,
) -> Result<(Loaded, Loaded, ResourceHost), FixtureError> {
    let (app, host, provider) = app_with_resource_host(engine)?;
    let component = Component::from_bytes(resource_component()).map_err(FixtureError::source)?;
    let first = app
        .load("resource-client-a", component.clone())
        .link(provider.clone())
        .await
        .map_err(FixtureError::source)?;
    let second = app
        .load("resource-client-b", component)
        .link(provider)
        .await
        .map_err(FixtureError::source)?;
    Ok((first, second, host))
}

fn app_with_resource_host(
    engine: impl Engine + 'static,
) -> Result<(App, ResourceHost, Provided), FixtureError> {
    let host = ResourceHost::default();
    let app = App::builder()
        .__custom_engine(engine)
        .build()
        .map_err(FixtureError::source)?;
    let provider = host.clone().provided();
    Ok((app, host, provider))
}

fn expect_engine_rejection(
    result: Result<Vals, CallError>,
    what: &str,
) -> Result<(), FixtureError> {
    match result {
        Ok(output) => Err(FixtureError::new(format!(
            "engine accepted {what}: {output:?}"
        ))),
        Err(error) if error.kind() == CallErrorKind::Trap => Ok(()),
        Err(error) => Err(FixtureError::new(format!(
            "unexpected rejection for {what}: {error}"
        ))),
    }
}

/// Checks byte streams in both directions and their exact lifecycle trace.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup, invocation, bytes, or tracing differs.
pub async fn run_streams(engine: impl Engine + 'static) -> Result<StreamFixture, FixtureError> {
    let fixture = StreamFixture::new(engine).await?;
    let output = fixture
        .call("motd", Vec::new())
        .await
        .map_err(FixtureError::source)?;
    if output != [Val::from("Have a good day. Stay curious.")] {
        return Err(FixtureError::new(format!("unexpected motd: {output:?}")));
    }
    fixture
        .call("audit", Vec::new())
        .await
        .map_err(FixtureError::source)?;
    if fixture.host.audit() != b"opened note\n" {
        return Err(FixtureError::new("unexpected audit bytes"));
    }
    if fixture.trace.entries() != EXPECTED_STREAM_TRACE {
        return Err(FixtureError::new(format!(
            "unexpected stream trace: {:#?}",
            fixture.trace.entries()
        )));
    }
    let bytes = vec![0, 1, 127, 255];
    let output = fixture
        .call("echo-bytes", vec![Val::Bytes(bytes.clone())])
        .await
        .map_err(FixtureError::source)?;
    if output != [Val::Bytes(bytes)] {
        return Err(FixtureError::new(format!(
            "unexpected byte-list round trip: {output:?}"
        )));
    }
    let output = fixture
        .call("echo-bytes", vec![Val::Bytes(Vec::new())])
        .await
        .map_err(FixtureError::source)?;
    if output != [Val::Bytes(Vec::new())] {
        return Err(FixtureError::new(format!(
            "unexpected empty byte-list round trip: {output:?}"
        )));
    }
    Ok(fixture)
}

/// Runs a pinned call while a replacement generation begins serving new calls.
///
/// # Errors
///
/// Returns [`FixtureError`] when setup, reload behavior, output, or tracing differs.
pub async fn run_reload(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let trace = Trace::with_lifecycle();
    let fixture = load_reload_pair(engine, trace.clone()).await?;
    let greeter = fixture
        .greeter
        .get::<ReloadGreeter>()
        .map_err(FixtureError::source)?;
    pin_and_switch(&fixture.host, &greeter, &fixture.greeter, &fixture.writer).await?;
    if trace.entries() != crate::EXPECTED_PINNED_RELOAD_TRACE {
        return Err(FixtureError::new(format!(
            "unexpected pinned reload trace: {:#?}",
            trace.entries()
        )));
    }
    Ok(())
}

/// Checks that a failed reload batch changes no target before a corrected batch succeeds.
///
/// # Errors
///
/// Returns [`FixtureError`] when the mismatch is misclassified, either old generation changes,
/// a reload event escapes, or the corrected batch fails.
pub async fn run_reload_all_atomicity(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let trace = Trace::with_lifecycle();
    let fixture = load_reload_pair(engine, trace.clone()).await?;
    trace.clear();

    let Err(error) = fixture
        .app
        .reload_all([
            fixture
                .greeter
                .reload(reload_component(reload_v2_component())?),
            fixture
                .writer
                .reload(reload_component(reload_shape_writer_component())?),
        ])
        .await
    else {
        return Err(FixtureError::new(
            "mismatched reload batch unexpectedly succeeded",
        ));
    };
    if !matches!(error, LifecycleError::SignatureMismatch { .. }) {
        return Err(FixtureError::new(format!(
            "mismatched reload batch returned the wrong error: {error}"
        )));
    }
    expect_call(
        &fixture.greeter,
        RELOAD_GREETER,
        "greet",
        "Ada",
        "v1: hello, Ada",
    )
    .await?;
    expect_call(
        &fixture.writer,
        RELOAD_WRITER,
        "write",
        "Lin",
        "v1: hello, Lin",
    )
    .await?;
    if trace
        .entries()
        .iter()
        .any(|entry| entry.starts_with("reload "))
    {
        return Err(FixtureError::new("failed reload batch emitted an event"));
    }

    fixture
        .app
        .reload_all([
            fixture
                .greeter
                .reload(reload_component(reload_shape_component())?),
            fixture
                .writer
                .reload(reload_component(reload_shape_writer_component())?),
        ])
        .await
        .map_err(FixtureError::source)
}

/// Reloads a routed target while its caller is between two imported calls.
///
/// # Errors
///
/// Returns [`FixtureError`] when either hop observes the wrong generation or tracing differs.
pub async fn run_reload_between_imports(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let trace = Trace::with_lifecycle();
    let fixture = load_reload_pair(engine, trace.clone()).await?;
    reload_between_writer_imports(&fixture.host, &fixture.greeter, &fixture.writer).await?;
    if trace.entries() != EXPECTED_RELOAD_TRACE {
        return Err(FixtureError::new(format!(
            "unexpected mid-call reload trace: {:#?}",
            trace.entries()
        )));
    }
    Ok(())
}

/// Reuses a caller's name while its old generation is between imported calls.
///
/// # Errors
///
/// Returns [`FixtureError`] if the old call reaches the replacement component's links or reports
/// an error that does not identify the unloaded caller.
pub async fn run_name_reuse_during_call(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let fixture = load_reload_pair(engine, Trace::default()).await?;
    let result = across_writer_gate(&fixture, async {
        fixture
            .writer
            .unload()
            .force()
            .await
            .map_err(FixtureError::source)?;
        fixture
            .app
            .load("writer", reload_component(reload_writer_component())?)
            .link(fixture.host.clone().provided())
            .link_component(&fixture.greeter)
            .await
            .map_err(FixtureError::source)?;
        Ok(())
    })
    .await?;
    expect_unavailable(result, &["writer", "was unloaded"])
}

/// Resolves a pinned caller's later import after its own reload or unload.
///
/// A reload that keeps the import serves it through the current link; a reload that drops it, or
/// an unload, fails the import as Unavailable naming the interface and the cause.
///
/// # Errors
///
/// Returns [`FixtureError`] if a kept import fails, or a pruned or unloaded import is reported
/// any other way.
pub async fn run_pinned_caller_imports(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let fixture = load_reload_pair(engine, Trace::default()).await?;
    let kept = across_writer_gate(&fixture, async {
        fixture
            .writer
            .reload(reload_component(reload_writer_component())?)
            .await
            .map_err(FixtureError::source)
    })
    .await?;
    expect_values(kept, "v1: hello, Lin; v1: hello, Lin")?;

    let pruned = across_writer_gate(&fixture, async {
        fixture
            .writer
            .reload(reload_component(reload_breaking_component())?)
            .await
            .map_err(FixtureError::source)
    })
    .await?;
    expect_unavailable(pruned, &[RELOAD_GREETER, "reloaded without"])?;

    fixture
        .writer
        .reload(reload_component(reload_writer_component())?)
        .link(fixture.host.clone().provided())
        .link_component(&fixture.greeter)
        .await
        .map_err(FixtureError::source)?;
    let unloaded = across_writer_gate(&fixture, async {
        fixture
            .writer
            .unload()
            .force()
            .await
            .map_err(FixtureError::source)
    })
    .await?;
    expect_unavailable(unloaded, &[RELOAD_GREETER, "was unloaded"])
}

async fn across_writer_gate(
    fixture: &ReloadFixture,
    change: impl Future<Output = Result<(), FixtureError>>,
) -> Result<Result<Vals, CallError>, FixtureError> {
    fixture.host.reset().map_err(FixtureError::source)?;
    let across = fixture
        .writer
        .call(RELOAD_WRITER, "write-across-reload", vec![Val::from("Lin")]);
    let mut across = std::pin::pin!(across);
    expect_pending(across.as_mut(), "writer gate").await?;
    fixture.host.wait_until_entered().await;
    change.await?;
    fixture.host.release();
    Ok(across.await)
}

/// Checks typed handles across compatible and forced breaking reloads.
///
/// # Errors
///
/// Returns [`FixtureError`] when handle discovery, dispatch, or breaking-reload behavior differs, or
/// a stale handle reaches or blocks a component that reuses its name.
pub async fn run_typed_handles(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let host = FixtureHost::default();
    let app = App::builder()
        .__custom_engine(engine)
        .build()
        .map_err(FixtureError::source)?;
    let notes = app
        .load("notes", reload_component(component())?)
        .link(host.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    let summary = notes
        .get::<summarizer::Summarizer>()
        .map_err(FixtureError::source)?;
    let summaries = app.all::<summarizer::Summarizer>();
    if summaries.len() != 1 {
        return Err(FixtureError::new(format!(
            "expected one summaries handle, found {}",
            summaries.len()
        )));
    }
    expect_summary(&summary).await?;
    for _ in 0..2 {
        notes
            .reload(reload_component(component())?)
            .await
            .map_err(FixtureError::source)?;
        expect_summary(&summary).await?;
    }

    let breaking = reload_component(reload_breaking_component())?;
    if !matches!(
        notes.reload(breaking.clone()).await,
        Err(LifecycleError::InUse { .. })
    ) {
        return Err(FixtureError::new(
            "typed handles did not prevent a breaking reload",
        ));
    }
    notes
        .reload(breaking)
        .force()
        .await
        .map_err(FixtureError::source)?;
    expect_unavailable_summary(&summary).await?;
    expect_unavailable_summary(&summaries[0].1).await?;
    if !matches!(
        notes.get::<summarizer::Summarizer>(),
        Err(wasm_junction::LookupError::MissingExport { .. })
    ) {
        return Err(FixtureError::new(
            "typed lookup did not report the removed export",
        ));
    }

    notes
        .reload(reload_component(component())?)
        .link(host.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    expect_summary(&summary).await?;
    drop(summary);
    drop(summaries);
    notes
        .reload(reload_component(reload_breaking_component())?)
        .await
        .map_err(|error| {
            FixtureError::new(format!("released handle still blocked reload: {error}"))
        })?;
    expect_stale_handle_ignores_reused_name(&app, &host).await
}

async fn expect_stale_handle_ignores_reused_name(
    app: &App,
    host: &FixtureHost,
) -> Result<(), FixtureError> {
    let load = async || {
        app.load("journal", reload_component(component())?)
            .link(host.clone().provided())
            .await
            .map_err(FixtureError::source)
    };
    let old = load().await?;
    let stale = old
        .get::<summarizer::Summarizer>()
        .map_err(FixtureError::source)?;
    old.unload().force().await.map_err(FixtureError::source)?;
    let newcomer = load().await?;
    match stale.summarize("daily").await {
        Err(error)
            if error.kind() == CallErrorKind::Unavailable
                && error.to_string().contains("was unloaded") => {}
        other => {
            return Err(FixtureError::new(format!(
                "stale handle reached the reused name: {other:?}"
            )));
        }
    }
    newcomer
        .reload(reload_component(reload_breaking_component())?)
        .await
        .map_err(|error| {
            FixtureError::new(format!(
                "stale handle blocked the newcomer's reload: {error}"
            ))
        })?;
    newcomer.unload().await.map_err(FixtureError::source)
}

/// Checks reloads that keep an interface name while changing one function's WIT shape.
///
/// # Errors
///
/// Returns [`FixtureError`] if an unforced reload succeeds, a forced stale call traps, or an
/// in-flight call leaves its original generation.
pub async fn run_reload_function_shape_change(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let trace = Trace::with_lifecycle();
    let host = ReloadHost::default();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .build()
        .map_err(FixtureError::source)?;
    let greeter = app
        .load("greeter", reload_component(reload_v1_component())?)
        .link(host.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    let writer = app
        .load("writer", reload_component(reload_writer_component())?)
        .link(host.clone().provided())
        .link_component(&greeter)
        .await
        .map_err(FixtureError::source)?;
    let handle = greeter
        .get::<ReloadGreeter>()
        .map_err(FixtureError::source)?;
    trace.clear();
    let slow = greeter.call(RELOAD_GREETER, "greet-slow", vec![Val::from("Ada")]);
    let mut slow = std::pin::pin!(slow);
    expect_pending(slow.as_mut(), "old generation gate").await?;
    host.wait_until_entered().await;

    let replacement = reload_component(reload_shape_component())?;
    if !matches!(
        greeter.reload(replacement.clone()).await,
        Err(LifecycleError::InUse { .. })
    ) {
        return Err(FixtureError::new(
            "function-shape reload did not name live dependents",
        ));
    }
    if trace
        .entries()
        .iter()
        .any(|entry| entry.starts_with("reload "))
    {
        return Err(FixtureError::new("failed shape reload emitted an event"));
    }
    greeter
        .reload(replacement)
        .force()
        .await
        .map_err(FixtureError::source)?;
    host.release();
    expect_values(slow.await, "v1: hello, Ada")?;

    let writer_error = writer
        .call(RELOAD_WRITER, "write", vec![Val::from("Lin")])
        .await
        .expect_err("stale component link unexpectedly succeeded");
    if writer_error.kind() != CallErrorKind::Unavailable
        || !writer_error.to_string().contains("greet")
    {
        return Err(FixtureError::new(format!(
            "stale component link returned an unclear error: {writer_error}"
        )));
    }
    let handle_error = handle
        .greet("Lin")
        .await
        .expect_err("stale typed handle unexpectedly succeeded");
    if handle_error.kind() != CallErrorKind::Unavailable
        || !handle_error.to_string().contains("greet")
    {
        return Err(FixtureError::new(format!(
            "stale typed handle returned an unclear error: {handle_error}"
        )));
    }
    let dropped_error = handle
        .greet_slow("Lin")
        .await
        .expect_err("dropped handle function unexpectedly succeeded");
    if dropped_error.kind() != CallErrorKind::Unavailable
        || !dropped_error.to_string().contains("greet-slow")
    {
        return Err(FixtureError::new(format!(
            "dropped handle function returned an unclear error: {dropped_error}"
        )));
    }
    Ok(())
}

/// Forces a breaking target reload, then heals its dangling dependent.
///
/// # Errors
///
/// Returns [`FixtureError`] when the dependent, unload, relink, or healing behavior differs.
pub async fn run_forced_break_and_heal(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let fixture = load_reload_pair(engine, Trace::default()).await?;
    force_break_and_heal(&fixture.host, &fixture.greeter, &fixture.writer).await
}

/// Checks reachable reload failures preserve the old generation and its links.
///
/// # Errors
///
/// Returns [`FixtureError`] if a failure changes dispatch, typed lookup, tracing, or recovery.
pub async fn run_failed_reloads(
    engine: impl Engine + 'static,
    invalid: Component,
    foreign_engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let trace = Trace::with_lifecycle();
    let host = ReloadHost::default();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .build()
        .map_err(FixtureError::source)?;
    let greeter = app
        .load("greeter", reload_component(reload_v1_component())?)
        .link(host.provided())
        .await
        .map_err(FixtureError::source)?;
    trace.clear();

    if !matches!(
        greeter.reload(invalid).await,
        Err(LifecycleError::Compile(_))
    ) {
        return Err(FixtureError::new(
            "engine-invalid replacement did not fail compilation",
        ));
    }
    assert_reload_unchanged(&greeter, &trace).await?;

    if !matches!(
        greeter
            .reload(reload_component(reload_writer_component())?)
            .await,
        Err(LifecycleError::MissingImports(_))
    ) {
        return Err(FixtureError::new(
            "replacement with a new import did not report missing imports",
        ));
    }
    assert_reload_unchanged(&greeter, &trace).await?;

    if !matches!(
        greeter
            .reload(reload_component(crate::owned_resource_component())?)
            .await,
        Err(LifecycleError::ResourceExports(_))
    ) {
        return Err(FixtureError::new(
            "replacement with a resource export returned the wrong error",
        ));
    }
    assert_reload_unchanged(&greeter, &trace).await?;

    let foreign_host = ReloadHost::default();
    let foreign_app = App::builder()
        .__custom_engine(foreign_engine)
        .build()
        .map_err(FixtureError::source)?;
    let foreign = foreign_app
        .load("foreign", reload_component(reload_v2_component())?)
        .link(foreign_host.provided())
        .await
        .map_err(FixtureError::source)?;
    if !matches!(
        greeter
            .reload(reload_component(reload_writer_component())?)
            .link_component(&foreign)
            .await,
        Err(LifecycleError::ForeignApp { .. })
    ) {
        return Err(FixtureError::new(
            "replacement with a foreign link returned the wrong error",
        ));
    }
    assert_reload_unchanged(&greeter, &trace).await?;

    greeter
        .reload(reload_component(reload_v2_component())?)
        .await
        .map_err(FixtureError::source)?;
    expect_call(&greeter, RELOAD_GREETER, "greet", "Ada", "v2: hello, Ada").await
}

async fn assert_reload_unchanged(greeter: &Loaded, trace: &Trace) -> Result<(), FixtureError> {
    expect_call(greeter, RELOAD_GREETER, "greet", "Ada", "v1: hello, Ada").await?;
    let handle = greeter
        .get::<ReloadGreeter>()
        .map_err(FixtureError::source)?;
    drop(handle);
    if trace
        .entries()
        .iter()
        .any(|entry| entry.starts_with("reload "))
    {
        return Err(FixtureError::new("failed reload emitted an event"));
    }
    Ok(())
}

struct ReloadFixture {
    app: App,
    host: ReloadHost,
    greeter: Loaded,
    writer: Loaded,
}

async fn load_reload_pair(
    engine: impl Engine + 'static,
    trace: Trace,
) -> Result<ReloadFixture, FixtureError> {
    let host = ReloadHost::default();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace)
        .build()
        .map_err(FixtureError::source)?;
    let greeter = app
        .load("greeter", reload_component(reload_v1_component())?)
        .link(host.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    let writer = app
        .load("writer", reload_component(reload_writer_component())?)
        .link(host.clone().provided())
        .link_component(&greeter)
        .await
        .map_err(|error| FixtureError::new(format!("writer load failed: {error}")))?;
    Ok(ReloadFixture {
        app,
        host,
        greeter,
        writer,
    })
}

async fn pin_and_switch(
    host: &ReloadHost,
    greeter: &ReloadGreeter,
    loaded_greeter: &Loaded,
    loaded_writer: &Loaded,
) -> Result<(), FixtureError> {
    let slow = greeter.greet_slow("Ada");
    let mut slow = std::pin::pin!(slow);
    poll_fn(|context| match slow.as_mut().poll(context) {
        Poll::Pending => Poll::Ready(Ok(())),
        Poll::Ready(result) => Poll::Ready(Err(FixtureError::new(format!(
            "slow call completed before reload: {result:?}"
        )))),
    })
    .await?;
    host.wait_until_entered().await;

    loaded_greeter
        .reload(reload_component(reload_v2_component())?)
        .await
        .map_err(FixtureError::source)?;
    expect_call(
        loaded_greeter,
        RELOAD_GREETER,
        "greet",
        "Bob",
        "v2: hello, Bob",
    )
    .await?;
    expect_call(
        loaded_writer,
        RELOAD_WRITER,
        "write",
        "Lin",
        "v2: hello, Lin",
    )
    .await?;
    host.release();
    if slow.await.map_err(FixtureError::source)? != "v1: hello, Ada" {
        return Err(FixtureError::new("slow call did not finish on v1"));
    }
    Ok(())
}

async fn reload_between_writer_imports(
    host: &ReloadHost,
    loaded_greeter: &Loaded,
    loaded_writer: &Loaded,
) -> Result<(), FixtureError> {
    host.reset().map_err(FixtureError::source)?;
    let across = loaded_writer.call(RELOAD_WRITER, "write-across-reload", vec![Val::from("Lin")]);
    let mut across = std::pin::pin!(across);
    expect_pending(across.as_mut(), "writer gate").await?;
    host.wait_until_entered().await;
    loaded_greeter
        .reload(reload_component(reload_v2_component())?)
        .await
        .map_err(|error| FixtureError::new(format!("mid-call reload failed: {error}")))?;
    host.release();
    expect_values(across.await, "v1: hello, Lin; v2: hello, Lin")?;
    Ok(())
}

async fn force_break_and_heal(
    host: &ReloadHost,
    loaded_greeter: &Loaded,
    loaded_writer: &Loaded,
) -> Result<(), FixtureError> {
    let breaking = reload_component(reload_breaking_component())?;
    loaded_greeter
        .reload(breaking)
        .force()
        .await
        .map_err(|error| FixtureError::new(format!("forced break failed: {error}")))?;
    let Err(error) = loaded_writer
        .call(RELOAD_WRITER, "write", vec![Val::from("Eve")])
        .await
    else {
        return Err(FixtureError::new("dependent call unexpectedly succeeded"));
    };
    if error.kind() != CallErrorKind::Unavailable || !error.to_string().contains("greeter") {
        return Err(FixtureError::new(format!(
            "unclear dependent error: {error}"
        )));
    }
    let Err(error) = loaded_writer.relink_component(loaded_greeter) else {
        return Err(FixtureError::new(
            "relink to the broken generation unexpectedly succeeded",
        ));
    };
    if !matches!(error, LifecycleError::NoMatchingImports { .. }) {
        return Err(FixtureError::new(format!(
            "broken relink returned the wrong error: {error}"
        )));
    }
    let Err(error) = loaded_greeter.unload().await else {
        return Err(FixtureError::new(
            "dangling dependent allowed an unforced unload",
        ));
    };
    if !matches!(error, LifecycleError::InUse { .. }) {
        return Err(FixtureError::new(format!(
            "dangling dependent returned the wrong error: {error}"
        )));
    }
    loaded_greeter
        .reload(reload_component(crate::reload_v3_component())?)
        .link(host.clone().provided())
        .await
        .map_err(|error| FixtureError::new(format!("healing reload failed: {error}")))?;
    expect_call(
        loaded_greeter,
        RELOAD_GREETER,
        "greet",
        "Healed",
        "v3: hello, Healed",
    )
    .await?;
    expect_call(
        loaded_writer,
        RELOAD_WRITER,
        "write",
        "Lin",
        "v3: hello, Lin",
    )
    .await?;
    Ok(())
}

/// Runs live provider and component relinks across suspension and call boundaries.
///
/// # Errors
///
/// Returns [`FixtureError`] when a relink changes an in-flight hop, misses a later hop, or fails
/// to revoke the provider.
pub async fn run_relink(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let guest_gate = ConsentGate::new("example:keys/gate@0.1.0", "wait");
    let sign_gate = ConsentGate::new(KEY_STORE, "sign");
    let trace = Trace::with_lifecycle();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .middleware(guest_gate.clone())
        .middleware(sign_gate.clone())
        .build()
        .map_err(FixtureError::source)?;
    let key_1 = KeyStore::new("key-1");
    let key_2 = KeyStore::new("key-2");
    let summariser = app
        .load(
            "summariser",
            Component::from_bytes(relink_summariser_component()).map_err(FixtureError::source)?,
        )
        .link(OpenGate.provided())
        .link(key_1.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    let deepl_host = RoutedHost::default();
    let google_host = RoutedHost::default();
    let deepl = app
        .load("deepl", reload_component(translator_component())?)
        .link(deepl_host.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    let google = app
        .load("google", reload_component(translator_component())?)
        .link(google_host.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    let writer = app
        .load("writer", reload_component(writer_component())?)
        .link_component(&deepl)
        .await
        .map_err(FixtureError::source)?;
    trace.clear();

    guest_gate.park_next().map_err(FixtureError::source)?;
    let first = summariser.call(KEY_SUMMARIES, "summarize", vec![Val::from("note")]);
    let mut first = std::pin::pin!(first);
    expect_pending(first.as_mut(), "guest gate").await?;
    guest_gate.wait_until_entered().await;
    summariser
        .relink(key_2.clone().provided())
        .map_err(FixtureError::source)?;
    guest_gate.release();
    expect_values(first.await, "key-1:note,key-2:note")?;

    sign_gate.park_next().map_err(FixtureError::source)?;
    let parked = summariser.call(KEY_SUMMARIES, "summarize", vec![Val::from("note")]);
    let mut parked = std::pin::pin!(parked);
    expect_pending(parked.as_mut(), "signing hop").await?;
    sign_gate.wait_until_entered().await;
    summariser
        .relink(key_1.clone().provided())
        .map_err(FixtureError::source)?;
    sign_gate.release();
    expect_values(parked.await, "key-2:note,key-1:note")?;

    expect_values(
        writer
            .call(crate::WRITER, "write", vec![Val::from("draft")])
            .await,
        "host: draft #1",
    )?;
    writer
        .relink_component(&google)
        .map_err(FixtureError::source)?;
    expect_values(
        writer
            .call(crate::WRITER, "write", vec![Val::from("draft")])
            .await,
        "host: draft #1",
    )?;
    if deepl_host.callers() != [wasm_junction::Caller::Component(Arc::from("deepl"))]
        || google_host.callers() != [wasm_junction::Caller::Component(Arc::from("google"))]
    {
        return Err(FixtureError::new(
            "component relink did not switch the writer's translator",
        ));
    }
    if trace.entries() != crate::EXPECTED_RELINK_TRACE {
        return Err(FixtureError::new(format!(
            "unexpected relink trace: {:#?}",
            trace.entries()
        )));
    }
    Ok(())
}

/// Signs, reopens, drops and keeps a host session across the signer's gate.
///
/// # Errors
///
/// Returns [`FixtureError`] if a session misses its provider, or a drop is lost or repeated.
pub async fn run_session_signing(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let trace = Trace::default();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .build()
        .map_err(FixtureError::source)?;
    let keys = SessionKeys::new("key-1");
    let signer = load_session_signer(&app, "signer", &keys).await?;
    expect_values(
        signer
            .call(SESSION_CLIENT, "sign-across-gate", vec![Val::from("note")])
            .await,
        "key-1:note",
    )?;
    expect_values(
        signer
            .call(
                SESSION_CLIENT,
                "reopen-across-gate",
                vec![Val::from("note")],
            )
            .await,
        "key-1:note",
    )?;
    for function in ["drop-across-gate", "keep-across-gate"] {
        signer
            .call(SESSION_CLIENT, function, Vec::new())
            .await
            .map_err(FixtureError::source)?;
    }
    expect_sessions(&keys, [5, 2, 5])?;
    expect_resource_drops(&trace, 5)
}

/// Relinks a signer's session keys while it and another component hold sessions with equal ids.
///
/// # Errors
///
/// Returns [`FixtureError`] if a held session's method or drop reaches the new provider, a drop is
/// lost or repeated, or the other component's session is touched.
pub async fn run_session_bound_to_issuer(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let signer_gate = ConsentGate::new(KEY_GATE, "wait");
    let other_gate = ConsentGate::new(KEY_GATE, "wait");
    let trace = Trace::default();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .middleware(signer_gate.clone())
        .middleware(other_gate.clone())
        .build()
        .map_err(FixtureError::source)?;
    let (key_1, key_2) = (SessionKeys::new("key-1"), SessionKeys::new("key-2"));
    let (key_1_link, key_2_link) = (key_1.clone().provided(), key_2.clone().provided());
    let signer = app
        .load("signer", reload_component(session_signer_component())?)
        .link(OpenGate.provided())
        .link(key_1_link.clone())
        .await
        .map_err(FixtureError::source)?;
    let other = load_session_signer(&app, "other", &key_2).await?;
    other
        .relink(key_2_link.clone())
        .map_err(FixtureError::source)?;

    for (function, args) in [
        ("sign-across-gate", vec![Val::from("note")]),
        ("drop-across-gate", Vec::new()),
        ("keep-across-gate", Vec::new()),
    ] {
        signer_gate.park_next().map_err(FixtureError::source)?;
        let held = signer.call(SESSION_CLIENT, function, args);
        let mut held = std::pin::pin!(held);
        expect_pending(held.as_mut(), "signer gate").await?;
        signer_gate.wait_until_entered().await;
        other_gate.park_next().map_err(FixtureError::source)?;
        let kept = other.call(SESSION_CLIENT, "keep-across-gate", Vec::new());
        let mut kept = std::pin::pin!(kept);
        expect_pending(kept.as_mut(), "other gate").await?;
        other_gate.wait_until_entered().await;

        signer
            .relink(key_2_link.clone())
            .map_err(FixtureError::source)?;
        signer_gate.release();
        let result = held.await;
        if function == "sign-across-gate" {
            expect_unavailable(result, &["session#0", "not issued by the provider"])?;
        } else {
            result.map_err(FixtureError::source)?;
        }
        other_gate.release();
        kept.await.map_err(FixtureError::source)?;
        signer
            .relink(key_1_link.clone())
            .map_err(FixtureError::source)?;
    }

    expect_sessions(&key_1, [3, 0, 3])?;
    expect_sessions(&key_2, [3, 0, 3])?;
    expect_resource_drops(&trace, 6)
}

/// Removes a signer's session link by reload or forced unload while its session is held.
///
/// # Errors
///
/// Returns [`FixtureError`] if the held call fails, or its session is not closed exactly once at
/// the provider that opened it.
pub async fn run_session_cleanup_after_link_removed(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let gate = ConsentGate::new(KEY_GATE, "wait");
    let trace = Trace::default();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .middleware(gate.clone())
        .build()
        .map_err(FixtureError::source)?;
    let keys = SessionKeys::new("key-1");

    for function in ["keep-across-gate", "drop-across-gate"] {
        for reload in [true, false] {
            let signer = load_session_signer(&app, "signer", &keys).await?;
            gate.park_next().map_err(FixtureError::source)?;
            let held = signer.call(SESSION_CLIENT, function, Vec::new());
            let mut held = std::pin::pin!(held);
            expect_pending(held.as_mut(), "signer gate").await?;
            gate.wait_until_entered().await;
            if reload {
                signer
                    .reload(reload_component(relink_summariser_component())?)
                    .link(KeyStore::new("key-2").provided())
                    .await
                    .map_err(FixtureError::source)?;
            } else {
                signer
                    .unload()
                    .force()
                    .await
                    .map_err(FixtureError::source)?;
            }
            gate.release();
            held.await.map_err(FixtureError::source)?;
            if reload {
                signer.unload().await.map_err(FixtureError::source)?;
            }
        }
    }

    expect_sessions(&keys, [4, 0, 4])?;
    expect_resource_drops(&trace, 4)
}

/// Relinks a signer while it holds a session, then opens or closes a session on the new link.
///
/// # Errors
///
/// Returns [`FixtureError`] if a session that cannot reach the guest, or that the guest passes to
/// the wrong provider, is not dropped exactly once at the provider that opened it.
pub async fn run_session_refusals_drop_at_issuer(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let gate = ConsentGate::new(KEY_GATE, "wait");
    let trace = Trace::default();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .middleware(gate.clone())
        .build()
        .map_err(FixtureError::source)?;
    let signer = SessionKeys::new("key-1");
    let signer = load_session_signer(&app, "signer", &signer).await?;
    expect_values(
        signer
            .call(SESSION_CLIENT, "close-across-gate", Vec::new())
            .await,
        "key-1 closed",
    )?;

    for (function, args, reason) in [
        ("reopen-across-gate", vec![Val::from("note")], "collides"),
        (
            "close-across-gate",
            Vec::new(),
            "not issued by the provider",
        ),
    ] {
        let (key_1, key_2) = (SessionKeys::new("key-1"), SessionKeys::new("key-2"));
        signer
            .relink(key_1.clone().provided())
            .map_err(FixtureError::source)?;
        trace.clear();
        gate.park_next().map_err(FixtureError::source)?;
        let held = signer.call(SESSION_CLIENT, function, args);
        let mut held = std::pin::pin!(held);
        expect_pending(held.as_mut(), "signer gate").await?;
        gate.wait_until_entered().await;
        signer
            .relink(key_2.clone().provided())
            .map_err(FixtureError::source)?;
        gate.release();
        expect_unavailable(held.await, &["session#0", reason])?;

        expect_sessions(&key_1, [1, 0, 1])?;
        let opened = usize::from(function == "reopen-across-gate");
        expect_sessions(&key_2, [opened, 0, opened])?;
        expect_resource_drops(&trace, 1 + opened)?;
    }
    Ok(())
}

/// Lends a session to a component that is then relinked to a provider with equal session ids.
///
/// # Errors
///
/// Returns [`FixtureError`] if the lent borrow fails before the relink, or reaches the new
/// provider after it.
pub async fn run_lent_borrow_bound_to_issuer(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let app = App::builder()
        .__custom_engine(engine)
        .build()
        .map_err(FixtureError::source)?;
    let (first, second) = (ResourceHost::default(), ResourceHost::default());
    let second_link = second.clone().provided();
    let component = reload_component(resource_component())?;
    let first_link = first.clone().provided();
    let mut loaded = Vec::new();
    for (name, link) in [
        ("owner", first_link.clone()),
        ("borrower", first_link),
        ("other", second_link.clone()),
    ] {
        loaded.push(
            app.load(name, component.clone())
                .link(link)
                .await
                .map_err(FixtureError::source)?,
        );
    }
    let [owner, borrower, other] = loaded.as_slice() else {
        return Err(FixtureError::new("resource clients were not loaded"));
    };
    let session = first_session(owner).await?;
    first_session(other).await?;

    let inspect = || {
        borrower.call(
            RESOURCE_CLIENT,
            "inspect",
            vec![Val::Resource(session.borrow())],
        )
    };
    expect_values(inspect().await, "profile:Ada")?;
    borrower.relink(second_link).map_err(FixtureError::source)?;
    expect_unavailable(
        inspect().await,
        &["session#0", "not issued by the provider"],
    )?;
    if second.profile_calls() != 0 {
        return Err(FixtureError::new("a lent borrow reached the new provider"));
    }
    Ok(())
}

async fn first_session(component: &Loaded) -> Result<Resource, FixtureError> {
    match component
        .call(RESOURCE_CLIENT, "return-sessions", Vec::new())
        .await
        .map_err(FixtureError::source)?
        .as_slice()
    {
        [Val::List(sessions)] => match sessions.first() {
            Some(Val::Resource(session)) => Ok(session.clone()),
            _ => Err(FixtureError::new("component returned no session")),
        },
        values => Err(FixtureError::new(format!(
            "unexpected sessions: {values:?}"
        ))),
    }
}

pub(crate) async fn load_session_signer(
    app: &App,
    name: &str,
    keys: &SessionKeys,
) -> Result<Loaded, FixtureError> {
    app.load(name, reload_component(session_signer_component())?)
        .link(OpenGate.provided())
        .link(keys.clone().provided())
        .await
        .map_err(FixtureError::source)
}

pub(crate) fn expect_sessions(
    keys: &SessionKeys,
    [opened, signed, dropped]: [usize; 3],
) -> Result<(), FixtureError> {
    let actual = [keys.opened(), keys.signed(), keys.dropped()];
    if actual == [opened, signed, dropped] {
        Ok(())
    } else {
        Err(FixtureError::new(format!(
            "sessions opened, signed and dropped: {actual:?}, expected {:?}",
            [opened, signed, dropped]
        )))
    }
}

pub(crate) fn expect_resource_drops(trace: &Trace, expected: usize) -> Result<(), FixtureError> {
    let drops = trace
        .entries()
        .iter()
        .filter(|entry| entry.starts_with("resource drop "))
        .count();
    if drops == expected {
        Ok(())
    } else {
        Err(FixtureError::new(format!(
            "{drops} resource drop events, expected {expected}"
        )))
    }
}

/// Relinks the middle of a writer → translator → host chain and unloads the old translator while
/// its import is parked.
///
/// # Errors
///
/// Returns [`FixtureError`] if the running translator's later import is not reported unloaded,
/// the writer's next call misses the replacement, or the trace is malformed.
pub async fn run_chain_relink_then_unload(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let gate = ConsentGate::new(crate::DECORATION, "decorate");
    let trace = Trace::with_lifecycle();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .middleware(gate.clone())
        .build()
        .map_err(FixtureError::source)?;
    let host = RoutedHost::default();
    let translator = app
        .load("translator", reload_component(translator_component())?)
        .link(host.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    let replacement = app
        .load("replacement", reload_component(translator_component())?)
        .link(host.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    let writer = app
        .load("writer", reload_component(writer_component())?)
        .link_component(&translator)
        .await
        .map_err(FixtureError::source)?;
    trace.clear();

    gate.park_next().map_err(FixtureError::source)?;
    let in_flight = writer.call(WRITER, "write-twice", vec![Val::from("draft")]);
    let mut in_flight = std::pin::pin!(in_flight);
    expect_pending(in_flight.as_mut(), "translator's first import").await?;
    gate.wait_until_entered().await;
    writer
        .relink_component(&replacement)
        .map_err(FixtureError::source)?;
    translator.unload().await.map_err(FixtureError::source)?;
    gate.release();
    expect_unavailable(
        in_flight.await,
        &[crate::DECORATION, "`translator`", "was unloaded"],
    )?;

    expect_values(
        writer.call(WRITER, "write", vec![Val::from("draft")]).await,
        "host: draft #1",
    )?;
    let callers = [
        wasm_junction::Caller::Component(Arc::from("translator")),
        wasm_junction::Caller::Component(Arc::from("replacement")),
    ];
    if host.callers() != callers {
        return Err(FixtureError::new(format!(
            "unexpected decoration callers: {:?}",
            host.callers()
        )));
    }
    if trace.entries() != crate::EXPECTED_CHAIN_RELINK_TRACE {
        return Err(FixtureError::new(format!(
            "unexpected chain relink trace: {:#?}",
            trace.entries()
        )));
    }
    Ok(())
}

/// Reloads a summariser whose raw-provider import changes signature while an old call is parked.
///
/// # Errors
///
/// Returns [`FixtureError`] if the parked call imports with the new generation's signature, or the
/// new generation imports with the old one.
pub async fn run_pinned_import_signature(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let guest_gate = ConsentGate::new("example:keys/gate@0.1.0", "wait");
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(guest_gate.clone())
        .build()
        .map_err(FixtureError::source)?;
    let store = RecordingStore::default();
    let summariser = app
        .load(
            "summariser",
            reload_component(relink_summariser_component())?,
        )
        .link(OpenGate.provided())
        .link(store.clone().provided())
        .await
        .map_err(FixtureError::source)?;

    guest_gate.park_next().map_err(FixtureError::source)?;
    let pinned = summariser.call(KEY_SUMMARIES, "summarize", vec![Val::from("note")]);
    let mut pinned = std::pin::pin!(pinned);
    expect_pending(pinned.as_mut(), "guest gate").await?;
    guest_gate.wait_until_entered().await;
    summariser
        .reload(reload_component(relink_summariser_v2_component())?)
        .await
        .map_err(FixtureError::source)?;
    guest_gate.release();
    expect_values(pinned.await, "signed:note,signed:note")?;
    expect_values(
        summariser
            .call(
                "example:keys/summaries@0.1.2",
                "summarize",
                vec![Val::from("note")],
            )
            .await,
        "signed:note",
    )?;

    let parameters = store.parameters();
    if parameters != ["value", "value", "value,max"] {
        return Err(FixtureError::new(format!(
            "signing calls used the wrong signatures: {parameters:?}"
        )));
    }
    Ok(())
}

/// Checks that provider relinks preserve a working link when a function signature differs.
///
/// # Errors
///
/// Returns [`FixtureError`] if a mismatch is accepted, mutates the link, or emits an event.
pub async fn run_relink_signature_validation(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let trace = Trace::with_lifecycle();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .build()
        .map_err(FixtureError::source)?;
    let summariser = app
        .load(
            "summariser",
            Component::from_bytes(relink_summariser_component()).map_err(FixtureError::source)?,
        )
        .link(OpenGate.provided())
        .link(KeyStore::new("current").provided())
        .await
        .map_err(FixtureError::source)?;
    trace.clear();
    let mismatches = [
        store_signature(
            false,
            [("value", ValType::String), ("max", ValType::U32)],
            Some(ValType::String),
        ),
        store_signature(true, [("value", ValType::String)], Some(ValType::String)),
        store_signature(false, [("value", ValType::String)], Some(ValType::U32)),
    ];
    for signature in mismatches {
        let error = summariser.relink(mismatched_store([signature]));
        if !matches!(
            error,
            Err(LifecycleError::SignatureMismatch { ref function, .. }) if function == "sign"
        ) {
            return Err(FixtureError::new(
                "signature relink returned the wrong error",
            ));
        }
        expect_values(
            summariser
                .call(KEY_SUMMARIES, "summarize", vec![Val::from("note")])
                .await,
            "current:note,current:note",
        )?;
    }
    if trace
        .entries()
        .iter()
        .any(|entry| entry.starts_with("relink "))
    {
        return Err(FixtureError::new(
            "failed signature relink emitted an event",
        ));
    }
    Ok(())
}

/// Checks function signatures when a component link is created or replaced.
///
/// # Errors
///
/// Returns [`FixtureError`] if an incompatible component link is accepted or changes routing.
pub async fn run_component_link_signature_mismatch(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let trace = Trace::with_lifecycle();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .build()
        .map_err(FixtureError::source)?;
    let gate = ReloadHost::default();
    let current = app
        .load("current", reload_component(reload_v1_component())?)
        .link(gate.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    let mismatch = app
        .load("mismatch", reload_component(reload_shape_component())?)
        .await
        .map_err(FixtureError::source)?;
    let rejected = app
        .load("rejected", reload_component(reload_writer_component())?)
        .link(gate.clone().provided())
        .link_component(&mismatch)
        .await;
    if !matches!(
        rejected,
        Err(LifecycleError::SignatureMismatch { ref function, .. }) if function == "greet"
    ) {
        return Err(FixtureError::new(
            "component load returned the wrong signature error",
        ));
    }
    let writer = app
        .load("writer", reload_component(reload_writer_component())?)
        .link(gate.provided())
        .link_component(&current)
        .await
        .map_err(FixtureError::source)?;
    trace.clear();
    let relink = writer.relink_component(&mismatch);
    if !matches!(
        relink,
        Err(LifecycleError::SignatureMismatch { ref function, .. }) if function == "greet"
    ) {
        return Err(FixtureError::new(
            "component relink returned the wrong signature error",
        ));
    }
    expect_call(&writer, RELOAD_WRITER, "write", "Lin", "v1: hello, Lin").await?;
    if trace
        .entries()
        .iter()
        .any(|entry| entry.starts_with("relink "))
    {
        return Err(FixtureError::new(
            "failed component relink emitted an event",
        ));
    }
    Ok(())
}

/// Checks a consumer reload whose new imported function differs from its retained link.
///
/// # Errors
///
/// Returns [`FixtureError`] if the reload succeeds, changes the old consumer, or emits an event.
pub async fn run_consumer_reload_signature_mismatch(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let trace = Trace::with_lifecycle();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .build()
        .map_err(FixtureError::source)?;
    let gate = ReloadHost::default();
    let greeter = app
        .load("greeter", reload_component(reload_v1_component())?)
        .link(gate.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    let writer = app
        .load("writer", reload_component(reload_writer_component())?)
        .link(gate.provided())
        .link_component(&greeter)
        .await
        .map_err(FixtureError::source)?;
    trace.clear();

    let error = writer
        .reload(reload_component(reload_shape_writer_component())?)
        .await;
    if !matches!(
        error,
        Err(LifecycleError::SignatureMismatch { ref function, .. }) if function == "greet"
    ) {
        return Err(FixtureError::new(
            "consumer reload returned the wrong signature error",
        ));
    }
    expect_call(&writer, RELOAD_WRITER, "write", "Lin", "v1: hello, Lin").await?;
    if trace
        .entries()
        .iter()
        .any(|entry| entry.starts_with("reload "))
    {
        return Err(FixtureError::new("failed consumer reload emitted an event"));
    }
    Ok(())
}

/// Revokes a provider while one call is between imported hops.
///
/// # Errors
///
/// Returns [`FixtureError`] if the current or a later call reaches an allowed provider.
pub async fn run_relink_refusal(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let guest_gate = ConsentGate::new("example:keys/gate@0.1.0", "wait");
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(guest_gate.clone())
        .build()
        .map_err(FixtureError::source)?;
    let summariser = app
        .load(
            "summariser",
            Component::from_bytes(relink_summariser_component()).map_err(FixtureError::source)?,
        )
        .link(OpenGate.provided())
        .link(KeyStore::new("key-1").provided())
        .await
        .map_err(FixtureError::source)?;
    let denied = KeyStore::deny_all();
    guest_gate.park_next().map_err(FixtureError::source)?;
    let revoked = summariser.call(KEY_SUMMARIES, "summarize", vec![Val::from("note")]);
    let mut revoked = std::pin::pin!(revoked);
    expect_pending(revoked.as_mut(), "revocation gate").await?;
    summariser
        .relink(denied.clone().provided())
        .map_err(FixtureError::source)?;
    guest_gate.release();
    expect_refused(revoked.await)?;
    expect_refused(
        summariser
            .call(KEY_SUMMARIES, "summarize", vec![Val::from("later")])
            .await,
    )?;
    if denied.calls() != 2 {
        return Err(FixtureError::new(format!(
            "revoked provider observed {} calls instead of 2",
            denied.calls()
        )));
    }
    Ok(())
}

/// Checks rejected component relinks without changing the working link.
///
/// # Errors
///
/// Returns [`FixtureError`] if validation order, link atomicity, or lifecycle tracing differs.
pub async fn run_failed_relinks(
    engine: impl Engine + 'static,
    foreign_engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let trace = Trace::with_lifecycle();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .build()
        .map_err(FixtureError::source)?;
    let host = RoutedHost::default();
    let translator = app
        .load("translator", reload_component(translator_component())?)
        .link(host.provided())
        .await
        .map_err(FixtureError::source)?;
    let writer = app
        .load("writer", reload_component(writer_component())?)
        .link_component(&translator)
        .await
        .map_err(FixtureError::source)?;
    let foreign_app = App::builder()
        .__custom_engine(foreign_engine)
        .build()
        .map_err(FixtureError::source)?;
    let foreign_writer = foreign_app
        .load("writer", reload_component(writer_component())?)
        .link_component(&translator)
        .await;
    if !matches!(foreign_writer, Err(LifecycleError::ForeignApp { .. })) {
        return Err(FixtureError::new(
            "foreign setup did not reject its cross-application link",
        ));
    }
    let foreign_writer = foreign_app
        .load("writer", reload_component(translator_component())?)
        .link(RoutedHost::default().provided())
        .await
        .map_err(FixtureError::source)?;
    trace.clear();

    if !matches!(
        writer.relink_component(&writer),
        Err(LifecycleError::SelfLink)
    ) {
        return Err(FixtureError::new("self relink returned the wrong error"));
    }
    if !matches!(
        writer.relink_component(&foreign_writer),
        Err(LifecycleError::ForeignApp { .. })
    ) {
        return Err(FixtureError::new(
            "foreign application was not checked before the matching name",
        ));
    }
    if !matches!(
        writer.relink(KeyStore::new("unused").provided()),
        Err(LifecycleError::NoMatchingImports { .. })
    ) {
        return Err(FixtureError::new(
            "unmatched host provider returned the wrong relink error",
        ));
    }
    expect_values(
        writer
            .call(crate::WRITER, "write", vec![Val::from("still-linked")])
            .await,
        "host[session=missing, hop=writer-to-translator]: still-linked #1",
    )?;
    if trace
        .entries()
        .iter()
        .any(|entry| entry.starts_with("relink "))
    {
        return Err(FixtureError::new("failed relink emitted an event"));
    }
    Ok(())
}

/// Runs a bounded component cycle through relink, reload, and forced teardown.
///
/// # Errors
///
/// Returns [`FixtureError`] when routing, generation pinning, dependency tracking, or teardown
/// differs.
pub async fn run_cycle(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let gate = ConsentGate::new(CYCLE_B, "recurse");
    let trace = Trace::with_lifecycle();
    let app = App::builder()
        .__custom_engine(engine)
        .max_call_depth(64)
        .middleware(trace.clone())
        .middleware(gate.clone())
        .build()
        .map_err(FixtureError::source)?;
    let first = app
        .load(
            "first",
            Component::from_bytes(cycle_a_component()).map_err(FixtureError::source)?,
        )
        .link(crate::cycle_b::provider(CycleStub))
        .await
        .map_err(FixtureError::source)?;
    let second = app
        .load(
            "second",
            Component::from_bytes(cycle_b_component()).map_err(FixtureError::source)?,
        )
        .link_component(&first)
        .await
        .map_err(FixtureError::source)?;
    first
        .relink_component(&second)
        .map_err(FixtureError::source)?;

    gate.park_next().map_err(FixtureError::source)?;
    let nested = first.call(CYCLE_A, "recurse", vec![Val::U32(0), Val::U32(2)]);
    let mut nested = std::pin::pin!(nested);
    expect_pending(nested.as_mut(), "cycle callback").await?;
    first
        .reload(Component::from_bytes(cycle_a_v2_component()).map_err(FixtureError::source)?)
        .await
        .map_err(FixtureError::source)?;
    gate.release();
    expect_values(nested.await, "a1>b>a2")?;
    expect_values(
        first
            .call(CYCLE_A, "recurse", vec![Val::U32(0), Val::U32(4)])
            .await,
        "a2>b>a2>b>a2",
    )?;
    let Err(error) = first
        .call(CYCLE_A, "recurse", vec![Val::U32(0), Val::U32(100)])
        .await
    else {
        return Err(FixtureError::new("cycle exceeded the configured depth"));
    };
    if !error
        .to_string()
        .ends_with("maximum call depth of 64 exceeded")
    {
        return Err(FixtureError::new(format!(
            "cycle returned the wrong depth error: {error}"
        )));
    }

    for (component, expected) in [(&first, "second"), (&second, "first")] {
        if !matches!(
            component.unload().await,
            Err(LifecycleError::InUse { dependents, .. }) if dependents == [expected]
        ) {
            return Err(FixtureError::new(
                "cycle component did not name its dependent",
            ));
        }
    }
    first.unload().force().await.map_err(FixtureError::source)?;
    let Err(error) = second
        .call(CYCLE_B, "recurse", vec![Val::U32(0), Val::U32(2)])
        .await
    else {
        return Err(FixtureError::new(
            "cycle call unexpectedly reached an unloaded component",
        ));
    };
    if error.kind() != CallErrorKind::Unavailable || !error.to_string().contains("first") {
        return Err(FixtureError::new(format!(
            "unavailable cycle target was unclear: {error}"
        )));
    }
    second.unload().await.map_err(FixtureError::source)?;
    let entries = trace.entries();
    if !entries
        .iter()
        .any(|entry| entry.starts_with("call first → second"))
        || !entries
            .iter()
            .any(|entry| entry.starts_with("call second → first"))
    {
        return Err(FixtureError::new("cycle trace lost a caller or callee"));
    }
    Ok(())
}

/// Drops a replacement compilation and verifies that the active generation is unchanged.
///
/// # Errors
///
/// Returns [`FixtureError`] if compilation completes synchronously or the dropped operation
/// changes the component or emits a reload event.
pub async fn run_dropped_reload(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let trace = Trace::with_lifecycle();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .build()
        .map_err(FixtureError::source)?;
    let host = ReloadHost::default();
    let greeter = app
        .load("greeter", reload_component(reload_v1_component())?)
        .link(host.provided())
        .await
        .map_err(FixtureError::source)?;
    trace.clear();

    let reload = greeter.reload(reload_component(reload_v2_component())?);
    let mut reload = Box::pin(reload.into_future());
    poll_fn(|context| match reload.as_mut().poll(context) {
        Poll::Pending => Poll::Ready(Ok(())),
        Poll::Ready(result) => Poll::Ready(Err(FixtureError::new(format!(
            "reload completed before it could be dropped: {result:?}"
        )))),
    })
    .await?;
    drop(reload);
    expect_call(&greeter, RELOAD_GREETER, "greet", "Ada", "v1: hello, Ada").await?;
    if trace
        .entries()
        .iter()
        .any(|entry| entry.starts_with("reload "))
    {
        return Err(FixtureError::new("dropped reload emitted an event"));
    }
    greeter
        .reload(reload_component(reload_v2_component())?)
        .await
        .map_err(FixtureError::source)?;
    expect_call(&greeter, RELOAD_GREETER, "greet", "Ada", "v2: hello, Ada").await
}

/// Interleaves routed calls with reloads and relinks under sustained load.
///
/// # Errors
///
/// Returns [`FixtureError`] if any call or lifecycle operation fails, an invocation returns the
/// wrong shape, or the lifecycle event counts do not match the successful operations. Concurrent
/// calls that fail with an error the shape tolerates don't stop the run; their number is returned.
pub async fn run_lifecycle_stress(
    engine: impl Engine + 'static,
    shape: LifecycleStressShape,
) -> Result<usize, FixtureError> {
    let trace = Trace::with_lifecycle();
    let gate = ConcurrentCallGate::default();
    let compiled = CompiledGenerations::default();
    let app = App::builder()
        .__custom_engine(LifecycleTrackingEngine {
            inner: engine,
            compiled: compiled.clone(),
        })
        .middleware(trace.clone())
        .middleware(gate.clone())
        .build()
        .map_err(FixtureError::source)?;
    let components = load_lifecycle_stress(&app).await?;
    trace.clear();

    let mut last_versions = vec![0; shape.workers];
    let mut tolerated = 0;
    for round in 0..shape.rounds {
        gate.arm();
        let mut calls = (0..shape.workers)
            .map(|_| {
                Box::pin(
                    components
                        .writer
                        .call(WRITER, "write-twice", vec![Val::from("draft")]),
                )
            })
            .collect::<Vec<_>>();
        let mut ready = (0..shape.workers).map(|_| None).collect::<Vec<_>>();
        poll_fn(|context| {
            for (call, result) in calls.iter_mut().zip(&mut ready) {
                if let Poll::Ready(output) = call.as_mut().poll(context) {
                    *result = Some(output);
                }
            }
            Poll::Ready(())
        })
        .await;
        if ready.iter().any(Option::is_some) {
            return Err(FixtureError::new(
                "stress call bypassed the concurrency gate",
            ));
        }
        gate.wait_until_entered(shape.workers).await;

        if round < shape.changes {
            apply_stress_change(round, &components).await?;
        }
        gate.release();

        for ((call, ready), last_version) in calls.into_iter().zip(ready).zip(&mut last_versions) {
            let result = match ready {
                Some(result) => result,
                None => call.await,
            };
            match result {
                Ok(values) => *last_version = check_stress_output(&values, *last_version)?,
                Err(error) if shape.tolerates(&error) => tolerated += 1,
                Err(error) => {
                    return Err(FixtureError::new(format!("stress round {round}: {error}")));
                }
            }
        }
    }
    app.reload_all([
        components
            .deepl
            .reload(reload_component(translator_v2_component())?),
        components
            .google
            .reload(reload_component(translator_v2_component())?),
    ])
    .await
    .map_err(FixtureError::source)?;
    let values = components
        .writer
        .call(WRITER, "write-twice", vec![Val::from("final")])
        .await
        .map_err(|error| FixtureError::new(format!("final stress call: {error}")))?;
    if check_stress_output(&values, 1)? != 1 {
        return Err(FixtureError::new("batch reload did not install v2"));
    }

    check_stress_events(&trace.entries(), shape.changes)?;
    check_retired_generations(&compiled, shape.changes)?;
    Ok(tolerated)
}

async fn load_lifecycle_stress(app: &App) -> Result<LifecycleStress, FixtureError> {
    let decoration = RoutedHost::default();
    let deepl = app
        .load("deepl", reload_component(translator_component())?)
        .link(decoration.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    let google = app
        .load("google", reload_component(translator_component())?)
        .link(decoration.provided())
        .await
        .map_err(FixtureError::source)?;
    let writer = app
        .load("writer", reload_component(writer_component())?)
        .link_component(&deepl)
        .await
        .map_err(FixtureError::source)?;
    let first_notes = FixtureHost::default();
    let second_notes = FixtureHost::default();
    let summarizer = app
        .load("summarizer", reload_component(component())?)
        .link(first_notes.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    Ok(LifecycleStress {
        deepl,
        google,
        writer,
        summarizer,
        first_notes,
        second_notes,
    })
}

async fn apply_stress_change(
    round: usize,
    components: &LifecycleStress,
) -> Result<(), FixtureError> {
    let target = if round.is_multiple_of(2) {
        &components.google
    } else {
        &components.deepl
    };
    target
        .reload(reload_component(translator_v2_component())?)
        .await
        .map_err(FixtureError::source)?;
    components
        .writer
        .relink_component(target)
        .map_err(FixtureError::source)?;
    let notes = if round.is_multiple_of(2) {
        components.second_notes.clone().provided()
    } else {
        components.first_notes.clone().provided()
    };
    components
        .summarizer
        .relink(notes)
        .map_err(FixtureError::source)
}

fn check_stress_output(values: &[Val], previous: u8) -> Result<u8, FixtureError> {
    let [Val::String(value)] = values else {
        return Err(FixtureError::new(format!(
            "stress call returned the wrong shape: {values:?}"
        )));
    };
    let Some((first, second)) = value.split_once(',') else {
        return Err(FixtureError::new(format!(
            "stress call missed one translator hop: {value}"
        )));
    };
    let version = |part: &str| u8::from(part.starts_with("v2:"));
    let first = version(first);
    let second = version(second);
    if first < previous || second < first {
        return Err(FixtureError::new(format!(
            "translator generations went backwards: {value}"
        )));
    }
    Ok(second)
}

fn check_stress_events(entries: &[String], changes: usize) -> Result<(), FixtureError> {
    let reloads = entries
        .iter()
        .filter(|entry| entry.starts_with("reload "))
        .count();
    let relinks = entries
        .iter()
        .filter(|entry| entry.starts_with("relink "))
        .count();
    if reloads == changes + 2 && relinks == changes * 2 {
        Ok(())
    } else {
        Err(FixtureError::new(format!(
            "unexpected lifecycle counts: {reloads} reloads, {relinks} relinks"
        )))
    }
}

fn check_retired_generations(
    compiled: &CompiledGenerations,
    changes: usize,
) -> Result<(), FixtureError> {
    let current = [2, 3, changes + 4, changes + 5];
    let retained = compiled.retained();
    if retained == current {
        Ok(())
    } else {
        Err(FixtureError::new(format!(
            "unexpected retained compiled generations: {retained:?}"
        )))
    }
}

async fn expect_summary(handle: &summarizer::Summarizer) -> Result<(), FixtureError> {
    let result = handle
        .summarize("daily")
        .await
        .map_err(FixtureError::source)?;
    if result.is_ok() {
        Ok(())
    } else {
        Err(FixtureError::new(format!(
            "summary handle returned a guest error: {result:?}"
        )))
    }
}

async fn expect_unavailable_summary(handle: &summarizer::Summarizer) -> Result<(), FixtureError> {
    match handle.summarize("daily").await {
        Err(error) if error.kind() == CallErrorKind::Unavailable => Ok(()),
        other => Err(FixtureError::new(format!(
            "broken summary handle was not unavailable: {other:?}"
        ))),
    }
}

pub(crate) async fn expect_pending<T: fmt::Debug, F: Future<Output = Result<T, CallError>>>(
    mut future: std::pin::Pin<&mut F>,
    point: &str,
) -> Result<(), FixtureError> {
    poll_fn(|context| match future.as_mut().poll(context) {
        Poll::Pending => Poll::Ready(Ok(())),
        Poll::Ready(result) => Poll::Ready(Err(FixtureError::new(format!(
            "call completed before {point}: {result:?}"
        )))),
    })
    .await
}

pub(crate) fn expect_values(
    result: Result<Vals, CallError>,
    expected: &str,
) -> Result<(), FixtureError> {
    let values = result.map_err(FixtureError::source)?;
    if values == [Val::from(expected)] {
        Ok(())
    } else {
        Err(FixtureError::new(format!("unexpected output: {values:?}")))
    }
}

pub(crate) fn expect_unavailable(
    result: Result<Vals, CallError>,
    reasons: &[&str],
) -> Result<(), FixtureError> {
    match result {
        Err(error)
            if error.kind() == CallErrorKind::Unavailable
                && reasons
                    .iter()
                    .all(|reason| error.to_string().contains(reason)) =>
        {
            Ok(())
        }
        other => Err(FixtureError::new(format!(
            "expected Unavailable naming {reasons:?}, got: {other:?}"
        ))),
    }
}

fn expect_refused(result: Result<Vals, CallError>) -> Result<(), FixtureError> {
    match result {
        Err(error) if error.kind() == CallErrorKind::Refused => Ok(()),
        other => Err(FixtureError::new(format!(
            "expected refusal, got: {other:?}"
        ))),
    }
}

pub(crate) fn reload_component(bytes: &'static [u8]) -> Result<Component, FixtureError> {
    Component::from_bytes(bytes).map_err(FixtureError::source)
}

async fn expect_call(
    component: &Loaded,
    interface: &str,
    function: &str,
    input: &str,
    expected: &str,
) -> Result<(), FixtureError> {
    let output = component
        .call(interface, function, vec![Val::from(input)])
        .await
        .map_err(FixtureError::source)?;
    if output == [Val::from(expected)] {
        Ok(())
    } else {
        Err(FixtureError::new(format!("unexpected output: {output:?}")))
    }
}

/// A failure while constructing or running the conformance fixture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FixtureError(String);

impl FixtureError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    pub(crate) fn source(error: impl Display) -> Self {
        Self::new(error.to_string())
    }
}

impl Display for FixtureError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Error for FixtureError {}
