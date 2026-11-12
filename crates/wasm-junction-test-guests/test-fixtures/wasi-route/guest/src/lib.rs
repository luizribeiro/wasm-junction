//! Agent that routes two calls to a WASI-backed analyzer.

mod bindings {
    wit_bindgen::generate!({ path: "../wit", world: "fixture", generate_all });
}

use bindings::test::wasi::environment;
use bindings::test::wasi_route::gate;

struct Component;

impl bindings::exports::test::wasi_route::agent::Guest for Component {
    async fn analyze(name: String) -> String {
        let first = environment::read(&name).unwrap_or_default();
        gate::wait().await;
        let second = environment::read(&name).unwrap_or_default();
        format!("{first},{second}")
    }
}

bindings::export!(Component with_types_in bindings);
