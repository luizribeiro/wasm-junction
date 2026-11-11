//! A host that provides users to a greeting component.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod bindings;
mod trace;

use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;

use bindings::{greeter, users};
use trace::Trace;
use wasm_junction::{App, CallContext, CallError, Component};

const COMPONENT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/greeter.wasm"));

type Output = Arc<dyn Fn(String) + Send + Sync>;

struct Users(HashMap<u32, users::User>);

impl Users {
    fn new() -> Self {
        Self(HashMap::from([
            (1, user("Ada", "en")),
            (2, user("Luiz", "pt")),
            (3, user("Lucía", "es")),
        ]))
    }
}

impl users::Host for Users {
    fn lookup(&self, _cx: &CallContext, id: u32) -> Result<Option<users::User>, CallError> {
        Ok(self.0.get(&id).cloned())
    }
}

fn user(name: &str, language: &str) -> users::User {
    users::User {
        name: name.to_owned(),
        language: language.to_owned(),
    }
}

/// Builds the application, calls the greeter, and writes its complete transcript.
///
/// # Errors
///
/// Returns an error when the application cannot be built, loaded, or called.
pub async fn run(write: impl Fn(String) + Send + Sync + 'static) -> Result<(), Box<dyn Error>> {
    let output: Output = Arc::new(write);
    let app = App::builder()
        .middleware(Trace::new(output.clone()))
        .build()?;

    let loaded = app
        .load("greeter", Component::from_bytes(COMPONENT)?)
        .link(users::provider(Users::new()))
        .await?;
    let greeter = loaded.get::<greeter::Greeter>()?;
    for id in [1, 2, 99] {
        match greeter.greet(id).await? {
            Ok(message) => output(format!("result {id}: {message}")),
            Err(message) => output(format!("result {id}: error: {message}")),
        }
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
