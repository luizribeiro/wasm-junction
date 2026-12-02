use wasm_junction::__engine::Engine;
use wasm_junction::{App, CallContext, CallError, Loaded, Provided, Val, Vals};

use crate::runner::{expect_unavailable, expect_values, reload_component};
use crate::{
    ASSISTANT_TASKS, ASSISTANT_UI, EXPECTED_UNAVAILABLE_RESOURCE_TRACE, EXPECTED_UNAVAILABLE_TRACE,
    FixtureError, Trace, assistant_component,
};

wasm_junction::bindgen!({
    path: "assistant-wit",
    interfaces: ["example:assistant/ui@0.1.0"],
});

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

/// Lends a panel from a desktop assistant to a headless one, whose user interface is unavailable.
///
/// # Errors
///
/// Returns [`FixtureError`] if the headless assistant's panel constructor, static or method is
/// not refused as unavailable, its background task fails after a refusal, or the refused calls'
/// trace differs from [`EXPECTED_UNAVAILABLE_RESOURCE_TRACE`].
pub async fn run_unavailable_resources(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let (app, trace) = traced_app(engine)?;
    let desktop = app
        .load("desktop", reload_component(assistant_component())?)
        .link(ui::provider(Desktop))
        .await
        .map_err(FixtureError::source)?;
    let headless = load_headless(&app).await?;
    let opened = desktop
        .call(ASSISTANT_TASKS, "open-inbox", Vec::new())
        .await
        .map_err(FixtureError::source)?;
    let [Val::Resource(inbox)] = opened.as_slice() else {
        return Err(FixtureError::new(format!(
            "the desktop opened no inbox: {opened:?}"
        )));
    };

    let mut refusals = Vec::new();
    for (function, args, refused) in [
        ("open-inbox", Vec::new(), "`[constructor]panel` was refused"),
        (
            "count-panels",
            Vec::new(),
            "`[static]panel.open-count` was refused",
        ),
        (
            "refresh",
            vec![Val::Resource(inbox.borrow()), Val::from("3 unread")],
            "not issued by the provider",
        ),
    ] {
        trace.clear();
        let result = headless.call(ASSISTANT_TASKS, function, args).await;
        expect_unavailable(result, &[ASSISTANT_UI, refused])?;
        refusals.extend(trace.entries());
        expect_values(summarise_inbox(&headless).await, INBOX_SUMMARY)?;
    }
    if refusals != EXPECTED_UNAVAILABLE_RESOURCE_TRACE {
        return Err(FixtureError::new(format!(
            "unexpected unavailable resource trace: {refusals:#?}"
        )));
    }
    Ok(())
}

/// A desktop user interface, whose panels have a title and show nothing.
struct Desktop;

impl ui::Host for Desktop {
    type Panel = String;

    fn panel_new(&self, _cx: &CallContext, title: String) -> Result<String, CallError> {
        Ok(title)
    }

    fn panel_show(
        &self,
        _cx: &CallContext,
        _panel: &String,
        _text: String,
    ) -> Result<(), CallError> {
        Ok(())
    }

    fn panel_open_count(&self, _cx: &CallContext) -> Result<u32, CallError> {
        Ok(1)
    }

    fn notify(&self, _cx: &CallContext, _text: String) -> Result<(), CallError> {
        Ok(())
    }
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
