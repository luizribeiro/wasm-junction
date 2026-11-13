use std::num::NonZeroUsize;
use std::sync::Arc;

use wasm_junction_core::{
    BoxFuture, CallError, CompiledComponent, Engine, EngineError, ImportDispatcher,
    InvocationContext, Vals,
};

use crate::{TranspiledComponent, transpile_component};

/// A non-executing jco engine placeholder for non-browser targets.
///
/// It can validate and transpile components, but calls remain unavailable because jco execution
/// requires a WebAssembly browser target. Built-in WASI links are unsupported.
#[derive(Clone, Copy, Debug, Default)]
pub struct JcoEngine;

impl JcoEngine {
    /// Creates a browser component engine.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    #[doc = max_calls_in_flight_doc!()]
    ///
    /// On targets other than WebAssembly this placeholder never runs calls, so the limit has no
    /// effect.
    #[must_use]
    pub const fn max_calls_in_flight(self, _limit: NonZeroUsize) -> Self {
        self
    }
}

impl Engine for JcoEngine {
    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
        let result = transpile_component(&bytes).map(|plan| {
            let _ = (&plan.source, &plan.modules);
            Arc::new(NativeCompiled { plan }) as Arc<dyn CompiledComponent>
        });
        Box::pin(std::future::ready(result))
    }
}

struct NativeCompiled {
    plan: TranspiledComponent,
}

impl CompiledComponent for NativeCompiled {
    fn import_signatures(&self) -> Vec<Arc<wasm_junction_core::Signature>> {
        self.plan.signatures.import_signatures()
    }

    fn export_signatures(&self) -> Vec<Arc<wasm_junction_core::Signature>> {
        self.plan.signatures.export_signatures()
    }

    fn import_signature(
        &self,
        interface: &str,
        function: &str,
    ) -> Option<Arc<wasm_junction_core::Signature>> {
        self.plan.signatures.import_signature(interface, function)
    }

    fn export_signature(
        &self,
        interface: &str,
        function: &str,
    ) -> Option<Arc<wasm_junction_core::Signature>> {
        self.plan.signatures.export_signature(interface, function)
    }

    fn call(
        &self,
        _imports: Arc<dyn ImportDispatcher>,
        _context: InvocationContext,
        _component: Arc<str>,
        _interface: Arc<str>,
        _function: Arc<str>,
        _args: Vals,
    ) -> BoxFuture<'_, Result<Vals, CallError>> {
        Box::pin(std::future::ready(Err(CallError::unavailable(
            "the jco engine executes only on WebAssembly browser targets",
        ))))
    }
}
