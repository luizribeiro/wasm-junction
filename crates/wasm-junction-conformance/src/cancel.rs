use std::sync::{Arc, Mutex, PoisonError};

use wasm_junction::__engine::Engine;
use wasm_junction::{
    App, Call, CallError, Component, Event, InvocationOutcome, Middleware, Next, Response, Val,
};

use crate::runner::expect_pending;
use crate::{ConsentGate, FixtureError, FixtureHost, NOTES, SUMMARIZER, component};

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
        .engine(engine)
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
