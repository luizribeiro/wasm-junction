//! A hook that rules on the tool calls its host paused.

mod bindings {
    wit_bindgen::generate!({
        path: "../../hooks-wit",
        world: "example:hooks/hook@0.1.0",
        generate_all,
    });
}

use bindings::example::hooks::tools::{PausedCall, resume};

struct Component;

impl bindings::exports::example::hooks::hooks::Guest for Component {
    fn review(call: &PausedCall) -> String {
        format!("allow {}", call.tool())
    }

    fn review_owned(call: PausedCall) -> String {
        format!("allow {}", call.tool())
    }

    fn pass_through(call: PausedCall) -> PausedCall {
        call
    }

    fn resume_now(call: PausedCall) -> String {
        resume(call)
    }

    fn discard(call: PausedCall) {
        drop(call);
    }

    fn abandon(call: PausedCall) {
        core::mem::forget(call);
    }

    fn pause(tool: String) -> PausedCall {
        PausedCall::new(&tool)
    }
}

bindings::export!(Component with_types_in bindings);
