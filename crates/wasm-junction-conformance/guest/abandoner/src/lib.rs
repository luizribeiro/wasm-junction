//! Component that gives up on a note read it started, to exercise cancellation by a guest.

mod bindings {
    wit_bindgen::generate!({
        path: "../../wit",
        world: "example:notes/abandoner-component@0.1.0",
        generate_all,
    });
}

use std::future::{Future, poll_fn};
use std::task::Poll;

use bindings::example::notes::{notes, types};

struct Component;

impl bindings::exports::example::notes::abandoner::Guest for Component {
    async fn read_or_give_up(first: String, fallback: String) -> String {
        let mut read = Box::pin(notes::read(first));
        if let Poll::Ready(note) = poll_fn(|context| Poll::Ready(read.as_mut().poll(context))).await
        {
            return title(note);
        }
        drop(read);
        format!("gave up; {}", title(notes::read(fallback).await))
    }
}

fn title(note: Result<types::Note, String>) -> String {
    note.map_or_else(|error| error, |note| note.title)
}

bindings::export!(Component with_types_in bindings);
