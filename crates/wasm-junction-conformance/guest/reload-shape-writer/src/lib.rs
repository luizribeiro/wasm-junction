//! Writer fixture with an incompatible imported function shape.

mod bindings {
    wit_bindgen::generate!({
        path: "../../reload-shape-wit",
        world: "writer-component",
        generate_all
    });
}

use bindings::example::reload::greeter;

struct Component;

impl bindings::exports::example::reload::writer::Guest for Component {
    fn write(name: String) -> u32 {
        greeter::greet(&name)
    }
}

bindings::export!(Component with_types_in bindings);
