use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::future::{Future, poll_fn};
use std::num::NonZeroUsize;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Poll, Waker};

use js_sys::{Array, Uint8Array};
use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::{future_to_promise, spawn_local};
use wasm_junction_core::{
    BoxFuture, CallError, CleanupPanics, CompiledComponent, Engine, EngineError, ImportDispatcher,
    InvocationContext, OutputStream, OutputStreamWriter, StreamHandle, TrapCode, Val, Vals,
};

use crate::types::{FunctionType, Signatures, ValueType};
use crate::values::{
    JsResult, ResourceTracker, lift_args_tracked, lift_result_error_tracked, lift_result_tracked,
    lift_stream_chunk, lower_args_tracked, lower_result_tracked,
};
use crate::{TranspiledComponent, transpile_component};
use pending::PendingImports;

mod pending;

#[wasm_bindgen(module = "/js/adapter.js")]
extern "C" {
    #[wasm_bindgen(catch, js_name = compileComponent)]
    async fn compile_component(
        source: &str,
        names: &Array,
        modules: &Array,
        resources: &Array,
    ) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(catch)]
    async fn invoke(
        runtime: &JsValue,
        interface: &str,
        function: &str,
        args: &Array,
        dispatch: &js_sys::Function,
        drop_resource: &js_sys::Function,
        read_stream: &js_sys::Function,
        close_stream: &js_sys::Function,
        settled: &js_sys::Function,
    ) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(js_name = isInstantiationOutOfMemory)]
    fn is_instantiation_out_of_memory(value: &JsValue) -> bool;

    #[wasm_bindgen(catch, js_name = readGuestStream)]
    async fn read_guest_stream(stream: &JsValue, byte_stream: bool) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(catch, js_name = closeGuestStream)]
    async fn close_guest_stream(stream: &JsValue) -> Result<(), JsValue>;
}

/// The browser component engine selected by wasm-junction applications.
///
/// It executes jco-generated JavaScript with JSPI and dispatches only the links explicitly
/// attached to each component load. Built-in WASI links are unsupported.
///
/// Every exported call creates a fresh WebAssembly instance, and browsers cap how much
/// WebAssembly memory a page can hold at once. The engine therefore refuses a call that would
/// exceed [`Self::max_calls_in_flight`] rather than let the browser fail it at an unpredictable
/// point. Clones share one count of calls in flight; use one engine per page.
#[derive(Clone)]
pub struct JcoEngine {
    state: Rc<EngineState>,
}

struct EngineState {
    instantiations: Cell<u64>,
    calls_in_flight: Cell<usize>,
    max_calls_in_flight: NonZeroUsize,
}

impl EngineState {
    fn new(max_calls_in_flight: NonZeroUsize) -> Rc<Self> {
        Rc::new(Self {
            instantiations: Cell::new(0),
            calls_in_flight: Cell::new(0),
            max_calls_in_flight,
        })
    }
}

impl Default for JcoEngine {
    fn default() -> Self {
        Self {
            state: EngineState::new(crate::DEFAULT_MAX_CALLS_IN_FLIGHT),
        }
    }
}

impl fmt::Debug for JcoEngine {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JcoEngine")
            .field("instantiations", &self.instantiations())
            .field("calls_in_flight", &self.state.calls_in_flight.get())
            .field("max_calls_in_flight", &self.state.max_calls_in_flight)
            .finish_non_exhaustive()
    }
}

impl JcoEngine {
    /// Creates a browser component engine.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[doc = max_calls_in_flight_doc!()]
    #[must_use]
    pub fn max_calls_in_flight(self, limit: NonZeroUsize) -> Self {
        Self {
            state: EngineState::new(limit),
        }
    }

    #[must_use]
    pub(crate) fn instantiations(&self) -> u64 {
        self.state.instantiations.get()
    }
}

impl Engine for JcoEngine {
    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
        let plan = transpile_component(&bytes);
        let state = self.state.clone();
        Box::pin(async move {
            let plan = plan?;
            compile(plan, state).await
        })
    }
}

#[cfg_attr(
    target_arch = "wasm32",
    allow(
        clippy::arc_with_non_send_sync,
        reason = "the engine trait requires Arc while browser compiled state stays on one thread"
    )
)]
async fn compile(
    plan: TranspiledComponent,
    engine: Rc<EngineState>,
) -> Result<Arc<dyn CompiledComponent>, EngineError> {
    let names = Array::new();
    let modules = Array::new();
    for (name, bytes) in plan.modules {
        names.push(&JsValue::from_str(&name));
        modules.push(&Uint8Array::from(bytes.as_slice()));
    }
    let resources = resource_definitions(&plan.signatures);
    let runtime = compile_component(&plan.source, &names, &modules, &resources)
        .await
        .map_err(|error| EngineError::new(js_error(&error)))?;
    Ok(Arc::new(BrowserCompiled {
        runtime,
        signatures: plan.signatures,
        engine,
    }))
}

struct BrowserCompiled {
    runtime: JsValue,
    signatures: Signatures,
    engine: Rc<EngineState>,
}

struct CallSlot(Rc<EngineState>);

impl CallSlot {
    fn acquire(engine: &Rc<EngineState>, call: &CallLabel<'_>) -> Result<Self, CallError> {
        let in_flight = engine.calls_in_flight.get();
        let limit = engine.max_calls_in_flight;
        if in_flight >= limit.get() {
            return Err(CallError::unavailable(format!(
                "browser engine at its limit of {limit} calls in flight; refused {call}; retry \
                 once calls finish or raise the limit with `JcoEngine::max_calls_in_flight`"
            )));
        }
        engine.calls_in_flight.set(in_flight + 1);
        Ok(Self(engine.clone()))
    }

    fn unless_nested(
        engine: &Rc<EngineState>,
        context: &InvocationContext,
        call: &CallLabel<'_>,
    ) -> Result<Option<Self>, CallError> {
        if context.is_nested() {
            Ok(None)
        } else {
            Self::acquire(engine, call).map(Some)
        }
    }
}

impl Drop for CallSlot {
    fn drop(&mut self) {
        let in_flight = &self.0.calls_in_flight;
        debug_assert!(in_flight.get() > 0, "a call slot was released twice");
        in_flight.set(in_flight.get().saturating_sub(1));
    }
}

struct CallLabel<'a> {
    component: &'a str,
    interface: &'a str,
    function: &'a str,
}

impl fmt::Display for CallLabel<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "a call to `{}.{}` of component `{}`",
            self.interface, self.function, self.component
        )
    }
}

impl CompiledComponent for BrowserCompiled {
    fn import_signatures(&self) -> Vec<Arc<wasm_junction_core::Signature>> {
        self.signatures.import_signatures()
    }

    fn export_signatures(&self) -> Vec<Arc<wasm_junction_core::Signature>> {
        self.signatures.export_signatures()
    }

    fn import_signature(
        &self,
        interface: &str,
        function: &str,
    ) -> Option<Arc<wasm_junction_core::Signature>> {
        self.signatures.import_signature(interface, function)
    }

    fn export_signature(
        &self,
        interface: &str,
        function: &str,
    ) -> Option<Arc<wasm_junction_core::Signature>> {
        self.signatures.export_signature(interface, function)
    }

    fn call(
        &self,
        imports: Arc<dyn ImportDispatcher>,
        context: InvocationContext,
        component: Arc<str>,
        interface: Arc<str>,
        function: Arc<str>,
        args: Vals,
    ) -> BoxFuture<'_, Result<Vals, CallError>> {
        let resources = ResourceTracker::with_imports(imports.clone(), context.invocation_id());
        resources.hold_owned(&args);
        let label = CallLabel {
            component: &component,
            interface: &interface,
            function: &function,
        };
        let prepared = self
            .signatures
            .export(&interface, &function)
            .cloned()
            .ok_or_else(|| {
                CallError::unavailable(format!("missing component export `{interface}.{function}`"))
            })
            .and_then(|signature| {
                let slot = CallSlot::unless_nested(&self.engine, &context, &label)?;
                let args = lower_args_tracked(args, &signature, &resources)?;
                Ok((signature, slot, args))
            });
        let call = CallState::default();
        let bridge = Bridge {
            imports,
            context,
            component: component.clone(),
            signatures: self.signatures.clone(),
            call: call.clone(),
            resources: resources.clone(),
        };
        let (signature, slot, args) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                let failed = match bridge.release_held_resources() {
                    Ok(()) => error,
                    Err(cleanup) => error.with_cleanup_error(cleanup),
                };
                return Box::pin(std::future::ready(Err(failed)));
            }
        };
        Box::pin(async move {
            let opener_call = call.clone();
            resources.set_guest_stream_opener(move |stream, item, resources| {
                Ok(Bridge::open_guest_stream(
                    stream,
                    item.clone(),
                    resources,
                    opener_call.clone(),
                ))
            });
            let cleanup_bridge = bridge.clone();
            let callbacks = GuestCallbacks::new(bridge);
            self.engine
                .instantiations
                .set(self.engine.instantiations.get().saturating_add(1));
            let functions = callbacks.functions();
            let held_until_settled = (slot, callbacks);
            let settled = Closure::once_into_js(move || drop(held_until_settled));
            let dropped = StopIfDropped(Some(cleanup_bridge.clone()));
            let invoked = invoke(
                &self.runtime,
                &interface,
                &function,
                &args,
                functions[0].unchecked_ref(),
                functions[1].unchecked_ref(),
                functions[2].unchecked_ref(),
                functions[3].unchecked_ref(),
                settled.unchecked_ref(),
            );
            let result = call.imports.observe(invoked).await;
            let label = CallLabel {
                component: &component,
                interface: &interface,
                function: &function,
            };
            let result =
                settled_result(result, call.take_failure(), &signature, &resources, &label);
            let cleanup = cleanup_bridge.cleanup().await;
            dropped.disarm();
            match (result, cleanup) {
                (Ok(values), Ok(())) => Ok(values),
                (Err(error), Ok(())) => Err(error),
                (Ok(_), Err(cleanup)) => Err(cleanup),
                (Err(error), Err(cleanup)) => Err(error.with_cleanup_error(cleanup)),
            }
        })
    }
}

/// The functions a call's guest reaches the host through, kept alive until its side of the call
/// settles.
struct GuestCallbacks {
    dispatch: Closure<dyn Fn(String, String, Array) -> js_sys::Promise>,
    drop_resource: Closure<dyn Fn(String, String, u32) -> js_sys::Promise>,
    read_stream: Closure<dyn Fn(u64) -> js_sys::Promise>,
    close_stream: Closure<dyn Fn(u64) -> js_sys::Promise>,
}

impl GuestCallbacks {
    fn new(bridge: Bridge) -> Self {
        let drop_bridge = bridge.clone();
        let read_bridge = bridge.clone();
        let close_bridge = bridge.clone();
        Self {
            dispatch: Closure::wrap(Box::new(
                move |interface: String, function: String, args: Array| {
                    bridge.start_import(interface, function, args)
                },
            )),
            drop_resource: Closure::wrap(Box::new(
                move |interface: String, resource: String, id: u32| {
                    let bridge = drop_bridge.clone();
                    future_to_promise(async move {
                        bridge.drop_resource(&interface, &resource, id)?;
                        Ok(JsValue::UNDEFINED)
                    })
                },
            )),
            read_stream: Closure::wrap(Box::new(move |id: u64| read_bridge.start_host_read(id))),
            close_stream: Closure::wrap(Box::new(move |id: u64| {
                let bridge = close_bridge.clone();
                future_to_promise(async move {
                    bridge.close_host_stream(id);
                    Ok(JsValue::UNDEFINED)
                })
            })),
        }
    }

    /// The functions in the order `invoke` takes them.
    fn functions(&self) -> [JsValue; 4] {
        [
            self.dispatch.as_ref().clone(),
            self.drop_resource.as_ref().clone(),
            self.read_stream.as_ref().clone(),
            self.close_stream.as_ref().clone(),
        ]
    }
}

/// Chooses what a call returns once its guest settled: the call's own failure if it had one,
/// otherwise the guest's result or error result, lifted.
fn settled_result(
    settled: Result<JsValue, JsValue>,
    failure: Option<CallError>,
    signature: &FunctionType,
    resources: &ResourceTracker,
    call: &CallLabel<'_>,
) -> Result<Vals, CallError> {
    if let Some(error) = failure {
        return Err(error);
    }
    match settled {
        Ok(result) => lift_result_tracked(result, signature, resources),
        Err(error) if is_instantiation_out_of_memory(&error) => {
            Err(CallError::unavailable(format!(
                "browser engine ran out of WebAssembly memory for {call} ({}); retry once calls \
             finish or lower `JcoEngine::max_calls_in_flight`",
                js_error(&error)
            )))
        }
        Err(error) => lift_result_error_tracked(&error, signature, resources)
            .and_then(|result| result.ok_or_else(|| guest_trap(&error))),
    }
}

/// Stops and cleans up a call dropped before its cleanup finished.
///
/// Its imports and host stream reads are dropped, and its guest, rejected at the imports it waits
/// on, is refused anything it tries after. Its streams are aborted, and the owned handles its
/// guest still holds are dropped at their issuers, each step running past a panic in another.
/// Finishing the guest's side of its streams waits for the guest, so it runs as a task of its own.
struct StopIfDropped(Option<Bridge>);

impl StopIfDropped {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for StopIfDropped {
    fn drop(&mut self) {
        let Some(bridge) = self.0.take() else {
            return;
        };
        let mut panics = CleanupPanics::default();
        panics.run(|| {
            bridge.remember(CallError::cancelled(
                "the call was dropped before it finished",
            ));
        });
        panics.run(|| bridge.release_guest_streams());
        let streams = std::mem::take(&mut *bridge.call.closing.borrow_mut());
        drop(bridge.drop_held_resources(&mut panics));
        spawn_local(async move {
            drop(finish_guest_streams(streams).await);
        });
        panics.finish();
    }
}

#[derive(Clone)]
struct Bridge {
    imports: Arc<dyn ImportDispatcher>,
    context: InvocationContext,
    component: Arc<str>,
    signatures: Signatures,
    call: CallState,
    resources: ResourceTracker,
}

/// What a call's bridge shares with its guest stream pumps: the first failure, which stops the
/// call, and the imports and guest streams to abort when it does.
///
/// The call's [`ResourceTracker`] is passed in rather than held, since the tracker holds the
/// stream opener that holds this state.
#[derive(Clone, Default)]
struct CallState {
    failure: Rc<RefCell<Option<CallError>>>,
    guest_streams: Rc<RefCell<HashMap<u64, ActiveGuestStream>>>,
    /// Guest streams reported closed whose guest side is still being closed, kept until each
    /// close completes so that a drop in the middle still finishes them.
    closing: Rc<RefCell<Vec<ActiveGuestStream>>>,
    imports: PendingImports,
}

impl CallState {
    fn has_failed(&self) -> bool {
        self.failure.borrow().is_some()
    }

    fn take_failure(&self) -> Option<CallError> {
        self.failure.borrow_mut().take()
    }

    /// Records the call's first failure, then aborts its streams and its pending imports, whose
    /// guest promises reject with the failure; later failures are ignored.
    fn remember(&self, resources: &ResourceTracker, error: CallError) {
        let reason = {
            let mut stored = self.failure.borrow_mut();
            if stored.is_some() {
                return;
            }
            let reason = rejection(&error);
            *stored = Some(error);
            reason
        };
        self.abort_streams(resources);
        self.imports.abort(&reason);
    }

    fn abort_streams(&self, resources: &ResourceTracker) {
        Self::close_host_streams(resources);
        let streams = self.guest_streams.borrow();
        let closing = self.closing.borrow();
        for stream in streams.values().chain(closing.iter()) {
            stream.writer.abort();
            stream.pump.cancel();
        }
    }

    fn close_host_streams(resources: &ResourceTracker) {
        for id in resources.host_ids() {
            if let Some(input) = resources.take_host(id) {
                input.close_reader();
            }
        }
    }
}

#[derive(Clone)]
struct ActiveGuestStream {
    writer: GuestWriter,
    stream: JsValue,
    pump: PumpControl,
}

#[derive(Clone)]
enum GuestWriter {
    Bytes(OutputStreamWriter),
    Values(OutputStreamWriter<Val>),
}

impl GuestWriter {
    fn abort(&self) {
        match self {
            Self::Bytes(writer) => writer.abort(),
            Self::Values(writer) => writer.abort(),
        }
    }
}

#[derive(Clone, Default)]
struct PumpControl(Rc<RefCell<PumpState>>);

#[derive(Default)]
struct PumpState {
    cancelled: bool,
    finished: bool,
    reading: bool,
    pump_waker: Option<Waker>,
    finish_waker: Option<Waker>,
}

impl PumpControl {
    async fn read(&self, stream: &JsValue, byte_stream: bool) -> Option<Result<JsValue, JsValue>> {
        let mut read = std::pin::pin!(read_guest_stream(stream, byte_stream));
        poll_fn(|context| {
            let mut state = self.0.borrow_mut();
            if state.cancelled {
                return Poll::Ready(None);
            }
            state.reading = true;
            state.pump_waker = Some(context.waker().clone());
            drop(state);
            read.as_mut().poll(context).map(Some)
        })
        .await
    }

    fn cancel(&self) {
        let waker = {
            let mut state = self.0.borrow_mut();
            state.cancelled = true;
            state.pump_waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn finish(&self) {
        let waker = {
            let mut state = self.0.borrow_mut();
            state.finished = true;
            state.reading = false;
            state.finish_waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    async fn wait(&self) {
        poll_fn(|context| {
            let mut state = self.0.borrow_mut();
            if state.finished {
                Poll::Ready(())
            } else {
                state.finish_waker = Some(context.waker().clone());
                Poll::Pending
            }
        })
        .await;
    }

    #[cfg(test)]
    fn is_reading(&self) -> bool {
        self.0.borrow().reading
    }
}

impl Bridge {
    fn remember(&self, error: CallError) {
        self.call.remember(&self.resources, error);
    }

    /// Records `error` as the call's failure and returns what the guest's promise rejects with.
    fn fail(&self, error: CallError) -> JsValue {
        let reason = rejection(&error);
        self.remember(error);
        reason.into()
    }

    /// Runs `task` as one of the call's pending tasks, returning the promise its guest waits on.
    fn start_task(
        &self,
        task: impl Future<Output = Result<JsValue, JsValue>> + 'static,
        aborted: Aborted,
    ) -> js_sys::Promise {
        let mut settle = None;
        let promise = js_sys::Promise::new(&mut |resolve, reject| settle = Some((resolve, reject)));
        let Some((resolve, reject)) = settle else {
            return promise;
        };
        let abort = match aborted {
            Aborted::Rejects => reject.clone(),
            Aborted::EndsTheStream => {
                JsValue::from(resolve.bind1(&JsValue::UNDEFINED, &JsValue::NULL)).unchecked_into()
            }
        };
        self.call.imports.start(abort, async move {
            let settled = match task.await {
                Ok(value) => resolve.call1(&JsValue::UNDEFINED, &value),
                Err(reason) => reject.call1(&JsValue::UNDEFINED, &reason),
            };
            drop(settled);
        });
        promise
    }

    /// Dispatches an import as a task of this call, returning the promise its guest waits on.
    fn start_import(&self, interface: String, function: String, args: Array) -> js_sys::Promise {
        let bridge = self.clone();
        self.start_task(
            async move {
                match bridge.dispatch(&interface, &function, &args).await {
                    Ok(JsResult::Return(value)) => Ok(value),
                    Ok(JsResult::Throw(value)) => Err(value),
                    Err(error) => Err(bridge.fail(error)),
                }
            },
            Aborted::Rejects,
        )
    }

    /// Reads a host stream for the guest as a task of this call.
    fn start_host_read(&self, id: u64) -> js_sys::Promise {
        let bridge = self.clone();
        self.start_task(
            async move {
                bridge
                    .read_host_stream(id)
                    .await
                    .map_err(|error| bridge.fail(error))
            },
            Aborted::EndsTheStream,
        )
    }

    async fn read_host_stream(&self, id: u64) -> Result<JsValue, CallError> {
        let Some(input) = self.resources.checkout_host(id) else {
            return Err(CallError::trap(format!("unknown host stream `{id}`")));
        };
        let mut reading = HostRead {
            resources: &self.resources,
            id,
            input: Some(input),
        };
        let Some(input) = reading.input.as_mut() else {
            return Ok(JsValue::NULL);
        };
        match input.read(&self.resources).await {
            Ok(Some(values)) => {
                reading.restore();
                Ok(values)
            }
            Ok(None) => Ok(JsValue::NULL),
            Err(error) => Err(error),
        }
    }

    fn close_host_stream(&self, id: u64) {
        if let Some(input) = self.resources.take_host(id) {
            input.close_reader();
        }
    }

    fn open_guest_stream(
        stream: JsValue,
        item: ValueType,
        resources: ResourceTracker,
        call: CallState,
    ) -> StreamHandle {
        let byte_stream = item == ValueType::U8;
        let (writer, handle) = if byte_stream {
            let (writer, output) = OutputStream::<u8>::channel();
            (GuestWriter::Bytes(writer), StreamHandle::from(output))
        } else {
            let (writer, output) = OutputStream::<Val>::channel();
            (GuestWriter::Values(writer), StreamHandle::from(output))
        };
        let id = handle.id();
        let pump = PumpControl::default();
        call.guest_streams.borrow_mut().insert(
            id,
            ActiveGuestStream {
                writer: writer.clone(),
                stream: stream.clone(),
                pump: pump.clone(),
            },
        );
        spawn_local(async move {
            while let Some(result) = pump.read(&stream, byte_stream).await {
                let value = match result {
                    Ok(value) if value.is_null() => break,
                    Ok(value) => value,
                    Err(error) => {
                        call.remember(
                            &resources,
                            CallError::trap(format!(
                                "could not read guest stream: {}",
                                js_error(&error)
                            )),
                        );
                        writer.abort();
                        break;
                    }
                };
                let written = match &writer {
                    GuestWriter::Bytes(writer) => {
                        writer.write(Uint8Array::new(&value).to_vec()).await
                    }
                    GuestWriter::Values(writer) => {
                        match lift_stream_chunk(value, &item, &resources) {
                            Ok(values) => writer.write(values).await,
                            Err(error) => {
                                call.remember(&resources, error);
                                writer.abort();
                                break;
                            }
                        }
                    }
                };
                if written.is_err() {
                    let _ = close_guest_stream(&stream).await;
                    break;
                }
            }
            if call.guest_streams.borrow_mut().remove(&id).is_some() {
                resources.close_guest(id);
            }
            pump.finish();
        });
        handle
    }

    async fn cleanup(&self) -> Result<(), CallError> {
        self.call
            .imports
            .abort(&js_sys::Error::new("the call ended before this import").into());
        CallState::close_host_streams(&self.resources);
        // Closing the generated stream settles copied reads after its instance lock is released.
        self.release_guest_streams();
        let mut failures = self.finish_closing_streams().await;
        if let Err(error) = self.release_held_resources() {
            failures.push(error.to_string());
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(CallError::trap(format!(
                "invocation cleanup failed: {}",
                failures.join("; ")
            )))
        }
    }

    async fn dispatch(
        &self,
        interface: &str,
        function: &str,
        args: &Array,
    ) -> Result<JsResult, CallError> {
        let (resolved_interface, signature) = self
            .signatures
            .import(interface, function)
            .map_err(CallError::unavailable)?;
        let args = lift_args_tracked(args, signature, &self.resources)?;
        let result = self
            .imports
            .call(
                self.context.clone(),
                self.component.clone(),
                Arc::from(resolved_interface),
                Arc::from(function),
                args,
            )
            .await?;
        lower_result_tracked(&result, signature, &self.resources)
            .inspect_err(|_| self.resources.hold_owned(&result))
    }

    fn drop_resource(&self, interface: &str, name: &str, id: u32) -> Result<(), JsValue> {
        if self.call.has_failed() {
            return Ok(());
        }
        let resource = self
            .resources
            .take(interface, name, id)
            .map_err(|error| self.fail(error))?;
        self.imports
            .drop_resource(self.context.clone(), self.component.clone(), resource)
            .map_err(|error| self.fail(error))
    }

    /// Reports the call's guest streams closed and moves them to the ones being closed.
    fn release_guest_streams(&self) {
        let streams = self
            .call
            .guest_streams
            .borrow_mut()
            .drain()
            .collect::<Vec<_>>();
        for (id, stream) in streams {
            self.resources.close_guest(id);
            self.call.closing.borrow_mut().push(stream);
        }
    }

    /// Closes the guest's side of each stream being closed, returning the closes that failed.
    async fn finish_closing_streams(&self) -> Vec<String> {
        let mut failures = Vec::new();
        loop {
            let Some(stream) = self.call.closing.borrow().first().cloned() else {
                return failures;
            };
            failures.extend(finish_guest_streams(vec![stream]).await);
            let mut closing = self.call.closing.borrow_mut();
            if !closing.is_empty() {
                closing.remove(0);
            }
        }
    }

    /// Drops the owned handles the guest still holds at their issuers, then raises any panic one
    /// of their drops raised.
    fn release_held_resources(&self) -> Result<(), CallError> {
        let mut panics = CleanupPanics::default();
        let dropped = self.drop_held_resources(&mut panics);
        panics.finish();
        dropped
    }

    /// Drops the owned handles the guest still holds at their issuers, each past a panic in
    /// another.
    fn drop_held_resources(&self, panics: &mut CleanupPanics) -> Result<(), CallError> {
        let failures = self
            .resources
            .drain()
            .into_iter()
            .filter_map(|resource| {
                panics
                    .run(|| {
                        self.imports.drop_resource(
                            self.context.clone(),
                            self.component.clone(),
                            resource,
                        )
                    })?
                    .err()
                    .map(|error| error.to_string())
            })
            .collect::<Vec<_>>();
        if failures.is_empty() {
            Ok(())
        } else {
            Err(CallError::trap(format!(
                "resource cleanup failed: {}",
                failures.join("; ")
            )))
        }
    }
}

/// Closes the guest's side of each stream and waits for its pump, returning the closes that failed.
async fn finish_guest_streams(streams: Vec<ActiveGuestStream>) -> Vec<String> {
    let mut failures = Vec::new();
    for stream in streams {
        if let Err(error) = close_guest_stream(&stream.stream).await {
            failures.push(js_error(&error));
            stream.writer.abort();
            stream.pump.cancel();
        }
        stream.pump.wait().await;
        stream.writer.abort();
    }
    failures
}

fn resource_definitions(signatures: &Signatures) -> Array {
    signatures
        .resources()
        .iter()
        .map(|resource| {
            let definition = Array::new();
            definition.push(&resource.interface.clone().into());
            definition.push(&resource.name.clone().into());
            definition.push(&resource.js_name.clone().into());
            definition.push(
                &resource
                    .constructor
                    .as_deref()
                    .map_or(JsValue::UNDEFINED, JsValue::from_str),
            );
            definition.push(&resource_functions(&resource.methods));
            definition.push(&resource_functions(&resource.statics));
            JsValue::from(definition)
        })
        .collect()
}

fn resource_functions(functions: &[crate::types::ResourceFunction]) -> Array {
    functions
        .iter()
        .map(|function| {
            JsValue::from(Array::of2(
                &JsValue::from_str(&function.wit_name),
                &JsValue::from_str(&function.js_name),
            ))
        })
        .collect()
}

/// What the guest's promise for a pending task settles to when its call stops the task.
#[derive(Clone, Copy)]
enum Aborted {
    Rejects,
    /// jco does not pass a failed host stream read on to the guest, which would wait for the
    /// stream forever, so an aborted read ends the stream instead.
    EndsTheStream,
}

/// A host stream checked out for one read. Unless the read puts it back, the stream is reported
/// closed and its reader closed, including when its call drops the read midway.
struct HostRead<'a> {
    resources: &'a ResourceTracker,
    id: u64,
    input: Option<crate::values::HostStream>,
}

impl HostRead<'_> {
    fn restore(mut self) {
        if let Some(input) = self.input.take() {
            self.resources.restore_host(self.id, input);
        }
    }
}

impl Drop for HostRead<'_> {
    fn drop(&mut self) {
        if let Some(input) = self.input.take() {
            self.resources.finish_host(self.id);
            input.close_reader();
        }
    }
}

/// The JavaScript error a guest's promise rejects with when `error` stops its call.
fn rejection(error: &CallError) -> js_sys::Error {
    js_sys::Error::new(&error.to_string())
}

fn js_error(value: &JsValue) -> String {
    value
        .as_string()
        .or_else(|| {
            js_sys::Reflect::get(value, &"message".into())
                .ok()
                .and_then(|message| message.as_string())
        })
        .unwrap_or_else(|| format!("JavaScript error: {value:?}"))
}

fn guest_trap(error: &JsValue) -> CallError {
    let message = js_error(error);
    let code = trap_code(&message);
    let message = code.map_or_else(
        || format!("wasm trap: {message}"),
        |code| format!("wasm trap: {code}"),
    );
    CallError::guest_trap(message, code, None)
}

fn trap_code(message: &str) -> Option<TrapCode> {
    let message = message.to_ascii_lowercase();
    if message.contains("unreachable") {
        Some(TrapCode::Unreachable)
    } else if message.contains("memory access out of bounds")
        || message.contains("out of bounds memory access")
        || message.contains("index out of bounds")
    {
        Some(TrapCode::MemoryOutOfBounds)
    } else if message.contains("maximum call stack size exceeded")
        || message.contains("call stack exhausted")
        || message.contains("stack overflow")
        || message.contains("too much recursion")
    {
        Some(TrapCode::StackOverflow)
    } else if message.contains("divide by zero") || message.contains("division by zero") {
        Some(TrapCode::IntegerDivideByZero)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use js_sys::{Object, Promise, Reflect};
    use wasm_bindgen_futures::JsFuture;
    use wasm_bindgen_test::wasm_bindgen_test;

    use super::*;
    use crate::types::{FunctionType, ValueType};

    const HOST: &str = "example:test/host@1.0.0";

    #[test]
    fn debug_reports_instantiations() {
        let engine = JcoEngine::new();
        let debug = format!("{engine:?}");
        assert!(debug.contains("instantiations: 0"));
        assert!(debug.contains("calls_in_flight: 0"));
    }

    #[wasm_bindgen_test]
    fn a_limit_set_on_a_clone_leaves_the_original_alone() {
        let engine = JcoEngine::new();
        let limited = engine.clone().max_calls_in_flight(NonZeroUsize::MIN);
        assert!(format!("{engine:?}").contains("max_calls_in_flight: 32"));
        assert!(format!("{limited:?}").contains("max_calls_in_flight: 1"));
    }

    #[derive(Default)]
    struct CountingDispatcher(Cell<usize>);

    impl ImportDispatcher for CountingDispatcher {
        fn call(
            &self,
            _context: InvocationContext,
            _caller: Arc<str>,
            _interface: Arc<str>,
            _function: Arc<str>,
            _args: Vals,
        ) -> BoxFuture<'_, Result<Vals, CallError>> {
            self.0.set(self.0.get() + 1);
            Box::pin(std::future::ready(Ok(Vec::new())))
        }

        fn call_engine(
            &self,
            _call: wasm_junction_core::EngineCall,
        ) -> BoxFuture<'_, Result<Vals, CallError>> {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }

        fn drop_resource(
            &self,
            _context: InvocationContext,
            _caller: Arc<str>,
            _resource: wasm_junction_core::Resource,
        ) -> Result<(), CallError> {
            self.0.set(self.0.get() + 1);
            Ok(())
        }
    }

    #[cfg_attr(
        target_arch = "wasm32",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "the test dispatcher stays on the browser thread"
        )
    )]
    #[wasm_bindgen_test]
    fn remembered_failure_blocks_resource_drops() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let bridge = Bridge {
            imports: dispatcher.clone(),
            context: InvocationContext::default(),
            component: Arc::from("resource-client"),
            signatures: Signatures::for_test_import(
                HOST,
                "read",
                FunctionType {
                    params: vec![ValueType::String],
                    result: Some(ValueType::U32),
                },
            ),
            call: CallState {
                failure: Rc::new(RefCell::new(Some(CallError::refused("denied")))),
                ..CallState::default()
            },
            resources: ResourceTracker::default(),
        };
        bridge.drop_resource(HOST, "session", 7).unwrap();
        assert_eq!(dispatcher.0.get(), 0);
    }

    #[wasm_bindgen_test]
    fn an_error_result_that_fails_to_lift_is_returned_for_cleanup_to_follow() {
        let signature = FunctionType {
            params: Vec::new(),
            result: Some(ValueType::Result {
                ok: None,
                err: Some(Box::new(ValueType::String)),
            }),
        };
        let thrown = Object::new();
        Reflect::set(&thrown, &"payload".into(), &42.into()).unwrap();
        let label = CallLabel {
            component: "summarizer",
            interface: HOST,
            function: "summarize",
        };

        let error = settled_result(
            Err(thrown.into()),
            None,
            &signature,
            &ResourceTracker::default(),
            &label,
        )
        .unwrap_err();

        assert!(error.to_string().contains("string"), "{error}");
    }

    #[wasm_bindgen_test]
    fn a_call_failure_wins_over_what_its_guest_returned() {
        let label = CallLabel {
            component: "summarizer",
            interface: HOST,
            function: "summarize",
        };

        let error = settled_result(
            Ok(JsValue::UNDEFINED),
            Some(CallError::refused("notes provider refused the call")),
            &FunctionType {
                params: Vec::new(),
                result: None,
            },
            &ResourceTracker::default(),
            &label,
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "notes provider refused the call");
    }

    /// Answers every import with the same values.
    struct Answer(Vals);

    impl ImportDispatcher for Answer {
        fn call(
            &self,
            _context: InvocationContext,
            _caller: Arc<str>,
            _interface: Arc<str>,
            _function: Arc<str>,
            _args: Vals,
        ) -> BoxFuture<'_, Result<Vals, CallError>> {
            Box::pin(std::future::ready(Ok(self.0.clone())))
        }

        fn call_engine(
            &self,
            _call: wasm_junction_core::EngineCall,
        ) -> BoxFuture<'_, Result<Vals, CallError>> {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }

        fn drop_resource(
            &self,
            _context: InvocationContext,
            _caller: Arc<str>,
            _resource: wasm_junction_core::Resource,
        ) -> Result<(), CallError> {
            Ok(())
        }
    }

    #[cfg_attr(
        target_arch = "wasm32",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "the test dispatcher stays on the browser thread"
        )
    )]
    #[wasm_bindgen_test]
    async fn a_result_that_fails_to_lower_midway_keeps_every_owned_handle_once() {
        const FILES: &str = "example:files/host@1.0.0";
        let file = ValueType::Resource(crate::types::ResourceType {
            interface: FILES.to_owned(),
            name: "file".to_owned(),
            ownership: wasm_junction_core::ResourceOwnership::Own,
        });
        let lowered = wasm_junction_core::Resource::__owned(FILES, "file", 1);
        let unlowered = wasm_junction_core::Resource::__owned(FILES, "file", 2);
        let bridge = Bridge {
            imports: Arc::new(Answer(vec![Val::Tuple(vec![
                Val::Resource(lowered.clone()),
                Val::from("not a size"),
                Val::Resource(unlowered.clone()),
            ])])),
            context: InvocationContext::default(),
            component: Arc::from("archiver"),
            signatures: Signatures::for_test_import(
                FILES,
                "open-pair",
                FunctionType {
                    params: Vec::new(),
                    result: Some(ValueType::Tuple(vec![file.clone(), ValueType::U32, file])),
                },
            ),
            call: CallState::default(),
            resources: ResourceTracker::default(),
        };

        let error = bridge
            .dispatch(FILES, "open-pair", &Array::new())
            .await
            .err()
            .unwrap();

        assert!(error.to_string().contains("u32"), "{error}");
        assert_eq!(bridge.resources.drain(), [lowered, unlowered]);
    }

    #[cfg_attr(
        target_arch = "wasm32",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "the test dispatcher stays on the browser thread"
        )
    )]
    #[wasm_bindgen_test]
    async fn cancellation_ends_a_pump_blocked_in_a_guest_read() {
        let dispatcher = Arc::new(CountingDispatcher::default());
        let bridge = Bridge {
            imports: dispatcher,
            context: InvocationContext::default(),
            component: Arc::from("streams"),
            signatures: Signatures::for_test_import(
                HOST,
                "read",
                FunctionType {
                    params: Vec::new(),
                    result: None,
                },
            ),
            call: CallState::default(),
            resources: ResourceTracker::default(),
        };
        let stream = Object::new();
        let read =
            Closure::wrap(
                Box::new(|_options: JsValue| Promise::new(&mut |_resolve, _reject| {}))
                    as Box<dyn FnMut(JsValue) -> Promise>,
            );
        Reflect::set(&stream, &"read".into(), read.as_ref()).unwrap();
        let closed = Rc::new(Cell::new(false));
        let close_state = closed.clone();
        let close = Closure::wrap(Box::new(move || {
            close_state.set(true);
            Promise::resolve(&JsValue::UNDEFINED)
        }) as Box<dyn FnMut() -> Promise>);
        Reflect::set(&stream, &"return".into(), close.as_ref()).unwrap();

        let handle = Bridge::open_guest_stream(
            stream.into(),
            ValueType::U8,
            bridge.resources.clone(),
            bridge.call.clone(),
        );
        bridge.resources.register_guest(handle);
        let pump = bridge
            .call
            .guest_streams
            .borrow()
            .values()
            .next()
            .unwrap()
            .pump
            .clone();
        for _ in 0..10 {
            if pump.is_reading() {
                break;
            }
            JsFuture::from(Promise::resolve(&JsValue::UNDEFINED))
                .await
                .unwrap();
        }
        assert!(pump.is_reading());
        let active = Rc::downgrade(&bridge.call.guest_streams);

        bridge.remember(CallError::cancelled("the call was cancelled"));
        bridge.cleanup().await.unwrap();
        assert!(closed.get());
        drop(bridge);
        assert!(active.upgrade().is_none());
    }

    #[cfg_attr(
        target_arch = "wasm32",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "the test dispatcher stays on the browser thread"
        )
    )]
    #[wasm_bindgen_test]
    async fn normal_close_preserves_copied_data_and_reports_close_failure() {
        for (copied, close_error) in [
            (None, false),
            (Some(b"copied".as_slice()), false),
            (None, true),
        ] {
            let bridge = Bridge {
                imports: Arc::new(CountingDispatcher::default()),
                context: InvocationContext::default(),
                component: Arc::from("streams"),
                signatures: Signatures::for_test_import(
                    HOST,
                    "read",
                    FunctionType {
                        params: Vec::new(),
                        result: None,
                    },
                ),
                call: CallState::default(),
                resources: ResourceTracker::default(),
            };
            let stream = Object::new();
            let pending = Rc::new(RefCell::new(None::<js_sys::Function>));
            let closed = Rc::new(Cell::new(false));
            let read_pending = pending.clone();
            let read_closed = closed.clone();
            let read = Closure::wrap(Box::new(move |_options: JsValue| {
                if read_closed.get() {
                    return Promise::resolve(&stream_result(None));
                }
                Promise::new(&mut |resolve, _reject| *read_pending.borrow_mut() = Some(resolve))
            }) as Box<dyn FnMut(JsValue) -> Promise>);
            Reflect::set(&stream, &"read".into(), read.as_ref()).unwrap();
            let close = Closure::wrap(Box::new(move || {
                if close_error {
                    return Promise::reject(&js_sys::Error::new("close failed"));
                }
                closed.set(true);
                pending
                    .borrow_mut()
                    .take()
                    .unwrap()
                    .call1(&JsValue::UNDEFINED, &stream_result(copied))
                    .unwrap();
                Promise::resolve(&JsValue::UNDEFINED)
            }) as Box<dyn FnMut() -> Promise>);
            Reflect::set(&stream, &"return".into(), close.as_ref()).unwrap();
            let handle = Bridge::open_guest_stream(
                stream.into(),
                ValueType::U8,
                bridge.resources.clone(),
                bridge.call.clone(),
            );
            let mut input =
                wasm_junction_core::InputStream::<u8>::from_handle(handle.clone()).unwrap();
            bridge.resources.register_guest(handle);
            let pump = bridge
                .call
                .guest_streams
                .borrow()
                .values()
                .next()
                .unwrap()
                .pump
                .clone();
            for _ in 0..10 {
                if pump.is_reading() {
                    break;
                }
                JsFuture::from(Promise::resolve(&JsValue::UNDEFINED))
                    .await
                    .unwrap();
            }
            assert!(pump.is_reading());
            let cleanup = bridge.cleanup().await;
            if close_error {
                assert!(cleanup.unwrap_err().to_string().contains("close failed"));
            } else {
                cleanup.unwrap();
            }
            if let Some(copied) = copied {
                assert_eq!(input.read().await.unwrap(), Some(copied.to_vec()));
            }
            assert_eq!(
                input.read().await.unwrap_err().to_string(),
                "stream was aborted when its invocation ended"
            );
        }
    }

    fn stream_result(bytes: Option<&[u8]>) -> JsValue {
        let result = Object::new();
        Reflect::set(
            &result,
            &"done".into(),
            &JsValue::from_bool(bytes.is_none()),
        )
        .unwrap();
        if let Some(bytes) = bytes {
            Reflect::set(&result, &"value".into(), &Uint8Array::from(bytes)).unwrap();
        }
        result.into()
    }

    #[cfg_attr(
        target_arch = "wasm32",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "the test dispatcher stays on the browser thread"
        )
    )]
    #[wasm_bindgen_test]
    async fn a_stream_still_closing_when_cleanup_is_dropped_stays_with_its_call() {
        let bridge = Bridge {
            imports: Arc::new(CountingDispatcher::default()),
            context: InvocationContext::default(),
            component: Arc::from("streams"),
            signatures: Signatures::for_test_import(
                HOST,
                "read",
                FunctionType {
                    params: Vec::new(),
                    result: None,
                },
            ),
            call: CallState::default(),
            resources: ResourceTracker::default(),
        };
        let stream = Object::new();
        let read =
            Closure::wrap(
                Box::new(|_options: JsValue| Promise::new(&mut |_resolve, _reject| {}))
                    as Box<dyn FnMut(JsValue) -> Promise>,
            );
        Reflect::set(&stream, &"read".into(), read.as_ref()).unwrap();
        let closes = Rc::new(RefCell::new(Vec::<js_sys::Function>::new()));
        let pending_closes = closes.clone();
        let close = Closure::wrap(Box::new(move || {
            Promise::new(&mut |resolve, _reject| pending_closes.borrow_mut().push(resolve))
        }) as Box<dyn FnMut() -> Promise>);
        Reflect::set(&stream, &"return".into(), close.as_ref()).unwrap();
        let handle = Bridge::open_guest_stream(
            stream.into(),
            ValueType::U8,
            bridge.resources.clone(),
            bridge.call.clone(),
        );
        bridge.resources.register_guest(handle);
        let pump = bridge
            .call
            .guest_streams
            .borrow()
            .values()
            .next()
            .unwrap()
            .pump
            .clone();

        {
            let mut cleanup = std::pin::pin!(bridge.cleanup());
            let waker = std::task::Waker::noop();
            assert!(
                cleanup
                    .as_mut()
                    .poll(&mut std::task::Context::from_waker(waker))
                    .is_pending()
            );
        }

        assert_eq!(bridge.call.closing.borrow().len(), 1);

        drop(StopIfDropped(Some(bridge.clone())));
        for _ in 0..10 {
            for resolve in closes.take() {
                resolve.call0(&JsValue::UNDEFINED).unwrap();
            }
            if Rc::strong_count(&pump.0) == 1 {
                break;
            }
            JsFuture::from(Promise::resolve(&JsValue::UNDEFINED))
                .await
                .unwrap();
        }
        assert!(pump.0.borrow().finished);
        assert_eq!(
            Rc::strong_count(&pump.0),
            1,
            "the stream still closing was never finished"
        );
    }

    #[wasm_bindgen_test]
    async fn pump_failure_aborts_a_sibling_guest_stream() {
        let resources = ResourceTracker::default();
        let call = CallState::default();

        let pending = Object::new();
        let pending_read =
            Closure::wrap(
                Box::new(|_options: JsValue| Promise::new(&mut |_resolve, _reject| {}))
                    as Box<dyn FnMut(JsValue) -> Promise>,
            );
        Reflect::set(&pending, &"read".into(), pending_read.as_ref()).unwrap();
        let sibling = Bridge::open_guest_stream(
            pending.into(),
            ValueType::String,
            resources.clone(),
            call.clone(),
        );

        let rejected = Object::new();
        let rejected_read = Closure::wrap(Box::new(|_options: JsValue| {
            Promise::reject(&JsValue::from_str("pump failed"))
        }) as Box<dyn FnMut(JsValue) -> Promise>);
        Reflect::set(&rejected, &"read".into(), rejected_read.as_ref()).unwrap();
        Bridge::open_guest_stream(rejected.into(), ValueType::String, resources, call.clone());

        let mut sibling =
            wasm_junction_core::InputStream::<Val>::__from_handle_with(sibling, Ok).unwrap();
        assert_eq!(
            sibling.read().await.unwrap_err().to_string(),
            "stream was aborted when its invocation ended"
        );
        assert!(
            call.take_failure()
                .unwrap()
                .to_string()
                .contains("pump failed")
        );
    }

    /// A timer that fires once after a delay unless dropped first, waking the worker when it
    /// does.
    struct WakeUp(JsValue);

    impl WakeUp {
        fn after(milliseconds: f64) -> Self {
            let id = global_function("setTimeout")
                .call2(
                    &JsValue::UNDEFINED,
                    &js_sys::Function::new_no_args(""),
                    &milliseconds.into(),
                )
                .unwrap();
            Self(id)
        }
    }

    impl Drop for WakeUp {
        fn drop(&mut self) {
            global_function("clearTimeout")
                .call1(&JsValue::UNDEFINED, &self.0)
                .unwrap();
        }
    }

    fn global_function(name: &str) -> js_sys::Function {
        Reflect::get(&js_sys::global(), &name.into())
            .unwrap()
            .unchecked_into()
    }

    /// A compile left waiting for another task to wake the worker would wait for the pending
    /// [`WakeUp`], about a second; without one it would never finish.
    ///
    /// The timer starts just before each compile, so a stalled compile takes at least the full
    /// wake-up delay. The limit sits just under it, which still catches every stall while
    /// leaving a heavily loaded machine most of a second for an ordinary compile.
    #[wasm_bindgen_test]
    async fn compiles_finish_without_waiting_for_another_task() {
        const COMPILES: usize = 5000;
        const WAKE_UP_MILLISECONDS: f64 = 1000.0;
        const LIMIT_MILLISECONDS: f64 = 900.0;
        let names = Array::of1(&"notes.core.wasm".into());
        let modules = Array::of1(&Uint8Array::from(b"\0asm\x01\0\0\0".as_slice()));
        for compile in 0..COMPILES {
            let _wake_up = WakeUp::after(WAKE_UP_MILLISECONDS);
            let started = js_sys::Date::now();
            compile_component("export {};", &names, &modules, &Array::new())
                .await
                .unwrap();
            let took = js_sys::Date::now() - started;
            assert!(
                took < LIMIT_MILLISECONDS,
                "compile {compile} of {COMPILES} took {took} ms"
            );
        }
    }
}
