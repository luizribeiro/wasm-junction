use std::fmt::Debug;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Poll, Waker};

use wasm_junction::__engine::Engine;
use wasm_junction::{
    App, AppBuilder, Call, CallError, Component, Event, Loaded, Middleware, Next, Response, Val,
    Vals,
};

use crate::cancel::drive_until;
use crate::host::lock_or_recover;
use crate::runner::expect_values;
use crate::{
    DECORATION, FixtureError, RoutedHost, TRANSLATOR, WRITER, translator_component,
    writer_component,
};

/// The text whose decoration waits for the test to release it.
pub(crate) const HELD: &str = "held for review";

#[derive(Default)]
struct HeldState {
    parked: usize,
    released: bool,
    wakers: Vec<Waker>,
    journal: Vec<String>,
}

fn is_held_decoration(call: &Call) -> bool {
    call.interface() == DECORATION
        && call
            .args()
            .get("text")
            .is_ok_and(|text| text == &Val::from(HELD))
}

/// Parks every call it holds until released, as a review queue would, and journals held calls
/// that were dropped and how each invocation ended.
#[derive(Clone)]
pub(crate) struct HeldCalls {
    state: Arc<Mutex<HeldState>>,
    label: &'static str,
    holds: fn(&Call) -> bool,
}

/// One parked call, which journals being dropped before its release.
struct Parked(HeldCalls);

impl Drop for Parked {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.parked -= 1;
        if !state.released {
            state.journal.push(format!("{} dropped", self.0.label));
        }
    }
}

impl HeldCalls {
    /// Holds the calls `holds` selects, journaling each one dropped as a dropped `label`.
    pub(crate) fn new(label: &'static str, holds: fn(&Call) -> bool) -> Self {
        Self {
            state: Arc::default(),
            label,
            holds,
        }
    }

    /// Holds every decoration of [`HELD`] text.
    pub(crate) fn decorations() -> Self {
        Self::new("decoration", is_held_decoration)
    }

    fn lock(&self) -> MutexGuard<'_, HeldState> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    pub(crate) fn parked(&self) -> usize {
        self.lock().parked
    }

    pub(crate) fn journal(&self) -> Vec<String> {
        self.lock().journal.clone()
    }

    pub(crate) fn release(&self) {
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

impl Middleware for HeldCalls {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if (self.holds)(&call) {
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

/// Starts an app on `engine` with each of `held` as middleware.
pub(crate) fn holding(engine: impl Engine + 'static, held: &[&HeldCalls]) -> AppBuilder {
    held.iter()
        .fold(App::builder().__custom_engine(engine), |builder, held| {
            builder.middleware((*held).clone())
        })
}

/// Builds an app and loads a writer into it, linked to a translator that decorates through
/// `host`.
pub(crate) async fn routed_app(
    builder: AppBuilder,
    host: &RoutedHost,
) -> Result<(App, Loaded, Loaded), FixtureError> {
    let app = builder.build().map_err(FixtureError::source)?;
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
    Ok((app, writer, translator))
}

pub(crate) fn expect_journal(held: &HeldCalls, expected: &[&str]) -> Result<(), FixtureError> {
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
    let held = HeldCalls::decorations();
    let host = RoutedHost::default();
    let (_app, writer, _translator) = routed_app(holding(engine, &[&held]), &host).await?;
    drop_at_parked_decoration(
        writer.call(WRITER, "write", vec![Val::from(HELD)]),
        &held,
        &host,
        &[
            "decoration dropped",
            "end translator Cancelled",
            "end writer Cancelled",
        ],
    )
    .await
}

/// Drops `call` once a decoration under it is parked in `held`, checks that the journal then
/// reads `journal`, and releases the decoration, which must never reach `host`.
pub(crate) async fn drop_at_parked_decoration<T: Debug>(
    call: impl Future<Output = Result<T, CallError>>,
    held: &HeldCalls,
    host: &RoutedHost,
    journal: &[&str],
) -> Result<(), FixtureError> {
    {
        let call = std::pin::pin!(call);
        drive_until(call, "the parked decoration", || held.parked() == 1).await?;
    }
    expect_journal(held, journal)?;
    held.release();
    if host.callers().is_empty() {
        Ok(())
    } else {
        Err(FixtureError::new(
            "the provider decorated the dropped call's text",
        ))
    }
}

pub(crate) type PendingCall<'a> = Pin<Box<dyn Future<Output = Result<Vals, CallError>> + 'a>>;

/// Polls every call until `parked` holds, failing if any call completes.
pub(crate) async fn park_all(
    calls: &mut [PendingCall<'_>],
    parked: impl Fn() -> bool,
) -> Result<(), FixtureError> {
    poll_fn(|context| {
        for call in calls.iter_mut() {
            if let Poll::Ready(result) = call.as_mut().poll(context) {
                return Poll::Ready(Err(FixtureError::new(format!(
                    "a held call completed: {result:?}"
                ))));
            }
        }
        if parked() {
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
    let held = HeldCalls::decorations();
    let host = RoutedHost::default();
    let (_app, writer, translator) = routed_app(holding(engine, &[&held]), &host).await?;
    let mut parked = (0..PARKED)
        .map(|_| -> PendingCall<'_> {
            Box::pin(translator.call(TRANSLATOR, function, vec![Val::from(HELD)]))
        })
        .collect::<Vec<_>>();
    park_all(&mut parked, || held.parked() == PARKED).await?;

    for _ in 0..COMPLETED {
        translator
            .call(TRANSLATOR, function, vec![Val::from("ready to ship")])
            .await
            .map_err(FixtureError::source)?;
        writer
            .call(WRITER, "write", vec![Val::from("ready to ship")])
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
        count("end writer Returned"),
        count("end translator Cancelled"),
        count("decoration dropped"),
        host.callers().len(),
    ];
    if counts == [2 * COMPLETED, COMPLETED, PARKED, PARKED, 2 * COMPLETED] {
        Ok(())
    } else {
        Err(FixtureError::new(format!(
            "returned translations and writes, cancelled translations, dropped decorations and \
             provider calls: {counts:?}"
        )))
    }
}

/// Parks many translations at their decoration through a synchronous export and import,
/// completes other translations and writer calls meanwhile, then drops the parked ones.
///
/// The completed calls, in the parked component and in another one, must not be held up by the
/// parked ones, every dropped one must end cancelled with its decoration dropped, and none of
/// them may reach the provider.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, a completed call waits for a parked one, or a dropped
/// call does not end cancelled with its decoration dropped before reaching the provider.
pub async fn run_many_parked_sync_calls(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    run_many_parked_calls(engine, "translate").await
}

/// Parks many translations at their decoration through an asynchronous export and import,
/// completes other translations and writer calls meanwhile, then drops the parked ones.
///
/// The completed calls, in the parked component and in another one, must not be held up by the
/// parked ones, every dropped one must end cancelled with its decoration dropped, and none of
/// them may reach the provider.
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

/// Before a held decoration goes ahead, has the translator translate the consent prompt shown for
/// it, as a prompt in the reader's language would.
#[derive(Clone, Default)]
struct TranslatedPrompt {
    translator: Arc<Mutex<Option<Loaded>>>,
    prompts: Arc<Mutex<Vec<Vals>>>,
}

impl Middleware for TranslatedPrompt {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if is_held_decoration(&call) {
            let translator = lock_or_recover(&self.translator)
                .clone()
                .ok_or_else(|| CallError::unavailable("no translator for the consent prompt"))?;
            let prompt = translator
                .call(TRANSLATOR, "translate", vec![Val::from("allow this?")])
                .await?;
            lock_or_recover(&self.prompts).push(prompt);
        }
        next.run(call).await
    }
}

/// Has middleware call the app while a writer's decoration waits in it, translating the consent
/// prompt through the translator whose own call is the one waiting.
///
/// The prompt's call must not deadlock on the waiting one, and the waiting call must then finish.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, either call fails, or a translation differs.
pub async fn run_middleware_calling_the_app_while_a_call_waits(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let prompt = TranslatedPrompt::default();
    let host = RoutedHost::default();
    let builder = App::builder()
        .__custom_engine(engine)
        .middleware(prompt.clone());
    let (_app, writer, translator) = routed_app(builder, &host).await?;
    *lock_or_recover(&prompt.translator) = Some(translator);
    let written = writer.call(WRITER, "write", vec![Val::from(HELD)]).await;
    // The middleware's handle keeps the app alive, and the app keeps the middleware.
    *lock_or_recover(&prompt.translator) = None;

    expect_values(written, &format!("host: {HELD} #1"))?;
    let prompts = lock_or_recover(&prompt.prompts).clone();
    if prompts == [vec![Val::from("host: allow this? #1")]] && host.callers().len() == 2 {
        Ok(())
    } else {
        Err(FixtureError::new(format!(
            "prompts {prompts:?} and {} decorations",
            host.callers().len()
        )))
    }
}
