//! Summariser whose key store takes a length limit.

mod bindings {
    wit_bindgen::generate!({
        path: "../../relink-v2-wit",
        world: "summariser-component",
        generate_all,
    });
}

use bindings::example::keys::store;

struct Component;

impl bindings::exports::example::keys::summaries::Guest for Component {
    async fn summarize(value: String) -> String {
        store::sign(&value, 8)
    }
}

bindings::export!(Component with_types_in bindings);
