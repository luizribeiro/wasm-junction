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
    BoxFuture, CallError, CompiledComponent, Engine, EngineError, ImportDispatcher,
    InvocationContext, OutputStream, OutputStreamWriter, StreamHandle, TrapCode, Val, Vals,
};

use crate::types::{Signatures, ValueType};
use crate::values::{
    JsResult, ResourceTracker, default_result, lift_args_tracked, lift_result_error_tracked,
    lift_result_tracked, lift_stream_chunk, lower_args_tracked, lower_result_tracked,
};
use crate::{TranspiledComponent, transpile_component};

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

    fn poison(value: JsValue) -> JsValue;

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

    #[cfg_attr(
        target_arch = "wasm32",
        allow(
            clippy::too_many_lines,
            reason = "JavaScript callback lifetimes must span invocation and cleanup in one async block"
        )
    )]
    fn call(
        &self,
        imports: Arc<dyn ImportDispatcher>,
        context: InvocationContext,
        component: Arc<str>,
        interface: Arc<str>,
        function: Arc<str>,
        args: Vals,
    ) -> BoxFuture<'_, Result<Vals, CallError>> {
        let Some(signature) = self.signatures.export(&interface, &function).cloned() else {
            return Box::pin(std::future::ready(Err(CallError::unavailable(format!(
                "missing component export `{interface}.{function}`"
            )))));
        };
        let label = CallLabel {
            component: &component,
            interface: &interface,
            function: &function,
        };
        let slot = match CallSlot::unless_nested(&self.engine, &context, &label) {
            Ok(slot) => slot,
            Err(error) => return Box::pin(std::future::ready(Err(error))),
        };
        let resources = ResourceTracker::with_imports(imports.clone(), context.invocation_id());
        let args = lower_args_tracked(args, &signature, &resources);
        Box::pin(async move {
            let args = args?;
            let import_error = Rc::new(RefCell::new(None));
            let guest_streams: Rc<RefCell<HashMap<u64, ActiveGuestStream>>> = Rc::default();
            let opener_streams = guest_streams.clone();
            let opener_error = import_error.clone();
            resources.set_guest_stream_opener(move |stream, item, resources| {
                Ok(Bridge::open_guest_stream(
                    stream,
                    item.clone(),
                    resources,
                    opener_streams.clone(),
                    opener_error.clone(),
                ))
            });
            let bridge = Bridge {
                imports,
                context,
                component: component.clone(),
                signatures: self.signatures.clone(),
                import_error: import_error.clone(),
                resources: resources.clone(),
                guest_streams,
            };
            let drop_bridge = bridge.clone();
            let read_bridge = bridge.clone();
            let close_bridge = bridge.clone();
            let cleanup_bridge = bridge.clone();
            let callback = Closure::wrap(Box::new(
                move |interface: String, function: String, args: Array| {
                    let bridge = bridge.clone();
                    future_to_promise(async move {
                        match bridge.dispatch(&interface, &function, &args).await {
                            Ok(JsResult::Return(value)) => Ok(value),
                            Ok(JsResult::Throw(value)) => Err(value),
                            Ok(JsResult::Poison(value)) => Ok(poison(value)),
                            Err(error) => {
                                bridge.remember(error.clone());
                                Err(js_sys::Error::new(&error.to_string()).into())
                            }
                        }
                    })
                },
            )
                as Box<dyn Fn(String, String, Array) -> js_sys::Promise>);
            let drop_callback = Closure::wrap(Box::new(
                move |interface: String, resource: String, id: u32| {
                    let bridge = drop_bridge.clone();
                    future_to_promise(async move {
                        bridge.drop_resource(interface, resource, id).await?;
                        Ok(JsValue::UNDEFINED)
                    })
                },
            )
                as Box<dyn Fn(String, String, u32) -> js_sys::Promise>);
            let read_callback = Closure::wrap(Box::new(move |id: u64| {
                let bridge = read_bridge.clone();
                future_to_promise(async move {
                    bridge.read_host_stream(id).await.map_err(|error| {
                        bridge.remember(error.clone());
                        js_sys::Error::new(&error.to_string()).into()
                    })
                })
            })
                as Box<dyn Fn(u64) -> js_sys::Promise>);
            let close_callback = Closure::wrap(Box::new(move |id: u64| {
                let bridge = close_bridge.clone();
                future_to_promise(async move {
                    bridge.close_host_stream(id);
                    Ok(JsValue::UNDEFINED)
                })
            })
                as Box<dyn Fn(u64) -> js_sys::Promise>);
            self.engine
                .instantiations
                .set(self.engine.instantiations.get().saturating_add(1));
            let functions: [JsValue; 4] = [
                callback.as_ref().clone(),
                drop_callback.as_ref().clone(),
                read_callback.as_ref().clone(),
                close_callback.as_ref().clone(),
            ];
            let held_until_settled = (slot, callback, drop_callback, read_callback, close_callback);
            let settled = Closure::once_into_js(move || drop(held_until_settled));
            let dropped = PoisonIfDropped(Some(cleanup_bridge.clone()));
            let result = invoke(
                &self.runtime,
                &interface,
                &function,
                &args,
                functions[0].unchecked_ref(),
                functions[1].unchecked_ref(),
                functions[2].unchecked_ref(),
                functions[3].unchecked_ref(),
                settled.unchecked_ref(),
            )
            .await;
            dropped.disarm();
            let result = match result {
                Ok(result) => {
                    if let Some(error) = import_error.borrow_mut().take() {
                        Err(error)
                    } else {
                        lift_result_tracked(result, &signature, &resources)
                    }
                }
                Err(error) => {
                    if let Some(error) = import_error.borrow_mut().take() {
                        Err(error)
                    } else if is_instantiation_out_of_memory(&error) {
                        let call = CallLabel {
                            component: &component,
                            interface: &interface,
                            function: &function,
                        };
                        Err(CallError::unavailable(format!(
                            "browser engine ran out of WebAssembly memory for {call} ({}); retry \
                             once calls finish or lower `JcoEngine::max_calls_in_flight`",
                            js_error(&error)
                        )))
                    } else if let Some(result) =
                        lift_result_error_tracked(&error, &signature, &resources)?
                    {
                        Ok(result)
                    } else {
                        Err(guest_trap(&error))
                    }
                }
            };
            match (result, cleanup_bridge.cleanup().await) {
                (Ok(values), Ok(())) => Ok(values),
                (Err(error), Ok(())) => Err(error),
                (Ok(_), Err(cleanup)) => Err(cleanup),
                (Err(error), Err(cleanup)) => Err(error.with_cleanup_error(cleanup)),
            }
        })
    }
}

/// Keeps a dropped call's guest from reaching the host again, so that it finishes and settles.
struct PoisonIfDropped(Option<Bridge>);

impl PoisonIfDropped {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for PoisonIfDropped {
    fn drop(&mut self) {
        if let Some(bridge) = self.0.take() {
            bridge.remember(CallError::trap("the call was dropped before it finished"));
        }
    }
}

#[derive(Clone)]
struct Bridge {
    imports: Arc<dyn ImportDispatcher>,
    context: InvocationContext,
    component: Arc<str>,
    signatures: Signatures,
    import_error: Rc<RefCell<Option<CallError>>>,
    resources: ResourceTracker,
    guest_streams: Rc<RefCell<HashMap<u64, ActiveGuestStream>>>,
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

fn remember_stream_error(
    stored: &RefCell<Option<CallError>>,
    resources: &ResourceTracker,
    streams: &RefCell<HashMap<u64, ActiveGuestStream>>,
    error: CallError,
) {
    let first = {
        let mut stored = stored.borrow_mut();
        if stored.is_some() {
            false
        } else {
            *stored = Some(error);
            true
        }
    };
    if first {
        Bridge::abort_streams_for(resources, streams);
    }
}

impl Bridge {
    fn remember(&self, error: CallError) {
        let first = {
            let mut stored = self.import_error.borrow_mut();
            if stored.is_some() {
                false
            } else {
                *stored = Some(error);
                true
            }
        };
        if first {
            self.abort_streams();
        }
    }

    async fn read_host_stream(&self, id: u64) -> Result<JsValue, CallError> {
        if self.import_error.borrow().is_some() {
            return Err(CallError::trap("stream read after import failure"));
        }
        let Some(input) = self.resources.checkout_host(id) else {
            return Err(CallError::trap(format!("unknown host stream `{id}`")));
        };
        let mut input = input;
        match input.read(&self.resources).await {
            Ok(Some(values)) => {
                self.resources.restore_host(id, input);
                Ok(values)
            }
            Ok(None) => {
                self.resources.finish_host(id);
                Ok(JsValue::NULL)
            }
            Err(error) => {
                self.resources.finish_host(id);
                Err(error)
            }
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
        active: Rc<RefCell<HashMap<u64, ActiveGuestStream>>>,
        import_error: Rc<RefCell<Option<CallError>>>,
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
        active.borrow_mut().insert(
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
                        remember_stream_error(
                            &import_error,
                            &resources,
                            &active,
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
                                remember_stream_error(&import_error, &resources, &active, error);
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
            if active.borrow_mut().remove(&id).is_some() {
                resources.close_guest(id);
            }
            pump.finish();
        });
        handle
    }

    fn abort_streams(&self) {
        Self::abort_streams_for(&self.resources, &self.guest_streams);
    }

    fn abort_streams_for(
        resources: &ResourceTracker,
        guest_streams: &RefCell<HashMap<u64, ActiveGuestStream>>,
    ) {
        for id in resources.host_ids() {
            if let Some(input) = resources.take_host(id) {
                input.close_reader();
            }
        }
        for stream in guest_streams.borrow().values() {
            stream.writer.abort();
            stream.pump.cancel();
        }
    }

    async fn cleanup(&self) -> Result<(), CallError> {
        self.abort_streams();
        let streams = self.guest_streams.borrow_mut().drain().collect::<Vec<_>>();
        let mut failures = Vec::new();
        for (id, stream) in streams {
            if let Err(error) = close_guest_stream(&stream.stream).await {
                failures.push(js_error(&error));
            }
            stream.pump.wait().await;
            self.resources.close_guest(id);
        }
        if let Err(error) = self.cleanup_resources().await {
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
        if self.import_error.borrow().is_some() {
            return default_result(signature);
        }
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
            .await;
        match result {
            Ok(result) => match lower_result_tracked(&result, signature, &self.resources) {
                Ok(result) => Ok(result),
                Err(error) => {
                    self.remember(error);
                    default_result(signature)
                }
            },
            Err(error) => {
                self.remember(error);
                default_result(signature)
            }
        }
    }

    async fn drop_resource(&self, interface: String, name: String, id: u32) -> Result<(), JsValue> {
        if self.import_error.borrow().is_some() {
            return Ok(());
        }
        let resource = self
            .resources
            .take(&interface, &name, id)
            .map_err(|error| {
                self.remember(error.clone());
                js_sys::Error::new(&error.to_string())
            })?;
        self.imports
            .drop_resource(self.context.clone(), self.component.clone(), resource)
            .await
            .map_err(|error| {
                self.remember(error.clone());
                js_sys::Error::new(&error.to_string()).into()
            })
    }

    async fn cleanup_resources(&self) -> Result<(), CallError> {
        let resources = self.resources.drain();
        let mut failures = Vec::new();
        for resource in resources {
            if let Err(error) = self
                .imports
                .drop_resource(self.context.clone(), self.component.clone(), resource)
                .await
            {
                failures.push(error.to_string());
            }
        }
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
        ) -> BoxFuture<'_, Result<(), CallError>> {
            self.0.set(self.0.get() + 1);
            Box::pin(std::future::ready(Ok(())))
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
    async fn remembered_failure_blocks_bridge_dispatch_and_drop() {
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
            import_error: Rc::new(RefCell::new(Some(CallError::refused("denied")))),
            resources: ResourceTracker::default(),
            guest_streams: Rc::default(),
        };
        let args = Array::of1(&JsValue::from_str("Ada"));
        assert!(matches!(
            bridge.dispatch(HOST, "read", &args).await.unwrap(),
            JsResult::Poison(_)
        ));
        bridge
            .drop_resource(HOST.to_owned(), "session".to_owned(), 7)
            .await
            .unwrap();
        assert_eq!(dispatcher.0.get(), 0);
    }

    #[cfg_attr(
        target_arch = "wasm32",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "the test dispatcher stays on the browser thread"
        )
    )]
    #[wasm_bindgen_test]
    async fn cleanup_ends_a_pump_blocked_in_a_guest_read() {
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
            import_error: Rc::default(),
            resources: ResourceTracker::default(),
            guest_streams: Rc::default(),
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
            bridge.guest_streams.clone(),
            bridge.import_error.clone(),
        );
        bridge.resources.register_guest(handle);
        let pump = bridge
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
        let active = Rc::downgrade(&bridge.guest_streams);

        bridge.cleanup().await.unwrap();
        assert!(closed.get());
        drop(bridge);
        assert!(active.upgrade().is_none());
    }

    #[wasm_bindgen_test]
    async fn pump_failure_aborts_a_sibling_guest_stream() {
        let resources = ResourceTracker::default();
        let streams = Rc::new(RefCell::new(HashMap::new()));
        let error = Rc::new(RefCell::new(None));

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
            streams.clone(),
            error.clone(),
        );

        let rejected = Object::new();
        let rejected_read = Closure::wrap(Box::new(|_options: JsValue| {
            Promise::reject(&JsValue::from_str("pump failed"))
        }) as Box<dyn FnMut(JsValue) -> Promise>);
        Reflect::set(&rejected, &"read".into(), rejected_read.as_ref()).unwrap();
        Bridge::open_guest_stream(
            rejected.into(),
            ValueType::String,
            resources,
            streams,
            error.clone(),
        );

        let mut sibling =
            wasm_junction_core::InputStream::<Val>::__from_handle_with(sibling, Ok).unwrap();
        assert_eq!(
            sibling.read().await.unwrap_err().to_string(),
            "stream was aborted when its invocation ended"
        );
        assert!(
            error
                .borrow()
                .as_ref()
                .unwrap()
                .to_string()
                .contains("pump failed")
        );
    }
}
