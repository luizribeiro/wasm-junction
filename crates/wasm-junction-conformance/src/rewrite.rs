use std::sync::{Arc, Mutex, PoisonError};

use wasm_junction::__engine::Engine;
use wasm_junction::{
    App, Call, CallError, CallErrorKind, Component, Middleware, Next, Response, Signature, Val,
    ValType,
};

use crate::host::note;
use crate::{FixtureError, FixtureHost, NOTES, SUMMARIZER, component, notes, summarizer, types};

const REWRITTEN_TITLE: &str = "Weekly";

/// Renames every note the host returns, as an inner middleware.
struct RetitleNotes;

impl Middleware for RetitleNotes {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let mut response = next.run(call).await?;
        if let Some(Ok(mut note)) = response.view::<notes::call::Read>()? {
            REWRITTEN_TITLE.clone_into(&mut note.title);
            response.set_view::<notes::call::Read>(Ok(note))?;
        }
        Ok(response)
    }
}

/// Records the titles of the notes read, as seen from outside [`RetitleNotes`].
#[derive(Clone, Default)]
struct ReadTitles(Arc<Mutex<Vec<String>>>);

impl ReadTitles {
    fn titles(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Middleware for ReadTitles {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let response = next.run(call).await?;
        if let Some(Ok(note)) = response.view::<notes::call::Read>()? {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(note.title);
        }
        Ok(response)
    }
}

/// Checks that a result rewritten by an inner middleware reaches the outer middleware, the guest
/// that made the call, and the host that called the guest.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails or any of them sees the original result.
pub async fn run_rewritten_result(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let titles = ReadTitles::default();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(titles.clone())
        .middleware(RetitleNotes)
        .build()
        .map_err(FixtureError::source)?;
    let summarizer = app
        .load(
            "summarizer",
            Component::from_bytes(component()).map_err(FixtureError::source)?,
        )
        .link(FixtureHost::default().provided())
        .await
        .map_err(FixtureError::source)?
        .get::<summarizer::Summarizer>()
        .map_err(FixtureError::source)?;

    let result = summarizer
        .summarize("daily")
        .await
        .map_err(FixtureError::source)?;

    let expected = types::Summary {
        text: format!("{REWRITTEN_TITLE}: 2 tags"),
        source: types::Note {
            title: REWRITTEN_TITLE.to_owned(),
            ..note()
        },
    };
    if result != Ok(expected) {
        return Err(FixtureError::new(format!(
            "the guest did not see the rewritten note: {result:?}"
        )));
    }
    if titles.titles() != [REWRITTEN_TITLE] {
        return Err(FixtureError::new(format!(
            "the outer middleware saw {:?}",
            titles.titles()
        )));
    }
    Ok(())
}

/// Reroutes the guest's note reads to a word count and answers it, as a caching middleware
/// that mixed up two functions would.
struct AnswerWordCount;

impl Middleware for AnswerWordCount {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() != NOTES || call.function() != "read" {
            return next.run(call).await;
        }
        call.reroute(Arc::new(Signature::new(
            NOTES,
            "word-count",
            true,
            [(Arc::from("name"), ValType::String)],
            Some(ValType::U32),
        )))?;
        Ok(call.respond_with(Some(Val::U32(42)))?)
    }
}

/// Answers the guest's note read with the result of a rerouted function whose result type
/// differs from the one the guest called.
///
/// The answer passes the result check, which follows the rerouted function, so the engine is
/// left to deliver a `u32` where the guest expects a note. The guest's caller must see a trap
/// whose message names both the `result` the guest expected and the `u32` it was given, which is
/// returned for engine-specific checks.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, the call does not trap, or the trap does not say
/// which types disagreed.
pub async fn run_rerouted_result_type(
    engine: impl Engine + 'static,
) -> Result<CallError, FixtureError> {
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(AnswerWordCount)
        .build()
        .map_err(FixtureError::source)?;
    let summarizer = app
        .load(
            "summarizer",
            Component::from_bytes(component()).map_err(FixtureError::source)?,
        )
        .link(FixtureHost::default().provided())
        .await
        .map_err(FixtureError::source)?;
    let error = match summarizer
        .call(SUMMARIZER, "summarize", vec![Val::from("daily")])
        .await
    {
        Err(error) if error.kind() == CallErrorKind::Trap => error,
        other => {
            return Err(FixtureError::new(format!(
                "expected a trap, got: {other:?}"
            )));
        }
    };
    let message = error.message().to_lowercase();
    if message.contains("result") && message.contains("u32") {
        Ok(error)
    } else {
        Err(FixtureError::new(format!(
            "the trap does not say which types disagreed: {error}"
        )))
    }
}
