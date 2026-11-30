//! Summariser that counts notes with a function added in a later release.

mod bindings {
    wit_bindgen::generate!({
        path: "../../evolve-v2-wit",
        world: "summariser",
        generate_all,
    });
}

use bindings::example::evolve::notes::{archive, count, open, read};

struct Component;

impl bindings::exports::example::evolve::plugin::Guest for Component {
    fn summarize(name: String) -> String {
        format!("summary of {} (1 of {})", read(&name), count())
    }

    fn headline(name: String) -> String {
        open(&name).title()
    }

    fn archive(name: String) -> String {
        archive(open(&name))
    }

    fn outline(name: String) -> String {
        format!("outline of {}", read(&name))
    }
}

bindings::export!(Component with_types_in bindings);
