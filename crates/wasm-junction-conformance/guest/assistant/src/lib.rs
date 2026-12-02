//! An assistant that summarises its inbox without its user interface, and whose other tasks use
//! it.

mod bindings {
    wit_bindgen::generate!({
        path: "../../assistant-wit",
        world: "example:assistant/assistant@0.1.0",
        generate_all,
    });
}

use bindings::example::assistant::ui::{self, Panel};

struct Component;

impl bindings::exports::example::assistant::tasks::Guest for Component {
    fn summarise_inbox(subjects: Vec<String>) -> String {
        format!("{} new: {}", subjects.len(), subjects.join("; "))
    }

    fn announce(text: String) {
        ui::notify(&text);
    }

    fn open_inbox() -> Panel {
        Panel::new("Inbox")
    }

    fn count_panels() -> u32 {
        Panel::open_count()
    }

    fn refresh(inbox: &Panel, text: String) {
        inbox.show(&text);
    }
}

bindings::export!(Component with_types_in bindings);
