use std::fmt::Debug;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;

use wasm_junction::__engine::Engine;
use wasm_junction::{
    App, Call, CallError, CallErrorKind, Component, Event, InvocationOutcome, Middleware, Next,
    Response, Val,
};

use crate::runner::{expect_pending, expect_resource_drops, expect_sessions, load_session_signer};
use crate::{
    ABANDONER, ConsentGate, FixtureError, FixtureHost, KEY_GATE, NOTES, RetainHost, SESSION_CLIENT,
    SESSION_KEYS, STREAM_HOST, STREAM_PROBE, SUMMARIZER, SessionKeys, Trace, abandoner_component,
    component, stream_component,
};

/// Records how each invocation ended, as an audit log would.
#[derive(Clone, Default)]
struct Outcomes(Arc<Mutex<Vec<InvocationOutcome>>>);

impl Outcomes {
    fn recorded(&self) -> Vec<InvocationOutcome> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Middleware for Outcomes {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        next.run(call).await
    }

    fn event(&self, event: &Event) {
        if let Event::InvocationEnd { outcome, .. } = event {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(*outcome);
        }
    }
}

/// Drops a summary while the guest's note read waits for consent, then grants the consent.
///
/// The dropped summary must end as cancelled, and the read released after the drop must never
/// reach the notes provider, whether the engine dropped the read with the call or left it
/// running. A later summary must still work.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, an outcome differs, or the released read reaches the
/// provider.
pub async fn run_dropped_call(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let outcomes = Outcomes::default();
    let gate = ConsentGate::new(NOTES, "read");
    let host = FixtureHost::default();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(outcomes.clone())
        .middleware(gate.clone())
        .build()
        .map_err(FixtureError::source)?;
    let summarizer = app
        .load(
            "summarizer",
            Component::from_bytes(component()).map_err(FixtureError::source)?,
        )
        .link(host.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    gate.park_next().map_err(FixtureError::source)?;
    {
        let call = summarizer.call(SUMMARIZER, "summarize", vec![Val::from("daily")]);
        let mut call = std::pin::pin!(call);
        expect_pending(call.as_mut(), "consent").await?;
        gate.wait_until_entered().await;
    }
    if outcomes.recorded() != [InvocationOutcome::Cancelled] {
        return Err(FixtureError::new(format!(
            "the dropped summary ended as {:?}",
            outcomes.recorded()
        )));
    }
    gate.release();

    summarizer
        .call(SUMMARIZER, "summarize", vec![Val::from("daily")])
        .await
        .map_err(FixtureError::source)?;

    if host.reads() != 1 {
        return Err(FixtureError::new(format!(
            "the provider read {} notes, including the dropped summary's",
            host.reads()
        )));
    }
    if outcomes.recorded() != [InvocationOutcome::Cancelled, InvocationOutcome::Returned] {
        return Err(FixtureError::new(format!(
            "unexpected outcomes: {:?}",
            outcomes.recorded()
        )));
    }
    Ok(())
}

/// Appends a trailer to every audit stream that ends cleanly, and records whether one did.
#[derive(Clone, Default)]
struct AuditTrailer(Arc<AtomicBool>);

impl AuditTrailer {
    fn flushed(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

impl Middleware for AuditTrailer {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == STREAM_HOST
            && call.function() == "audit"
            && let Val::Stream(lines) = call.args().get("lines")?.clone()
        {
            let flushed = self.0.clone();
            let lines = lines.map_chunks_with_flush(
                |chunk| chunk,
                move || {
                    flushed.store(true, Ordering::Relaxed);
                    b"-- end of audit --".to_vec()
                },
            );
            call.args_mut().set("lines", Val::Stream(lines))?;
        }
        next.run(call).await
    }
}

/// Polls `call` until `reached` holds, failing if the call completes first.
pub(crate) async fn drive_until<T: Debug, F: Future<Output = Result<T, CallError>> + ?Sized>(
    mut call: Pin<&mut F>,
    point: &str,
    reached: impl Fn() -> bool,
) -> Result<(), FixtureError> {
    poll_fn(|context| match call.as_mut().poll(context) {
        Poll::Ready(result) => Poll::Ready(Err(FixtureError::new(format!(
            "call completed before {point}: {result:?}"
        )))),
        Poll::Pending if reached() => Poll::Ready(Ok(())),
        Poll::Pending => Poll::Pending,
    })
    .await
}

/// Drops a call while its guest is in the middle of writing a stream that the host keeps.
///
/// The reader is a host provider because a stream cannot pass from one component to another:
/// only plain values cross between components. The host has read the first chunk and the guest
/// waits for consent before writing the rest.
/// Once the call is dropped, the host's reader must see the stream aborted rather than ended,
/// so it cannot take the truncated audit for a complete one, and the trailer that middleware
/// appends at a clean end must not be written. Middleware must see the stream's channel close
/// before the call ends cancelled.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, the stream ends cleanly or yields more data, the
/// trailer is written, or the call ends before its stream closes or any way but cancelled.
pub async fn run_dropped_stream_transfer(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let trailer = AuditTrailer::default();
    let gate = ConsentGate::new(STREAM_HOST, "checkpoint");
    let host = RetainHost::default();
    let trace = Trace::default();
    let outcomes = Outcomes::default();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .middleware(outcomes.clone())
        .middleware(trailer.clone())
        .middleware(gate.clone())
        .build()
        .map_err(FixtureError::source)?;
    let streams = app
        .load(
            "streams",
            Component::from_bytes(stream_component()).map_err(FixtureError::source)?,
        )
        .link(host.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    gate.park_next().map_err(FixtureError::source)?;
    {
        let call = streams.call(STREAM_PROBE, "leave-open", Vec::new());
        let mut call = std::pin::pin!(call);
        drive_until(call.as_mut(), "the guest's checkpoint", || {
            gate.is_parked() && !host.first().is_empty()
        })
        .await?;
    }
    gate.release();

    let mut audit = host
        .take_input()
        .ok_or_else(|| FixtureError::new("the host did not keep the audit stream"))?;
    match audit.read().await {
        Err(error) if error.to_string() == "stream was aborted when its invocation ended" => {}
        other => {
            return Err(FixtureError::new(format!(
                "the kept audit stream read {other:?} after its call was dropped"
            )));
        }
    }
    if trailer.flushed() {
        return Err(FixtureError::new(
            "the trailer was appended to a truncated audit",
        ));
    }
    expect_closed_before_end(&trace.entries(), "invocation end streams")?;
    if outcomes.recorded() == [InvocationOutcome::Cancelled] {
        Ok(())
    } else {
        Err(FixtureError::new(format!(
            "the dropped call ended {:?}",
            outcomes.recorded()
        )))
    }
}

/// Checks that `trace` closes every channel it opened before its `end` entry.
fn expect_closed_before_end(trace: &[String], end: &str) -> Result<(), FixtureError> {
    let position = |prefix: &str| {
        trace
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.starts_with(prefix))
            .map(|(index, _)| index)
            .collect::<Vec<_>>()
    };
    let (opened, closed, ended) = (
        position("channel open"),
        position("channel close"),
        position(end),
    );
    let ordered = !opened.is_empty()
        && opened.len() == closed.len()
        && ended.len() == 1
        && closed.iter().all(|close| *close < ended[0]);
    if ordered {
        Ok(())
    } else {
        Err(FixtureError::new(format!(
            "channels did not all close before the call ended: {trace:#?}"
        )))
    }
}

/// Drops a call while its guest holds a session and waits for consent.
///
/// The session the guest owned must be dropped once, at the provider that opened it.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails or the session is not dropped exactly once.
pub async fn run_dropped_session_holder(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let gate = ConsentGate::new(KEY_GATE, "wait");
    let trace = Trace::default();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .middleware(gate.clone())
        .build()
        .map_err(FixtureError::source)?;
    let keys = SessionKeys::new("key-1");
    let signer = load_session_signer(&app, "signer", &keys).await?;
    gate.park_next().map_err(FixtureError::source)?;
    {
        let call = signer.call(SESSION_CLIENT, "keep-across-gate", Vec::new());
        let mut call = std::pin::pin!(call);
        drive_until(call.as_mut(), "consent", || gate.is_parked()).await?;
    }
    gate.release();

    expect_sessions(&keys, [1, 0, 1])?;
    expect_resource_drops(&trace, 1)
}

fn opens_a_session(call: &Call) -> bool {
    call.interface() == SESSION_KEYS && call.function() == "[constructor]session"
}

/// Once armed, holds the next session the provider opens instead of passing it to the guest, as
/// middleware that inspects a result before a slow audit write would.
#[derive(Clone, Default)]
struct HoldOpenedSession {
    armed: Arc<AtomicBool>,
    holding: Arc<AtomicBool>,
}

impl Middleware for HoldOpenedSession {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let holds = opens_a_session(&call) && self.armed.swap(false, Ordering::Relaxed);
        let response = next.run(call).await?;
        if holds {
            self.holding.store(true, Ordering::Relaxed);
            std::future::pending::<()>().await;
        }
        Ok(response)
    }
}

/// Drops calls while a session is on its way between the guest and the provider: passed by the
/// guest to an import that waits for consent, and opened by the provider but held by middleware
/// before it reaches the guest.
///
/// Each session must be dropped once, at the provider that opened it.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails or a session is not dropped exactly once.
pub async fn run_dropped_sessions_in_flight(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let gate = ConsentGate::new(SESSION_KEYS, "close");
    let hold = HoldOpenedSession::default();
    let trace = Trace::default();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .middleware(gate.clone())
        .middleware(hold.clone())
        .build()
        .map_err(FixtureError::source)?;
    let keys = SessionKeys::new("key-1");
    let signer = load_session_signer(&app, "signer", &keys).await?;

    gate.park_next().map_err(FixtureError::source)?;
    {
        let call = signer.call(SESSION_CLIENT, "close-across-gate", Vec::new());
        let mut call = std::pin::pin!(call);
        drive_until(call.as_mut(), "consent to close", || gate.is_parked()).await?;
    }
    gate.release();
    expect_sessions(&keys, [1, 0, 1])?;
    expect_resource_drops(&trace, 1)?;

    hold.armed.store(true, Ordering::Relaxed);
    {
        let call = signer.call(SESSION_CLIENT, "keep-across-gate", Vec::new());
        let mut call = std::pin::pin!(call);
        drive_until(call.as_mut(), "the held session", || {
            hold.holding.load(Ordering::Relaxed)
        })
        .await?;
    }
    expect_sessions(&keys, [2, 0, 2])?;
    expect_resource_drops(&trace, 2)
}

/// Refuses every session the provider opens, after the provider opened it.
struct RefuseOpenedSession;

impl Middleware for RefuseOpenedSession {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let refuses = opens_a_session(&call);
        let response = next.run(call).await?;
        if refuses {
            return Err(CallError::refused("sessions are not allowed here"));
        }
        Ok(response)
    }
}

/// Refuses a session in middleware after the provider opened it.
///
/// The session never reaches the guest, so it must be dropped once, at the provider that opened
/// it.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, the call is not refused, or the session is not dropped
/// exactly once.
pub async fn run_session_refused_after_opening(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let trace = Trace::default();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .middleware(RefuseOpenedSession)
        .build()
        .map_err(FixtureError::source)?;
    let keys = SessionKeys::new("key-1");
    let signer = load_session_signer(&app, "signer", &keys).await?;

    match signer
        .call(SESSION_CLIENT, "keep-across-gate", Vec::new())
        .await
    {
        Err(error) if error.kind() == CallErrorKind::Refused => {}
        other => {
            return Err(FixtureError::new(format!(
                "expected the session to be refused, got: {other:?}"
            )));
        }
    }
    expect_sessions(&keys, [1, 0, 1])?;
    expect_resource_drops(&trace, 1)
}

/// Journals each note read: when it starts, and whether it returned or was dropped first.
#[derive(Clone, Debug, Default)]
pub struct ReadJournal(Arc<Mutex<Vec<String>>>);

impl ReadJournal {
    fn push(&self, entry: String) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
    }

    /// Returns the journal, such as `read daily started` then `read daily returned`.
    #[must_use]
    pub fn entries(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// A note read in progress, journaled when it ends.
struct ReadInProgress {
    journal: ReadJournal,
    name: String,
    returned: bool,
}

impl Drop for ReadInProgress {
    fn drop(&mut self) {
        let ending = if self.returned { "returned" } else { "dropped" };
        self.journal.push(format!("read {} {ending}", self.name));
    }
}

impl Middleware for ReadJournal {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() != NOTES || call.function() != "read" {
            return next.run(call).await;
        }
        let name = match call.args().get("name")? {
            Val::String(name) => name.clone(),
            other => format!("{other:?}"),
        };
        self.push(format!("read {name} started"));
        let mut read = ReadInProgress {
            journal: self.clone(),
            name,
            returned: false,
        };
        let result = next.run(call).await;
        read.returned = true;
        result
    }
}

/// Has a guest give up on a note read that waits for consent, then read another note.
///
/// The guest cancels the waiting read itself. The engine must drop that import before the guest
/// carries on, so its middleware stops at once and the read never reaches the provider, even
/// once consent is granted.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, the call fails, the abandoned read is dropped late or
/// not at all, or it reaches the provider.
pub async fn run_guest_abandoned_import(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let journal = ReadJournal::default();
    let gate = ConsentGate::new(NOTES, "read");
    let host = FixtureHost::default();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(journal.clone())
        .middleware(gate.clone())
        .build()
        .map_err(FixtureError::source)?;
    let abandoner = app
        .load(
            "abandoner",
            Component::from_bytes(abandoner_component()).map_err(FixtureError::source)?,
        )
        .link(host.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    gate.park_next().map_err(FixtureError::source)?;

    let output = abandoner
        .call(
            ABANDONER,
            "read-or-give-up",
            vec![Val::from("daily"), Val::from("weekly")],
        )
        .await
        .map_err(FixtureError::source)?;
    gate.release();

    if output != [Val::from("gave up; Daily")] {
        return Err(FixtureError::new(format!("unexpected output: {output:?}")));
    }
    let expected = [
        "read daily started",
        "read daily dropped",
        "read weekly started",
        "read weekly returned",
    ];
    if journal.entries() != expected {
        return Err(FixtureError::new(format!(
            "reads journaled as {:?}, expected {expected:?}",
            journal.entries()
        )));
    }
    if host.reads() != 1 {
        return Err(FixtureError::new(format!(
            "the provider served {} reads, including the abandoned one",
            host.reads()
        )));
    }
    Ok(())
}
