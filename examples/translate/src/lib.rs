//! Routes one component's import between two translator components.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod bindings;
mod trace;

use std::error::Error;
use std::sync::Arc;

use bindings::{translator, writer};
use trace::Trace;
use wasm_junction::{App, Component, LifecycleError};

const DEEPL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/deepl.wasm"));
const GOOGLE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/google.wasm"));
const WRITER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/writer.wasm"));

type Output = Arc<dyn Fn(String) + Send + Sync>;

/// Loads, links, and calls the translation components while writing their transcript.
///
/// # Errors
///
/// Returns an error when the application cannot be built, loaded, linked, or called.
pub async fn run(write: impl Fn(String) + Send + Sync + 'static) -> Result<(), Box<dyn Error>> {
    let output: Output = Arc::new(write);
    let app = App::builder()
        .middleware(Trace::new(output.clone()))
        .build()?;

    app.load("deepl", component(DEEPL)?).await?;
    app.load("writer", component(WRITER)?).await?;
    let writer = app.get::<writer::Writer>("writer")?;
    draft(&writer, "deepl", &output).await?;

    let google = component(GOOGLE)?;
    match app.load("google", google.clone()).await {
        Err(error @ LifecycleError::WouldMakeAmbiguous { .. }) => {
            output(format!("google refused: {error}"));
        }
        Err(error) => return Err(error.into()),
        Ok(()) => return Err("google unexpectedly loaded".into()),
    }

    app.link("writer", translator::INTERFACE, "deepl")?;
    app.load("google", google).await?;
    draft(&writer, "linked to deepl", &output).await?;

    app.link("writer", translator::INTERFACE, "google")?;
    draft(&writer, "linked to google", &output).await?;

    if let Some(issue) = app.check().first() {
        return Err(issue.to_string().into());
    }
    output("check: clean".to_owned());
    Ok(())
}

fn component(bytes: &'static [u8]) -> Result<Component, Box<dyn Error>> {
    Ok(Component::from_bytes(bytes)?)
}

async fn draft(
    writer: &writer::Writer,
    stage: &str,
    output: &Output,
) -> Result<(), Box<dyn Error>> {
    let result = writer.write("hello", "pt").await?;
    match result {
        Ok(text) => output(format!("{stage}: {text}")),
        Err(error) => output(format!("{stage}: error: {error}")),
    }
    Ok(())
}

#[cfg(all(test, target_family = "wasm"))]
mod browser_tests {
    use std::sync::{Arc, Mutex};

    use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};

    wasm_bindgen_test_configure!(run_in_dedicated_worker);

    #[wasm_bindgen_test]
    async fn browser_output_matches_native_output() {
        let actual = Arc::new(Mutex::new(String::new()));
        let captured = actual.clone();
        super::run(move |line| {
            let mut output = captured.lock().unwrap();
            output.push_str(&line);
            output.push('\n');
        })
        .await
        .unwrap();
        assert_eq!(
            *actual.lock().unwrap(),
            include_str!("../tests/expected-output.txt")
        );
    }
}
