use wasm_junction::__engine::Engine;
use wasm_junction::{App, CallError, Loaded, Provided, Val, Vals};

use crate::runner::{expect_unavailable, expect_values, reload_component};
use crate::{
    ASSISTANT_TASKS, ASSISTANT_UI, EXPECTED_UNAVAILABLE_TRACE, FixtureError, Trace,
    assistant_component,
};

const INBOX_SUMMARY: &str = "2 new: Lunch on Friday?; Invoice 42";

/// Runs an assistant whose user interface is linked as unavailable, as a headless embedder would.
///
/// # Errors
///
/// Returns [`FixtureError`] if the assistant fails to load, its background task fails, its
/// announcement is not refused as unavailable, or the trace differs from
/// [`EXPECTED_UNAVAILABLE_TRACE`].
pub async fn run_unavailable_interface(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let (app, trace) = traced_app(engine)?;
    let headless = load_headless(&app).await?;
    expect_values(summarise_inbox(&headless).await, INBOX_SUMMARY)?;
    trace.clear();

    let announced = headless
        .call(
            ASSISTANT_TASKS,
            "announce",
            vec![Val::from("Inbox is up to date")],
        )
        .await;
    expect_unavailable(announced, &[ASSISTANT_UI, "`notify` was refused"])?;
    expect_values(summarise_inbox(&headless).await, INBOX_SUMMARY)?;
    if trace.entries() != EXPECTED_UNAVAILABLE_TRACE {
        return Err(FixtureError::new(format!(
            "unexpected unavailable interface trace: {:#?}",
            trace.entries()
        )));
    }
    Ok(())
}

fn traced_app(engine: impl Engine + 'static) -> Result<(App, Trace), FixtureError> {
    let trace = Trace::default();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .build()
        .map_err(FixtureError::source)?;
    Ok((app, trace))
}

async fn load_headless(app: &App) -> Result<Loaded, FixtureError> {
    app.load("headless", reload_component(assistant_component())?)
        .link(Provided::unavailable(ASSISTANT_UI))
        .await
        .map_err(FixtureError::source)
}

async fn summarise_inbox(assistant: &Loaded) -> Result<Vals, CallError> {
    let subjects = Val::List(vec![Val::from("Lunch on Friday?"), Val::from("Invoice 42")]);
    assistant
        .call(ASSISTANT_TASKS, "summarise-inbox", vec![subjects])
        .await
}
