//! Helpers shared by the browser test pages.

#![allow(
    dead_code,
    reason = "each browser test page uses a different subset of the shared helpers"
)]

use std::cell::RefCell;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex, Weak};
use std::task::Poll;

use js_sys::Uint8Array;
use wasm_bindgen::prelude::*;
use wasm_junction::__engine::{CompiledComponent, Engine};
use wasm_junction::__private::{Handle, Provider};
use wasm_junction::{
    App, BoxFuture, Call, CallContext, CallError, CallErrorKind, Component, EngineError,
    InterfaceHandle, Loaded, Middleware, Next, OutputStream, OutputStreamWriter, Response, Val,
    Vals,
};
use wasm_junction_conformance::{CYCLE_A, FixtureHost, SUMMARIZER, component, sample_note};
use wasm_junction_jco::JcoEngine;

#[derive(Clone)]
pub(crate) struct TrackingEngine {
    pub(crate) inner: JcoEngine,
    pub(crate) compiled: Rc<RefCell<Vec<Weak<dyn CompiledComponent>>>>,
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

#[wasm_bindgen(inline_js = r#"
export async function jspiSmoke(bytes) {
  if (typeof WebAssembly.Suspending !== 'function' ||
      typeof WebAssembly.promising !== 'function') {
    throw new Error('WebAssembly JSPI is unavailable');
  }
  const module = await WebAssembly.compile(bytes);
  const delayed = () => new Promise(resolve => setTimeout(() => resolve(41), 10));
  const instance = new WebAssembly.Instance(module, {
    host: { delayed: new WebAssembly.Suspending(delayed) },
  });
  return WebAssembly.promising(instance.exports.run)();
}

const instantiateCore = WebAssembly.instantiate;

let instantiationAttempts = 0;
let failedAttempts = [];

export function failInstantiations(count, error) {
  let remaining = count;
  instantiationAttempts = 0;
  failedAttempts = [];
  WebAssembly.instantiate = (...args) => {
    instantiationAttempts += 1;
    if (remaining === 0) return instantiateCore(...args);
    remaining -= 1;
    failedAttempts.push(performance.now());
    return Promise.reject(error);
  };
}

export function attemptedInstantiations() {
  return instantiationAttempts;
}

export function failedAttemptsSpan() {
  return failedAttempts.length === 0 ? 0 : failedAttempts.at(-1) - failedAttempts[0];
}

export function countLiveMemories(limit) {
  const memories = [];
  try {
    while (memories.length < limit) memories.push(new WebAssembly.Memory({ initial: 1 }));
  } catch {
    // The browser refused one more memory; the count so far is the measurement.
  }
  return memories.length;
}

export function restoreInstantiations() {
  WebAssembly.instantiate = instantiateCore;
}

export function delay(milliseconds) {
  return new Promise(resolve => setTimeout(resolve, milliseconds));
}
"#)]
extern "C" {
    #[wasm_bindgen(catch, js_name = jspiSmoke)]
    pub(crate) async fn jspi_smoke(bytes: Uint8Array) -> Result<JsValue, JsValue>;

    pub(crate) fn delay(milliseconds: u32) -> js_sys::Promise;

    #[wasm_bindgen(js_name = failInstantiations)]
    pub(crate) fn fail_instantiations(count: u32, error: JsValue);

    #[wasm_bindgen(js_name = attemptedInstantiations)]
    pub(crate) fn attempted_instantiations() -> u32;

    /// Milliseconds from the first failed instantiation attempt to the last.
    #[wasm_bindgen(js_name = failedAttemptsSpan)]
    pub(crate) fn failed_attempts_span() -> f64;

    #[wasm_bindgen(js_name = restoreInstantiations)]
    pub(crate) fn restore_instantiations();

    #[wasm_bindgen(js_name = countLiveMemories)]
    pub(crate) fn count_live_memories(limit: u32) -> u32;
}

#[derive(Clone)]
pub(crate) struct CycleA(pub(crate) Handle);

impl InterfaceHandle for CycleA {
    const INTERFACE: &'static str = CYCLE_A;

    fn from_loaded(handle: Handle) -> Self {
        Self(handle)
    }
}

#[derive(Clone, Default)]
pub(crate) struct CycleBack {
    pub(crate) target: Rc<RefCell<Option<CycleA>>>,
    pub(crate) starts_fresh_calls: bool,
}

impl Provider for CycleBack {
    fn call<'a>(
        &'a self,
        context: &'a CallContext,
        call: Call,
    ) -> BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move {
            let handle = self
                .target
                .borrow()
                .clone()
                .ok_or_else(|| CallError::unavailable("cycle target is not loaded"))?
                .0;
            let handle = if self.starts_fresh_calls {
                handle
            } else {
                handle.within(context)
            };
            let result = handle
                .call(
                    CYCLE_A,
                    "recurse",
                    call.args()
                        .iter()
                        .map(|(_, value)| value)
                        .cloned()
                        .collect(),
                )
                .await?;
            Ok(call.respond_with(result.into_iter().next())?)
        })
    }
}

#[derive(Clone)]
pub(crate) struct HoldImport {
    pub(crate) function: &'static str,
    pub(crate) state: Rc<RefCell<HeldImports>>,
}

#[derive(Default)]
pub(crate) struct HeldImports {
    pub(crate) entered: usize,
    pub(crate) forwarded: usize,
    pub(crate) released: bool,
    pub(crate) waiting: Vec<std::task::Waker>,
    pub(crate) observer: Option<std::task::Waker>,
}

impl HoldImport {
    pub(crate) fn new(function: &'static str) -> Self {
        Self {
            function,
            state: Rc::default(),
        }
    }

    pub(crate) fn entered(&self) -> usize {
        self.state.borrow().entered
    }

    pub(crate) fn forwarded(&self) -> usize {
        self.state.borrow().forwarded
    }

    pub(crate) fn release(&self) {
        let mut state = self.state.borrow_mut();
        state.released = true;
        state.waiting.drain(..).for_each(std::task::Waker::wake);
    }
}

impl Middleware for HoldImport {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() == self.function {
            let observer = {
                let mut state = self.state.borrow_mut();
                state.entered += 1;
                state.observer.take()
            };
            if let Some(observer) = observer {
                observer.wake();
            }
            poll_fn(|context| {
                let mut state = self.state.borrow_mut();
                if state.released {
                    Poll::Ready(())
                } else {
                    state.waiting.push(context.waker().clone());
                    Poll::Pending
                }
            })
            .await;
            self.state.borrow_mut().forwarded += 1;
        }
        next.run(call).await
    }
}

pub(crate) type PendingCall<'a> = Pin<Box<dyn Future<Output = Result<Vals, CallError>> + 'a>>;

pub(crate) async fn finish_or_hold(
    calls: &mut Vec<PendingCall<'_>>,
    hold: &HoldImport,
) -> Vec<CallError> {
    let mut finished = Vec::new();
    poll_fn(|context| {
        calls.retain_mut(|call| match call.as_mut().poll(context) {
            Poll::Ready(result) => {
                finished.push(result.unwrap_err());
                false
            }
            Poll::Pending => true,
        });
        let mut state = hold.state.borrow_mut();
        if state.entered == calls.len() {
            Poll::Ready(())
        } else {
            state.observer = Some(context.waker().clone());
            Poll::Pending
        }
    })
    .await;
    finished
}

pub(crate) fn calls_in_flight(limit: usize) -> JcoEngine {
    JcoEngine::new().max_calls_in_flight(std::num::NonZeroUsize::new(limit).unwrap())
}

pub(crate) async fn held_summarizer(engine: JcoEngine, host: FixtureHost) -> (HoldImport, Loaded) {
    let hold = HoldImport::new("read");
    let app = App::builder()
        .engine(engine)
        .middleware(hold.clone())
        .build()
        .unwrap();
    let summarizer = app
        .load("summarizer", Component::from_bytes(component()).unwrap())
        .link(host.provided())
        .await
        .unwrap();
    (hold, summarizer)
}

pub(crate) fn summarize(summarizer: &Loaded) -> PendingCall<'_> {
    Box::pin(summarizer.call(SUMMARIZER, "summarize", vec![Val::from("daily")]))
}

#[derive(Default)]
pub(crate) struct UnfinishedState {
    pub(crate) writer: Option<OutputStreamWriter>,
    pub(crate) audits: usize,
    pub(crate) advances: usize,
    pub(crate) aborts_on_advance: bool,
}

/// Serves `chunks` as a stream that sends one chunk and never finishes, accepts every `poison`,
/// and counts `advance`; when armed, `advance` aborts the stream instead, as a failed source
/// would.
#[derive(Clone, Default)]
pub(crate) struct UnfinishedChunks(pub(crate) Arc<Mutex<UnfinishedState>>);

impl Provider for UnfinishedChunks {
    fn call<'a>(
        &'a self,
        _cx: &'a CallContext,
        call: Call,
    ) -> BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move {
            match call.function() {
                "chunks" => {
                    let (writer, stream) = OutputStream::channel();
                    writer.write(b"first".to_vec()).await?;
                    self.0.lock().unwrap().writer = Some(writer);
                    Ok(call.respond_with(Some(stream.into()))?)
                }
                "poison" => {
                    self.0.lock().unwrap().audits += 1;
                    Ok(call.respond_with(None)?)
                }
                "advance" => {
                    let mut state = self.0.lock().unwrap();
                    if state.aborts_on_advance {
                        if let Some(writer) = state.writer.take() {
                            writer.abort();
                        }
                    } else {
                        state.advances += 1;
                    }
                    Ok(call.respond_with(None)?)
                }
                function => Err(CallError::unavailable(format!("no `{function}`"))),
            }
        })
    }
}

pub(crate) fn echo(summarizer: &Loaded) -> PendingCall<'_> {
    Box::pin(summarizer.call(SUMMARIZER, "echo", vec![sample_note()]))
}

pub(crate) const DEFAULT_MAX_CALLS_IN_FLIGHT: usize = 32;
