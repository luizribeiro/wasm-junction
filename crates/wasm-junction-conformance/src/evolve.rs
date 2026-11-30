use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use wasm_junction::__engine::Engine;
use wasm_junction::__private::{Provider, provided};
use wasm_junction::{
    App, BoxFuture, Call, CallContext, CallError, CallErrorKind, Component, LifecycleError, Loaded,
    LookupError, Provided, Resource, Response, Val,
};

use crate::{
    FixtureError, evolve_counter_component, evolve_reader_component, evolve_summariser_component,
};

mod older {
    wasm_junction::bindgen!({ path: "evolve-wit" });
}

mod newer {
    wasm_junction::bindgen!({ path: "evolve-v2-wit" });
}

/// A notes host that serves either release of `example:evolve/notes` and records each call.
#[derive(Clone, Debug, Default)]
struct NoteShelf(Arc<Mutex<Vec<String>>>);

#[derive(Debug)]
struct ShelvedNote {
    name: String,
}

impl NoteShelf {
    fn older(self) -> Provided {
        older::notes::provider(self)
    }

    fn newer(self) -> Provided {
        newer::notes::provider(self)
    }

    fn calls(&self) -> Vec<String> {
        self.lock().clone()
    }

    fn record(&self, call: String) {
        self.lock().push(call);
    }

    fn lock(&self) -> MutexGuard<'_, Vec<String>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn open(&self, name: String) -> ShelvedNote {
        self.record(format!("open {name}"));
        ShelvedNote { name }
    }

    fn read(&self, name: &str) -> String {
        self.record(format!("read {name}"));
        "eggs, milk".to_owned()
    }

    fn title(&self, note: &ShelvedNote) -> String {
        self.record(format!("title {}", note.name));
        note.name.to_uppercase()
    }

    fn archive(&self, note: &ShelvedNote) -> String {
        self.record(format!("archive {}", note.name));
        format!("archived {}", note.name)
    }

    fn drop_note(&self, note: &ShelvedNote) {
        self.record(format!("drop {}", note.name));
    }
}

impl older::notes::Host for NoteShelf {
    type Note = ShelvedNote;

    fn open(&self, _cx: &CallContext, name: String) -> Result<ShelvedNote, CallError> {
        Ok(NoteShelf::open(self, name))
    }

    fn read(&self, _cx: &CallContext, name: String) -> Result<String, CallError> {
        Ok(NoteShelf::read(self, &name))
    }

    fn archive(&self, _cx: &CallContext, note: ShelvedNote) -> Result<String, CallError> {
        Ok(NoteShelf::archive(self, &note))
    }

    fn note_title(&self, _cx: &CallContext, note: &ShelvedNote) -> Result<String, CallError> {
        Ok(self.title(note))
    }

    fn drop_note(&self, _cx: &CallContext, note: ShelvedNote) -> Result<(), CallError> {
        NoteShelf::drop_note(self, &note);
        Ok(())
    }
}

impl newer::notes::Host for NoteShelf {
    type Note = ShelvedNote;

    fn open(&self, _cx: &CallContext, name: String) -> Result<ShelvedNote, CallError> {
        Ok(NoteShelf::open(self, name))
    }

    fn read(&self, _cx: &CallContext, name: String) -> Result<String, CallError> {
        Ok(NoteShelf::read(self, &name))
    }

    fn archive(&self, _cx: &CallContext, note: ShelvedNote) -> Result<String, CallError> {
        Ok(NoteShelf::archive(self, &note))
    }

    fn count(&self, _cx: &CallContext) -> Result<u32, CallError> {
        self.record("count".to_owned());
        Ok(3)
    }

    fn note_title(&self, _cx: &CallContext, note: &ShelvedNote) -> Result<String, CallError> {
        Ok(self.title(note))
    }

    fn note_body(&self, _cx: &CallContext, note: &ShelvedNote) -> Result<String, CallError> {
        self.record(format!("body {}", note.name));
        Ok("eggs, milk".to_owned())
    }

    fn drop_note(&self, _cx: &CallContext, note: ShelvedNote) -> Result<(), CallError> {
        NoteShelf::drop_note(self, &note);
        Ok(())
    }
}

fn app(engine: impl Engine + 'static) -> Result<App, FixtureError> {
    App::builder()
        .__custom_engine(engine)
        .build()
        .map_err(FixtureError::source)
}

async fn load(
    app: &App,
    name: &str,
    component: &[u8],
    notes: Provided,
) -> Result<Result<Loaded, LifecycleError>, FixtureError> {
    let component = Component::from_bytes(component).map_err(FixtureError::source)?;
    Ok(app.load(name, component).link(notes).await)
}

fn expect_output(output: Result<String, CallError>, expected: &str) -> Result<(), FixtureError> {
    let output = output.map_err(FixtureError::source)?;
    if output == expected {
        Ok(())
    } else {
        Err(FixtureError::new(format!("unexpected output: {output}")))
    }
}

fn expect_calls(shelf: &NoteShelf, expected: &[&str]) -> Result<(), FixtureError> {
    let calls = shelf.calls();
    if calls == expected {
        Ok(())
    } else {
        Err(FixtureError::new(format!(
            "unexpected notes calls: {calls:?}"
        )))
    }
}

/// Links a guest built against `example:evolve/notes@0.5.0` to a provider of `@0.5.1`, which adds
/// a `count` function.
///
/// # Errors
///
/// Returns [`FixtureError`] if the older guest cannot call the function it imports, or if its
/// calls reach `count`, which only a guest built against `@0.5.1` reaches.
pub async fn run_older_guest_on_newer_provider(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let app = app(engine)?;
    let shelf = NoteShelf::default();
    let summariser = load(
        &app,
        "summariser",
        evolve_summariser_component(),
        shelf.clone().newer(),
    )
    .await?
    .map_err(FixtureError::source)?;
    let plugin = summariser
        .get::<older::plugin::Plugin>()
        .map_err(FixtureError::source)?;
    expect_output(plugin.summarize("groceries").await, "summary of eggs, milk")?;
    expect_calls(&shelf, &["read groceries"])?;

    let counter = load(
        &app,
        "counter",
        evolve_counter_component(),
        shelf.clone().newer(),
    )
    .await?
    .map_err(FixtureError::source)?;
    let plugin = counter
        .get::<newer::plugin::Plugin>()
        .map_err(FixtureError::source)?;
    expect_output(
        plugin.summarize("groceries").await,
        "summary of eggs, milk (1 of 3)",
    )?;
    expect_calls(&shelf, &["read groceries", "read groceries", "count"])
}

/// Loads guests that call a function and a resource method added in `example:evolve/notes@0.5.1`
/// against a provider of `@0.5.0`.
///
/// # Errors
///
/// Returns [`FixtureError`] if a load succeeds, or fails without naming what the provider lacks.
pub async fn run_newer_guest_on_older_provider(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let app = app(engine)?;
    for (component, missing) in [
        (evolve_counter_component(), "count"),
        (evolve_reader_component(), "[method]note.body"),
    ] {
        let error = load(&app, "summariser", component, NoteShelf::default().older())
            .await?
            .err();
        if !matches!(
            &error,
            Some(LifecycleError::SignatureMismatch { interface, function, .. })
                if interface == newer::notes::INTERFACE && function == missing
        ) {
            return Err(FixtureError::new(format!(
                "load without `{missing}` returned {error:?}"
            )));
        }
        let message = error.map(|error| error.to_string()).unwrap_or_default();
        if !message.contains(missing) {
            return Err(FixtureError::new(format!(
                "refusal does not name `{missing}`: {message}"
            )));
        }
    }
    Ok(())
}

/// Hands notes from a provider of `example:evolve/notes@0.5.1` to a guest built against `@0.5.0`,
/// which reads one through a method and drops it, then gives another back to the provider.
///
/// # Errors
///
/// Returns [`FixtureError`] if a call fails, or a note does not reach the provider exactly once.
pub async fn run_older_guest_with_newer_resources(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let app = app(engine)?;
    let shelf = NoteShelf::default();
    let summariser = load(
        &app,
        "summariser",
        evolve_summariser_component(),
        shelf.clone().newer(),
    )
    .await?
    .map_err(FixtureError::source)?;
    let plugin = summariser
        .get::<older::plugin::Plugin>()
        .map_err(FixtureError::source)?;
    expect_output(plugin.headline("groceries").await, "GROCERIES")?;
    expect_calls(
        &shelf,
        &["open groceries", "title groceries", "drop groceries"],
    )?;
    expect_output(plugin.archive("chores").await, "archived chores")?;
    expect_calls(
        &shelf,
        &[
            "open groceries",
            "title groceries",
            "drop groceries",
            "open chores",
            "archive chores",
        ],
    )
}

/// A raw notes provider whose notes belong to `example:evolve/notes@0.6.0`, an incompatible
/// release.
struct MisversionedShelf;

impl Provider for MisversionedShelf {
    fn call<'a>(
        &'a self,
        _cx: &'a CallContext,
        call: Call,
    ) -> BoxFuture<'a, Result<Response, CallError>> {
        let note = Resource::__owned("example:evolve/notes@0.6.0", "note", 0);
        let response = if call.function() == "open" {
            call.respond_with(Some(Val::Resource(note)))
                .map_err(CallError::from)
        } else {
            Err(CallError::trap(format!(
                "the guest used an incompatible note: `{}`",
                call.function()
            )))
        };
        Box::pin(std::future::ready(response))
    }
}

/// Offers a guest built against `example:evolve/notes@0.5.0` notes from the incompatible `@0.6.0`.
///
/// # Errors
///
/// Returns [`FixtureError`] if a provider of `@0.6.0` links, or the guest receives its note.
pub async fn run_incompatible_resource_versions(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let app = app(engine)?;
    let linked = load(
        &app,
        "linked",
        evolve_summariser_component(),
        provided("example:evolve/notes@0.6.0", MisversionedShelf),
    )
    .await?;
    if !matches!(&linked, Err(LifecycleError::MissingImports(missing)) if missing == &[older::notes::INTERFACE])
    {
        return Err(FixtureError::new(format!(
            "an incompatible provider linked: {:?}",
            linked.err()
        )));
    }
    let summariser = load(
        &app,
        "summariser",
        evolve_summariser_component(),
        provided(newer::notes::INTERFACE, MisversionedShelf),
    )
    .await?
    .map_err(FixtureError::source)?;
    let headline = summariser
        .get::<older::plugin::Plugin>()
        .map_err(FixtureError::source)?
        .headline("groceries")
        .await;
    match headline {
        Err(error) if error.message().contains("example:evolve/notes@0.6.0") => Ok(()),
        other => Err(FixtureError::new(format!(
            "an incompatible note reached the guest: {other:?}"
        ))),
    }
}

/// Looks up typed handles across releases of `example:evolve/plugin`: a host built against
/// `@0.5.1` asks a guest that exports `@0.5.0` for its plugin, and a host built against `@0.5.0`
/// asks a guest that exports `@0.5.1`.
///
/// # Errors
///
/// Returns [`FixtureError`] if a newer handle is handed out, by `get` or `all`, for a guest
/// without `outline`, untyped calls change, or the older handle cannot reach a newer guest.
pub async fn run_typed_handles_across_releases(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let app = app(engine)?;
    let summariser = load(
        &app,
        "summariser",
        evolve_summariser_component(),
        NoteShelf::default().newer(),
    )
    .await?
    .map_err(FixtureError::source)?;
    let refused = summariser.get::<newer::plugin::Plugin>();
    let expected = LookupError::MissingFunction {
        component: "summariser".to_owned(),
        interface: newer::plugin::INTERFACE.to_owned(),
        function: "outline".to_owned(),
    };
    if refused.as_ref().err() != Some(&expected) {
        return Err(FixtureError::new(format!(
            "a newer handle reached an older guest: {:?}",
            refused.err()
        )));
    }
    let summary = summariser
        .call(
            newer::plugin::INTERFACE,
            "summarize",
            vec![Val::from("groceries")],
        )
        .await
        .map_err(FixtureError::source)?;
    if summary != [Val::from("summary of eggs, milk")] {
        return Err(FixtureError::new(format!(
            "unexpected summary: {summary:?}"
        )));
    }
    let outline = summariser
        .call(
            newer::plugin::INTERFACE,
            "outline",
            vec![Val::from("groceries")],
        )
        .await;
    if !outline.is_err_and(|error| error.kind() == CallErrorKind::Refused) {
        return Err(FixtureError::new(
            "an untyped call reached a missing export",
        ));
    }

    let counter = load(
        &app,
        "counter",
        evolve_counter_component(),
        NoteShelf::default().newer(),
    )
    .await?
    .map_err(FixtureError::source)?;
    let plugin = counter
        .get::<older::plugin::Plugin>()
        .map_err(FixtureError::source)?;
    expect_output(
        plugin.summarize("groceries").await,
        "summary of eggs, milk (1 of 3)",
    )?;
    let served = app
        .all::<newer::plugin::Plugin>()
        .into_iter()
        .map(|(loaded, _)| loaded.name().to_owned())
        .collect::<Vec<_>>();
    if served == ["counter"] {
        Ok(())
    } else {
        Err(FixtureError::new(format!(
            "newer handles reached the wrong guests: {served:?}"
        )))
    }
}
