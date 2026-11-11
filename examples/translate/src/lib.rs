//! Routes one component's import between two translator components.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod bindings;
mod trace;

use std::error::Error;
use std::sync::Arc;

use bindings::writer;
use trace::Trace;
use wasm_junction::{App, Component};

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

    let deepl = app.load("deepl", component(DEEPL)?).await?;
    let writer = app
        .load("writer", component(WRITER)?)
        .link_component(&deepl)
        .await?;
    let drafts = writer.get::<writer::Writer>()?;
    draft(&drafts, "linked to deepl", &output).await?;

    let google = app.load("google", component(GOOGLE)?).await?;
    writer.relink_component(&google)?;
    draft(&drafts, "linked to google", &output).await?;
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
