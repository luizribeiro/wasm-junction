//! Reload fixture generation with an incompatible function shape.

mod bindings {
    wit_bindgen::generate!({
        path: "../../reload-shape-wit",
        world: "greeter-component",
        generate_all
    });
}

struct Component;

impl bindings::exports::example::reload::greeter::Guest for Component {
    fn greet(name: String) -> u32 {
        name.len().try_into().unwrap_or(u32::MAX)
    }
}

bindings::export!(Component with_types_in bindings);
