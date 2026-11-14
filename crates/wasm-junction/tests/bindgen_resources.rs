//! Generated host-resource binding surfaces.

#![forbid(unsafe_code)]

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use wasm_junction::__engine::{ImportDispatcher, InvocationContext, import_dispatcher};
use wasm_junction::__private::{Provider, provided};
use wasm_junction::{
    App, BoxFuture, Call, CallContext, CallError, CallErrorKind, Component, InputStream, Loaded,
    Middleware, Next, OutputStream, Provided, Resource, Response, TypedCall, Val, Vals,
};

wasm_junction::bindgen!({ path: "tests/fixtures/resources/wit" });

const PLUGIN_WIT: &str = r"
    package test:resource-plugin@1.0.0;
    interface client {
      use test:resources/resources@1.0.0.{host, session};
      open: func(user: string) -> session;
      profile: func(value: borrow<session>) -> string;
      new: func(value: borrow<session>) -> string;
      lookup: func(user: string) -> option<session>;
      consume: func(value: session) -> string;
      maybe: func(value: option<session>) -> option<session>;
      choose: func(value: result<session, string>) -> result<session, string>;
      make-host: func() -> host;
      consume-sessions: async func() -> list<string>;
      consume-stream: async func(values: stream<session>) -> list<string>;
    }
    world plugin { import test:resources/resources@1.0.0; export client; }
";

#[derive(Debug, PartialEq, Eq)]
struct SessionState(String);

struct DropProbe(Arc<AtomicUsize>);

#[derive(Default)]
struct Gate {
    paused: AtomicUsize,
    released: AtomicUsize,
    waker: Mutex<Option<Waker>>,
}

impl Gate {
    fn pause(&self) {
        self.released.store(0, Ordering::Relaxed);
        self.paused.store(1, Ordering::Relaxed);
    }

    async fn wait(&self) {
        std::future::poll_fn(|cx| {
            if self.paused.load(Ordering::Relaxed) == 0
                || self.released.load(Ordering::Relaxed) == 1
            {
                Poll::Ready(())
            } else {
                *self.waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await;
    }

    fn release(&self) {
        self.released.store(1, Ordering::Relaxed);
        if let Some(waker) = self.waker.lock().unwrap().take() {
            waker.wake();
        }
    }
}

impl Drop for DropProbe {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct ResourceHost {
    dropped: Mutex<Vec<String>>,
    default_drops: Arc<AtomicUsize>,
    stream_items: AtomicUsize,
    gate: Gate,
}

struct ObserveResourceItems(Arc<ResourceHost>);

impl Middleware for ObserveResourceItems {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let mut response = next.run(call).await?;
        if let Some(Val::Stream(stream)) = response.get()?.cloned() {
            let host = self.0.clone();
            response.set(Val::Stream(stream.map_items(move |item| {
                if matches!(item, Val::Resource(_)) {
                    host.stream_items.fetch_add(1, Ordering::Relaxed);
                }
                item
            })))?;
        }
        Ok(response)
    }
}

impl resources::Host for ResourceHost {
    type Session = SessionState;
    type Host_ = DropProbe;
    type Provider = ();

    fn session_new(&self, _cx: &CallContext, user: String) -> Result<SessionState, CallError> {
        Ok(SessionState(user))
    }

    async fn session_profile(
        &self,
        _cx: &CallContext,
        session: &SessionState,
    ) -> Result<String, CallError> {
        self.gate.wait().await;
        if session.0 == "refuse" {
            return Err(CallError::refused("profile is private"));
        }
        Ok(format!("profile:{}", session.0))
    }

    fn session_new_(&self, _cx: &CallContext, session: &SessionState) -> Result<String, CallError> {
        Ok(format!("new:{}", session.0))
    }

    fn session_lookup(
        &self,
        _cx: &CallContext,
        user: String,
    ) -> Result<Option<SessionState>, CallError> {
        Ok(Some(SessionState(user)))
    }

    fn consume(&self, _cx: &CallContext, value: SessionState) -> Result<String, CallError> {
        Ok(value.0)
    }

    fn maybe(
        &self,
        _cx: &CallContext,
        value: Option<SessionState>,
    ) -> Result<Option<SessionState>, CallError> {
        Ok(value)
    }

    fn choose(
        &self,
        _cx: &CallContext,
        value: Result<SessionState, String>,
    ) -> Result<Result<SessionState, String>, CallError> {
        Ok(value)
    }

    fn make_host(&self, _cx: &CallContext) -> Result<DropProbe, CallError> {
        Ok(DropProbe(self.default_drops.clone()))
    }

    fn sessions(&self, _cx: &CallContext) -> Result<OutputStream<SessionState>, CallError> {
        Ok(OutputStream::from_items([
            SessionState("Ada".to_owned()),
            SessionState("Grace".to_owned()),
        ]))
    }

    async fn consume_stream(
        &self,
        _cx: &CallContext,
        values: InputStream<SessionState>,
    ) -> Result<Vec<String>, CallError> {
        Ok(values
            .read_all()
            .await?
            .into_iter()
            .map(|value| value.0)
            .collect())
    }

    fn drop_session(&self, _cx: &CallContext, value: SessionState) -> Result<(), CallError> {
        if value.0 == "refuse-drop" {
            return Err(CallError::refused("session cannot be dropped"));
        }
        self.dropped.lock().unwrap().push(value.0);
        Ok(())
    }
}

#[test]
fn host_resources_use_associated_values_and_arc_forwarding() {
    let host = Arc::new(ResourceHost::default());
    let context = CallContext::for_test("plugin");
    let session = resources::Host::session_new(&host, &context, "Ada".to_owned()).unwrap();
    assert_eq!(
        support::block_on(resources::Host::session_profile(&host, &context, &session)).unwrap(),
        "profile:Ada"
    );
    assert_eq!(
        resources::Host::session_new_(&host, &context, &session).unwrap(),
        "new:Ada"
    );
    resources::Host::drop_session(&host, &context, session).unwrap();
    assert_eq!(*host.dropped.lock().unwrap(), ["Ada"]);
    let _provided = resources::provider(host);
}

#[test]
fn typed_surfaces_keep_resource_ids() {
    let resource = Resource::__owned(resources::INTERFACE, "session", 7);
    let call = resources::call::Consume {
        value: resource.clone(),
    };
    assert_eq!(call.into_vals(), [Val::Resource(resource.clone())]);
    assert_eq!(
        resources::Envelope::try_from(Val::from(resources::Envelope {
            value: resource.clone(),
        }))
        .unwrap()
        .value,
        resource
    );
}

#[test]
fn app_dispatch_maps_resource_values_and_stale_ids() {
    let host = Arc::new(ResourceHost::default());
    let app = resource_app(host.clone());
    let call = |function, args| {
        support::block_on(
            app.component
                .call(support::RESOURCE_BINDGEN_CLIENT, function, args),
        )
    };

    let session = one_resource(&call("open", vec![Val::from("Ada")]).unwrap());
    let borrowed = session.borrow();
    assert_eq!(
        call("profile", vec![Val::Resource(borrowed.clone())]).unwrap(),
        [Val::from("profile:Ada")]
    );
    assert_eq!(
        call("new", vec![Val::Resource(borrowed)]).unwrap(),
        [Val::from("new:Ada")]
    );

    let found = one_optional_resource(&call("lookup", vec![Val::from("Grace")]).unwrap());
    let found = one_optional_resource(
        &call(
            "maybe",
            vec![Val::Option(Some(Box::new(Val::Resource(found))))],
        )
        .unwrap(),
    );
    let found = one_result_resource(
        &call(
            "choose",
            vec![Val::Result(Ok(Some(Box::new(Val::Resource(found)))))],
        )
        .unwrap(),
    );
    assert_eq!(
        call("consume", vec![Val::Resource(found)]).unwrap(),
        [Val::from("Grace")]
    );

    drop_guest_resource(&app.component, session.clone()).unwrap();
    assert_eq!(*host.dropped.lock().unwrap(), ["Ada"]);
    let stale = session.borrow();
    let error = call("profile", vec![Val::Resource(stale)]).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Trap);
    assert!(error.to_string().contains("unknown resource"));

    let refused = one_resource(&call("open", vec![Val::from("refuse")]).unwrap());
    let error = call("profile", vec![Val::Resource(refused.borrow())]).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.to_string(), "profile is private");

    let refused_drop = one_resource(&call("open", vec![Val::from("refuse-drop")]).unwrap());
    let error = drop_guest_resource(&app.component, refused_drop).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.to_string(), "session cannot be dropped");

    let host_resource = one_resource(&call("make-host", Vec::new()).unwrap());
    drop_guest_resource(&app.component, host_resource).unwrap();
    assert_eq!(host.default_drops.load(Ordering::Relaxed), 1);
}

#[test]
fn component_link_routes_resource_drops_to_its_provider() {
    let host = Arc::new(ResourceHost::default());
    let app = App::builder()
        .__custom_engine(support::FakeEngine)
        .build()
        .unwrap();
    let bytes = support::component_bytes_from(
        &[
            (
                "resources.wit",
                include_str!("fixtures/resources/wit/package.wit"),
            ),
            ("plugin.wit", PLUGIN_WIT),
        ],
        "test:resource-plugin/plugin@1.0.0",
    );
    let component = support::block_on(
        app.load("plugin", Component::from_bytes(bytes).unwrap())
            .link(resources::provider(host.clone())),
    )
    .unwrap();

    let session = one_resource(
        &support::block_on(component.call(
            support::RESOURCE_BINDGEN_CLIENT,
            "open",
            vec![Val::from("Ada")],
        ))
        .unwrap(),
    );
    drop_guest_resource(&component, session).unwrap();

    assert_eq!(*host.dropped.lock().unwrap(), ["Ada"]);
}

#[test]
fn provided_clones_share_resource_tables() {
    let host = Arc::new(ResourceHost::default());
    let first = resources::provider(host.clone());
    let second = first.clone();
    let first_app = resource_app_with(first);
    let second_app = resource_app_with(second);

    let session = one_resource(
        &support::block_on(first_app.component.call(
            support::RESOURCE_BINDGEN_CLIENT,
            "open",
            vec![Val::from("Ada")],
        ))
        .unwrap(),
    );
    let borrowed = session.borrow();
    let profile = support::block_on(second_app.component.call(
        support::RESOURCE_BINDGEN_CLIENT,
        "profile",
        vec![Val::Resource(borrowed)],
    ))
    .unwrap();
    assert_eq!(profile, [Val::from("profile:Ada")]);

    drop_guest_resource(&second_app.component, session.clone()).unwrap();
    let error = drop_guest_resource(&first_app.component, session).unwrap_err();
    assert!(error.to_string().contains("unknown resource"));
    assert_eq!(*host.dropped.lock().unwrap(), ["Ada"]);
}

#[test]
fn generated_provider_rejects_the_wrong_resource_type() {
    let app = resource_app(Arc::new(ResourceHost::default()));
    let wrong = one_resource(&call_plugin(&app.component, "make-host", Vec::new()).unwrap());
    let error = call_plugin(
        &app.component,
        "profile",
        vec![Val::Resource(wrong.borrow())],
    )
    .unwrap_err();

    assert!(error.to_string().contains("/host"), "{error}");
    assert!(error.to_string().contains("/session"), "{error}");
}

#[test]
fn a_handle_without_an_issuer_never_reaches_a_provider() {
    let relinked = relinked_plugin();
    let forged = Resource::__borrowed(
        relinked.session.interface().to_owned(),
        relinked.session.name().to_owned(),
        relinked.session.id(),
    );

    let error = call_plugin(
        &relinked.plugin,
        "profile",
        vec![Val::Resource(forged.clone())],
    )
    .unwrap_err();
    let drop = drop_guest_resource(
        &relinked.plugin,
        Resource::__owned(
            forged.interface().to_owned(),
            forged.name().to_owned(),
            forged.id(),
        ),
    )
    .unwrap_err();

    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(error.to_string().contains("not issued"), "{error}");
    assert_eq!(drop.kind(), CallErrorKind::Unavailable);
    assert!(relinked.first.dropped.lock().unwrap().is_empty());
    assert!(relinked.second.dropped.lock().unwrap().is_empty());
}

#[test]
fn generated_provider_reports_resource_id_exhaustion() {
    let provider =
        resources::__provider_with_next_resource_id(Arc::new(ResourceHost::default()), u32::MAX);
    let app = resource_app_with(provider);
    let last = one_resource(
        &support::block_on(app.component.call(
            support::RESOURCE_BINDGEN_CLIENT,
            "open",
            vec![Val::from("Ada")],
        ))
        .unwrap(),
    );
    assert_eq!(last.id(), u32::MAX);

    let error = support::block_on(app.component.call(
        support::RESOURCE_BINDGEN_CLIENT,
        "open",
        vec![Val::from("Grace")],
    ))
    .unwrap_err();
    assert!(error.to_string().contains("is exhausted"), "{error}");
}

#[test]
fn resource_streams_use_host_values_and_reject_invalid_handles() {
    let host = Arc::new(ResourceHost::default());
    let app = resource_app(host.clone());
    let values = support::block_on(app.component.call(
        support::RESOURCE_BINDGEN_CLIENT,
        "consume-sessions",
        Vec::new(),
    ))
    .unwrap();
    assert_eq!(
        values,
        [Val::List(vec![Val::from("Ada"), Val::from("Grace")])]
    );
    assert_eq!(host.stream_items.load(Ordering::Relaxed), 2);

    let issued_host = one_resource(&call_plugin(&app.component, "make-host", Vec::new()).unwrap());
    for (resource, message) in [
        (
            Resource::__owned(resources::INTERFACE, "session", u32::MAX),
            "not issued by the provider",
        ),
        (issued_host, "expected resource"),
        (
            Resource::__owned("test:foreign/resources@1.0.0", "session", 0),
            "not issued by the provider",
        ),
    ] {
        let error = support::block_on(app.component.call(
            support::RESOURCE_BINDGEN_CLIENT,
            "consume-stream",
            vec![OutputStream::from_items([resource]).into()],
        ))
        .unwrap_err();
        assert_eq!(error.kind(), CallErrorKind::Trap);
        assert!(error.to_string().contains(message), "{error}");
    }
}

struct ResourceApp {
    component: Loaded,
}

fn drop_guest_resource(component: &Loaded, resource: Resource) -> Result<(), CallError> {
    ImportDispatcher::drop_resource(
        &*import_dispatcher(component).unwrap(),
        InvocationContext::default(),
        Arc::from(component.name()),
        resource,
    )
}

fn resource_app(host: Arc<ResourceHost>) -> ResourceApp {
    let observer = host.clone();
    resource_app_with_builder(
        App::builder()
            .__custom_engine(support::FakeEngine)
            .middleware(ObserveResourceItems(observer)),
        resources::provider(host),
    )
}

fn resource_app_with(provider: Provided) -> ResourceApp {
    resource_app_with_builder(
        App::builder().__custom_engine(support::FakeEngine),
        provider,
    )
}

fn resource_app_with_builder(
    builder: wasm_junction::AppBuilder,
    provider: Provided,
) -> ResourceApp {
    let app = builder.build().unwrap();
    ResourceApp {
        component: load_plugin(&app, "plugin", provider),
    }
}

fn load_plugin(app: &App, name: &str, provider: Provided) -> Loaded {
    support::block_on(
        app.load(name, Component::from_bytes(plugin_bytes()).unwrap())
            .link(provider),
    )
    .unwrap()
}

fn plugin_bytes() -> Vec<u8> {
    support::component_bytes_from(
        &[
            (
                "resources.wit",
                include_str!("fixtures/resources/wit/package.wit"),
            ),
            ("plugin.wit", PLUGIN_WIT),
        ],
        "test:resource-plugin/plugin@1.0.0",
    )
}

fn call_plugin(plugin: &Loaded, function: &str, args: Vals) -> Result<Vals, CallError> {
    support::block_on(plugin.call(support::RESOURCE_BINDGEN_CLIENT, function, args))
}

fn open_session(plugin: &Loaded, user: &str) -> Resource {
    one_resource(&call_plugin(plugin, "open", vec![Val::from(user)]).unwrap())
}

#[test]
fn resource_handle_bound_to_issuing_provider_after_relink() {
    let (first, second) = (
        Arc::new(ResourceHost::default()),
        Arc::new(ResourceHost::default()),
    );
    let app = App::builder()
        .__custom_engine(support::FakeEngine)
        .build()
        .unwrap();
    let second_keys = resources::provider(second.clone());
    let plugin = load_plugin(&app, "plugin", resources::provider(first.clone()));
    let other = load_plugin(&app, "other", second_keys.clone());
    let session = open_session(&plugin, "Ada");
    let other_session = open_session(&other, "Grace");
    assert_eq!(session.id(), other_session.id());

    plugin.relink(second_keys).unwrap();
    let error = call_plugin(&plugin, "profile", vec![Val::Resource(session.borrow())]).unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(
        error.to_string().contains("not issued by the provider"),
        "{error}"
    );
    drop_guest_resource(&plugin, session).unwrap();

    assert_eq!(*first.dropped.lock().unwrap(), ["Ada"]);
    assert!(second.dropped.lock().unwrap().is_empty());
    assert_eq!(
        call_plugin(
            &other,
            "profile",
            vec![Val::Resource(other_session.borrow())]
        )
        .unwrap(),
        [Val::from("profile:Grace")]
    );
}

/// A provider written without bindings, which hands out session ids and names streamed ones.
struct HandWrittenSessions;

impl Provider for HandWrittenSessions {
    fn call<'a>(
        &'a self,
        _cx: &'a CallContext,
        call: Call,
    ) -> BoxFuture<'a, Result<Response, CallError>> {
        Box::pin(async move {
            match call.function() {
                "[constructor]session" => Ok(call.respond_with(Some(Val::Resource(
                    Resource::__owned(resources::INTERFACE, "session", 7),
                )))?),
                "consume-stream" => {
                    let Val::Stream(mut stream) = call.args().get("values")?.clone() else {
                        return Err(CallError::trap("values is not a stream"));
                    };
                    let sessions = InputStream::<Resource>::from_handle(stream.take())?
                        .read_all()
                        .await?;
                    Ok(call.respond_with(Some(Val::List(
                        sessions
                            .iter()
                            .map(|session| Val::from(format!("session#{}", session.id())))
                            .collect(),
                    )))?)
                }
                function => Err(CallError::refused(format!("unexpected `{function}`"))),
            }
        })
    }
}

#[test]
fn a_hand_written_provider_reads_only_its_own_streamed_handles() {
    let host = Arc::new(ResourceHost::default());
    let app = App::builder()
        .__custom_engine(support::FakeEngine)
        .build()
        .unwrap();
    let plugin = load_plugin(
        &app,
        "plugin",
        provided(resources::INTERFACE, HandWrittenSessions),
    );
    let other = load_plugin(&app, "other", resources::provider(host.clone()));
    let own = open_session(&plugin, "Ada");
    let foreign = open_session(&other, "Grace");

    let names = call_plugin(
        &plugin,
        "consume-stream",
        vec![OutputStream::from_items([own]).into()],
    )
    .unwrap();
    let error = call_plugin(
        &plugin,
        "consume-stream",
        vec![OutputStream::from_items([foreign]).into()],
    )
    .unwrap_err();

    assert_eq!(names, [Val::List(vec![Val::from("session#7")])]);
    assert!(
        error.to_string().contains("not issued by the provider"),
        "{error}"
    );
    assert_eq!(*host.dropped.lock().unwrap(), ["Grace"]);
}

/// Rewrites each new session through a typed view or by value, or swaps in another handle.
enum RewriteSession {
    View,
    Value,
    Swap(Arc<Mutex<Option<Resource>>>),
}

impl Middleware for RewriteSession {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let constructs = call.function() == "[constructor]session";
        let mut response = next.run(call).await?;
        if !constructs {
            return Ok(response);
        }
        match self {
            Self::View => {
                if let Some(session) = response.view::<resources::call::ConstructorSession>()? {
                    response.set_view::<resources::call::ConstructorSession>(session)?;
                }
            }
            Self::Value => {
                if let Some(session) = response.get()?.cloned() {
                    response.set(session)?;
                }
            }
            Self::Swap(foreign) => {
                if let Some(session) = foreign.lock().unwrap().clone() {
                    response.set(Val::Resource(session))?;
                }
            }
        }
        Ok(response)
    }
}

fn rewriting_app(rewrite: RewriteSession) -> App {
    App::builder()
        .__custom_engine(support::FakeEngine)
        .middleware(rewrite)
        .build()
        .unwrap()
}

#[test]
fn a_rewritten_session_keeps_its_issuer() {
    for rewrite in [RewriteSession::View, RewriteSession::Value] {
        let host = Arc::new(ResourceHost::default());
        let plugin = load_plugin(&rewriting_app(rewrite), "plugin", resources::provider(host));
        let session = open_session(&plugin, "Ada");

        let profile = call_plugin(&plugin, "profile", vec![Val::Resource(session.borrow())]);

        assert_eq!(profile.unwrap(), [Val::from("profile:Ada")]);
    }
}

#[test]
fn a_session_swapped_in_from_another_provider_is_refused() {
    let foreign = Arc::new(Mutex::new(None));
    let app = rewriting_app(RewriteSession::Swap(foreign.clone()));
    let host = Arc::new(ResourceHost::default());
    let plugin = load_plugin(&app, "plugin", resources::provider(host.clone()));
    let other = load_plugin(&app, "other", resources::provider(host));
    *foreign.lock().unwrap() = Some(open_session(&other, "Grace"));

    let swapped = open_session(&plugin, "Ada");
    let error = call_plugin(&plugin, "profile", vec![Val::Resource(swapped.borrow())]).unwrap_err();

    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert!(
        error.to_string().contains("not issued by the provider"),
        "{error}"
    );
}

struct RelinkedPlugin {
    first: Arc<ResourceHost>,
    second: Arc<ResourceHost>,
    plugin: Loaded,
    session: Resource,
}

fn relinked_plugin() -> RelinkedPlugin {
    let (first, second) = (
        Arc::new(ResourceHost::default()),
        Arc::new(ResourceHost::default()),
    );
    let app = App::builder()
        .__custom_engine(support::FakeEngine)
        .build()
        .unwrap();
    let second_keys = resources::provider(second.clone());
    let plugin = load_plugin(&app, "plugin", resources::provider(first.clone()));
    let other = load_plugin(&app, "other", second_keys.clone());
    let session = open_session(&plugin, "Ada");
    open_session(&other, "Grace");
    plugin.relink(second_keys).unwrap();
    RelinkedPlugin {
        first,
        second,
        plugin,
        session,
    }
}

#[test]
fn streamed_handles_from_a_relinked_provider_are_refused() {
    let relinked = relinked_plugin();

    let error = call_plugin(
        &relinked.plugin,
        "consume-stream",
        vec![OutputStream::from_items([relinked.session]).into()],
    )
    .unwrap_err();

    assert!(
        error.to_string().contains("not issued by the provider"),
        "{error}"
    );
    assert_eq!(*relinked.first.dropped.lock().unwrap(), ["Ada"]);
    assert!(relinked.second.dropped.lock().unwrap().is_empty());
}

#[test]
fn owned_handle_refused_after_relink_is_dropped_at_its_issuer() {
    let relinked = relinked_plugin();

    let error = call_plugin(
        &relinked.plugin,
        "consume",
        vec![Val::Resource(relinked.session)],
    )
    .unwrap_err();

    assert_eq!(error.kind(), CallErrorKind::Unavailable);
    assert_eq!(*relinked.first.dropped.lock().unwrap(), ["Ada"]);
    assert!(relinked.second.dropped.lock().unwrap().is_empty());
}

#[test]
fn resource_cleanup_after_reload_or_unload_reaches_its_issuer() {
    const BARE_WIT: &str = r"
        package test:bare-plugin@1.0.0;
        interface client { ping: func() -> string; }
        world bare { export client; }
    ";
    let host = Arc::new(ResourceHost::default());
    let app = App::builder()
        .__custom_engine(support::FakeEngine)
        .build()
        .unwrap();
    let reloaded = load_plugin(&app, "reloaded", resources::provider(host.clone()));
    let unloaded = load_plugin(&app, "unloaded", resources::provider(host.clone()));
    let sessions = [
        (
            open_session(&reloaded, "Ada"),
            import_dispatcher(&reloaded).unwrap(),
        ),
        (
            open_session(&unloaded, "Grace"),
            import_dispatcher(&unloaded).unwrap(),
        ),
    ];

    let bare =
        support::component_bytes_from(&[("bare.wit", BARE_WIT)], "test:bare-plugin/bare@1.0.0");
    support::block_on(reloaded.reload(Component::from_bytes(bare).unwrap())).unwrap();
    support::block_on(unloaded.unload().force()).unwrap();
    for (session, imports) in sessions {
        imports
            .drop_resource(InvocationContext::default(), Arc::from("plugin"), session)
            .unwrap();
    }

    assert_eq!(*host.dropped.lock().unwrap(), ["Ada", "Grace"]);
}

#[test]
fn async_resource_borrows_release_the_table_lock() {
    use std::future::Future;

    let host = Arc::new(ResourceHost::default());
    let app = resource_app(host.clone());
    let session = one_resource(
        &support::block_on(app.component.call(
            support::RESOURCE_BINDGEN_CLIENT,
            "open",
            vec![Val::from("Ada")],
        ))
        .unwrap(),
    );
    host.gate.pause();
    let borrowed = session.borrow();
    let mut profile = std::pin::pin!(app.component.call(
        support::RESOURCE_BINDGEN_CLIENT,
        "profile",
        vec![Val::Resource(borrowed)],
    ));
    assert!(matches!(
        profile
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop())),
        Poll::Pending
    ));

    let lookup = support::block_on(app.component.call(
        support::RESOURCE_BINDGEN_CLIENT,
        "lookup",
        vec![Val::from("Grace")],
    ));
    assert!(lookup.is_ok());
    let error = support::block_on(app.component.call(
        support::RESOURCE_BINDGEN_CLIENT,
        "consume",
        vec![Val::Resource(session.clone())],
    ))
    .unwrap_err();
    assert!(error.to_string().contains("while it is borrowed"));

    host.gate.release();
    assert_eq!(
        support::block_on(profile).unwrap(),
        [Val::from("profile:Ada")]
    );
    assert_eq!(
        support::block_on(app.component.call(
            support::RESOURCE_BINDGEN_CLIENT,
            "consume",
            vec![Val::Resource(session)],
        ))
        .unwrap(),
        [Val::from("Ada")]
    );
}
fn one_resource(values: &[Val]) -> Resource {
    let [Val::Resource(resource)] = values else {
        panic!("expected resource")
    };
    resource.clone()
}

fn one_optional_resource(values: &[Val]) -> Resource {
    let [Val::Option(Some(value))] = values else {
        panic!("expected optional resource")
    };
    let Val::Resource(resource) = value.as_ref() else {
        panic!("expected optional resource")
    };
    resource.clone()
}

fn one_result_resource(values: &[Val]) -> Resource {
    let [Val::Result(Ok(Some(value)))] = values else {
        panic!("expected result resource")
    };
    let Val::Resource(resource) = value.as_ref() else {
        panic!("expected result resource")
    };
    resource.clone()
}
