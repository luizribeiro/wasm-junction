//! Shared handwritten bindings for integration tests.

#![allow(
    dead_code,
    reason = "each integration test uses a different subset of the shared bindings"
)]

use std::collections::BTreeMap;
use std::future::IntoFuture;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex, Weak};
use std::task::{Context, Poll, Waker};

use wasm_junction::__engine::{CompiledComponent, Engine, ImportDispatcher, InvocationContext};
use wasm_junction::{
    BoxFuture, Call, CallContext, CallError, Caller, EngineError, InputStream, Resource,
    ResourceOwnership, Signature, TypeError, TypedCall, Val, ValType, Vals,
};
use wit_component::{
    ComponentEncoder, DecodedWasm, StringEncoding, decode, dummy_module, embed_component_metadata,
};
use wit_parser::{Handle, ManglingAndAbi, Resolve, Type, TypeDefKind, TypeOwner, WorldItem};

/// Implements an empty exported-signature list for handwritten compiled-component fakes.
#[macro_export]
macro_rules! empty_export_signatures {
    () => {
        fn export_signatures(&self) -> Vec<std::sync::Arc<wasm_junction::Signature>> {
            Vec::new()
        }
    };
}

pub mod journal_bindings {
    wasm_junction::bindgen!({ path: "tests/fixtures/app-journal/wit" });
}

pub mod context_bindings {
    wasm_junction::bindgen!({ path: "tests/fixtures/app-context/wit" });
}

pub mod hosted_bindings {
    wasm_junction::bindgen!({
        path: "tests/fixtures/app-hosted/wit",
        interfaces: ["example:hosted/host@1.0.0"]
    });
}

/// The interface implemented by the handwritten notes fixtures.
pub const NOTES: &str = "example:journal/notes@0.1.0";

/// The generated-handle fixture interface.
pub const HANDLE_SUMMARIES: &str = "test:handles/summaries@1.0.0";

/// The reserved interface-name fixture.
pub const RESERVED_HOST: &str = "test:keywords/host";

/// The interface used to verify invocation context propagation.
pub const CONTEXT_TARGET: &str = "example:context/target@1.0.0";

/// The host interface used to inspect per-component settings.
pub const SETTINGS_HOST: &str = "test:settings/host@1.0.0";

/// The component interface used to inspect per-component settings.
pub const SETTINGS_TARGET: &str = "test:settings/target@1.0.0";

/// The routed caller used to inspect settings on both sides of a boundary.
pub const SETTINGS_CALLER: &str = "test:settings/caller@1.0.0";

/// The host-resource bindgen fixture's exported interface.
pub const RESOURCE_BINDGEN_CLIENT: &str = "test:resource-plugin/client@1.0.0";

/// The host-resource bindgen fixture's imported interface.
pub const RESOURCE_BINDGEN_HOST: &str = "test:resources/resources@1.0.0";

/// The generated stream fixture's imported interface.
pub const STREAM_BINDGEN_HOST: &str = "test:bindgen-streams/host@1.0.0";

/// The generated stream fixture's exported interface.
pub const STREAM_BINDGEN_GUEST: &str = "test:bindgen-streams/guest@1.0.0";

const CYCLE_FIRST: &str = "example:cycle/first-api@1.0.0";
const CYCLE_SECOND: &str = "example:cycle/second-api@1.0.0";
const TRANSLATOR: &str = "example:translate/translator@0.1.0";
const GLOSSARY: &str = "example:glossary/glossary@0.1.0";

/// Per-invocation data checked by the context propagation fixture.
#[derive(Clone, Copy)]
pub struct ContextMarker(pub u32);

/// Data attached by middleware in context propagation tests.
#[derive(Clone, Copy)]
pub struct MiddlewareMarker(pub u32);

/// Builds a real component from inline WIT and a matching dummy core module.
pub fn component_bytes(wit: &str, world_name: &str) -> Vec<u8> {
    component_bytes_from(&[("fixture.wit", wit)], world_name)
}

/// Builds a component from multiple WIT packages.
pub fn component_bytes_from(packages: &[(&str, &str)], world_name: &str) -> Vec<u8> {
    let mut resolve = Resolve::default();
    let packages = packages
        .iter()
        .map(|(name, wit)| resolve.push_str(name, wit).unwrap())
        .collect::<Vec<_>>();
    let world = resolve.select_world(&packages, Some(world_name)).unwrap();
    let mut module = dummy_module(&resolve, world, ManglingAndAbi::Standard32);
    embed_component_metadata(&mut module, &resolve, world, StringEncoding::UTF8).unwrap();
    ComponentEncoder::default()
        .module(&module)
        .unwrap()
        .validate(true)
        .encode()
        .unwrap()
}

struct SignedComponent {
    inner: Arc<dyn CompiledComponent>,
    imports: SignatureMap,
    exports: SignatureMap,
}

type SignatureMap = BTreeMap<String, BTreeMap<String, Arc<Signature>>>;

impl CompiledComponent for SignedComponent {
    fn import_signatures(&self) -> Vec<Arc<Signature>> {
        self.imports
            .values()
            .flat_map(BTreeMap::values)
            .cloned()
            .collect()
    }

    fn export_signatures(&self) -> Vec<Arc<Signature>> {
        self.exports
            .values()
            .flat_map(BTreeMap::values)
            .cloned()
            .collect()
    }

    fn import_signature(&self, interface: &str, function: &str) -> Option<Arc<Signature>> {
        self.imports.get(interface)?.get(function).cloned()
    }

    fn export_signature(&self, interface: &str, function: &str) -> Option<Arc<Signature>> {
        self.exports.get(interface)?.get(function).cloned()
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
        self.inner
            .call(imports, context, component, interface, function, args)
    }
}

/// Adds decoded component signatures to a handwritten test component.
pub fn signed_component(
    bytes: &[u8],
    inner: Arc<dyn CompiledComponent>,
) -> Arc<dyn CompiledComponent> {
    let DecodedWasm::Component(resolve, world) = decode(bytes).unwrap() else {
        panic!("fixture is not a component");
    };
    Arc::new(SignedComponent {
        imports: collect_signatures(&resolve, resolve.worlds[world].imports.iter()),
        exports: collect_signatures(&resolve, resolve.worlds[world].exports.iter()),
        inner,
    })
}

fn collect_signatures<'a>(
    resolve: &Resolve,
    items: impl Iterator<Item = (&'a wit_parser::WorldKey, &'a WorldItem)>,
) -> SignatureMap {
    let mut signatures = SignatureMap::new();
    for (key, item) in items {
        let WorldItem::Interface { id, .. } = item else {
            continue;
        };
        let interface = resolve.name_world_key(key);
        for (name, function) in &resolve.interfaces[*id].functions {
            let params = function
                .params
                .iter()
                .map(|param| {
                    (
                        Arc::from(param.name.as_str()),
                        fixture_type(resolve, param.ty),
                    )
                })
                .collect::<Vec<_>>();
            let result = function.result.map(|ty| fixture_type(resolve, ty));
            signatures.entry(interface.clone()).or_default().insert(
                name.clone(),
                Arc::new(Signature::new(
                    interface.as_str(),
                    name.as_str(),
                    function.kind.is_async(),
                    params,
                    result,
                )),
            );
        }
    }
    signatures
}

fn fixture_type(resolve: &Resolve, ty: Type) -> ValType {
    match ty {
        Type::Bool => ValType::Bool,
        Type::S8 => ValType::S8,
        Type::U8 => ValType::U8,
        Type::S16 => ValType::S16,
        Type::U16 => ValType::U16,
        Type::S32 => ValType::S32,
        Type::U32 => ValType::U32,
        Type::S64 => ValType::S64,
        Type::U64 => ValType::U64,
        Type::F32 => ValType::F32,
        Type::F64 => ValType::F64,
        Type::Char => ValType::Char,
        Type::String => ValType::String,
        Type::ErrorContext => panic!("unsupported error-context fixture"),
        Type::Id(id) => fixture_type_kind(resolve, &resolve.types[id].kind),
    }
}

fn fixture_type_kind(resolve: &Resolve, kind: &TypeDefKind) -> ValType {
    match kind {
        TypeDefKind::Type(ty) => fixture_type(resolve, *ty),
        TypeDefKind::List(ty) => ValType::List(Box::new(fixture_type(resolve, *ty))),
        TypeDefKind::Tuple(tuple) => ValType::Tuple(
            tuple
                .types
                .iter()
                .map(|ty| fixture_type(resolve, *ty))
                .collect(),
        ),
        TypeDefKind::Record(record) => ValType::Record(
            record
                .fields
                .iter()
                .map(|field| {
                    (
                        Arc::from(field.name.as_str()),
                        fixture_type(resolve, field.ty),
                    )
                })
                .collect(),
        ),
        TypeDefKind::Variant(variant) => ValType::Variant(
            variant
                .cases
                .iter()
                .map(|case| {
                    (
                        Arc::from(case.name.as_str()),
                        case.ty.map(|ty| fixture_type(resolve, ty)),
                    )
                })
                .collect(),
        ),
        TypeDefKind::Enum(enum_) => ValType::Enum(
            enum_
                .cases
                .iter()
                .map(|case| Arc::from(case.name.as_str()))
                .collect(),
        ),
        TypeDefKind::Flags(flags) => ValType::Flags(
            flags
                .flags
                .iter()
                .map(|flag| Arc::from(flag.name.as_str()))
                .collect(),
        ),
        TypeDefKind::Option(ty) => ValType::Option(Box::new(fixture_type(resolve, *ty))),
        TypeDefKind::Result(result) => ValType::Result {
            ok: result.ok.map(|ty| Box::new(fixture_type(resolve, ty))),
            err: result.err.map(|ty| Box::new(fixture_type(resolve, ty))),
        },
        TypeDefKind::Handle(handle) => fixture_resource(resolve, *handle),
        TypeDefKind::Stream(item) => {
            ValType::Stream(item.map(|ty| Box::new(fixture_type(resolve, ty))))
        }
        TypeDefKind::Future(item) => {
            ValType::Future(item.map(|ty| Box::new(fixture_type(resolve, ty))))
        }
        other => panic!("unsupported {} fixture", other.as_str()),
    }
}

fn fixture_resource(resolve: &Resolve, handle: Handle) -> ValType {
    let (mut id, ownership) = match handle {
        Handle::Own(id) => (id, ResourceOwnership::Own),
        Handle::Borrow(id) => (id, ResourceOwnership::Borrow),
    };
    while let TypeDefKind::Type(Type::Id(alias)) = &resolve.types[id].kind {
        id = *alias;
    }
    let definition = &resolve.types[id];
    let TypeOwner::Interface(owner) = definition.owner else {
        panic!("fixture resource has no interface");
    };
    ValType::Resource {
        interface: Arc::from(resolve.id_of(owner).unwrap()),
        name: Arc::from(definition.name.as_deref().unwrap()),
        ownership,
    }
}

/// Drives a fixture future that does not depend on an executor.
pub fn block_on<F: IntoFuture>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future.into_future());
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
    }
}

/// An engine that compiles to an export which is never called.
pub struct FakeEngine;

impl Engine for FakeEngine {
    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
        Box::pin(async move {
            Ok(signed_component(
                &bytes,
                Arc::new(UnusedComponent) as Arc<dyn CompiledComponent>,
            ))
        })
    }
}

/// An engine that records how many components reached compilation.
pub struct CountingEngine(pub Arc<AtomicUsize>);

impl Engine for CountingEngine {
    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
        self.0.fetch_add(1, Ordering::Relaxed);
        FakeEngine.compile(bytes)
    }
}

/// An engine that succeeds a configured number of times before failing once.
pub struct FailingEngine {
    successes: AtomicUsize,
    fallback: FakeEngine,
}

impl FailingEngine {
    /// Creates an engine that fails after `successes` compilations.
    pub fn after(successes: usize) -> Self {
        Self {
            successes: AtomicUsize::new(successes),
            fallback: FakeEngine,
        }
    }
}

impl Engine for FailingEngine {
    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
        if self
            .successes
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                count.checked_sub(1)
            })
            .is_ok()
        {
            self.fallback.compile(bytes)
        } else {
            self.successes.store(usize::MAX, Ordering::Relaxed);
            Box::pin(async { Err(EngineError::new("invalid adapter")) })
        }
    }
}

/// Shared observations and synchronization for [`GenerationEngine`].
#[derive(Default)]
pub struct GenerationState {
    compilations: AtomicUsize,
    generations: Mutex<Vec<Weak<GenerationComponent>>>,
    gate: Gate,
}

impl GenerationState {
    /// Waits until the first generation has entered its call.
    pub fn wait_until_called(&self) {
        self.gate.wait_until_entered();
    }

    /// Lets the first generation's call finish.
    pub fn release(&self) {
        self.gate.release();
    }

    /// Returns a weak reference to the compiled generation at `index`.
    pub fn generation(&self, index: usize) -> Weak<GenerationComponent> {
        self.generations.lock().unwrap()[index].clone()
    }
}

/// An engine whose successive generations return `old` and `new`.
pub struct GenerationEngine(pub Arc<GenerationState>);

impl Engine for GenerationEngine {
    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
        let version = self.0.compilations.fetch_add(1, Ordering::SeqCst);
        let component = Arc::new(GenerationComponent {
            value: if version == 0 { "old" } else { "new" },
            gate: (version == 0).then(|| self.0.gate.clone()),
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

/// A generation engine that routes writers through successive translator generations.
pub struct RoutingGenerationEngine(pub Arc<GenerationState>);

impl Engine for RoutingGenerationEngine {
    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
        if bytes
            .windows(b"example:writer/article".len())
            .any(|window| window == b"example:writer/article")
        {
            return Box::pin(async move {
                Ok(signed_component(
                    &bytes,
                    Arc::new(WriterComponent) as Arc<dyn CompiledComponent>,
                ))
            });
        }
        let version = self.0.compilations.fetch_add(1, Ordering::SeqCst);
        let component = Arc::new(GenerationComponent {
            value: if version == 0 { "old" } else { "new" },
            gate: (version == 0).then(|| self.0.gate.clone()),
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

/// Shared gate for an engine whose replacement compilation suspends.
#[derive(Default)]
pub struct CompileState {
    compilations: AtomicUsize,
    gate: Gate,
}

impl CompileState {
    /// Waits until replacement compilation has started.
    pub fn wait_until_compiling(&self) {
        self.gate.wait_until_entered();
    }

    /// Lets replacement compilation finish.
    pub fn release(&self) {
        self.gate.release();
    }
}

/// An engine that gates its second compilation while the old component stays callable.
pub struct GatedCompileEngine(pub Arc<CompileState>);

impl Engine for GatedCompileEngine {
    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
        let replacement = self.0.compilations.fetch_add(1, Ordering::SeqCst) > 0;
        let gate = self.0.gate.clone();
        Box::pin(async move {
            if replacement {
                gate.enter();
            }
            Ok(signed_component(
                &bytes,
                Arc::new(GenerationComponent {
                    value: if replacement { "new" } else { "old" },
                    gate: None,
                }) as Arc<dyn CompiledComponent>,
            ))
        })
    }
}

/// An engine that parks one selected compilation while other compilations continue.
pub struct IndexedGatedCompileEngine {
    state: Arc<CompileState>,
    gated: usize,
}

impl IndexedGatedCompileEngine {
    /// Uses `state` to park compilation number `gated`, counted from zero.
    pub const fn new(state: Arc<CompileState>, gated: usize) -> Self {
        Self { state, gated }
    }
}

impl Engine for IndexedGatedCompileEngine {
    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
        let compilation = self.state.compilations.fetch_add(1, Ordering::SeqCst);
        let gate = self.state.gate.clone();
        let gated = compilation == self.gated;
        Box::pin(async move {
            if gated {
                gate.enter();
            }
            Ok(signed_component(
                &bytes,
                Arc::new(GenerationComponent {
                    value: if compilation == 0 { "old" } else { "new" },
                    gate: None,
                }) as Arc<dyn CompiledComponent>,
            ))
        })
    }
}

/// An engine whose selected compilation remains pending until its future is dropped.
pub struct DroppableCompileEngine {
    compilations: AtomicUsize,
    pending: usize,
}

impl DroppableCompileEngine {
    /// Creates an engine that parks compilation number `pending`, counted from zero.
    pub const fn new(pending: usize) -> Self {
        Self {
            compilations: AtomicUsize::new(0),
            pending,
        }
    }
}

impl Engine for DroppableCompileEngine {
    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
        let compilation = self.compilations.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if compilation == self.pending {
                std::future::pending::<()>().await;
            }
            Ok(signed_component(
                &bytes,
                Arc::new(GenerationComponent {
                    value: if compilation == 0 { "old" } else { "new" },
                    gate: None,
                }) as Arc<dyn CompiledComponent>,
            ))
        })
    }
}

/// An engine that releases two replacement compilations at the same time.
pub struct ConcurrentCompileEngine {
    compilations: AtomicUsize,
    replacements: Barrier,
}

impl Default for ConcurrentCompileEngine {
    fn default() -> Self {
        Self {
            compilations: AtomicUsize::new(0),
            replacements: Barrier::new(2),
        }
    }
}

impl Engine for ConcurrentCompileEngine {
    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
        let replacement = self.compilations.fetch_add(1, Ordering::SeqCst) > 0;
        Box::pin(async move {
            if replacement {
                self.replacements.wait();
            }
            Ok(signed_component(
                &bytes,
                Arc::new(UnusedComponent) as Arc<dyn CompiledComponent>,
            ))
        })
    }
}

struct WriterComponent;

impl CompiledComponent for WriterComponent {
    empty_export_signatures!();

    fn call(
        &self,
        imports: Arc<dyn ImportDispatcher>,
        context: InvocationContext,
        component: Arc<str>,
        _interface: Arc<str>,
        _function: Arc<str>,
        args: Vals,
    ) -> BoxFuture<'_, Result<Vals, CallError>> {
        Box::pin(async move {
            imports
                .call(
                    context,
                    component,
                    Arc::from("example:translate/translator@0.1.0"),
                    Arc::from("translate"),
                    args,
                )
                .await
        })
    }
}

#[derive(Clone, Default)]
struct Gate(Arc<(Mutex<(bool, bool)>, Condvar)>);

impl Gate {
    fn enter(&self) {
        let (lock, changed) = &*self.0;
        let mut state = lock.lock().unwrap();
        state.0 = true;
        changed.notify_all();
        while !state.1 {
            state = changed.wait(state).unwrap();
        }
    }

    fn wait_until_entered(&self) {
        let (lock, changed) = &*self.0;
        let mut state = lock.lock().unwrap();
        while !state.0 {
            state = changed.wait(state).unwrap();
        }
    }

    fn release(&self) {
        let (lock, changed) = &*self.0;
        lock.lock().unwrap().1 = true;
        changed.notify_all();
    }
}

/// A compiled generation observable through a weak reference.
pub struct GenerationComponent {
    value: &'static str,
    gate: Option<Gate>,
}

impl CompiledComponent for GenerationComponent {
    empty_export_signatures!();

    fn call(
        &self,
        _imports: Arc<dyn ImportDispatcher>,
        _context: InvocationContext,
        _component: Arc<str>,
        _interface: Arc<str>,
        _function: Arc<str>,
        _args: Vals,
    ) -> BoxFuture<'_, Result<Vals, CallError>> {
        Box::pin(async move {
            if let Some(gate) = &self.gate {
                gate.enter();
            }
            Ok(vec![Val::from(self.value)])
        })
    }
}

struct UnusedComponent;

impl CompiledComponent for UnusedComponent {
    empty_export_signatures!();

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
            match interface.as_ref() {
                CYCLE_FIRST => {
                    forward_call(imports, context, component, CYCLE_SECOND, function, args).await
                }
                CYCLE_SECOND => {
                    forward_call(imports, context, component, CYCLE_FIRST, function, args).await
                }
                "example:writer/article@1.0.0" => {
                    forward_call(
                        imports,
                        context,
                        component,
                        TRANSLATOR,
                        Arc::from("translate"),
                        args,
                    )
                    .await
                }
                "example:writer/client@1.0.0" => {
                    forward_call(
                        imports,
                        context,
                        component,
                        GLOSSARY,
                        Arc::from("define"),
                        args,
                    )
                    .await
                }
                GLOSSARY => glossary_definition(&args),
                interface if interface.starts_with("example:translate/translator@") => {
                    let [wasm_junction::Val::String(text)] = args.as_slice() else {
                        return Err(CallError::trap("translator expected one string"));
                    };
                    Ok(vec![format!("translated: {text}").into()])
                }
                CONTEXT_TARGET => context_values(&context),
                SETTINGS_TARGET => {
                    imports
                        .call(context, component, Arc::from(SETTINGS_HOST), function, args)
                        .await
                }
                SETTINGS_CALLER => settings_route(imports, context, component).await,
                RESOURCE_BINDGEN_CLIENT => {
                    if function.as_ref() == "consume-sessions" {
                        return consume_sessions(imports, context, component).await;
                    }
                    let import = resource_import(&function)?;
                    imports
                        .call(
                            context,
                            component,
                            Arc::from(RESOURCE_BINDGEN_HOST),
                            Arc::from(import),
                            args,
                        )
                        .await
                }
                STREAM_BINDGEN_GUEST => {
                    stream_import(imports, context, component, function, args).await
                }
                RESERVED_HOST => {
                    imports
                        .call(context, component, interface, function, args)
                        .await
                }
                HANDLE_SUMMARIES if function.as_ref() == "context" => Ok(vec![Val::U32(
                    context
                        .extensions()
                        .get::<ContextMarker>()
                        .map_or(0, |marker| marker.0),
                )]),
                HANDLE_SUMMARIES => handle_call(&function, args),
                "example:journal/summaries@0.1.0" => {
                    let import = match function.as_ref() {
                        "summarize" => "read",
                        "search" => "search",
                        "clear" => "clear",
                        "unknown" => "unknown",
                        _ => return Err(CallError::trap("engine received the wrong function")),
                    };
                    imports
                        .call(
                            context,
                            component,
                            Arc::from(NOTES),
                            Arc::from(import),
                            args,
                        )
                        .await
                }
                _ => Err(CallError::trap("engine received an unresolved export")),
            }
        })
    }
}

async fn forward_call(
    imports: Arc<dyn ImportDispatcher>,
    context: InvocationContext,
    component: Arc<str>,
    interface: &'static str,
    function: Arc<str>,
    args: Vals,
) -> Result<Vals, CallError> {
    imports
        .call(context, component, Arc::from(interface), function, args)
        .await
}

fn glossary_definition(args: &[Val]) -> Result<Vals, CallError> {
    let [Val::String(word)] = args else {
        return Err(CallError::trap("glossary expected one string"));
    };
    Ok(vec![Val::from(format!("defined: {word}"))])
}

fn context_values(context: &InvocationContext) -> Result<Vals, CallError> {
    let marker = context
        .extensions()
        .get::<ContextMarker>()
        .ok_or_else(|| CallError::trap("invocation context marker is missing"))?;
    let added = context
        .extensions()
        .get::<MiddlewareMarker>()
        .map_or(0, |marker| marker.0);
    Ok(vec![Val::Tuple(vec![Val::U32(marker.0), Val::U32(added)])])
}

async fn settings_route(
    imports: Arc<dyn ImportDispatcher>,
    context: InvocationContext,
    component: Arc<str>,
) -> Result<Vals, CallError> {
    let own = imports
        .call(
            context.clone(),
            component.clone(),
            Arc::from(SETTINGS_HOST),
            Arc::from("read"),
            Vec::new(),
        )
        .await?;
    let reached = imports
        .call(
            context,
            component,
            Arc::from(SETTINGS_TARGET),
            Arc::from("run"),
            Vec::new(),
        )
        .await?;
    Ok(vec![Val::Tuple(vec![own[0].clone(), reached[0].clone()])])
}

async fn stream_import(
    imports: Arc<dyn ImportDispatcher>,
    context: InvocationContext,
    component: Arc<str>,
    function: Arc<str>,
    args: Vals,
) -> Result<Vals, CallError> {
    imports
        .call(
            context,
            component,
            Arc::from(STREAM_BINDGEN_HOST),
            function,
            args,
        )
        .await
}

fn resource_import(function: &str) -> Result<&str, CallError> {
    match function {
        "open" => Ok("[constructor]session"),
        "profile" => Ok("[method]session.profile"),
        "new" => Ok("[method]session.new"),
        "lookup" => Ok("[static]session.lookup"),
        "consume" | "maybe" | "choose" | "make-host" | "sessions" | "consume-stream" => {
            Ok(function)
        }
        _ => Err(CallError::trap("unknown resource fixture function")),
    }
}

async fn consume_sessions(
    imports: Arc<dyn ImportDispatcher>,
    context: InvocationContext,
    component: Arc<str>,
) -> Result<Vals, CallError> {
    let mut values = imports
        .call(
            context.clone(),
            component.clone(),
            Arc::from(RESOURCE_BINDGEN_HOST),
            Arc::from("sessions"),
            Vec::new(),
        )
        .await?;
    let [Val::Stream(stream)] = values.as_mut_slice() else {
        return Err(CallError::trap("sessions returned the wrong value"));
    };
    let resources = InputStream::<Resource>::from_handle(stream.take())
        .map_err(CallError::from)?
        .read_all()
        .await?;
    let mut names = Vec::with_capacity(resources.len());
    for resource in resources {
        let values = imports
            .call(
                context.clone(),
                component.clone(),
                Arc::from(RESOURCE_BINDGEN_HOST),
                Arc::from("consume"),
                vec![Val::Resource(resource)],
            )
            .await?;
        let [Val::String(name)] = values.as_slice() else {
            return Err(CallError::trap("consume returned the wrong value"));
        };
        names.push(Val::String(name.clone()));
    }
    Ok(vec![Val::List(names)])
}

fn handle_call(function: &str, args: Vals) -> Result<Vals, CallError> {
    match function {
        "summarize" => {
            let expected = vec![
                Val::String("today".into()),
                Val::Record(vec![("title".into(), Val::String("project".into()))]),
                Val::Variant {
                    case: "one".into(),
                    value: Some(Box::new(Val::String("open".into()))),
                },
                Val::List(vec![Val::U32(2), Val::U32(4)]),
                Val::U32(10),
            ];
            if args != expected {
                return Err(CallError::trap("handle arguments were encoded incorrectly"));
            }
            Ok(vec![Val::String("summary".into())])
        }
        "accepted" => Ok(vec![Val::Result(Ok(Some(Box::new(Val::String(
            "saved".into(),
        )))))]),
        "rejected" => Ok(vec![Val::Result(Err(Some(Box::new(Val::String(
            "denied".into(),
        )))))]),
        "clone" | "f" | "from-loaded" | "g" | "with" | "within" => Ok(args),
        "inspect" => {
            let expected = vec![
                Val::Result(Ok(Some(Box::new(Val::String("done".into()))))),
                Val::Tuple(vec![Val::String("pair".into()), Val::U32(7)]),
            ];
            if args != expected {
                return Err(CallError::trap(
                    "borrowed arguments were encoded incorrectly",
                ));
            }
            Ok(Vec::new())
        }
        _ => Err(CallError::trap("engine received the wrong function")),
    }
}

/// A host used only to satisfy a component import.
pub struct UnusedHost;

impl journal_bindings::notes::Host for UnusedHost {
    fn read(&self, _cx: &CallContext, _name: String) -> Result<String, CallError> {
        Err(CallError::trap("unused provider"))
    }
}

impl journal_bindings::clock::Host for UnusedHost {
    fn now(&self, _cx: &CallContext) -> Result<u64, CallError> {
        Err(CallError::trap("unused provider"))
    }
}

impl hosted_bindings::host::Host for UnusedHost {
    type Session = ();

    fn drop_session(&self, _cx: &CallContext, _value: ()) -> Result<(), CallError> {
        Ok(())
    }
}

/// Typed arguments for the notes `read` function.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Read {
    /// The note name to read.
    pub name: String,
}

impl TypedCall for Read {
    type Output = String;

    const INTERFACE: &'static str = NOTES;
    const FUNCTION: &'static str = "read";

    fn from_vals(values: &[Val]) -> Result<Self, TypeError> {
        let [Val::String(name)] = values else {
            return Err(TypeError::new("notes.read expects one string"));
        };
        Ok(Self { name: name.clone() })
    }

    fn into_vals(self) -> Vals {
        vec![self.name.into()]
    }

    fn __encode_output(value: Self::Output) -> Vals {
        vec![value.into()]
    }

    fn __decode_output(values: &[Val]) -> Result<Self::Output, TypeError> {
        let [Val::String(value)] = values else {
            return Err(TypeError::new("notes.read returns one string"));
        };
        Ok(value.clone())
    }
}

/// Typed arguments for the notes `delete` function.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delete {
    /// The note name to delete.
    pub name: String,
}

impl TypedCall for Delete {
    type Output = ();

    const INTERFACE: &'static str = NOTES;
    const FUNCTION: &'static str = "delete";

    fn from_vals(values: &[Val]) -> Result<Self, TypeError> {
        let [Val::String(name)] = values else {
            return Err(TypeError::new("notes.delete expects one string"));
        };
        Ok(Self { name: name.clone() })
    }

    fn into_vals(self) -> Vals {
        vec![self.name.into()]
    }

    fn __encode_output(_value: Self::Output) -> Vals {
        Vec::new()
    }

    fn __decode_output(values: &[Val]) -> Result<Self::Output, TypeError> {
        if values.is_empty() {
            Ok(())
        } else {
            Err(TypeError::new("notes.delete returns no values"))
        }
    }
}

/// Builds a notes `read` invocation from the summarizer component.
pub fn read_call(name: &str) -> Call {
    Call::new(
        Caller::Component(Arc::from("summarizer")),
        "notebook",
        Arc::new(wasm_junction::Signature::new(
            NOTES,
            "read",
            false,
            [(Arc::from("name"), wasm_junction::ValType::String)],
            Some(wasm_junction::ValType::String),
        )),
        vec![name.into()],
    )
}
