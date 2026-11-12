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

    async fn analyze_note() -> String {
        let first = environment::read_file("/notes/note.txt")
            .unwrap_or_else(|error| error);
        gate::wait().await;
        let second = environment::read_file("/notes/note.txt")
            .unwrap_or_else(|error| error);
        format!("{first},{second}")
    }
}

bindings::export!(Component with_types_in bindings);
