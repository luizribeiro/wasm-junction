//! Helpers shared by the browser test pages.

#![allow(
    dead_code,
    reason = "each browser test page uses a different subset of the shared helpers"
)]

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Weak};

use wasm_junction::__engine::{CompiledComponent, Engine};
use wasm_junction::{BoxFuture, CallError, CallErrorKind, EngineError};
use wasm_junction_jco::JcoEngine;

#[derive(Clone)]
pub(crate) struct TrackingEngine {
    inner: JcoEngine,
    compiled: Rc<RefCell<Vec<Weak<dyn CompiledComponent>>>>,
}

impl TrackingEngine {
    pub(crate) fn new() -> Self {
        Self {
            inner: JcoEngine::new(),
            compiled: Rc::default(),
        }
    }

    pub(crate) fn compilation(&self, index: usize) -> Weak<dyn CompiledComponent> {
        self.compiled.borrow()[index].clone()
    }
}

impl Engine for TrackingEngine {
    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
        Box::pin(async move {
            let compiled = self.inner.compile(bytes).await?;
            self.compiled.borrow_mut().push(Arc::downgrade(&compiled));
            Ok(compiled)
        })
    }
}

/// Chromium frees the memory of finished calls late, so a burst can get this refusal even under
/// the limit; any other error, and any trap, still fails a stress run.
pub(crate) fn ran_out_of_memory(error: &CallError) -> bool {
    error.kind() == CallErrorKind::Unavailable
        && error.message().contains("ran out of WebAssembly memory")
}
