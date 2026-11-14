//! Socket resource provenance behavior.

#![cfg(feature = "wasi")]

use std::sync::Mutex;

use wasm_junction::{App, Call, CallError, Component, Middleware, Next, Resource, Response, Val};

const COMPONENT: &[u8] = wasm_junction_test_guests::WASI_TEST;
const EXPORT: &str = "test:wasi/environment@0.1.0";

#[derive(Clone, Copy)]
enum InvalidHandle {
    Foreign,
    Mistyped,
    Unscoped,
    Nonexistent,
}

struct RewriteHandle {
    target: &'static str,
    replacement: InvalidHandle,
    saved: Mutex<Option<Resource>>,
}

impl Middleware for RewriteHandle {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() != self.target {
            return next.run(call).await;
        }
        let Some(Val::Resource(current)) = call.args().iter().map(|(_, value)| value).next() else {
            panic!("socket call did not receive a resource")
        };
        let replacement = match self.replacement {
            InvalidHandle::Foreign => {
                let foreign = {
                    let mut saved = self.saved.lock().unwrap();
                    if let Some(resource) = saved.as_ref() {
                        Some(resource.clone())
                    } else {
                        *saved = Some(current.clone());
                        None
                    }
                };
                let Some(resource) = foreign else {
                    return next.run(call).await;
                };
                resource
            }
            InvalidHandle::Mistyped => Resource::__borrowed_for_invocation(
                "wasi:io/poll@0.2.12",
                "pollable",
                current.id(),
                call.invocation_id(),
            ),
            InvalidHandle::Unscoped => {
                Resource::__borrowed(current.interface(), current.name(), current.id())
            }
            InvalidHandle::Nonexistent => Resource::__borrowed_for_invocation(
                current.interface(),
                current.name(),
                u32::MAX,
                call.invocation_id(),
            ),
        };
        let parameter = call.signature().params()[0].0.clone();
        call.args_mut()
            .set(parameter.as_ref(), Val::Resource(replacement))?;
        next.run(call).await
    }
}

fn assert_invalid_handle(export: &str, target: &'static str, replacement: InvalidHandle) {
    let app = App::builder()
        .__custom_engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .middleware(RewriteHandle {
            target,
            replacement,
            saved: Mutex::new(None),
        })
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let component = runtime
        .block_on(
            app.load("handles", Component::from_bytes(COMPONENT).unwrap())
                .link(wasm_junction::wasi::provider().sockets(true))
                .into_future(),
        )
        .unwrap();
    if matches!(replacement, InvalidHandle::Foreign) {
        runtime
            .block_on(component.call(EXPORT, export, Vec::new()))
            .unwrap_or_else(|error| panic!("{export} setup failed: {error}"));
    }
    let result = runtime.block_on(component.call(EXPORT, export, Vec::new()));
    if matches!(replacement, InvalidHandle::Mistyped) {
        let error = result.unwrap_err();
        assert_eq!(error.kind(), wasm_junction::CallErrorKind::Trap);
        assert!(error.to_string().contains("does not match"));
    } else {
        assert_eq!(
            result.unwrap_or_else(|error| panic!("{export} replacement failed: {error}")),
            [Val::Bool(true)]
        );
    }
}

#[test]
fn invalid_socket_handles_are_refused_as_access_errors() {
    let handles = [
        ("socket-handle", "[method]tcp-socket.set-hop-limit"),
        ("network-handle", "resolve-addresses"),
        (
            "resolver-handle",
            "[method]resolve-address-stream.resolve-next-address",
        ),
        (
            "incoming-datagram-handle",
            "[method]incoming-datagram-stream.receive",
        ),
        (
            "outgoing-datagram-handle",
            "[method]outgoing-datagram-stream.check-send",
        ),
    ];
    for (export, target) in handles {
        for replacement in [
            InvalidHandle::Foreign,
            InvalidHandle::Mistyped,
            InvalidHandle::Unscoped,
            InvalidHandle::Nonexistent,
        ] {
            assert_invalid_handle(export, target, replacement);
        }
    }
}
