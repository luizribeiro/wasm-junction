//! WASI interception coverage for the native engine.

#![cfg(feature = "wasi")]

#[path = "support/test_directory.rs"]
mod test_directory;

use std::collections::BTreeSet;
use std::future::IntoFuture;
use std::net::{TcpListener, UdpSocket};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use test_directory::TestDirectory;
use wasm_junction::wasi::{self, Access};
use wasm_junction::{
    App, Call, CallError, CallErrorKind, Component, Event, InvocationId, Loaded, Middleware, Next,
    Resource, Response, Val, Vals,
};
use wasm_junction_conformance::ConsentGate;
use wasm_junction_wasmtime::__engine::WASI_INTERFACES;

const COMPONENT: &[u8] = wasm_junction_test_guests::WASI_TEST;
const EXPORT: &str = "test:wasi/environment@0.1.0";

struct RecordGates(Arc<Mutex<BTreeSet<(String, String)>>>);

impl Middleware for RecordGates {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        tokio::task::yield_now().await;
        if call.interface().starts_with("wasi:") {
            validate_io_call(&call);
            self.0
                .lock()
                .unwrap()
                .insert((call.interface().to_owned(), call.function().to_owned()));
        }
        if matches!(
            call.function(),
            "[drop]terminal-input" | "[drop]terminal-output"
        ) {
            return Ok(call.respond_with(None)?);
        }
        if call.function() == "[method]output-stream.write"
            && call.args().get("contents")? == &Val::Bytes(vec![0xfa])
        {
            return Err(CallError::refused("fixture write denied"));
        }
        let invocation = call.invocation_id();
        let function = call.function().to_owned();
        let mut response = next.run(call).await?;
        let terminal = match function.as_str() {
            "get-terminal-stdin" => Some(("wasi:cli/terminal-input@0.2.12", "terminal-input", 10)),
            "get-terminal-stdout" | "get-terminal-stderr" => {
                Some(("wasi:cli/terminal-output@0.2.12", "terminal-output", 11))
            }
            _ => None,
        };
        if let Some((interface, name, id)) = terminal {
            response.set(Val::Option(Some(Box::new(Val::Resource(
                Resource::__owned_for_invocation(interface, name, id, invocation),
            )))))?;
        }
        Ok(response)
    }
}

fn validate_io_call(call: &Call) {
    let function = call.function();
    let expected = match function {
        "[method]input-stream.read"
        | "[method]input-stream.blocking-read"
        | "[method]input-stream.skip"
        | "[method]input-stream.blocking-skip" => &["input-stream", "u64"][..],
        "[method]input-stream.subscribe" => &["input-stream"][..],
        "[method]output-stream.write" | "[method]output-stream.blocking-write-and-flush" => {
            &["output-stream", "bytes"][..]
        }
        "[method]output-stream.check-write"
        | "[method]output-stream.flush"
        | "[method]output-stream.blocking-flush"
        | "[method]output-stream.subscribe" => &["output-stream"][..],
        "[method]output-stream.write-zeroes"
        | "[method]output-stream.blocking-write-zeroes-and-flush" => &["output-stream", "u64"][..],
        "[method]output-stream.splice" | "[method]output-stream.blocking-splice" => {
            &["output-stream", "input-stream", "u64"][..]
        }
        "[method]error.to-debug-string" => &["error"][..],
        "[drop]input-stream" => &["own input-stream"][..],
        "[drop]output-stream" => &["own output-stream"][..],
        "[drop]error" => &["own error"][..],
        "[drop]terminal-input" => &["own terminal-input"][..],
        "[drop]terminal-output" => &["own terminal-output"][..],
        "get-random-bytes" | "get-insecure-random-bytes" => &["u64"][..],
        "exit" => &["result"][..],
        "exit-with-code" => &["u8"][..],
        _ => return,
    };
    let args = call
        .args()
        .iter()
        .map(|(_, value)| value)
        .collect::<Vec<_>>();
    assert_eq!(args.len(), expected.len(), "wrong arguments for {function}");
    for (value, expected) in args.iter().zip(expected) {
        match (value, *expected) {
            (Val::U64(_), "u64")
            | (Val::U8(_), "u8")
            | (Val::Bytes(_), "bytes")
            | (Val::Result(Ok(None) | Err(None)), "result") => {}
            (Val::Resource(resource), expected) => {
                let (ownership, name) = expected.strip_prefix("own ").map_or(
                    (wasm_junction::ResourceOwnership::Borrow, expected),
                    |name| (wasm_junction::ResourceOwnership::Own, name),
                );
                assert_eq!(resource.name(), name, "wrong resource for {function}");
                assert_eq!(
                    resource.ownership(),
                    ownership,
                    "wrong ownership for {function}"
                );
                assert_eq!(resource.invocation_id(), Some(call.invocation_id()));
            }
            _ => panic!("wrong value for {function}: {value:?}"),
        }
    }
}

struct RewriteRandom;

impl Middleware for RewriteRandom {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let rewrites = call.interface() == "wasi:random/random@0.2.12"
            && call.function() == "get-random-bytes";
        let mut response = next.run(call).await?;
        if rewrites {
            response.set(Val::Bytes(vec![3, 1, 4, 1]))?;
        }
        Ok(response)
    }
}

struct RefuseRandom;

impl Middleware for RefuseRandom {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() == "get-random-bytes" {
            Err(CallError::refused("random denied by policy"))
        } else {
            next.run(call).await
        }
    }
}

struct RefuseExit(Arc<Mutex<Option<(String, Vals)>>>);

impl Middleware for RefuseExit {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == "wasi:cli/exit@0.2.12" {
            *self.0.lock().unwrap() = Some((
                call.function().to_owned(),
                call.args()
                    .iter()
                    .map(|(_, value)| value)
                    .cloned()
                    .collect(),
            ));
            Err(CallError::refused("exit denied by policy"))
        } else {
            next.run(call).await
        }
    }
}

enum RewriteTerminalInput {
    Foreign(Mutex<Option<Resource>>),
    Mistyped,
    Unscoped,
    Unknown,
}

impl Middleware for RewriteTerminalInput {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() == "[drop]terminal-input" {
            let Some(Val::Resource(current)) = call.args().iter().map(|(_, value)| value).next()
            else {
                panic!("terminal drop did not receive a resource");
            };
            let replacement = match self {
                Self::Foreign(saved) => {
                    let mut saved = saved.lock().unwrap();
                    if let Some(foreign) = saved.as_ref() {
                        Some(foreign.clone())
                    } else {
                        *saved = Some(current.clone());
                        return Ok(call.respond_with(None)?);
                    }
                }
                Self::Mistyped => Some(Resource::__owned_for_invocation(
                    "wasi:io/streams@0.2.12",
                    "input-stream",
                    current.id(),
                    call.invocation_id(),
                )),
                Self::Unscoped => Some(Resource::__owned(
                    current.interface(),
                    current.name(),
                    current.id(),
                )),
                Self::Unknown => Some(current.clone()),
            };
            call.args_mut()
                .set("self", Val::Resource(replacement.unwrap()))?;
        }
        let invocation = call.invocation_id();
        let terminal_stdin = call.function() == "get-terminal-stdin";
        let mut response = next.run(call).await?;
        if terminal_stdin {
            response.set(Val::Option(Some(Box::new(Val::Resource(
                Resource::__owned_for_invocation(
                    "wasi:cli/terminal-input@0.2.12",
                    "terminal-input",
                    23,
                    invocation,
                ),
            )))))?;
        }
        Ok(response)
    }
}

struct RefuseOutputDrop(Arc<Mutex<Vec<&'static str>>>);

impl Middleware for RefuseOutputDrop {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() == "[drop]output-stream" {
            Err(CallError::refused("keep output open"))
        } else {
            next.run(call).await
        }
    }

    fn event(&self, event: &Event) {
        let observed = match event {
            Event::ChannelOpen { .. } => Some("open"),
            Event::ChannelClose { .. } => Some("close"),
            Event::ResourceDrop { resource, .. } if resource.as_ref() == "output-stream" => {
                Some("drop")
            }
            _ => None,
        };
        if let Some(observed) = observed {
            self.0.lock().unwrap().push(observed);
        }
    }
}

struct RefuseWrite;

impl Middleware for RefuseWrite {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() == "[method]output-stream.write" {
            Err(CallError::refused("write denied by policy"))
        } else {
            next.run(call).await
        }
    }
}

struct RewriteOversizedWrite;

impl Middleware for RewriteOversizedWrite {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() == "[method]output-stream.blocking-write-and-flush"
            && matches!(call.args().get("contents")?, Val::Bytes(bytes) if bytes.len() == 4097)
        {
            call.args_mut()
                .set("contents", Val::Bytes(b"rewritten".to_vec()))?;
        }
        next.run(call).await
    }
}

struct RecordWriteBytes(Arc<Mutex<Vec<Vec<u8>>>>);

impl Middleware for RecordWriteBytes {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() == "[method]output-stream.blocking-write-and-flush" {
            let Val::Bytes(bytes) = call.args().get("contents")? else {
                panic!("blocking write did not receive bytes");
            };
            self.0.lock().unwrap().push(bytes.clone());
        }
        next.run(call).await
    }
}

enum RewriteOutputStream {
    Foreign(Mutex<Option<Resource>>),
    Mistyped,
    Unscoped,
}

impl Middleware for RewriteOutputStream {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() == "[method]output-stream.write" {
            let invocation = call.invocation_id();
            let Some(Val::Resource(current)) = call.args().iter().map(|(_, value)| value).next()
            else {
                panic!("write did not receive a stream");
            };
            let replacement = match self {
                Self::Foreign(saved) => {
                    let mut saved = saved.lock().unwrap();
                    if let Some(foreign) = saved.as_ref() {
                        Some(foreign.clone())
                    } else {
                        *saved = Some(current.clone());
                        None
                    }
                }
                Self::Mistyped => Some(Resource::__borrowed_for_invocation(
                    "wasi:io/streams@0.2.12",
                    "input-stream",
                    current.id(),
                    invocation,
                )),
                Self::Unscoped => Some(Resource::__borrowed(
                    current.interface(),
                    current.name(),
                    current.id(),
                )),
            };
            if let Some(replacement) = replacement {
                call.args_mut().set("self", Val::Resource(replacement))?;
            }
        }
        next.run(call).await
    }
}

struct UnscopeInputStream;

impl Middleware for UnscopeInputStream {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() == "[method]input-stream.read" {
            let Some(Val::Resource(current)) = call.args().iter().map(|(_, value)| value).next()
            else {
                panic!("read did not receive a stream");
            };
            let replacement =
                Resource::__borrowed(current.interface(), current.name(), current.id());
            call.args_mut().set("self", Val::Resource(replacement))?;
        }
        next.run(call).await
    }
}

enum RewriteError {
    Mistyped,
    Unscoped,
}

impl Middleware for RewriteError {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() == "[method]output-stream.write" {
            return Err(CallError::refused("create an error resource"));
        }
        if call.function() == "[method]error.to-debug-string" {
            let Some(Val::Resource(current)) = call.args().iter().map(|(_, value)| value).next()
            else {
                panic!("to-debug-string did not receive an error");
            };
            let replacement = match self {
                Self::Mistyped => Resource::__borrowed_for_invocation(
                    "wasi:io/streams@0.2.12",
                    "input-stream",
                    current.id(),
                    call.invocation_id(),
                ),
                Self::Unscoped => {
                    Resource::__borrowed(current.interface(), current.name(), current.id())
                }
            };
            call.args_mut().set("self", Val::Resource(replacement))?;
        }
        next.run(call).await
    }
}

struct RecordResourceScope(Arc<Mutex<Option<(InvocationId, InvocationId)>>>);

impl Middleware for RecordResourceScope {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let invocation = call.invocation_id();
        let records_subscription = call.function() == "subscribe-duration";
        let response = next.run(call).await?;
        if records_subscription {
            let Some(Val::Resource(resource)) = response.get()? else {
                panic!("subscription did not return a resource");
            };
            *self.0.lock().unwrap() = Some((invocation, resource.invocation_id().unwrap()));
        }
        Ok(response)
    }
}

enum RewritePollable {
    Foreign(Mutex<Option<Resource>>),
    Mistyped,
    Unscoped,
}

impl Middleware for RewritePollable {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() == "[method]pollable.ready" {
            let invocation = call.invocation_id();
            let Some(Val::Resource(current)) = call.args().iter().map(|(_, value)| value).next()
            else {
                panic!("ready did not receive a resource");
            };
            let replacement = match self {
                Self::Foreign(saved) => {
                    let mut saved = saved.lock().unwrap();
                    if let Some(foreign) = saved.as_ref() {
                        Some(foreign.clone())
                    } else {
                        *saved = Some(current.clone());
                        None
                    }
                }
                Self::Mistyped => Some(Resource::__borrowed_for_invocation(
                    "test:wrong/handle@1.0.0",
                    "wrong",
                    current.id(),
                    invocation,
                )),
                Self::Unscoped => Some(Resource::__borrowed(
                    current.interface(),
                    current.name(),
                    current.id(),
                )),
            };
            if let Some(replacement) = replacement {
                call.args_mut().set("self", Val::Resource(replacement))?;
            }
        }
        next.run(call).await
    }
}

fn checked_app(middleware: impl Middleware + 'static) -> (Loaded, tokio::runtime::Runtime) {
    let app = App::builder()
        .engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .middleware(middleware)
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let component = runtime
        .block_on(
            app.load("checked", Component::from_bytes(COMPONENT).unwrap())
                .link(wasm_junction::wasi::provider())
                .into_future(),
        )
        .unwrap();
    (component, runtime)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DropObservation {
    invocation: InvocationId,
    interface: String,
    resource: String,
}

struct RecordPollableDrop(Arc<Mutex<Vec<DropObservation>>>);

impl Middleware for RecordPollableDrop {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() == "[drop]pollable" {
            self.0.lock().unwrap().push(DropObservation {
                invocation: call.invocation_id(),
                interface: call.interface().to_owned(),
                resource: "pollable".to_owned(),
            });
        }
        next.run(call).await
    }

    fn event(&self, event: &Event) {
        if let Event::ResourceDrop {
            invocation,
            interface,
            resource,
            ..
        } = event
        {
            self.0.lock().unwrap().push(DropObservation {
                invocation: *invocation,
                interface: interface.to_string(),
                resource: resource.to_string(),
            });
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ChannelObservation {
    open: bool,
    invocation: InvocationId,
    stream: u64,
    direction: wasm_junction::ChannelDirection,
}

struct RecordChannels {
    calls: Arc<Mutex<Vec<InvocationId>>>,
    events: Arc<Mutex<Vec<ChannelObservation>>>,
}

impl Middleware for RecordChannels {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == "wasi:io/streams@0.2.12" {
            self.calls.lock().unwrap().push(call.invocation_id());
        }
        next.run(call).await
    }

    fn event(&self, event: &Event) {
        let observation = match event {
            Event::ChannelOpen {
                invocation,
                stream,
                direction,
                ..
            } => Some(ChannelObservation {
                open: true,
                invocation: *invocation,
                stream: *stream,
                direction: *direction,
            }),
            Event::ChannelClose {
                invocation,
                stream,
                direction,
                ..
            } => Some(ChannelObservation {
                open: false,
                invocation: *invocation,
                stream: *stream,
                direction: *direction,
            }),
            _ => None,
        };
        if let Some(observation) = observation {
            self.events.lock().unwrap().push(observation);
        }
    }
}
#[test]
fn gated_wasi_set_changes_only_deliberately() {
    assert_eq!(
        &WASI_INTERFACES[..27],
        [
            "wasi:cli/environment@0.2.12",
            "wasi:cli/exit@0.2.12",
            "wasi:cli/stderr@0.2.12",
            "wasi:cli/stdin@0.2.12",
            "wasi:cli/stdout@0.2.12",
            "wasi:cli/terminal-input@0.2.12",
            "wasi:cli/terminal-output@0.2.12",
            "wasi:cli/terminal-stderr@0.2.12",
            "wasi:cli/terminal-stdin@0.2.12",
            "wasi:cli/terminal-stdout@0.2.12",
            "wasi:clocks/monotonic-clock@0.2.12",
            "wasi:clocks/wall-clock@0.2.12",
            "wasi:filesystem/preopens@0.2.12",
            "wasi:filesystem/types@0.2.12",
            "wasi:io/error@0.2.12",
            "wasi:io/poll@0.2.12",
            "wasi:io/streams@0.2.12",
            "wasi:random/insecure-seed@0.2.12",
            "wasi:random/insecure@0.2.12",
            "wasi:random/random@0.2.12",
            "wasi:sockets/instance-network@0.2.12",
            "wasi:sockets/ip-name-lookup@0.2.12",
            "wasi:sockets/network@0.2.12",
            "wasi:sockets/tcp-create-socket@0.2.12",
            "wasi:sockets/tcp@0.2.12",
            "wasi:sockets/udp-create-socket@0.2.12",
            "wasi:sockets/udp@0.2.12",
        ]
    );
    #[cfg(not(feature = "wasi-p3"))]
    assert_eq!(WASI_INTERFACES.len(), 27);
    #[cfg(feature = "wasi-p3")]
    assert_eq!(
        &WASI_INTERFACES[27..],
        [
            "wasi:cli/environment@0.3.0",
            "wasi:cli/exit@0.3.0",
            "wasi:cli/types@0.3.0",
            "wasi:cli/stderr@0.3.0",
            "wasi:cli/stdin@0.3.0",
            "wasi:cli/stdout@0.3.0",
            "wasi:cli/terminal-input@0.3.0",
            "wasi:cli/terminal-output@0.3.0",
            "wasi:cli/terminal-stderr@0.3.0",
            "wasi:cli/terminal-stdin@0.3.0",
            "wasi:cli/terminal-stdout@0.3.0",
            "wasi:clocks/types@0.3.0",
            "wasi:clocks/monotonic-clock@0.3.0",
            "wasi:clocks/system-clock@0.3.0",
            "wasi:filesystem/preopens@0.3.0",
            "wasi:filesystem/types@0.3.0",
            "wasi:random/insecure-seed@0.3.0",
            "wasi:random/insecure@0.3.0",
            "wasi:random/random@0.3.0",
            "wasi:sockets/ip-name-lookup@0.3.0",
            "wasi:sockets/types@0.3.0",
        ]
    );
}

#[test]
fn random_bytes_can_be_rewritten() {
    let (app, runtime) = checked_app(RewriteRandom);
    let values = runtime
        .block_on(app.call(EXPORT, "random-bytes", Vec::new()))
        .unwrap();
    assert_eq!(values, [Val::Bytes(vec![3, 1, 4, 1])]);
}

#[test]
fn random_refusal_traps_with_its_kind() {
    let (app, runtime) = checked_app(RefuseRandom);
    let error = runtime
        .block_on(app.call(EXPORT, "random-bytes", Vec::new()))
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.to_string(), "random denied by policy");
}

#[test]
fn refused_exit_is_observed_and_ends_the_invocation() {
    let seen = Arc::new(Mutex::new(None));
    let (app, runtime) = checked_app(RefuseExit(seen.clone()));
    let error = runtime
        .block_on(app.call(EXPORT, "exit-code", Vec::new()))
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.to_string(), "exit denied by policy");
    assert_eq!(
        *seen.lock().unwrap(),
        Some(("exit-with-code".to_owned(), vec![Val::U8(7)]))
    );
}

fn assert_invalid_terminal_handle(
    middleware: RewriteTerminalInput,
    kind: CallErrorKind,
    expected: &str,
) {
    let (app, runtime) = checked_app(middleware);
    let error = runtime
        .block_on(app.call(EXPORT, "terminal-handles", Vec::new()))
        .unwrap_err();
    assert_eq!(error.kind(), kind);
    assert!(error.to_string().contains(expected));
}

#[test]
fn foreign_terminal_handle_is_refused() {
    let (app, runtime) = checked_app(RewriteTerminalInput::Foreign(Mutex::new(None)));
    runtime
        .block_on(app.call(EXPORT, "terminal-handles", Vec::new()))
        .unwrap();
    let error = runtime
        .block_on(app.call(EXPORT, "terminal-handles", Vec::new()))
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert!(
        error
            .to_string()
            .contains("does not belong to this invocation")
    );
}

#[test]
fn mistyped_terminal_handle_is_refused() {
    assert_invalid_terminal_handle(
        RewriteTerminalInput::Mistyped,
        CallErrorKind::Trap,
        "does not match",
    );
}

#[test]
fn unscoped_terminal_handle_is_refused() {
    assert_invalid_terminal_handle(
        RewriteTerminalInput::Unscoped,
        CallErrorKind::Refused,
        "does not belong to this invocation",
    );
}

#[test]
fn unknown_terminal_handle_is_refused() {
    assert_invalid_terminal_handle(
        RewriteTerminalInput::Unknown,
        CallErrorKind::Refused,
        "unknown terminal-input handle",
    );
}

#[test]
fn refused_stream_drop_does_not_emit_channel_close() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let (app, runtime) = checked_app(RefuseOutputDrop(events.clone()));
    let error = runtime
        .block_on(app.call(EXPORT, "stdout-channel", Vec::new()))
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(*events.lock().unwrap(), ["open", "drop"]);
}

#[test]
fn wasi_resources_carry_their_invocation() {
    let seen = Arc::new(Mutex::new(None));
    let app = App::builder()
        .engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .middleware(RecordResourceScope(seen.clone()))
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let component = runtime
        .block_on(
            app.load("scope", Component::from_bytes(COMPONENT).unwrap())
                .link(wasm_junction::wasi::provider())
                .into_future(),
        )
        .unwrap();
    runtime
        .block_on(component.call(EXPORT, "start-timer", Vec::new()))
        .unwrap();

    let (call, resource) = seen.lock().unwrap().unwrap();
    assert_eq!(resource, call);
}

#[test]
fn foreign_pollable_is_refused() {
    let (app, runtime) = checked_app(RewritePollable::Foreign(Mutex::new(None)));
    runtime
        .block_on(app.call(EXPORT, "coverage", Vec::new()))
        .unwrap();
    let error = runtime
        .block_on(app.call(EXPORT, "coverage", Vec::new()))
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("does not belong to this invocation")
    );
}

#[test]
fn mistyped_pollable_is_refused() {
    let (app, runtime) = checked_app(RewritePollable::Mistyped);
    let error = runtime
        .block_on(app.call(EXPORT, "coverage", Vec::new()))
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Trap);
    assert!(error.to_string().contains("does not match"));
}

#[test]
fn unscoped_pollable_is_refused() {
    let (app, runtime) = checked_app(RewritePollable::Unscoped);
    let error = runtime
        .block_on(app.call(EXPORT, "coverage", Vec::new()))
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("does not belong to this invocation")
    );
}

#[test]
fn refused_write_is_a_guest_stream_error() {
    let (app, runtime) = checked_app(RefuseWrite);
    let values = runtime
        .block_on(app.call(EXPORT, "refused-write", Vec::new()))
        .unwrap();
    let [Val::String(message)] = values.as_slice() else {
        panic!("refused write returned the wrong shape");
    };
    assert!(message.contains("write denied by policy"));
}

#[test]
fn rewritten_write_bytes_reach_wasmtime_wasi() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .middleware(RewriteOversizedWrite)
        .middleware(RecordWriteBytes(seen.clone()))
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let app = runtime
        .block_on(
            app.load("rewrite", Component::from_bytes(COMPONENT).unwrap())
                .link(wasm_junction::wasi::provider())
                .into_future(),
        )
        .unwrap();
    let values = runtime
        .block_on(app.call(EXPORT, "rewritten-write", Vec::new()))
        .unwrap();
    assert_eq!(values, [Val::Bool(true)]);
    assert_eq!(*seen.lock().unwrap(), [b"rewritten".to_vec()]);
}

#[test]
fn foreign_output_stream_is_refused() {
    let (app, runtime) = checked_app(RewriteOutputStream::Foreign(Mutex::new(None)));
    runtime
        .block_on(app.call(EXPORT, "refused-write", Vec::new()))
        .unwrap();
    let values = runtime
        .block_on(app.call(EXPORT, "refused-write", Vec::new()))
        .unwrap();
    let [Val::String(message)] = values.as_slice() else {
        panic!("foreign stream returned the wrong shape");
    };
    assert!(message.contains("does not belong to this invocation"));
}

#[test]
fn mistyped_output_stream_is_refused() {
    let (app, runtime) = checked_app(RewriteOutputStream::Mistyped);
    let error = runtime
        .block_on(app.call(EXPORT, "refused-write", Vec::new()))
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Trap);
    assert!(error.to_string().contains("does not match"));
}

#[test]
fn unscoped_output_stream_is_refused() {
    let (app, runtime) = checked_app(RewriteOutputStream::Unscoped);
    let values = runtime
        .block_on(app.call(EXPORT, "refused-write", Vec::new()))
        .unwrap();
    let [Val::String(message)] = values.as_slice() else {
        panic!("unscoped stream returned the wrong shape");
    };
    assert!(message.contains("does not belong to this invocation"));
}

#[test]
fn unscoped_input_stream_is_refused() {
    let (app, runtime) = checked_app(UnscopeInputStream);
    let values = runtime
        .block_on(app.call(EXPORT, "input-read", Vec::new()))
        .unwrap();
    let [Val::String(message)] = values.as_slice() else {
        panic!("unscoped input stream returned the wrong shape");
    };
    assert!(message.contains("does not belong to this invocation"));
}

#[test]
fn mistyped_error_handle_is_refused() {
    let (app, runtime) = checked_app(RewriteError::Mistyped);
    let error = runtime
        .block_on(app.call(EXPORT, "refused-write", Vec::new()))
        .unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Trap);
    assert!(error.to_string().contains("does not match"));
}

#[test]
fn unscoped_error_handle_is_refused() {
    let (app, runtime) = checked_app(RewriteError::Unscoped);
    let error = runtime
        .block_on(app.call(EXPORT, "refused-write", Vec::new()))
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("does not belong to this invocation")
    );
}

#[test]
fn pollable_drop_is_a_call_and_an_event() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .middleware(RecordPollableDrop(seen.clone()))
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let app = runtime
        .block_on(
            app.load("drop", Component::from_bytes(COMPONENT).unwrap())
                .link(wasm_junction::wasi::provider())
                .into_future(),
        )
        .unwrap();
    runtime
        .block_on(app.call(EXPORT, "start-timer", Vec::new()))
        .unwrap();

    let drops = seen.lock().unwrap();
    assert_eq!(drops.len(), 2);
    assert_eq!(drops[0], drops[1]);
    assert_eq!(drops[0].interface, "wasi:io/poll@0.2.12");
    assert_eq!(drops[0].resource, "pollable");
}

#[test]
fn stdout_getter_opens_one_channel_and_drop_closes_it() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .middleware(RecordChannels {
            calls: calls.clone(),
            events: events.clone(),
        })
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let app = runtime
        .block_on(
            app.load("channels", Component::from_bytes(COMPONENT).unwrap())
                .link(wasm_junction::wasi::provider())
                .into_future(),
        )
        .unwrap();
    runtime
        .block_on(app.call(EXPORT, "stdout-channel", Vec::new()))
        .unwrap();

    let calls = calls.lock().unwrap();
    let events = events.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(events.len(), 2);
    assert!(events[0].open);
    assert!(!events[1].open);
    assert_eq!(events[0].invocation, calls[0]);
    assert_eq!(events[0].stream, events[1].stream);
    assert_eq!(events[0].direction, events[1].direction);
    assert_eq!(events[0].invocation, events[1].invocation);
}

#[test]
#[allow(clippy::too_many_lines)]
fn wasi_narrowing_relink_in_flight_vs_next_call() {
    let directory = TestDirectory::new("wasi-narrowing");
    let file_gate = ConsentGate::new(
        "wasi:filesystem/types@0.2.12",
        "[method]descriptor.write-via-stream",
    );
    let socket_gate =
        ConsentGate::new("wasi:sockets/tcp-create-socket@0.2.12", "create-tcp-socket");
    let app = App::builder()
        .engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .middleware(file_gate.clone())
        .middleware(socket_gate.clone())
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let component = runtime
        .block_on(
            app.load("narrowing", Component::from_bytes(COMPONENT).unwrap())
                .link(
                    wasi::provider()
                        .preopen(&directory.0, "/data", Access::ReadWrite)
                        .sockets(true),
                )
                .into_future(),
        )
        .unwrap();

    runtime.block_on(async {
        file_gate.park_next().unwrap();
        let (write, ()) = tokio::join!(
            component.call(
                EXPORT,
                "write-file",
                vec![Val::from("/data/note.txt"), Val::from("old access")],
            ),
            async {
                file_gate.wait_until_entered().await;
                component
                    .relink(
                        wasi::provider()
                            .preopen(&directory.0, "/data", Access::ReadOnly)
                            .sockets(false),
                    )
                    .unwrap();
                file_gate.release();
            }
        );
        assert_in_flight_write_succeeded(&write.unwrap());
        assert_eq!(
            std::fs::read_to_string(directory.0.join("note.txt")).unwrap(),
            "old access"
        );
        assert_eq!(
            component
                .call(
                    EXPORT,
                    "write-file",
                    vec![Val::from("/data/note.txt"), Val::from("blocked")],
                )
                .await
                .unwrap(),
            [Val::Result(Err(Some(Box::new(Val::from(
                "PermissionDenied"
            )))))]
        );

        component
            .relink(
                wasi::provider()
                    .preopen(&directory.0, "/data", Access::ReadWrite)
                    .sockets(true),
            )
            .unwrap();
        socket_gate.park_next().unwrap();
        let (socket, ()) =
            tokio::join!(component.call(EXPORT, "socket-handle", Vec::new()), async {
                socket_gate.wait_until_entered().await;
                component
                    .relink(
                        wasi::provider()
                            .preopen(&directory.0, "/data", Access::ReadOnly)
                            .sockets(false),
                    )
                    .unwrap();
                socket_gate.release();
            });
        assert_in_flight_socket_succeeded(&socket.unwrap());
        assert_eq!(
            component
                .call(EXPORT, "sockets-denied", Vec::new())
                .await
                .unwrap(),
            [Val::Tuple(vec![
                Val::from("access-denied"),
                Val::from("access-denied")
            ])]
        );

        component.relink(wasi::provider()).unwrap();
        assert!(matches!(
            component
                .call(
                    EXPORT,
                    "write-file",
                    vec![Val::from("/data/note.txt"), Val::from("blocked")],
                )
                .await
                .unwrap()
                .as_slice(),
            [Val::Result(Err(Some(_)))]
        ));
    });
}

fn assert_in_flight_write_succeeded(values: &Vals) {
    assert_eq!(values.as_slice(), [Val::Result(Ok(None))]);
}

fn assert_in_flight_socket_succeeded(values: &Vals) {
    assert_eq!(values.as_slice(), [Val::Bool(false)]);
}

#[test]
fn every_function_in_each_gated_wit_interface_has_a_gate() {
    let seen = Arc::new(Mutex::new(BTreeSet::new()));
    let app = App::builder()
        .engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .middleware(RecordGates(seen.clone()))
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let directory = std::env::temp_dir().join(format!(
        "wasm-junction-filesystem-coverage-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("note.txt"), b"note").unwrap();
    let component = runtime
        .block_on(
            app.load("coverage", Component::from_bytes(COMPONENT).unwrap())
                .link(
                    wasi::provider()
                        .preopen(&directory, "/data", Access::ReadWrite)
                        .sockets(true),
                )
                .into_future(),
        )
        .unwrap();
    runtime
        .block_on(component.call(EXPORT, "coverage", Vec::new()))
        .unwrap();
    runtime
        .block_on(component.call(EXPORT, "filesystem-coverage", Vec::new()))
        .unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let tcp_port = tcp.local_addr().unwrap().port();
    let tcp_peer = std::thread::spawn(move || drop(tcp.accept().unwrap()));
    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let udp_port = udp.local_addr().unwrap().port();
    let udp_peer = std::thread::spawn(move || {
        let mut bytes = [0; 3];
        let _ = udp.recv_from(&mut bytes).unwrap();
    });
    runtime
        .block_on(component.call(
            EXPORT,
            "socket-coverage",
            vec![Val::U16(tcp_port), Val::U16(udp_port)],
        ))
        .unwrap();
    tcp_peer.join().unwrap();
    udp_peer.join().unwrap();
    runtime
        .block_on(component.call(EXPORT, "exit-success", Vec::new()))
        .unwrap_err();
    let exit = runtime
        .block_on(component.call(EXPORT, "exit-code", Vec::new()))
        .unwrap_err();
    assert_eq!(exit.kind(), CallErrorKind::Trap);
    assert!(exit.to_string().contains('7'));

    assert_eq!(*seen.lock().unwrap(), wit_functions());
}

fn wit_functions() -> BTreeSet<(String, String)> {
    let output = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--locked"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let resolved: Vec<_> = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|package| package["name"] == "wasmtime-wasi")
        .collect();
    assert_eq!(resolved.len(), 1, "expected one resolved wasmtime-wasi");
    let manifest = resolved[0]["manifest_path"].as_str().unwrap();
    let wit = Path::new(manifest).parent().unwrap().join("src/p2/wit");
    let mut resolve = wit_parser::Resolve::default();
    resolve.push_dir(wit).unwrap();

    resolve
        .packages
        .iter()
        .flat_map(|(_, package)| {
            package.interfaces.iter().filter_map(|(name, interface)| {
                let name = package.name.interface_id(name);
                WASI_INTERFACES
                    .contains(&name.as_str())
                    .then_some((name, &resolve.interfaces[*interface]))
            })
        })
        .flat_map(|(interface_name, interface)| {
            interface
                .functions
                .keys()
                .map(move |function| (interface_name.clone(), function.clone()))
        })
        .chain([
            (
                "wasi:cli/terminal-input@0.2.12".to_owned(),
                "[drop]terminal-input".to_owned(),
            ),
            (
                "wasi:cli/terminal-output@0.2.12".to_owned(),
                "[drop]terminal-output".to_owned(),
            ),
            ("wasi:io/error@0.2.12".to_owned(), "[drop]error".to_owned()),
            (
                "wasi:io/poll@0.2.12".to_owned(),
                "[drop]pollable".to_owned(),
            ),
            (
                "wasi:io/streams@0.2.12".to_owned(),
                "[drop]input-stream".to_owned(),
            ),
            (
                "wasi:io/streams@0.2.12".to_owned(),
                "[drop]output-stream".to_owned(),
            ),
            (
                "wasi:filesystem/types@0.2.12".to_owned(),
                "[drop]descriptor".to_owned(),
            ),
            (
                "wasi:filesystem/types@0.2.12".to_owned(),
                "[drop]directory-entry-stream".to_owned(),
            ),
            (
                "wasi:sockets/network@0.2.12".to_owned(),
                "[drop]network".to_owned(),
            ),
            (
                "wasi:sockets/ip-name-lookup@0.2.12".to_owned(),
                "[drop]resolve-address-stream".to_owned(),
            ),
            (
                "wasi:sockets/tcp@0.2.12".to_owned(),
                "[drop]tcp-socket".to_owned(),
            ),
            (
                "wasi:sockets/udp@0.2.12".to_owned(),
                "[drop]udp-socket".to_owned(),
            ),
            (
                "wasi:sockets/udp@0.2.12".to_owned(),
                "[drop]incoming-datagram-stream".to_owned(),
            ),
            (
                "wasi:sockets/udp@0.2.12".to_owned(),
                "[drop]outgoing-datagram-stream".to_owned(),
            ),
        ])
        .collect()
}
