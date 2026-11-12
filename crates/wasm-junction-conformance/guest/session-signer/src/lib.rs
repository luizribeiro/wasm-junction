//! Signer that holds a host session across a host-controlled gate.

mod bindings {
    wit_bindgen::generate!({
        path: "../../relink-wit",
        world: "session-component",
        generate_all,
    });
}

use bindings::example::keys::gate;
use bindings::example::keys::sessions::{Session, close};

struct Component;

impl bindings::exports::example::keys::session_client::Guest for Component {
    async fn sign_across_gate(value: String) -> String {
        let session = Session::new();
        gate::wait().await;
        session.sign(&value)
    }

    async fn drop_across_gate() {
        let session = Session::new();
        gate::wait().await;
        drop(session);
    }

    async fn keep_across_gate() {
        let session = Session::new();
        gate::wait().await;
        std::mem::forget(session);
    }

    async fn reopen_across_gate(value: String) -> String {
        let _held = Session::new();
        gate::wait().await;
        Session::new().sign(&value)
    }

    async fn close_across_gate() -> String {
        let session = Session::new();
        gate::wait().await;
        close(session)
    }
}

bindings::export!(Component with_types_in bindings);
