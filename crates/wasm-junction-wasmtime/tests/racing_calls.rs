//! Calls racing their completion against being dropped, on many threads at once.

use std::cell::{Cell, RefCell};
use std::future::{Future, IntoFuture, poll_fn};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use wasm_junction::{
    App, Call, CallError, Component, Event, InvocationOutcome, Middleware, Next, Response, Val,
};
use wasm_junction_conformance::{
    FixtureHost, NOTES, OpenGate, SESSION_CLIENT, SESSION_KEYS, SUMMARIZER, SessionKeys, component,
    session_signer_component,
};
use wasm_junction_wasmtime::WasmtimeEngine;

const RACERS: usize = 8;
const RACES: usize = 1000;

/// A note read's answer, which arrives once another thread opens it.
#[derive(Clone, Default)]
struct Answer(Arc<(AtomicBool, Mutex<Option<Waker>>)>);

impl Answer {
    fn arrive(&self) {
        self.0.0.store(true, Ordering::SeqCst);
        if let Some(waker) = self.0.1.lock().unwrap().take() {
            waker.wake();
        }
    }

    async fn arrived(&self) {
        poll_fn(|context| {
            *self.0.1.lock().unwrap() = Some(context.waker().clone());
            if self.0.0.load(Ordering::SeqCst) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
}

thread_local! {
    /// Where the racer on this thread sends the answers its note reads wait for.
    static NETWORK: RefCell<Option<Sender<Answer>>> = const { RefCell::new(None) };
    /// How many sessions middleware holds for the racer on this thread.
    static HELD: Cell<usize> = const { Cell::new(0) };
}

/// Makes every note read wait for an answer that the racing thread's network delivers.
struct AnsweredElsewhere;

impl Middleware for AnsweredElsewhere {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == NOTES {
            let answer = Answer::default();
            NETWORK.with_borrow(|network| network.as_ref().map(|sent| sent.send(answer.clone())));
            answer.arrived().await;
        }
        next.run(call).await
    }
}

/// Holds every session the provider opens, as a slow audit of results would, forever.
struct HoldOpened;

impl Middleware for HoldOpened {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let holds = call.interface() == SESSION_KEYS && call.function() == "[constructor]session";
        let response = next.run(call).await?;
        if holds {
            HELD.set(HELD.get() + 1);
            std::future::pending::<()>().await;
        }
        Ok(response)
    }
}

/// Records how each invocation ended.
#[derive(Clone, Default)]
struct Ends(Arc<Mutex<Vec<InvocationOutcome>>>);

impl Ends {
    fn counted(&self, outcome: InvocationOutcome) -> usize {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|ended| **ended == outcome)
            .count()
    }

    fn total(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

impl Middleware for Ends {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        next.run(call).await
    }

    fn event(&self, event: &Event) {
        if let Event::InvocationEnd { outcome, .. } = event {
            self.0.lock().unwrap().push(*outcome);
        }
    }
}

fn block_on<F: IntoFuture>(future: F) -> F::Output {
    let mut future = pin!(future.into_future());
    loop {
        if let Poll::Ready(output) = future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            return output;
        }
        std::thread::yield_now();
    }
}

/// Polls `call` until `reached` holds, failing if it finishes first.
fn poll_until<F: Future>(
    call: std::pin::Pin<&mut F>,
    reached: impl Fn() -> bool,
) -> Option<F::Output> {
    let mut call = call;
    loop {
        if let Poll::Ready(output) = call.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            return Some(output);
        }
        if reached() {
            return None;
        }
        std::thread::yield_now();
    }
}

#[test]
fn summaries_finishing_while_their_answer_arrives_on_another_thread_end_once() {
    let ends = Ends::default();
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(ends.clone())
        .middleware(AnsweredElsewhere)
        .build()
        .unwrap();
    let summarizer = block_on(
        app.load("summarizer", Component::from_bytes(component()).unwrap())
            .link(FixtureHost::default().provided()),
    )
    .unwrap();
    let finished = std::thread::scope(|scope| {
        let racers = (0..RACERS)
            .map(|_| {
                let summarizer = &summarizer;
                scope.spawn(move || {
                    let (network, answers) = std::sync::mpsc::channel::<Answer>();
                    let answering = std::thread::spawn(move || {
                        for answer in answers {
                            answer.arrive();
                        }
                    });
                    NETWORK.set(Some(network));
                    let mut finished = 0;
                    for round in 0..RACES {
                        let call =
                            summarizer.call(SUMMARIZER, "summarize", vec![Val::from("daily")]);
                        let mut call = pin!(call);
                        if round % 2 == 0 {
                            block_on(call.as_mut()).unwrap();
                            finished += 1;
                        } else if poll_until(call.as_mut(), || true).is_some() {
                            finished += 1;
                        }
                    }
                    NETWORK.set(None);
                    answering.join().unwrap();
                    finished
                })
            })
            .collect::<Vec<_>>();
        racers
            .into_iter()
            .map(|racer| racer.join().unwrap())
            .sum::<usize>()
    });

    assert_eq!(ends.total(), RACERS * RACES);
    assert_eq!(ends.counted(InvocationOutcome::Returned), finished);
    assert_eq!(
        ends.counted(InvocationOutcome::Cancelled),
        RACERS * RACES - finished
    );
}

#[test]
fn calls_dropped_on_many_threads_after_their_session_opened_each_drop_it_once() {
    let ends = Ends::default();
    let keys = SessionKeys::new("key-1");
    let app = App::builder()
        .__custom_engine(WasmtimeEngine::new().unwrap())
        .middleware(ends.clone())
        .middleware(HoldOpened)
        .build()
        .unwrap();
    let signer = block_on(
        app.load(
            "signer",
            Component::from_bytes(session_signer_component()).unwrap(),
        )
        .link(OpenGate.provided())
        .link(keys.clone().provided()),
    )
    .unwrap();
    std::thread::scope(|scope| {
        for _ in 0..RACERS {
            let signer = &signer;
            scope.spawn(move || {
                for round in 0..RACES {
                    let call = signer.call(SESSION_CLIENT, "keep-across-gate", Vec::new());
                    let held = poll_until(pin!(call), || HELD.get() > round);
                    assert!(held.is_none(), "a call finished with its session held");
                }
            });
        }
    });

    assert_eq!(keys.opened(), RACERS * RACES);
    assert_eq!(keys.dropped(), RACERS * RACES);
    assert_eq!(ends.counted(InvocationOutcome::Cancelled), RACERS * RACES);
    assert_eq!(ends.total(), RACERS * RACES);
}
