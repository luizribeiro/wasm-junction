//! Summariser built against the first release of the notes interface.

mod bindings {
    wit_bindgen::generate!({
        path: "../../evolve-wit",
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
        open(&name).title()
    }

    fn archive(name: String) -> String {
        archive(open(&name))
    }
}

bindings::export!(Component with_types_in bindings);
