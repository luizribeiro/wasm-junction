use std::error::Error;
use std::fmt::{self, Display};
use std::future::{Future, poll_fn};
use std::sync::Arc;
use std::task::Poll;

use wasm_junction::__engine::{Engine, ImportDispatcher, InvocationContext};
use wasm_junction::{
    App, Call, CallError, CallErrorKind, Component, LifecycleError, Loaded, Middleware, Next,
    Provided, Resource, Val, Vals,
};

use crate::host::summary;
use crate::{
    CYCLE_A, CYCLE_B, ConsentGate, EXPECTED_RELOAD_TRACE, EXPECTED_RESOURCE_REFUSAL_TRACE,
    EXPECTED_RESOURCE_TRACE, EXPECTED_ROUTED_TRACE, EXPECTED_STREAM_TRACE, EXPECTED_TRACE,
    FixtureHost, KEY_STORE, KEY_SUMMARIES, KeyStore, OpenGate, RELOAD_GREETER, RELOAD_WRITER,
    RESOURCE_CLIENT, RESOURCE_FORGER, RESOURCE_HOST, ReloadGreeter, ReloadHost, ResourceHost,
    RoutedHost, STREAM_PROBE, SUMMARIZER, SessionId, StreamHost, Trace, component,
    cycle_a_component, cycle_a_v2_component, cycle_b_component, relink_summariser_component,
    reload_breaking_component, reload_v1_component, reload_v2_component, reload_writer_component,
    resource_component, resource_forger_component, stream_component, summarizer,
    translator_component, writer, writer_component,
};

struct CycleStub;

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
    app: App,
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
    async fn call(&self, call: Call, next: Next) -> Result<Vals, CallError> {
        let flushes = call.interface() == crate::STREAM_HOST && call.function() == "motd";
        let mut output = next.run(call).await?;
        if flushes && let Some(Val::Stream(stream)) = output.first_mut() {
            *stream = stream
                .take()
                .map_chunks_with_flush(|chunk| chunk, || b" Stay curious.".to_vec());
        }
        Ok(output)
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
            .engine(engine)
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
            .engine(engine)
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
            app,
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
        ImportDispatcher::call(
            &self.app,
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
            .engine(engine)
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
        Self::build(App::builder().engine(engine)).await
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
        .engine(engine)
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

/// Runs pinned, switched, refused, and forced reload calls with an exact lifecycle trace.
///
/// # Errors
///
/// Returns [`FixtureError`] when setup, reload behavior, output, or tracing differs.
pub async fn run_reload(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let host = ReloadHost::default();
    let trace = Trace::with_lifecycle();
    let app = App::builder()
        .engine(engine)
        .middleware(trace.clone())
        .build()
        .map_err(FixtureError::source)?;
    let loaded_greeter = app
        .load("greeter", reload_component(reload_v1_component())?)
        .link(host.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    let loaded_writer = app
        .load("writer", reload_component(reload_writer_component())?)
        .link(host.clone().provided())
        .link_component(&loaded_greeter)
        .await
        .map_err(|error| FixtureError::new(format!("writer load failed: {error}")))?;
    let greeter = loaded_greeter
        .get::<ReloadGreeter>()
        .map_err(FixtureError::source)?;

    pin_and_switch(&host, &greeter, &loaded_greeter, &loaded_writer).await?;
    reload_between_writer_imports(&host, &loaded_greeter, &loaded_writer).await?;
    force_break_and_heal(&host, &greeter, &loaded_greeter, &loaded_writer).await?;
    loaded_greeter
        .unload()
        .force()
        .await
        .map_err(FixtureError::source)?;
    if !reload_trace_matches(&trace.entries()) {
        return Err(FixtureError::new(format!(
            "unexpected reload trace: {:#?}",
            trace.entries()
        )));
    }
    Ok(())
}

fn reload_trace_matches(actual: &[String]) -> bool {
    const WRITE_ACROSS: &str =
        "call host → writer example:reload/writer@0.1.0.write-across-reload(name=\"Lin\")";
    const IMPORTED_GREET: &str =
        "call writer → greeter example:reload/greeter@0.1.0.greet(name=\"Lin\")";

    if actual
        .iter()
        .map(String::as_str)
        .eq(EXPECTED_RELOAD_TRACE.iter().copied())
    {
        return true;
    }

    let mut early_reload = EXPECTED_RELOAD_TRACE.to_vec();
    let Some(write_index) = early_reload.iter().position(|entry| *entry == WRITE_ACROSS) else {
        return false;
    };
    let Some(reload_offset) = early_reload[write_index..]
        .iter()
        .position(|entry| entry.starts_with("reload greeter "))
    else {
        return false;
    };
    let Some(greet_offset) = early_reload[write_index..]
        .iter()
        .position(|entry| *entry == IMPORTED_GREET)
    else {
        return false;
    };
    let reload = early_reload.remove(write_index + reload_offset);
    early_reload.insert(write_index + greet_offset + 1, reload);

    actual
        .iter()
        .map(String::as_str)
        .eq(early_reload.iter().copied())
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
    loaded_greeter
        .reload(reload_component(reload_v1_component())?)
        .await
        .map_err(|error| FixtureError::new(format!("mid-call reload failed: {error}")))?;
    host.release();
    expect_values(across.await, "v2: hello, Lin; v1: hello, Lin")?;
    Ok(())
}

async fn force_break_and_heal(
    host: &ReloadHost,
    greeter: &ReloadGreeter,
    loaded_greeter: &Loaded,
    loaded_writer: &Loaded,
) -> Result<(), FixtureError> {
    let breaking = reload_component(reload_breaking_component())?;
    let Err(error) = loaded_greeter.reload(breaking.clone()).await else {
        return Err(FixtureError::new("breaking reload unexpectedly succeeded"));
    };
    let message = error.to_string();
    let expected = "component `greeter` is in use; dependents: host handle for `greeter` uses \
                    `example:reload/greeter@0.1.0`, writer";
    if message != expected {
        return Err(FixtureError::new(format!("unnamed dependents: {error}")));
    }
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
        .reload(reload_component(reload_v2_component())?)
        .link(host.clone().provided())
        .await
        .map_err(|error| FixtureError::new(format!("healing reload failed: {error}")))?;
    if greeter
        .greet_slow("Healed")
        .await
        .map_err(FixtureError::source)?
        != "v2: hello, Healed"
    {
        return Err(FixtureError::new(
            "typed handle did not follow the healed version",
        ));
    }
    expect_call(
        loaded_writer,
        RELOAD_WRITER,
        "write",
        "Lin",
        "v2: hello, Lin",
    )
    .await?;
    Ok(())
}

/// Runs live provider relinks across guest and middleware suspension points.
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
        .engine(engine)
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
    if !trace
        .entries()
        .iter()
        .any(|entry| entry == "relink summariser [example:keys/store@0.1.0]")
    {
        return Err(FixtureError::new("relink trace entry was missing"));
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
        .engine(engine)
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

    for component in [&first, &second] {
        if !matches!(component.unload().await, Err(LifecycleError::InUse { .. })) {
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
        .engine(engine)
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

async fn expect_pending<F: Future<Output = Result<Vals, CallError>>>(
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

fn expect_values(result: Result<Vals, CallError>, expected: &str) -> Result<(), FixtureError> {
    let values = result.map_err(FixtureError::source)?;
    if values == [Val::from(expected)] {
        Ok(())
    } else {
        Err(FixtureError::new(format!("unexpected output: {values:?}")))
    }
}

fn expect_refused(result: Result<Vals, CallError>) -> Result<(), FixtureError> {
    match result {
        Err(error) if error.kind() == CallErrorKind::Refused => Ok(()),
        other => Err(FixtureError::new(format!(
            "revoked signing call was not refused: {other:?}"
        ))),
    }
}

fn reload_component(bytes: &'static [u8]) -> Result<Component, FixtureError> {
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
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    fn source(error: impl Display) -> Self {
        Self::new(error.to_string())
    }
}

impl Display for FixtureError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Error for FixtureError {}
