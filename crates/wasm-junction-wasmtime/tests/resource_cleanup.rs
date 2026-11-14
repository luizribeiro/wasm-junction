//! Cleanup behavior for guest-owned host resources.

use std::collections::HashMap;
use std::future::IntoFuture;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use wasm_junction::__private::Handle;
use wasm_junction::{
    App, CallContext, CallError, CallErrorKind, Component, InterfaceHandle, Loaded, TrapCode, Val,
};
use wasm_junction_conformance::{RESOURCE_CLIENT, resource_component};
use wasm_junction_wasmtime::WasmtimeEngine;

wasm_junction::bindgen!({
    path: "../wasm-junction-conformance/resource-wit",
    interfaces: ["example:resources/host@1.0.0"]
});

struct ThreadWake(std::thread::Thread);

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

impl Wake for ThreadWake {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on<F: IntoFuture>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future.into_future());
    let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::park(),
        }
    }
}

#[derive(Clone, Default)]
struct FailingDropHost(Arc<FailingDropState>);

#[derive(Default)]
struct FailingDropState {
    sessions: Mutex<HashMap<u32, String>>,
    next_id: AtomicU32,
    attempts: Mutex<Vec<DropAttempt>>,
    panics: std::sync::atomic::AtomicBool,
}

struct Session(u32);

impl FailingDropHost {
    fn app(&self) -> (App, Loaded) {
        let app = App::builder()
            .__custom_engine(WasmtimeEngine::new().unwrap())
            .build()
            .unwrap();
        let component = Component::from_bytes(resource_component()).unwrap();
        let component = block_on(
            app.load("resource-client", component)
                .link(host::provider(self.clone())),
        )
        .unwrap();
        (app, component)
    }

    fn remove_failed_resource(&self) {
        self.0.sessions.lock().unwrap().remove(&0).unwrap();
    }

    fn active_resources(&self) -> usize {
        self.0.sessions.lock().unwrap().len()
    }
}

impl host::Host for FailingDropHost {
    type File = ();
    type Session = Session;

    fn open_file(&self, _cx: &CallContext, _name: String) -> Result<(), CallError> {
        Ok(())
    }

    fn session_new(&self, _cx: &CallContext, user: String) -> Result<Session, CallError> {
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        self.0.sessions.lock().unwrap().insert(id, user);
        Ok(Session(id))
    }

    fn session_profile(&self, _cx: &CallContext, session: &Session) -> Result<String, CallError> {
        let user = self.0.sessions.lock().unwrap()[&session.0].clone();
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
        self.0.attempts.lock().unwrap().push(DropAttempt {
            resource: session.0,
            caller: cx.caller().to_string(),
            marker: cx.extensions().get::<DropMarker>().map(|marker| marker.0),
        });
        if session.0 == 0 && self.0.panics.load(Ordering::Relaxed) {
            panic!("session store poisoned while dropping session#0");
        } else if session.0 == 0 {
            Err(CallError::trap("drop refused for session#0"))
        } else {
            self.0.sessions.lock().unwrap().remove(&session.0);
            Ok(())
        }
    }
}

#[test]
fn successful_calls_report_cleanup_failures_after_attempting_every_drop() {
    let provider = FailingDropHost::default();
    let (_, component) = provider.app();
    let handle = component.get::<Client>().unwrap().0.with(DropMarker(42));
    let error = block_on(handle.call(RESOURCE_CLIENT, "retain", Vec::new())).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Trap);
    assert!(error.to_string().contains("drop refused for session#0"));
    assert_eq!(
        *provider.0.attempts.lock().unwrap(),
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

#[test]
fn a_panicking_drop_does_not_stop_the_drops_after_it() {
    let provider = FailingDropHost::default();
    provider.0.panics.store(true, Ordering::Relaxed);
    let (_, component) = provider.app();

    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        block_on(component.call(RESOURCE_CLIENT, "retain", Vec::new()))
    }))
    .unwrap_err();

    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"session store poisoned while dropping session#0")
    );
    let dropped = provider
        .0
        .attempts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .map(|attempt| attempt.resource)
        .collect::<Vec<_>>();
    assert_eq!(dropped, [0, 1]);
    assert_eq!(provider.active_resources(), 1);
}

#[test]
fn refusals_keep_their_kind_when_cleanup_fails() {
    let provider = FailingDropHost::default();
    let (_, component) = provider.app();
    let error =
        block_on(component.call(RESOURCE_CLIENT, "drop-after-refusal", Vec::new())).unwrap_err();

    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.to_string(), "profile refused");
    assert_eq!(error.trap_code(), None);
    assert_eq!(error.backtrace(), None);
    assert_eq!(
        error.cleanup_error().unwrap().to_string(),
        "resource cleanup failed: drop refused for session#0"
    );
    assert_eq!(
        *provider.0.attempts.lock().unwrap(),
        [DropAttempt {
            resource: 0,
            caller: "resource-client".to_owned(),
            marker: None,
        }]
    );
    assert_eq!(provider.active_resources(), 1);
    provider.remove_failed_resource();
}

#[test]
fn traps_include_cleanup_failures_after_attempting_every_drop() {
    let provider = FailingDropHost::default();
    let (_, component) = provider.app();
    let error =
        block_on(component.call(RESOURCE_CLIENT, "run", vec![Val::Bool(true)])).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Trap);
    assert_eq!(
        error.to_string(),
        "wasm trap: unreachable instruction executed"
    );
    assert_eq!(error.trap_code(), Some(TrapCode::Unreachable));
    assert_eq!(
        error.cleanup_error().unwrap().to_string(),
        "resource cleanup failed: drop refused for session#0"
    );
    assert_eq!(
        *provider.0.attempts.lock().unwrap(),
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
