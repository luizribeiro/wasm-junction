//! WASI Preview 2 filesystem behavior.

#![cfg(feature = "wasi")]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use wasm_junction::wasi::{self, Access, WasiProvider};
use wasm_junction::{
    App, Call, CallError, CallErrorKind, ChannelDirection, Component, Event, InvocationId,
    LifecycleError, Loaded, Middleware, Next, Response, Val, Vals,
};
use wasm_junction_conformance::ConsentGate;

const COMPONENT: &[u8] = wasm_junction_test_guests::WASI_TEST;
const EXPORT: &str = "test:wasi/environment@0.1.0";
const RELOAD_EXPORT: &str = "test:wasi-reload/probe@0.1.0";
const SNAPSHOT_SWAPS: usize = 400;
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(60);

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(name: &str) -> Self {
        Self::with_contents(name, "a filesystem note")
    }

    fn with_contents(name: &str, contents: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("wasm-junction-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("note.txt"), contents).unwrap();
        Self(path)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn app(provider: WasiProvider) -> (Loaded, tokio::runtime::Runtime) {
    let app = App::builder()
        .__custom_engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let component = runtime
        .block_on(
            app.load("files", Component::from_bytes(COMPONENT).unwrap())
                .link(provider)
                .into_future(),
        )
        .unwrap();
    (component, runtime)
}

struct ObserveFilesystem {
    refuse_open: bool,
    seen: Arc<Mutex<Vec<ObservedCall>>>,
}

struct ObservedCall {
    function: String,
    args: Vals,
    guest_paths: Vec<String>,
    signature: wasm_junction::Signature,
}

impl Middleware for ObserveFilesystem {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == "wasi:filesystem/types@0.2.12"
            && matches!(
                call.function(),
                "[method]descriptor.open-at"
                    | "[method]descriptor.stat"
                    | "[method]descriptor.link-at"
                    | "[method]descriptor.read-directory"
                    | "[method]directory-entry-stream.read-directory-entry"
                    | "[drop]descriptor"
                    | "[drop]directory-entry-stream"
            )
        {
            self.seen.lock().unwrap().push(ObservedCall {
                function: call.function().to_owned(),
                args: call
                    .args()
                    .iter()
                    .map(|(_, value)| value)
                    .cloned()
                    .collect(),
                guest_paths: call
                    .facts()
                    .get::<wasm_junction::wasi::filesystem::Preopen>()
                    .map_or_else(Vec::new, |fact| fact.guest_paths.clone()),
                signature: call.signature().clone(),
            });
        }
        if self.refuse_open && call.function() == "[method]descriptor.open-at" {
            Err(CallError::refused("filesystem policy denied open"))
        } else {
            next.run(call).await
        }
    }
}

fn observed_app(
    refuse_open: bool,
    seen: Arc<Mutex<Vec<ObservedCall>>>,
    provider: WasiProvider,
) -> (Loaded, tokio::runtime::Runtime) {
    let app = App::builder()
        .__custom_engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .middleware(ObserveFilesystem { refuse_open, seen })
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let component = runtime
        .block_on(
            app.load("files", Component::from_bytes(COMPONENT).unwrap())
                .link(provider)
                .into_future(),
        )
        .unwrap();
    (component, runtime)
}

struct RebuildFilesystemCall;

impl Middleware for RebuildFilesystemCall {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() != "wasi:filesystem/types@0.2.12" {
            return next.run(call).await;
        }
        let rebuilt = Call::new(
            call.caller().clone(),
            call.callee().to_owned(),
            Arc::new(call.signature().clone()),
            call.args().iter().map(|(_, value)| value.clone()).collect(),
        );
        next.run(rebuilt).await
    }
}

#[test]
fn rebuilding_a_wasi_call_without_engine_facts_is_refused() {
    let directory = TestDirectory::new("filesystem-rebuilt-call");
    let app = App::builder()
        .__custom_engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .middleware(RebuildFilesystemCall)
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let component = runtime
        .block_on(
            app.load("files", Component::from_bytes(COMPONENT).unwrap())
                .link(wasi::provider().preopen(&directory.0, "/data", Access::ReadOnly))
                .into_future(),
        )
        .unwrap();

    let error = runtime
        .block_on(component.call(EXPORT, "stat-preopen", Vec::new()))
        .unwrap_err();

    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert!(error.to_string().contains("rebuilt without its host facts"));
}

#[test]
fn preopens_default_empty_and_live_configuration_is_readable() {
    let directory = TestDirectory::new("filesystem-live");
    let (component, runtime) = app(wasi::provider());
    let empty = runtime
        .block_on(component.call(EXPORT, "directories", Vec::new()))
        .unwrap();
    assert_eq!(empty, [Val::List(Vec::new())]);

    component
        .relink(wasi::provider().preopen(&directory.0, "/data", Access::ReadOnly))
        .unwrap();
    let directories = runtime
        .block_on(component.call(EXPORT, "directories", Vec::new()))
        .unwrap();
    assert_eq!(directories, [Val::List(vec![Val::from("/data")])]);
    let contents = runtime
        .block_on(component.call(EXPORT, "read-file", vec![Val::from("/data/note.txt")]))
        .unwrap();
    assert_eq!(
        contents,
        [Val::Result(Ok(Some(Box::new(Val::from(
            "a filesystem note"
        )))))]
    );
}

#[test]
fn reload_can_add_filesystem_imports_with_a_fresh_wasi_provider() {
    let directory = TestDirectory::with_contents("filesystem-reload", "reloaded note");
    let app = App::builder()
        .__custom_engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let component = runtime
        .block_on(
            app.load(
                "files",
                Component::from_bytes(wasm_junction_test_guests::WASI_RELOAD_ENVIRONMENT).unwrap(),
            )
            .link(wasi::provider().env("NOTE", "environment only"))
            .into_future(),
        )
        .unwrap();
    assert_eq!(
        runtime
            .block_on(component.call(RELOAD_EXPORT, "read", Vec::new()))
            .unwrap(),
        [Val::from("environment only")]
    );

    runtime
        .block_on(
            component
                .reload(
                    Component::from_bytes(wasm_junction_test_guests::WASI_RELOAD_FILESYSTEM)
                        .unwrap(),
                )
                .link(wasi::provider().env("NOTE", "filesystem").preopen(
                    &directory.0,
                    "/notes",
                    Access::ReadOnly,
                ))
                .into_future(),
        )
        .unwrap();

    assert_eq!(
        runtime
            .block_on(component.call(RELOAD_EXPORT, "read", Vec::new()))
            .unwrap(),
        [Val::from("reloaded note")]
    );
}

fn spawn_probe_reads(
    component: &Loaded,
    stop: &Arc<AtomicBool>,
) -> std::sync::mpsc::Receiver<Vec<Result<Vals, CallError>>> {
    let (sender, receiver) = std::sync::mpsc::channel();
    let caller = component.clone();
    let stop = stop.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut results = Vec::new();
        loop {
            results.push(runtime.block_on(caller.call(RELOAD_EXPORT, "read", Vec::new())));
            if stop.load(Ordering::Acquire) {
                break;
            }
        }
        let _ = sender.send(results);
    });
    receiver
}

struct SnapshotFixture {
    analyzer: Loaded,
    gate: ConsentGate,
    runtime: tokio::runtime::Runtime,
    environment: Component,
    filesystem: Component,
    directory: TestDirectory,
}

impl SnapshotFixture {
    fn new() -> Self {
        let gate = ConsentGate::new(RELOAD_EXPORT, "read");
        let app = App::builder()
            .__custom_engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
            .middleware(gate.clone())
            .build()
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let environment =
            Component::from_bytes(wasm_junction_test_guests::WASI_RELOAD_ENVIRONMENT).unwrap();
        let analyzer = runtime
            .block_on(
                app.load("analyzer", environment.clone())
                    .link(wasi::provider().env("NOTE", "alice"))
                    .into_future(),
            )
            .unwrap();
        Self {
            analyzer,
            gate,
            runtime,
            environment,
            filesystem: Component::from_bytes(wasm_junction_test_guests::WASI_RELOAD_FILESYSTEM)
                .unwrap(),
            directory: TestDirectory::with_contents("snapshot", "bob's secret"),
        }
    }

    fn reload(&self, component: &Component, wasi: WasiProvider) {
        self.runtime
            .block_on(
                self.analyzer
                    .reload(component.clone())
                    .link(wasi)
                    .into_future(),
            )
            .unwrap();
    }

    fn swap_to_bob(&self) {
        self.reload(
            &self.filesystem,
            wasi::provider().env("NOTE", "bob").preopen(
                &self.directory.0,
                "/notes",
                Access::ReadOnly,
            ),
        );
    }

    fn swap_to_alice(&self) {
        self.reload(&self.environment, wasi::provider().env("NOTE", "alice"));
    }

    fn assert_consistent(results: Vec<Result<Vals, CallError>>) {
        let consistent = [Val::from("alice"), Val::from("bob's secret")];
        for values in results {
            let values = values.unwrap();
            assert!(consistent.contains(&values[0]), "{values:?}");
        }
    }
}

#[test]
fn callee_generation_and_wasi_settings_from_one_snapshot() {
    let fixture = SnapshotFixture::new();

    let stop = Arc::new(AtomicBool::new(true));
    fixture.gate.park_next().unwrap();
    let parked = spawn_probe_reads(&fixture.analyzer, &stop);
    fixture.runtime.block_on(fixture.gate.wait_until_entered());
    fixture.swap_to_bob();
    fixture.gate.release();
    SnapshotFixture::assert_consistent(parked.recv_timeout(SNAPSHOT_TIMEOUT).unwrap());

    let stop = Arc::new(AtomicBool::new(false));
    let racing = spawn_probe_reads(&fixture.analyzer, &stop);
    for _ in 0..SNAPSHOT_SWAPS {
        fixture.swap_to_alice();
        fixture.swap_to_bob();
    }
    stop.store(true, Ordering::Release);
    SnapshotFixture::assert_consistent(racing.recv_timeout(SNAPSHOT_TIMEOUT).unwrap());
}

#[test]
fn in_flight_file_read_never_uses_a_reused_name_preopen() {
    let alice = TestDirectory::with_contents("reuse-alice", "alice's note");
    let bob = TestDirectory::with_contents("reuse-bob", "bob's note");
    let gate = ConsentGate::new("wasi:filesystem/preopens@0.2.12", "get-directories");
    let app = App::builder()
        .__custom_engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .middleware(gate.clone())
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let load = |directory: &TestDirectory| {
        runtime
            .block_on(
                app.load("notes", Component::from_bytes(COMPONENT).unwrap())
                    .link(wasi::provider().preopen(&directory.0, "/data", Access::ReadOnly))
                    .into_future(),
            )
            .unwrap()
    };
    let old = load(&alice);

    gate.park_next().unwrap();
    let reading = old.clone();
    let read = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(reading.call(EXPORT, "read-file", vec![Val::from("/data/note.txt")]))
    });
    runtime.block_on(gate.wait_until_entered());
    runtime
        .block_on(old.unload().force().into_future())
        .unwrap();
    let newcomer = load(&bob);
    gate.release();

    let error = read.join().unwrap().unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(error.to_string().contains("was unloaded"), "{error}");
    assert_eq!(
        read_note(&newcomer, &runtime),
        [Val::Result(Ok(Some(Box::new(Val::from("bob's note")))))]
    );
}

fn read_environment(component: &Loaded, runtime: &tokio::runtime::Runtime, name: &str) -> Vals {
    runtime
        .block_on(component.call(EXPORT, "read", vec![Val::from(name)]))
        .unwrap()
}

fn read_note(component: &Loaded, runtime: &tokio::runtime::Runtime) -> Vals {
    runtime
        .block_on(component.call(EXPORT, "read-file", vec![Val::from("/data/note.txt")]))
        .unwrap()
}

#[test]
fn identical_components_keep_separate_environment_and_preopens() {
    let first_directory = TestDirectory::with_contents("isolation-first", "first note");
    let second_directory = TestDirectory::with_contents("isolation-second", "second note");
    let app = App::builder()
        .__custom_engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let load = |name, owner, directory: &TestDirectory| {
        runtime
            .block_on(
                app.load(name, Component::from_bytes(COMPONENT).unwrap())
                    .link(wasi::provider().env("OWNER", owner).preopen(
                        &directory.0,
                        "/data",
                        Access::ReadOnly,
                    ))
                    .into_future(),
            )
            .unwrap()
    };
    let first = load("first", "first", &first_directory);
    let second = load("second", "second", &second_directory);

    assert_eq!(
        read_environment(&first, &runtime, "OWNER"),
        [Val::Option(Some(Box::new(Val::from("first"))))]
    );
    assert_eq!(
        read_environment(&second, &runtime, "OWNER"),
        [Val::Option(Some(Box::new(Val::from("second"))))]
    );
    assert_eq!(
        read_note(&first, &runtime),
        [Val::Result(Ok(Some(Box::new(Val::from("first note")))))]
    );
    assert_eq!(
        read_note(&second, &runtime),
        [Val::Result(Ok(Some(Box::new(Val::from("second note")))))]
    );
}

#[test]
fn reload_keeps_wasi_configuration_and_unload_drops_it() {
    let directory = TestDirectory::with_contents("lifecycle", "retained note");
    let app = App::builder()
        .__custom_engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let component = runtime
        .block_on(
            app.load("lifecycle", Component::from_bytes(COMPONENT).unwrap())
                .link(wasi::provider().env("OWNER", "retained").preopen(
                    &directory.0,
                    "/data",
                    Access::ReadOnly,
                ))
                .into_future(),
        )
        .unwrap();

    runtime
        .block_on(
            component
                .reload(Component::from_bytes(COMPONENT).unwrap())
                .into_future(),
        )
        .unwrap();
    assert_eq!(
        read_environment(&component, &runtime, "OWNER"),
        [Val::Option(Some(Box::new(Val::from("retained"))))]
    );
    assert_eq!(
        read_note(&component, &runtime),
        [Val::Result(Ok(Some(Box::new(Val::from("retained note")))))]
    );

    runtime.block_on(component.unload().into_future()).unwrap();
    let error = runtime
        .block_on(
            app.load("lifecycle", Component::from_bytes(COMPONENT).unwrap())
                .into_future(),
        )
        .unwrap_err();
    assert!(matches!(error, LifecycleError::MissingImports(_)));
}

#[test]
fn read_only_preopen_refuses_std_writes() {
    let directory = TestDirectory::new("filesystem-read-only");
    let (component, runtime) =
        app(wasi::provider().preopen(&directory.0, "/data", Access::ReadOnly));
    let result = runtime
        .block_on(component.call(
            EXPORT,
            "write-file",
            vec![Val::from("/data/new.txt"), Val::from("blocked")],
        ))
        .unwrap();
    assert_eq!(
        result,
        [Val::Result(Err(Some(Box::new(Val::from(
            "PermissionDenied"
        )))))]
    );
    assert!(!directory.0.join("new.txt").exists());
}

#[test]
fn middleware_refusal_becomes_permission_denied() {
    let directory = TestDirectory::new("filesystem-refusal");
    let (component, runtime) = observed_app(
        true,
        Arc::new(Mutex::new(Vec::new())),
        wasi::provider().preopen(&directory.0, "/data", Access::ReadOnly),
    );
    let result = runtime
        .block_on(component.call(EXPORT, "read-file", vec![Val::from("/data/note.txt")]))
        .unwrap();
    assert_eq!(
        result,
        [Val::Result(Err(Some(Box::new(Val::from(
            "PermissionDenied"
        )))))]
    );
}

#[test]
fn descriptor_calls_carry_guest_paths_in_descriptor_order() {
    let directory = TestDirectory::new("filesystem-context");
    let peer = TestDirectory::new("filesystem-context-peer");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (component, runtime) = observed_app(
        false,
        seen.clone(),
        wasi::provider()
            .preopen(&directory.0, "/data", Access::ReadWrite)
            .preopen(&peer.0, "/peer", Access::ReadWrite),
    );
    runtime
        .block_on(component.call(EXPORT, "read-file", vec![Val::from("/data/note.txt")]))
        .unwrap();
    runtime
        .block_on(component.call(EXPORT, "stat-preopen", Vec::new()))
        .unwrap();
    runtime
        .block_on(component.call(EXPORT, "link-preopens", Vec::new()))
        .unwrap();

    let seen = seen.lock().unwrap();
    let open = seen
        .iter()
        .find(|call| call.function == "[method]descriptor.open-at")
        .unwrap();
    assert_eq!(open.signature.interface(), "wasi:filesystem/types@0.2.12");
    assert!(
        open.signature
            .params()
            .iter()
            .any(|(name, ty)| { name.as_ref() == "path" && *ty == wasm_junction::ValType::String })
    );
    assert_eq!(open.guest_paths, ["/data"]);
    assert!(seen.iter().any(|call| {
        call.function == "[method]descriptor.stat" && call.guest_paths == ["/data"]
    }));
    let link = seen
        .iter()
        .find(|call| call.function == "[method]descriptor.link-at")
        .unwrap();
    assert_eq!(link.guest_paths, ["/data", "/peer"]);
}

#[test]
fn derived_descriptors_carry_their_lexical_guest_paths() {
    let directory = TestDirectory::new("filesystem-derived-paths");
    std::fs::create_dir_all(directory.0.join("private/nested")).unwrap();
    std::fs::write(directory.0.join("private/passwords.md"), "secret").unwrap();
    std::fs::write(directory.0.join("private/nested/diary.md"), "private").unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (component, runtime) = observed_app(
        false,
        seen.clone(),
        wasi::provider().preopen(&directory.0, "/data", Access::ReadOnly),
    );

    runtime
        .block_on(component.call(EXPORT, "descriptor-paths", Vec::new()))
        .unwrap();

    let seen = seen.lock().unwrap();
    let open_context = |path: &str| {
        seen.iter()
            .find(|call| {
                call.function == "[method]descriptor.open-at"
                    && call.args.get(2) == Some(&Val::from(path))
            })
            .and_then(|call| call.guest_paths.first())
    };
    assert_eq!(open_context("private").map(String::as_str), Some("/data"));
    assert_eq!(
        open_context("passwords.md").map(String::as_str),
        Some("/data/private")
    );
    assert_eq!(
        open_context("./nested").map(String::as_str),
        Some("/data/private")
    );
    assert_eq!(
        open_context("diary.md").map(String::as_str),
        Some("/data/private/nested")
    );
    for function in [
        "[method]descriptor.read-directory",
        "[method]directory-entry-stream.read-directory-entry",
    ] {
        assert!(
            seen.iter()
                .any(|call| { call.function == function && call.guest_paths == ["/data/private"] })
        );
    }
    for function in ["[drop]descriptor", "[drop]directory-entry-stream"] {
        assert!(seen.iter().any(|call| {
            call.function == function && call.args.len() == 1 && !call.guest_paths.is_empty()
        }));
    }
    for path in [
        "/data",
        "/data/private/passwords.md",
        "/data/private/nested/diary.md",
    ] {
        assert!(seen.iter().any(|call| {
            call.function == "[method]descriptor.stat" && call.guest_paths == [path]
        }));
    }
}

type ChannelEvents = Arc<Mutex<Vec<(bool, InvocationId, u64, ChannelDirection)>>>;

struct RecordChannels {
    calls: Arc<Mutex<Vec<(InvocationId, ChannelDirection)>>>,
    events: ChannelEvents,
}

impl Middleware for RecordChannels {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let direction = match call.function() {
            "[method]descriptor.read-via-stream" => Some(ChannelDirection::HostToGuest),
            "[method]descriptor.write-via-stream" | "[method]descriptor.append-via-stream" => {
                Some(ChannelDirection::GuestToHost)
            }
            _ => None,
        };
        if let Some(direction) = direction {
            self.calls
                .lock()
                .unwrap()
                .push((call.invocation_id(), direction));
        }
        next.run(call).await
    }

    fn event(&self, event: &Event) {
        let observed = match event {
            Event::ChannelOpen {
                invocation,
                stream,
                direction,
                ..
            } => Some((true, *invocation, *stream, *direction)),
            Event::ChannelClose {
                invocation,
                stream,
                direction,
                ..
            } => Some((false, *invocation, *stream, *direction)),
            _ => None,
        };
        if let Some(observed) = observed {
            self.events.lock().unwrap().push(observed);
        }
    }
}

#[test]
fn filesystem_streams_open_and_close_invocation_channels() {
    let directory = TestDirectory::new("filesystem-channels");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let app = App::builder()
        .__custom_engine(wasm_junction_wasmtime::WasmtimeEngine::new().unwrap())
        .middleware(RecordChannels {
            calls: calls.clone(),
            events: events.clone(),
        })
        .build()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let component = runtime
        .block_on(
            app.load("files", Component::from_bytes(COMPONENT).unwrap())
                .link(wasi::provider().preopen(&directory.0, "/data", Access::ReadWrite))
                .into_future(),
        )
        .unwrap();
    runtime
        .block_on(component.call(EXPORT, "filesystem-channels", Vec::new()))
        .unwrap();

    let calls = calls.lock().unwrap();
    let events = events.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(events.len(), 6);
    for (invocation, direction) in calls.iter() {
        let matching = events
            .iter()
            .filter(|event| event.1 == *invocation && event.3 == *direction)
            .collect::<Vec<_>>();
        assert!(matching.iter().any(|event| event.0));
        assert!(matching.iter().any(|event| !event.0));
    }
    for opened in events.iter().filter(|event| event.0) {
        assert!(events.iter().any(|closed| {
            !closed.0 && closed.1 == opened.1 && closed.2 == opened.2 && closed.3 == opened.3
        }));
    }
}

#[derive(Clone, Copy)]
enum InvalidHandle {
    Foreign,
    Mistyped,
    Unscoped,
}

struct RewriteHandle {
    target: &'static str,
    replacement: InvalidHandle,
    saved: Mutex<Option<wasm_junction::Resource>>,
}

impl Middleware for RewriteHandle {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if call.function() != self.target {
            return next.run(call).await;
        }
        let Some(Val::Resource(current)) = call.args().iter().map(|(_, value)| value).next() else {
            panic!("filesystem handle call did not receive a resource")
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
            InvalidHandle::Mistyped => wasm_junction::Resource::__borrowed_for_invocation(
                "wasi:io/poll@0.2.12",
                "pollable",
                current.id(),
                call.invocation_id(),
            ),
            InvalidHandle::Unscoped => wasm_junction::Resource::__borrowed(
                current.interface(),
                current.name(),
                current.id(),
            ),
        };
        call.args_mut().set("self", Val::Resource(replacement))?;
        next.run(call).await
    }
}

fn assert_invalid_handle(export: &str, target: &'static str, replacement: InvalidHandle) {
    let directory = TestDirectory::new(export);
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
        .build()
        .unwrap();
    let component = runtime
        .block_on(
            app.load("files", Component::from_bytes(COMPONENT).unwrap())
                .link(wasi::provider().preopen(&directory.0, "/data", Access::ReadOnly))
                .into_future(),
        )
        .unwrap();
    if matches!(replacement, InvalidHandle::Foreign) {
        runtime
            .block_on(component.call(EXPORT, export, Vec::new()))
            .unwrap();
    }
    let result = runtime.block_on(component.call(EXPORT, export, Vec::new()));
    if matches!(replacement, InvalidHandle::Mistyped) {
        let error = result.unwrap_err();
        assert_eq!(error.kind(), CallErrorKind::Trap);
        assert!(error.to_string().contains("does not match"));
    } else {
        assert_eq!(result.unwrap(), [Val::Bool(true)]);
    }
}

#[test]
fn invalid_filesystem_handles_are_refused_as_access_errors() {
    for (export, target) in [
        ("descriptor-handle", "[method]descriptor.stat"),
        (
            "directory-stream-handle",
            "[method]directory-entry-stream.read-directory-entry",
        ),
    ] {
        for replacement in [
            InvalidHandle::Foreign,
            InvalidHandle::Mistyped,
            InvalidHandle::Unscoped,
        ] {
            assert_invalid_handle(export, target, replacement);
        }
    }
}
