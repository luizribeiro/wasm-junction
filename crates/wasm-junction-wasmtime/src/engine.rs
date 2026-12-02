use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

#[cfg(feature = "wasi-http")]
use wasm_junction_core::WASI_HTTP_PROVIDER_NAME;
#[cfg(feature = "wasi")]
use wasm_junction_core::{Access, WASI_PROVIDER_NAME, WasiSettings};
use wasm_junction_core::{
    BoxFuture, CallError, CleanupPanics, CompiledComponent, Engine, EngineError, FutureHandle,
    GuestBacktrace, GuestFrame, HeldResources, ImportDispatcher, InvocationContext, Resource,
    TrapCode, Val, Vals, validate_resource_lowering,
};
use wasmtime::component::{
    Component, FutureAny, InstancePre, Linker, ResourceAny, ResourceDynamic, ResourceType,
    Val as WasmtimeVal,
};
use wasmtime::{AsContextMut, Config, Engine as RuntimeEngine, Store};
#[cfg(feature = "wasi")]
use wasmtime_wasi::{FsPerms, WasiCtxBuilder, WasiCtxView, WasiView};
#[cfg(feature = "wasi-http")]
use wasmtime_wasi_http::{WasiHttpCtxView, WasiHttpView};

#[cfg(feature = "wasi-http")]
use crate::__engine::WASI_HTTP_INTERFACES;
#[cfg(feature = "wasi")]
use crate::__engine::WASI_INTERFACES;
use crate::compile_cache::CompileCache;
use crate::futures::ActiveFutures;
use crate::imports::{ResourceDefinition, define_imports};
use crate::signatures::{SignatureMap, all_signatures, signature};
use crate::stream_types::validate_component_streams;
use crate::streams::{lower_typed_stream, recover_exported_stream};
use crate::values::{ExpectedResource, LiftValue, LowerValue, from_wasmtime, to_wasmtime};
#[cfg(feature = "wasi")]
use crate::wasi::{WasiState, add_gates};

pub(crate) struct StoreData {
    pub(crate) imports: Arc<dyn ImportDispatcher>,
    pub(crate) context: InvocationContext,
    pub(crate) component: Arc<str>,
    #[cfg(feature = "wasi")]
    wasi: WasiState,
    pub(crate) resources: Arc<[ResourceDefinition]>,
    pub(crate) held_resources: HeldResources,
    pub(crate) active_streams: crate::streams::ActiveStreams,
    pub(crate) active_futures: ActiveFutures<FutureAny>,
}

#[cfg(test)]
impl StoreData {
    pub(crate) fn for_value_test(imports: Arc<dyn ImportDispatcher>) -> Self {
        #[cfg(feature = "wasi")]
        let wasi = wasi_context(&WasiSettings::new()).unwrap();
        Self {
            imports,
            context: InvocationContext::default(),
            component: Arc::from("test"),
            #[cfg(feature = "wasi")]
            wasi,
            resources: Arc::from([]),
            held_resources: HeldResources::default(),
            active_streams: Arc::new(Mutex::new(HashMap::new())),
            active_futures: ActiveFutures::default(),
        }
    }
}

#[cfg(feature = "wasi")]
impl WasiView for StoreData {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi.context,
            table: &mut self.wasi.table,
        }
    }
}

#[cfg(feature = "wasi-http")]
impl WasiHttpView for StoreData {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            hooks: &mut self.wasi.http_hooks,
            table: &mut self.wasi.table,
            ctx: &mut self.wasi.http,
        }
    }
}

#[cfg(feature = "wasi")]
impl StoreData {
    #[cfg(test)]
    pub(crate) fn for_wasi_test(
        imports: Arc<dyn ImportDispatcher>,
        context: InvocationContext,
        wasi: WasiState,
    ) -> Self {
        Self {
            imports,
            context,
            component: Arc::from("test"),
            wasi,
            resources: Arc::from([]),
            held_resources: HeldResources::default(),
            active_streams: Arc::new(Mutex::new(HashMap::new())),
            active_futures: ActiveFutures::default(),
        }
    }

    pub(crate) fn wasi_table(&mut self) -> &mut wasmtime::component::ResourceTable {
        &mut self.wasi.table
    }

    pub(crate) fn open_wasi_channel(&mut self, id: u32) -> bool {
        self.wasi.open_channel(id)
    }

    pub(crate) fn close_wasi_channel(&mut self, id: u32) -> bool {
        self.wasi.close_channel(id)
    }

    pub(crate) fn set_descriptor_guest_path(&mut self, id: u32, guest_path: String) {
        self.wasi.set_descriptor_guest_path(id, guest_path);
    }

    pub(crate) fn descriptor_guest_path(&self, id: u32) -> Option<&str> {
        self.wasi.descriptor_guest_path(id)
    }

    pub(crate) fn remove_descriptor_guest_path(&mut self, id: u32) {
        self.wasi.remove_descriptor_guest_path(id);
    }

    pub(crate) fn set_directory_stream_guest_path(&mut self, id: u32, guest_path: String) {
        self.wasi.set_directory_stream_guest_path(id, guest_path);
    }

    pub(crate) fn directory_stream_guest_path(&self, id: u32) -> Option<&str> {
        self.wasi.directory_stream_guest_path(id)
    }

    pub(crate) fn remove_directory_stream_guest_path(&mut self, id: u32) {
        self.wasi.remove_directory_stream_guest_path(id);
    }

    pub(crate) fn set_wasi_handle_context(&mut self, id: u32, context: Val) {
        self.wasi.set_handle_context(id, context);
    }

    pub(crate) fn wasi_handle_context(&self, id: u32) -> Option<&Val> {
        self.wasi.handle_context(id)
    }

    pub(crate) fn remove_wasi_handle_context(&mut self, id: u32) {
        self.wasi.remove_handle_context(id);
    }

    pub(crate) fn set_socket_local_address(&mut self, id: u32, address: Val) {
        self.wasi.set_socket_local_address(id, address);
    }

    pub(crate) fn use_socket_local_address(&mut self, id: u32) -> bool {
        self.wasi.use_socket_local_address(id)
    }
}

/// The native component engine selected by wasm-junction applications.
///
/// It compiles components with Wasmtime and serves only the host, component, and built-in provider
/// links explicitly attached to each load.
///
/// # Calls that wait
///
/// Each call gets its own Wasmtime store and instance. A call that waits, for example on a
/// consent prompt in middleware, holds its store, its instance and the guest's memory until it
/// finishes or its caller drops it, so many unanswered prompts add up. Nothing bounds how long or
/// how much a guest runs yet: there is no fuel or epoch deadline. Drop calls that are no longer
/// wanted, or give up on a wait in middleware.
///
/// Dropping a call cleans it up at once, on the thread that drops it: the streams its guest was
/// still writing are aborted, the host resources its guest still owns are dropped at their
/// issuers, and its pending imports are dropped with their middleware. A guest that cancels one
/// of its own asynchronous imports drops that import the same way.
#[derive(Clone)]
pub struct WasmtimeEngine {
    engine: RuntimeEngine,
    linker: Linker<StoreData>,
    instantiations: Arc<AtomicU64>,
    compilations: Arc<AtomicU64>,
    compile_cache: Option<CompileCache>,
}

impl fmt::Debug for WasmtimeEngine {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WasmtimeEngine")
            .field("instantiations", &self.instantiations())
            .field("compile_cache", &self.compile_cache)
            .finish_non_exhaustive()
    }
}

impl WasmtimeEngine {
    /// Creates an engine configured for async component-model calls.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError`] when Wasmtime cannot initialize its compiler or runtime; its
    /// message includes Wasmtime's chain of causes.
    pub fn new() -> Result<Self, EngineError> {
        Self::configured().map_err(|error| EngineError::new(format!("{error:#}")))
    }

    fn configured() -> wasmtime::Result<Self> {
        let mut config = Config::new();
        config
            .wasm_component_model_async(true)
            .concurrency_support(true);
        let engine = RuntimeEngine::new(&config)?;
        let linker = Linker::new(&engine);
        #[cfg(feature = "wasi")]
        let linker = {
            let mut linker = linker;
            add_gates(&mut linker)?;
            linker
        };
        Ok(Self {
            engine,
            linker,
            instantiations: Arc::new(AtomicU64::new(0)),
            compilations: Arc::new(AtomicU64::new(0)),
            compile_cache: None,
        })
    }

    /// Keeps compiled components in `directory`, so that a later process loading the same
    /// component skips compiling it.
    ///
    /// Use it when start-up time matters, for example for a command-line tool or a service with
    /// large components, which can take seconds to compile. The cache is off by default.
    ///
    /// A component is cached under its bytes and everything in this engine that affects the code
    /// Wasmtime generates for it, such as the Wasmtime version, its configuration and the CPU's
    /// features, so a change to any of them compiles it again. The directory is created when the
    /// first component is stored. Deleting it at any time is safe: the next load compiles again.
    /// Old entries are never removed, so delete the directory to reclaim their space.
    /// A cache that cannot be read or written never fails a load; the component is compiled
    /// instead.
    ///
    /// # Trust
    ///
    /// Cached components are native code that Wasmtime loads without validating them again.
    /// Anyone who can write to `directory` can run code in this process, so it must not be
    /// writable by anything less trusted than the application. A shared temporary directory, for
    /// example, is not safe. Each cached component carries a checksum, so one damaged by a crash
    /// or a disk error is compiled again, but the checksum does not stop deliberate changes.
    ///
    /// Pass the engine to [`AppBuilder::engine`] to use it:
    ///
    /// ```
    /// use wasm_junction_wasmtime::WasmtimeEngine;
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let engine = WasmtimeEngine::new()?.compile_cache("/var/cache/notes/components");
    /// # let _ = engine;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// [`AppBuilder::engine`]: https://docs.rs/wasm-junction/latest/wasm_junction/struct.AppBuilder.html#method.engine
    #[must_use]
    pub fn compile_cache(mut self, directory: impl Into<PathBuf>) -> Self {
        self.compile_cache = Some(CompileCache::new(directory.into()));
        self
    }

    #[must_use]
    pub(crate) fn instantiations(&self) -> u64 {
        self.instantiations.load(Ordering::Relaxed)
    }

    #[must_use]
    pub(crate) fn compilations(&self) -> u64 {
        self.compilations.load(Ordering::Relaxed)
    }

    fn load_component(&self, bytes: &[u8]) -> wasmtime::Result<Component> {
        let Some(cache) = &self.compile_cache else {
            return self.compile_from_scratch(bytes);
        };
        let entry = cache.entry(&self.engine, bytes);
        if let Some(component) = entry.load(&self.engine) {
            return Ok(component);
        }
        let component = self.compile_from_scratch(bytes)?;
        entry.store(&component);
        Ok(component)
    }

    fn compile_from_scratch(&self, bytes: &[u8]) -> wasmtime::Result<Component> {
        self.compilations.fetch_add(1, Ordering::Relaxed);
        Component::new(&self.engine, bytes)
    }
}

impl Engine for WasmtimeEngine {
    fn provider_interfaces(&self, provider: &str) -> Option<&'static [&'static str]> {
        #[cfg(feature = "wasi")]
        {
            match provider {
                WASI_PROVIDER_NAME => Some(WASI_INTERFACES),
                #[cfg(feature = "wasi-http")]
                WASI_HTTP_PROVIDER_NAME => Some(WASI_HTTP_INTERFACES),
                _ => None,
            }
        }
        #[cfg(not(feature = "wasi"))]
        {
            let _ = provider;
            None
        }
    }

    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
        let engine = self.clone();
        Box::pin(spawn_compile(move || compile_component(engine, &bytes)))
    }
}

fn spawn_compile(compile: impl FnOnce() -> CompileResult + Send + 'static) -> CompileReceiver {
    let (channel, receiver) = compile_channel();
    let worker = channel.clone();
    let run = move || {
        let result = catch_unwind(AssertUnwindSafe(compile)).unwrap_or_else(|panic| {
            Err(EngineError::new(format!(
                "compilation panicked: {}",
                panic_message(panic.as_ref())
            )))
        });
        send_compile(&worker, result);
    };
    if let Err(error) = std::thread::Builder::new()
        .name("wasm-junction-compile".to_owned())
        .spawn(run)
    {
        send_compile(
            &channel,
            Err(EngineError::new(format!(
                "could not start compilation worker: {error}"
            ))),
        );
    }
    receiver
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> &str {
    if let Some(message) = panic.downcast_ref::<&str>() {
        message
    } else if let Some(message) = panic.downcast_ref::<String>() {
        message
    } else {
        "unknown panic"
    }
}

type CompileResult = Result<Arc<dyn CompiledComponent>, EngineError>;

#[derive(Default)]
struct CompileChannel {
    result: Option<CompileResult>,
    waker: Option<Waker>,
}

struct CompileReceiver(Arc<Mutex<CompileChannel>>);

impl Future for CompileReceiver {
    type Output = CompileResult;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut channel = lock_channel(&self.0);
        if let Some(result) = channel.result.take() {
            Poll::Ready(result)
        } else {
            channel.waker = Some(context.waker().clone());
            Poll::Pending
        }
    }
}

fn compile_channel() -> (Arc<Mutex<CompileChannel>>, CompileReceiver) {
    let channel = Arc::new(Mutex::new(CompileChannel::default()));
    (channel.clone(), CompileReceiver(channel))
}

fn send_compile(channel: &Mutex<CompileChannel>, result: CompileResult) {
    let waker = {
        let mut channel = lock_channel(channel);
        channel.result = Some(result);
        channel.waker.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

fn lock_channel(channel: &Mutex<CompileChannel>) -> std::sync::MutexGuard<'_, CompileChannel> {
    match channel.lock() {
        Ok(channel) => channel,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn compile_component(engine: WasmtimeEngine, bytes: &[u8]) -> CompileResult {
    let component = engine
        .load_component(bytes)
        .map_err(|error| EngineError::new(error.to_string()))?;
    let WasmtimeEngine {
        engine: runtime,
        mut linker,
        instantiations,
        ..
    } = engine;
    let signatures = crate::signatures::collect(&component, &runtime).map_err(EngineError::new)?;
    validate_component_streams(&component, &runtime, crate::STATIC_STREAM_INTERFACES)
        .map_err(|error| EngineError::new(error.to_string()))?;
    let resources = define_imports(&mut linker, &component)
        .map_err(|error| EngineError::new(error.to_string()))?;
    let pre = linker
        .instantiate_pre(&component)
        .map_err(|error| EngineError::new(error.to_string()))?;
    Ok(Arc::new(Compiled {
        pre,
        instantiations,
        resources: resources.into(),
        import_signatures: signatures.imports,
        signatures: signatures.exports,
    }))
}

struct Compiled {
    pre: InstancePre<StoreData>,
    instantiations: Arc<AtomicU64>,
    resources: Arc<[ResourceDefinition]>,
    import_signatures: SignatureMap,
    signatures: SignatureMap,
}

impl CompiledComponent for Compiled {
    fn import_signatures(&self) -> Vec<Arc<wasm_junction_core::Signature>> {
        all_signatures(&self.import_signatures)
    }

    fn export_signatures(&self) -> Vec<Arc<wasm_junction_core::Signature>> {
        all_signatures(&self.signatures)
    }

    fn import_signature(
        &self,
        interface: &str,
        function: &str,
    ) -> Option<Arc<wasm_junction_core::Signature>> {
        signature(&self.import_signatures, interface, function)
    }

    fn export_signature(
        &self,
        interface: &str,
        function: &str,
    ) -> Option<Arc<wasm_junction_core::Signature>> {
        signature(&self.signatures, interface, function)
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
        Box::pin(async move {
            let error_component = component.clone();
            self.call_export(imports, context, component, &interface, &function, args)
                .await
                .map_err(|error| call_error(&error, &error_component))
        })
    }
}

fn call_error(error: &wasmtime::Error, component: &str) -> CallError {
    if let Some(error) = error.downcast_ref::<CallError>() {
        return error.clone();
    }
    let wasm_backtrace = error.downcast_ref::<wasmtime::WasmBacktrace>();
    let backtrace = wasm_backtrace.map(|backtrace| {
        GuestBacktrace::new(
            backtrace
                .frames()
                .iter()
                .map(|frame| {
                    GuestFrame::new(
                        component,
                        frame.func_name().map(str::to_owned),
                        frame.module_offset(),
                    )
                })
                .collect(),
        )
    });
    let Some(trap) = error.downcast_ref::<wasmtime::Trap>() else {
        let message = wasm_backtrace.map_or_else(
            || format!("{error:#}"),
            |location| failure_without_location(error, location),
        );
        return CallError::guest_trap(message, None, backtrace);
    };
    let code = trap_code(*trap);
    let message = code.map_or_else(|| trap.to_string(), |code| format!("wasm trap: {code}"));
    CallError::guest_trap(message, code, backtrace)
}

/// Describes a host error raised under guest code by every layer of its context except the wasm
/// backtrace that Wasmtime wraps it in, which says only where the error happened.
fn failure_without_location(error: &wasmtime::Error, location: &wasmtime::WasmBacktrace) -> String {
    let location = location.to_string();
    error
        .chain()
        .map(ToString::to_string)
        .filter(|layer| *layer != location)
        .collect::<Vec<_>>()
        .join(": ")
}

fn trap_code(trap: wasmtime::Trap) -> Option<TrapCode> {
    Some(match trap {
        wasmtime::Trap::StackOverflow => TrapCode::StackOverflow,
        wasmtime::Trap::MemoryOutOfBounds => TrapCode::MemoryOutOfBounds,
        wasmtime::Trap::HeapMisaligned => TrapCode::HeapMisaligned,
        wasmtime::Trap::TableOutOfBounds => TrapCode::TableOutOfBounds,
        wasmtime::Trap::IndirectCallToNull => TrapCode::IndirectCallToNull,
        wasmtime::Trap::BadSignature => TrapCode::IndirectCallTypeMismatch,
        wasmtime::Trap::IntegerOverflow => TrapCode::IntegerOverflow,
        wasmtime::Trap::IntegerDivisionByZero => TrapCode::IntegerDivideByZero,
        wasmtime::Trap::BadConversionToInteger => TrapCode::BadConversionToInteger,
        wasmtime::Trap::UnreachableCodeReached => TrapCode::Unreachable,
        wasmtime::Trap::Interrupt => TrapCode::Interrupt,
        wasmtime::Trap::OutOfFuel => TrapCode::OutOfFuel,
        wasmtime::Trap::NullReference => TrapCode::NullReference,
        wasmtime::Trap::ArrayOutOfBounds => TrapCode::ArrayOutOfBounds,
        wasmtime::Trap::AllocationTooLarge => TrapCode::AllocationTooLarge,
        wasmtime::Trap::CastFailure => TrapCode::CastFailure,
        _ => return None,
    })
}

impl Compiled {
    #[allow(clippy::too_many_lines)]
    async fn call_export(
        &self,
        imports: Arc<dyn ImportDispatcher>,
        context: InvocationContext,
        component: Arc<str>,
        interface: &str,
        function: &str,
        args: Vals,
    ) -> Result<Vals, wasmtime::Error> {
        #[cfg(feature = "wasi")]
        let wasi = wasi_context(&wasi_settings(&context))?;
        #[cfg(feature = "wasi-http")]
        let wasi = wasi.with_http(context.http().clone());
        let mut call = CallStore::new(Store::new(
            self.pre.engine(),
            StoreData {
                imports,
                context,
                component: component.clone(),
                #[cfg(feature = "wasi")]
                wasi,
                resources: self.resources.clone(),
                held_resources: held_arguments(&args),
                active_streams: Arc::new(std::sync::Mutex::new(HashMap::new())),
                active_futures: ActiveFutures::default(),
            },
        ));
        let result = async {
            let store = &mut call.store;
            self.instantiations.fetch_add(1, Ordering::Relaxed);
            let instance = self.pre.instantiate_async(&mut *store).await?;
            let interface = instance
                .get_export_index(&mut *store, None, interface)
                .ok_or_else(|| wasmtime::Error::msg("missing exported interface"))?;
            let function = instance
                .get_export_index(&mut *store, Some(&interface), function)
                .ok_or_else(|| wasmtime::Error::msg("missing exported function"))?;
            let function = instance
                .get_func(&mut *store, function)
                .ok_or_else(|| wasmtime::Error::msg("export is not a function"))?;
            let function_type = function.ty(&*store);
            let parameter_types = function_type.params().map(|(_, ty)| ty).collect::<Vec<_>>();
            let result_types = function_type.results().collect::<Vec<_>>();
            let result_count = result_types.len();
            let values = store
                .run_concurrent(async |accessor| {
                    let params = args
                        .into_iter()
                        .enumerate()
                        .map(|(index, value)| {
                            to_wasmtime(
                                value,
                                parameter_types.get(index),
                                &mut |value| match value {
                                    LowerValue::Resource(resource, expected) => accessor
                                        .with(|store| {
                                            lower_resource(&resource, expected, store)
                                        })
                                        .map(WasmtimeVal::Resource),
                                    LowerValue::Stream(stream, item_type) => accessor
                                        .with(|store| lower_typed_stream(stream, item_type, store))
                                        .map(WasmtimeVal::Stream),
                                    LowerValue::Future(future) => accessor
                                        .with(|mut store| lower_future(&future, store.data_mut()))
                                        .map(WasmtimeVal::Future),
                                },
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    let mut results = vec![WasmtimeVal::Bool(false); result_count];
                    function
                        .call_concurrent(accessor, &params, &mut results)
                        .await?;
                    results
                        .into_iter()
                        .enumerate()
                        .map(|(index, value)| {
                            from_wasmtime(value, result_types.get(index), &mut |value| match value {
                                LiftValue::Resource(resource) => accessor
                                    .with(|store| lift_resource(resource, store))
                                    .map(Val::Resource),
                                LiftValue::Future(mut future) => accessor.with(|mut store| {
                                    future.close(store.as_context_mut())?;
                                    Err(wasmtime::Error::new(CallError::refused(
                                        "guest-created futures cannot be returned because the Wasmtime store ends with each call",
                                    )))
                                }),
                                LiftValue::Stream(stream, item_type) => accessor
                                    .with(|store| recover_exported_stream(stream, item_type, store))
                                    .map(Val::Stream),
                            })
                        })
                        .collect::<Result<Vals, wasmtime::Error>>()
                })
                .await??;
            Ok(values)
        }
        .await;
        let cleanup = call.finish();
        match result {
            Ok(values) => cleanup.map(|()| values),
            Err(error) => match cleanup {
                Ok(()) => Err(error),
                Err(cleanup) => Err(wasmtime::Error::new(
                    call_error(&error, &component)
                        .with_cleanup_error(call_error(&cleanup, &component)),
                )),
            },
        }
    }
}

/// Holds the owned handles a call gives its guest from the call's start, so that the call's
/// cleanup drops at their issuers those that never reach the guest because instantiation or
/// lowering fails first.
fn held_arguments(args: &[Val]) -> HeldResources {
    let mut held = HeldResources::default();
    for resource in Val::__owned_resources(args) {
        held.insert_owned(resource);
    }
    held
}

/// The store of one call, which releases what the call still holds exactly once: when the call
/// finishes, or when it is dropped before then.
///
/// Releasing aborts the streams the guest was still writing, then drops the resources the guest
/// still owns at their issuers. Streams go first because a writer dropped with the store would end
/// its stream cleanly, so a reader could not tell a truncated stream from a complete one.
struct CallStore {
    store: Store<StoreData>,
    released: bool,
}

impl CallStore {
    const fn new(store: Store<StoreData>) -> Self {
        Self {
            store,
            released: false,
        }
    }

    fn finish(mut self) -> Result<(), wasmtime::Error> {
        self.release()
    }

    fn release(&mut self) -> Result<(), wasmtime::Error> {
        if std::mem::replace(&mut self.released, true) {
            return Ok(());
        }
        let mut panics = CleanupPanics::default();
        crate::streams::abort_streams(self.store.data(), &mut panics);
        let cleanup = cleanup_resources(&mut self.store, &mut panics);
        panics.finish();
        cleanup
    }
}

impl Drop for CallStore {
    fn drop(&mut self) {
        // A dropped call has no caller left to report a failed resource drop to. Middleware
        // still saw each drop attempted, though not whether it failed.
        let _ = self.release();
    }
}

pub(crate) fn lift_future(
    future: FutureAny,
    store: &mut StoreData,
) -> Result<FutureHandle, wasmtime::Error> {
    let invocation = store
        .context
        .invocation_id()
        .ok_or_else(|| wasmtime::Error::msg("component future has no invocation id"))?;
    store
        .active_futures
        .insert(future, invocation)
        .map_err(wasmtime::Error::new)
}

pub(crate) fn lower_future(
    future: &FutureHandle,
    store: &mut StoreData,
) -> Result<FutureAny, wasmtime::Error> {
    let invocation = store
        .context
        .invocation_id()
        .ok_or_else(|| wasmtime::Error::msg("component future has no invocation id"))?;
    store
        .active_futures
        .take(future, invocation)
        .map_err(wasmtime::Error::new)
}

pub(crate) fn lift_resource(
    resource: ResourceAny,
    mut store: impl AsContextMut<Data = StoreData>,
) -> Result<Resource, wasmtime::Error> {
    let owned = resource.owned();
    let resource = resource.try_into_resource_dynamic(store.as_context_mut())?;
    let (interface, name) = store
        .as_context()
        .data()
        .resources
        .get(resource.ty() as usize)
        .filter(|definition| definition.runtime_type == resource.ty())
        .map(|definition| (definition.interface.clone(), definition.name.clone()))
        .ok_or_else(|| wasmtime::Error::msg("unknown host resource type"))?;
    let mut store = store.as_context_mut();
    let held = &mut store.data_mut().held_resources;
    if !owned {
        return Ok(held.borrow(Resource::__borrowed(interface, name, resource.rep())));
    }
    let released = Resource::__owned(interface, name, resource.rep());
    held.take_owned(&released).ok_or_else(|| {
        wasmtime::Error::new(CallError::refused(format!(
            "resource `{}/{}#{}` is no longer owned by this invocation",
            released.interface(),
            released.name(),
            released.id()
        )))
    })
}

pub(crate) fn lower_resource(
    resource: &Resource,
    expected: Option<ExpectedResource>,
    mut store: impl AsContextMut<Data = StoreData>,
) -> Result<ResourceAny, wasmtime::Error> {
    let expected = expected.ok_or_else(|| {
        wasmtime::Error::new(CallError::refused(format!(
            "resource `{}/{}#{}` does not match the declared value type",
            resource.interface(),
            resource.name(),
            resource.id()
        )))
    })?;
    let (runtime_type, expected_interface, expected_name) = {
        let resources = &store.as_context().data().resources;
        if !resources
            .iter()
            .any(|definition| resource.__has_type(&definition.interface, &definition.name))
        {
            return Err(wasmtime::Error::new(CallError::refused(format!(
                "component does not import resource `{}/{}`",
                resource.interface(),
                resource.name()
            ))));
        }
        let expected_definition = resources
            .iter()
            .find(|definition| expected.ty == ResourceType::host_dynamic(definition.runtime_type))
            .ok_or_else(|| wasmtime::Error::msg("unknown expected host resource type"))?;
        (
            expected_definition.runtime_type,
            expected_definition.interface.clone(),
            expected_definition.name.clone(),
        )
    };
    validate_resource_lowering(
        resource,
        &expected_interface,
        &expected_name,
        expected.ownership,
    )
    .map_err(wasmtime::Error::new)?;
    store
        .as_context_mut()
        .data_mut()
        .held_resources
        .retain_lowered(resource.clone())
        .map_err(wasmtime::Error::new)?;
    // Wasmtime lowers an owned host resource into a `borrow<T>` parameter as a loan that ends
    // when the call returns, so one path serves both ownerships.
    let dynamic = ResourceDynamic::new_own(resource.id(), runtime_type);
    dynamic.try_into_resource_any(store.as_context_mut())
}

fn cleanup_resources(
    store: &mut Store<StoreData>,
    panics: &mut CleanupPanics,
) -> Result<(), wasmtime::Error> {
    let (imports, context, caller, resources) = {
        let data = store.data_mut();
        (
            data.imports.clone(),
            data.context.clone(),
            data.component.clone(),
            data.held_resources.drain(),
        )
    };
    let mut failures = Vec::new();
    for resource in resources {
        let dropped = panics.run(|| {
            #[cfg(feature = "wasi-p3")]
            match crate::wasi::drop_owned_resource(store.data_mut(), &resource) {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(error) => return Err(error.to_string()),
            }
            imports
                .drop_resource(context.clone(), caller.clone(), resource)
                .map_err(|error| error.to_string())
        });
        if let Some(Err(error)) = dropped {
            failures.push(error);
        }
    }
    if !failures.is_empty() {
        return Err(wasmtime::Error::msg(format!(
            "resource cleanup failed: {}",
            failures.join("; ")
        )));
    }
    Ok(())
}

#[cfg(feature = "wasi")]
fn wasi_settings(context: &InvocationContext) -> WasiSettings {
    context.wasi().clone()
}

#[cfg(feature = "wasi")]
fn wasi_context(settings: &WasiSettings) -> wasmtime::Result<WasiState> {
    let mut builder = WasiCtxBuilder::new();
    for (name, value) in settings.environment() {
        builder.env(name, value);
    }
    for argument in settings.arguments() {
        builder.arg(argument);
    }
    for (host_path, guest_path, access) in settings.preopens() {
        let permissions = match access {
            Access::ReadOnly => FsPerms::ReadOnly,
            Access::ReadWrite => FsPerms::ReadWrite,
        };
        builder.preopened_dir(host_path, guest_path, permissions)?;
    }
    if settings.sockets_enabled() {
        builder
            .inherit_network()
            .allow_ip_name_lookup(true)
            .allow_tcp(true)
            .allow_udp(true);
    }
    Ok(WasiState::new(builder.build()))
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::task::{Context, Poll, Wake, Waker};
    use std::time::Duration;

    use wasm_junction_conformance::component;

    use super::*;

    struct ThreadWake(std::thread::Thread);

    impl Wake for ThreadWake {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
        let mut context = Context::from_waker(&waker);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::park(),
            }
        }
    }

    /// Stands in for a host import parked inside a store, and records when it is dropped.
    struct ParkedImport(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for ParkedImport {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    #[test]
    fn a_dropped_run_concurrent_leaves_host_data_usable_and_parked_tasks_in_the_store() {
        let mut config = Config::new();
        config.concurrency_support(true);
        let mut store = Store::new(&RuntimeEngine::new(&config).unwrap(), 0_u32);
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let parked = ParkedImport(dropped.clone());
        {
            let mut run = std::pin::pin!(store.run_concurrent(async move |accessor| {
                accessor
                    .spawn(async move |_accessor| {
                        let _parked = parked;
                        std::future::pending().await
                    })
                    .unwrap();
                std::future::pending::<()>().await;
            }));
            let waker = Waker::noop();
            assert!(
                run.as_mut()
                    .poll(&mut Context::from_waker(waker))
                    .is_pending()
            );
        }

        *store.data_mut() += 1;
        assert_eq!(*store.data(), 1);
        assert!(!dropped.load(Ordering::Relaxed));
        drop(store);
        assert!(dropped.load(Ordering::Relaxed));
    }

    #[test]
    fn a_host_error_under_guest_code_keeps_its_context_but_not_its_location() {
        let store = Store::new(&RuntimeEngine::default(), ());
        let error = wasmtime::Error::msg("type mismatch: expected result, found u32")
            .context("lowering the result of `example:notes/notes.read`")
            .context(wasmtime::WasmBacktrace::force_capture(&store));

        let error = call_error(&error, "summarizer");

        assert_eq!(
            error.message(),
            "lowering the result of `example:notes/notes.read`: type mismatch: expected result, \
             found u32"
        );
        assert!(error.backtrace().is_some());
    }

    #[test]
    fn a_host_error_without_a_location_keeps_its_context() {
        let error = wasmtime::Error::msg("type mismatch: expected result, found u32")
            .context("lowering the result of `example:notes/notes.read`");

        let error = call_error(&error, "summarizer");

        assert_eq!(
            error.message(),
            "lowering the result of `example:notes/notes.read`: type mismatch: expected result, \
             found u32"
        );
        assert!(error.backtrace().is_none());
    }

    #[test]
    fn compiles_component_once_without_instantiating_it() {
        let engine = WasmtimeEngine::new().unwrap();
        block_on(engine.compile(Arc::from(component()))).unwrap();
        assert_eq!(engine.instantiations(), 0);
    }

    #[test]
    fn debug_reports_instantiations() {
        let engine = WasmtimeEngine::new().unwrap();
        assert!(format!("{engine:?}").contains("instantiations: 0"));
    }

    #[test]
    fn compiles_imported_host_resources() {
        let engine = WasmtimeEngine::new().unwrap();
        block_on(engine.compile(Arc::from(wasm_junction_conformance::resource_component())))
            .unwrap();
    }

    #[test]
    fn reports_a_compilation_worker_panic() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            sender
                .send(block_on(spawn_compile(|| {
                    panic!("deliberate compilation panic")
                })))
                .unwrap();
        });

        let result = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("panicking compilation left its receiver pending");
        worker.join().unwrap();
        let Err(error) = result else {
            panic!("panicking compilation unexpectedly succeeded");
        };
        assert_eq!(
            error.to_string(),
            "compilation panicked: deliberate compilation panic"
        );
    }
}
