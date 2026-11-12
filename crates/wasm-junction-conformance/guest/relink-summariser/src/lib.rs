//! Summariser that signs on both sides of a host-controlled gate.

mod bindings {
    wit_bindgen::generate!({
        path: "../../relink-wit",
        world: "summariser-component",
        generate_all,
    });
}

use bindings::example::keys::{gate, store};

struct Component;

impl bindings::exports::example::keys::summaries::Guest for Component {
    async fn summarize(value: String) -> String {
        let first = store::sign(&value);
        gate::wait().await;
        let second = store::sign(&value);
        format!("{first},{second}")
    }
}

bindings::export!(Component with_types_in bindings);
