//! Summariser that reads note bodies with a method added in a later release.

mod bindings {
    wit_bindgen::generate!({
        path: "../../evolve-v2-wit",
        world: "summariser",
        generate_all,
    });
}

use bindings::example::evolve::notes::{archive, open, read};

struct Component;

impl bindings::exports::example::evolve::plugin::Guest for Component {
    fn summarize(name: String) -> String {
        format!("summary of {}", read(&name))
    }

    fn headline(name: String) -> String {
        let note = open(&name);
        format!("{}: {}", note.title(), note.body())
    }

    fn archive(name: String) -> String {
        archive(open(&name))
    }

    fn outline(name: String) -> String {
        format!("outline of {}", read(&name))
    }
}

bindings::export!(Component with_types_in bindings);
