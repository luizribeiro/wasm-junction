use std::future::{Future, IntoFuture};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use wasm_junction::{
    App, AppBuilder, Call, CallContext, CallError, Component, Loaded, Middleware, Next, Response,
    Val,
};
use wasm_junction_conformance::{DISPATCH_RUNNER, dispatch_component};
use wasm_junction_wasmtime::WasmtimeEngine;

pub(crate) const CALLS: u32 = 100_000;
pub(crate) const INSTANTIATIONS: u32 = 1_000;
pub(crate) const SAMPLES: usize = 5;

wasm_junction::bindgen!({ path: "../wasm-junction-conformance/dispatch-wit" });

struct Ping;

impl pinger::Host for Ping {
    fn ping(&self, _context: &CallContext, value: u32) -> Result<u32, CallError> {
        Ok(value + 1)
    }
}

#[derive(Clone, Default)]
pub(crate) struct Counting(Arc<AtomicU64>);

impl Counting {
    pub(crate) fn calls(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

impl Middleware for Counting {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        next.run(call).await
    }
}

pub(crate) async fn loaded(middleware: Option<Counting>) -> Loaded {
    let builder = App::builder().__custom_engine(WasmtimeEngine::new().unwrap());
    let app = add_middleware(builder, middleware).build().unwrap();
    app.load(
        "dispatch",
        Component::from_bytes(dispatch_component()).unwrap(),
    )
    .link(pinger::provider(Ping))
    .await
    .unwrap()
}

fn add_middleware(builder: AppBuilder, middleware: Option<Counting>) -> AppBuilder {
    match middleware {
        Some(middleware) => builder.middleware(middleware),
        None => builder,
    }
}

pub(crate) async fn imports(component: &Loaded, iterations: u32) {
    let values = component
        .call(DISPATCH_RUNNER, "imports", vec![Val::U32(iterations)])
        .await
        .unwrap();
    assert_eq!(values, [Val::U32(iterations)]);
}

pub(crate) async fn noop(component: &Loaded) {
    let values = component
        .call(DISPATCH_RUNNER, "noop", Vec::new())
        .await
        .unwrap();
    assert_eq!(values, [Val::U32(0)]);
}

struct ThreadWake(std::thread::Thread);

impl Wake for ThreadWake {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

pub(crate) fn block_on<F: IntoFuture>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future.into_future());
    let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::park(),
        }
    }
}

pub(crate) fn collect_samples<F, Fut>(mut run: F) -> Vec<Duration>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = ()>,
{
    (0..SAMPLES)
        .map(|_| {
            let start = Instant::now();
            block_on(run());
            start.elapsed()
        })
        .collect()
}

pub(crate) fn median(samples: &[Duration]) -> Duration {
    let mut ordered = samples.to_vec();
    ordered.sort_unstable();
    ordered[ordered.len() / 2]
}

pub(crate) fn print_ns(label: &str, samples: &[Duration], operations: u32) {
    let per_operation =
        |sample: &Duration| sample.as_secs_f64() * 1_000_000_000.0 / f64::from(operations);
    let values = samples.iter().map(per_operation).collect::<Vec<_>>();
    println!(
        "{label}: {:.1} ns/call; samples {values:.1?}",
        per_operation(&median(samples))
    );
}

pub(crate) fn print_us(label: &str, samples: &[Duration], operations: u32) {
    let per_operation =
        |sample: &Duration| sample.as_secs_f64() * 1_000_000.0 / f64::from(operations);
    let values = samples.iter().map(per_operation).collect::<Vec<_>>();
    println!(
        "{label}: {:.1} us/call; samples {values:.1?}",
        per_operation(&median(samples))
    );
}
