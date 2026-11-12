//! Cleanup behavior for guest-owned host resources in browsers.

#![cfg(target_family = "wasm")]

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};
use wasm_junction::__private::Handle;
use wasm_junction::{
    App, CallContext, CallError, CallErrorKind, Component, InterfaceHandle, Loaded, TrapCode, Val,
};
use wasm_junction_conformance::{RESOURCE_CLIENT, resource_component};
use wasm_junction_jco::JcoEngine;

wasm_junction::bindgen!({
    path: "../wasm-junction-conformance/resource-wit",
    interfaces: ["example:resources/host@1.0.0"]
});

wasm_bindgen_test_configure!(run_in_dedicated_worker);

#[derive(Clone, Copy)]
struct DropMarker(u32);

struct Client(Handle);

impl InterfaceHandle for Client {
    const INTERFACE: &'static str = RESOURCE_CLIENT;

    fn from_loaded(handle: Handle) -> Self {
        Self(handle)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct DropAttempt {
    resource: u32,
    caller: String,
    marker: Option<u32>,
}

#[derive(Clone, Default)]
struct FailingDropHost(Rc<FailingDropState>);

#[derive(Default)]
struct FailingDropState {
    sessions: RefCell<HashMap<u32, String>>,
    next_id: Cell<u32>,
    attempts: RefCell<Vec<DropAttempt>>,
}

struct Session(u32);

impl FailingDropHost {
    async fn app(&self) -> (App, Loaded) {
        let app = App::builder().engine(JcoEngine::new()).build().unwrap();
        let component = app
            .load(
                "resource-client",
                Component::from_bytes(resource_component()).unwrap(),
            )
            .link(host::provider(self.clone()))
            .await
            .unwrap();
        (app, component)
    }

    fn remove_failed_resource(&self) {
        self.0.sessions.borrow_mut().remove(&0).unwrap();
    }

    fn active_resources(&self) -> usize {
        self.0.sessions.borrow().len()
    }
}

impl host::Host for FailingDropHost {
    type File = ();
    type Session = Session;

    fn open_file(&self, _cx: &CallContext, _name: String) -> Result<(), CallError> {
        Ok(())
    }

    fn session_new(&self, _cx: &CallContext, user: String) -> Result<Session, CallError> {
        let id = self.0.next_id.get();
        self.0.next_id.set(id + 1);
        self.0.sessions.borrow_mut().insert(id, user);
        Ok(Session(id))
    }

    fn session_profile(&self, _cx: &CallContext, session: &Session) -> Result<String, CallError> {
        let user = self.0.sessions.borrow()[&session.0].clone();
        if user == "refuse" {
            return Err(CallError::refused("profile refused"));
        }
        Ok(format!("profile:{user}"))
    }

    fn session_hold(
        &self,
        _cx: &CallContext,
        _session: &Session,
    ) -> impl Future<Output = Result<(), CallError>> {
        std::future::ready(Ok(()))
    }

    fn drop_session(&self, cx: &CallContext, session: Session) -> Result<(), CallError> {
        self.0.attempts.borrow_mut().push(DropAttempt {
            resource: session.0,
            caller: cx.caller().to_string(),
            marker: cx.extensions().get::<DropMarker>().map(|marker| marker.0),
        });
        if session.0 == 0 {
            Err(CallError::trap("drop refused for session#0"))
        } else {
            self.0.sessions.borrow_mut().remove(&session.0);
            Ok(())
        }
    }
}

#[wasm_bindgen_test]
async fn successful_calls_report_cleanup_failures_after_attempting_every_drop() {
    let provider = FailingDropHost::default();
    let (_, component) = provider.app().await;
    let handle = component.get::<Client>().unwrap().0.with(DropMarker(42));
    let error = handle
        .call(RESOURCE_CLIENT, "retain", Vec::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Trap);
    assert!(error.to_string().contains("drop refused for session#0"));
    assert_eq!(
        *provider.0.attempts.borrow(),
        [
            DropAttempt {
                resource: 0,
                caller: "resource-client".to_owned(),
                marker: Some(42),
            },
            DropAttempt {
                resource: 1,
                caller: "resource-client".to_owned(),
                marker: Some(42),
            }
        ]
    );
    assert_eq!(provider.active_resources(), 1);
    provider.remove_failed_resource();
}

#[wasm_bindgen_test]
async fn refusals_keep_their_kind_when_cleanup_fails() {
    let provider = FailingDropHost::default();
    let (_, component) = provider.app().await;
    let error = component
        .call(RESOURCE_CLIENT, "drop-after-refusal", Vec::new())
        .await
        .unwrap_err();

    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.to_string(), "profile refused");
    assert_eq!(error.trap_code(), None);
    assert_eq!(error.backtrace(), None);
    assert_eq!(
        error.cleanup_error().unwrap().to_string(),
        "invocation cleanup failed: resource cleanup failed: drop refused for session#0"
    );
    assert_eq!(
        *provider.0.attempts.borrow(),
        [DropAttempt {
            resource: 0,
            caller: "resource-client".to_owned(),
            marker: None,
        }]
    );
    assert_eq!(provider.active_resources(), 1);
    provider.remove_failed_resource();
}

#[wasm_bindgen_test]
async fn traps_include_cleanup_failures_after_attempting_every_drop() {
    let provider = FailingDropHost::default();
    let (_, component) = provider.app().await;
    let error = component
        .call(RESOURCE_CLIENT, "run", vec![Val::Bool(true)])
        .await
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Trap);
    assert_eq!(
        error.to_string(),
        "wasm trap: unreachable instruction executed"
    );
    assert_eq!(error.trap_code(), Some(TrapCode::Unreachable));
    assert_eq!(
        error.cleanup_error().unwrap().to_string(),
        "invocation cleanup failed: resource cleanup failed: drop refused for session#0"
    );
    assert_eq!(
        *provider.0.attempts.borrow(),
        [
            DropAttempt {
                resource: 0,
                caller: "resource-client".to_owned(),
                marker: None,
            },
            DropAttempt {
                resource: 1,
                caller: "resource-client".to_owned(),
                marker: None,
            }
        ]
    );
    assert_eq!(provider.active_resources(), 1);
    provider.remove_failed_resource();
}
