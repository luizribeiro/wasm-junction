use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Poll, Waker};

use wasm_junction::__engine::Engine;
use wasm_junction::{
    App, Call, CallError, Component, Event, Loaded, Middleware, Next, Response, Val, Vals,
};

use crate::cancel::drive_until;
use crate::{
    DECORATION, FixtureError, RoutedHost, TRANSLATOR, WRITER, translator_component,
    writer_component,
};

/// The text whose decoration waits for the test to release it.
const HELD: &str = "held for review";

#[derive(Default)]
struct HeldState {
    parked: usize,
    released: bool,
    wakers: Vec<Waker>,
    journal: Vec<String>,
}

/// Parks every decoration of [`HELD`] text until released, as a review queue would, and journals
/// parked decorations that were dropped and how each invocation ended.
#[derive(Clone, Default)]
struct HeldDecorations(Arc<Mutex<HeldState>>);

/// One parked decoration, which journals being dropped before its release.
struct Parked(HeldDecorations);

impl Drop for Parked {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.parked -= 1;
        if !state.released {
            state.journal.push("decoration dropped".to_owned());
        }
    }
}

impl HeldDecorations {
    fn lock(&self) -> MutexGuard<'_, HeldState> {
        match self.0.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn parked(&self) -> usize {
        self.lock().parked
    }

    fn journal(&self) -> Vec<String> {
        self.lock().journal.clone()
    }

    fn release(&self) {
        let wakers = {
            let mut state = self.lock();
            state.released = true;
            std::mem::take(&mut state.wakers)
        };
        wakers.into_iter().for_each(Waker::wake);
    }

    fn park(&self) -> Parked {
        self.lock().parked += 1;
        Parked(self.clone())
    }

    async fn until_released(&self) {
        poll_fn(|context| {
            let mut state = self.lock();
            if state.released {
                Poll::Ready(())
            } else {
                state.wakers.push(context.waker().clone());
                Poll::Pending
            }
        })
        .await;
    }
}

impl Middleware for HeldDecorations {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == DECORATION && call.args().get("text")? == &Val::from(HELD) {
            let _parked = self.park();
            self.until_released().await;
        }
        next.run(call).await
    }

    fn event(&self, event: &Event) {
        if let Event::InvocationEnd {
            component, outcome, ..
        } = event
        {
            self.lock()
                .journal
                .push(format!("end {component} {outcome:?}"));
        }
    }
}

async fn routed_app(
    engine: impl Engine + 'static,
    held: &HeldDecorations,
    host: &RoutedHost,
) -> Result<(Loaded, Loaded), FixtureError> {
    let app = App::builder()
        .engine(engine)
        .middleware(held.clone())
        .build()
        .map_err(FixtureError::source)?;
    let translator = app
        .load(
            "translator",
            Component::from_bytes(translator_component()).map_err(FixtureError::source)?,
        )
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
        .map_err(FixtureError::source)?;
    Ok((writer, translator))
}

fn expect_journal(held: &HeldDecorations, expected: &[&str]) -> Result<(), FixtureError> {
    let journal = held.journal();
    if journal == expected {
        Ok(())
    } else {
        Err(FixtureError::new(format!(
            "journal {journal:?}, expected {expected:?}"
        )))
    }
}

/// Drops a writer's call while the translator it called waits for its decoration to be reviewed.
///
/// Only the translator's import is parked. Dropping the writer's call must drop that import,
/// then end the translator's invocation, then the writer's, both as cancelled, and the
/// decoration released afterwards must never reach the provider.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, the cleanup happens in another order, or the
/// provider decorates the dropped text.
pub async fn run_dropped_nested_call(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let held = HeldDecorations::default();
    let host = RoutedHost::default();
    let (writer, _translator) = routed_app(engine, &held, &host).await?;
    {
        let call = writer.call(WRITER, "write", vec![Val::from(HELD)]);
        let mut call = std::pin::pin!(call);
        drive_until(call.as_mut(), "the parked decoration", || {
            held.parked() == 1
        })
        .await?;
    }
    expect_journal(
        &held,
        &[
            "decoration dropped",
            "end translator Cancelled",
            "end writer Cancelled",
        ],
    )?;
    held.release();
    if !host.callers().is_empty() {
        return Err(FixtureError::new(
            "the provider decorated the dropped call's text",
        ));
    }
    Ok(())
}

type PendingCall<'a> = Pin<Box<dyn Future<Output = Result<Vals, CallError>> + 'a>>;

/// Polls every call until `parked` decorations wait, failing if any call completes.
async fn park_all(
    calls: &mut [PendingCall<'_>],
    held: &HeldDecorations,
    parked: usize,
) -> Result<(), FixtureError> {
    poll_fn(|context| {
        for call in calls.iter_mut() {
            if let Poll::Ready(result) = call.as_mut().poll(context) {
                return Poll::Ready(Err(FixtureError::new(format!(
                    "a held call completed: {result:?}"
                ))));
            }
        }
        if held.parked() == parked {
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    })
    .await
}

async fn run_many_parked_calls(
    engine: impl Engine + 'static,
    function: &str,
) -> Result<(), FixtureError> {
    const PARKED: usize = 8;
    const COMPLETED: usize = 4;
    let held = HeldDecorations::default();
    let host = RoutedHost::default();
    let (_writer, translator) = routed_app(engine, &held, &host).await?;
    let mut parked = (0..PARKED)
        .map(|_| -> PendingCall<'_> {
            Box::pin(translator.call(TRANSLATOR, function, vec![Val::from(HELD)]))
        })
        .collect::<Vec<_>>();
    park_all(&mut parked, &held, PARKED).await?;

    for _ in 0..COMPLETED {
        translator
            .call(TRANSLATOR, function, vec![Val::from("ready to ship")])
            .await
            .map_err(FixtureError::source)?;
    }
    if held.parked() != PARKED {
        return Err(FixtureError::new(format!(
            "{} decorations stayed parked while others completed",
            held.parked()
        )));
    }
    drop(parked);
    held.release();

    let journal = held.journal();
    let count = |entry: &str| journal.iter().filter(|line| *line == entry).count();
    let counts = [
        count("end translator Returned"),
        count("end translator Cancelled"),
        count("decoration dropped"),
        host.callers().len(),
    ];
    if counts == [COMPLETED, PARKED, PARKED, COMPLETED] {
        Ok(())
    } else {
        Err(FixtureError::new(format!(
            "returned, cancelled, dropped decorations and provider calls: {counts:?}"
        )))
    }
}

/// Parks many translations at their decoration through a synchronous export and import,
/// completes others meanwhile, then drops the parked ones.
///
/// The completed translations must not be held up by the parked ones, every dropped one must
/// end cancelled with its decoration dropped, and none of them may reach the provider.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, a completed call waits for a parked one, or a dropped
/// call does not end cancelled with its decoration dropped before reaching the provider.
pub async fn run_many_parked_sync_calls(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    run_many_parked_calls(engine, "translate").await
}

/// Parks many translations at their decoration through an asynchronous export and import,
/// completes others meanwhile, then drops the parked ones.
///
/// The completed translations must not be held up by the parked ones, every dropped one must
/// end cancelled with its decoration dropped, and none of them may reach the provider.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, a completed call waits for a parked one, or a dropped
/// call does not end cancelled with its decoration dropped before reaching the provider.
pub async fn run_many_parked_async_calls(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    run_many_parked_calls(engine, "translate-async").await
}
