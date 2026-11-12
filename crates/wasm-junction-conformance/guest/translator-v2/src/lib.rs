//! Replacement translator used by lifecycle stress tests.

mod bindings {
    wit_bindgen::generate!({
        path: "../../wit",
        world: "example:notes/translator-component@0.1.0",
        generate_all,
    });
}

use bindings::example::notes::decoration;

struct Component;

impl bindings::exports::example::notes::translator::Guest for Component {
    fn translate(text: String) -> String {
        format!("v2:{}", decoration::decorate(&text))
    }

    fn translate_twice(text: String) -> String {
        let first = decoration::decorate(&text);
        let second = decoration::decorate(&text);
        format!("v2:{first},v2:{second}")
    }

    async fn translate_async(text: String) -> String {
        format!("v2:{}", decoration::decorate_async(text).await)
    }
}

bindings::export!(Component with_types_in bindings);
