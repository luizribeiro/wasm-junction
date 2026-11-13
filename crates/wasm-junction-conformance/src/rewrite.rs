use std::sync::{Arc, Mutex, PoisonError};

use wasm_junction::__engine::Engine;
use wasm_junction::{App, Call, CallError, Component, Middleware, Next, Response};

use crate::host::note;
use crate::{FixtureError, FixtureHost, component, notes, summarizer, types};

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
        .engine(engine)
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
