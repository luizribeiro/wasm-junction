//! Build Rust applications out of WebAssembly components, with middleware on every call.
//!
//! You load components into an [`App`], link each of their imports to a host provider or to
//! another component, and call their exports. Every call between them, in either direction,
//! passes through your [`Middleware`], natively with Wasmtime and in the browser with jco.
//!
//! Use it when your application hosts plugins or is assembled from components, and you want to
//! see, change or refuse what they do. To run one component with no host policy, Wasmtime alone
//! is simpler.
//!
//! # Quick start
//!
//! A component imports `users` and exports `greeter`, both described in a WIT package:
//!
//! ```wit
//! package example:greeter@0.1.0;
//!
//! interface users {
//!   record user { name: string, language: string }
//!   lookup: func(id: u32) -> option<user>;
//! }
//!
//! interface greeter {
//!   greet: async func(id: u32) -> result<string, string>;
//! }
//!
//! world plugin {
//!   import users;
//!   export greeter;
//! }
//! ```
//!
//! [`bindgen!`] generates a typed provider for `users` and a typed handle for `greeter`. The host
//! implements the provider, links it to the component's import, and calls the export:
//!
//! ```standalone_crate
//! use wasm_junction::{App, CallContext, CallError, Component};
//!
//! wasm_junction::bindgen!({ path: "tests/fixtures/greeter/wit" });
//!
//! struct Users;
//!
//! impl users::Host for Users {
//!     fn lookup(&self, _cx: &CallContext, id: u32) -> Result<Option<users::User>, CallError> {
//!         Ok((id == 1).then(|| users::User {
//!             name: "Ada".to_owned(),
//!             language: "en".to_owned(),
//!         }))
//!     }
//! }
//!
//! async fn greet() -> Result<String, Box<dyn std::error::Error>> {
//!     let app = App::builder().build()?;
//!     let plugin = app
//!         .load("greeter", Component::from_file("greeter.wasm")?)
//!         .link(users::provider(Users))
//!         .await?;
//!     let greeting = plugin.get::<greeter::Greeter>()?.greet(1).await??;
//!     Ok(greeting)
//! }
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! #     #[cfg(feature = "wasmtime")]
//! #     {
//! #         let directory = std::env::temp_dir()
//! #             .join(format!("wasm-junction-quick-start-{}", std::process::id()));
//! #         std::fs::create_dir_all(&directory)?;
//! #         std::fs::write(directory.join("greeter.wasm"), wasm_junction_test_guests::GREETER)?;
//! #         std::env::set_current_dir(&directory)?;
//! #         let greeting = wasm_junction_test_guests::block_on(greet());
//! #         std::fs::remove_dir_all(&directory)?;
//! #         assert_eq!(greeting?, "Hello, Ada!");
//! #     }
//! #     Ok(())
//! # }
//! ```
//!
//! The `path` given to [`bindgen!`] is relative to your crate's `Cargo.toml`: here it names a
//! copy of the package kept in this repository. In your crate, save the package as
//! `wit/package.wit` and pass `path: "wit"`. The [greeter example] builds the same application
//! with its guest and a tracing middleware, ready to run.
//!
//! [greeter example]: https://github.com/luizribeiro/wasm-junction/tree/v0.1.0/examples/greeter
//!
//! # Linking
//!
//! Nothing is linked by default. A component reaches only what you link at its load site, and
//! the load fails with [`LifecycleError::MissingImports`] while one of its imports has no link.
//!
//! - [`Load::link`] links a host provider, such as the `users::provider(..)` that [`bindgen!`]
//!   generates for each imported interface.
//! - [`Load::link_component`] links imports to the exports of a component loaded earlier.
//! - [`wasi::provider()`] is a WASI link like any other; it needs the `wasi` feature, which is on
//!   by default. The component sees no environment variables, arguments, directories or sockets
//!   until you add them to it.
//! - [`Provided::unavailable`] links an interface your host doesn't serve. The component loads,
//!   and only the export calls that reach that interface fail, with
//!   [`CallErrorKind::Unavailable`].
//!
//! ```no_run
//! # #[cfg(feature = "wasi")]
//! use wasm_junction::{App, Component, wasi};
//!
//! # #[cfg(feature = "wasi")]
//! # async fn assemble(app: &App) -> Result<(), Box<dyn std::error::Error>> {
//! let translator = app
//!     .load("translator", Component::from_file("translator.wasm")?)
//!     .await?;
//! let writer = app
//!     .load("writer", Component::from_file("writer.wasm")?)
//!     .link_component(&translator)
//!     .link(wasi::provider().env("LANGUAGE", "pt"))
//!     .await?;
//! # let _ = writer;
//! # Ok(())
//! # }
//! # fn main() {}
//! ```
//!
//! With the `wasi-http` feature, [`wasi::http::provider()`] grants outgoing HTTP the same way.
//!
//! # Middleware
//!
//! Middleware sees every call: from the host into an export, from a component to a host
//! provider, between components, and into WASI. Register it with [`AppBuilder::middleware`]; the
//! first one registered runs outermost.
//!
//! - Read a call through the typed views [`bindgen!`] generates under each interface's `call`
//!   module, with [`Call::view`], and change it with [`Call::set_view`].
//! - Without bindings, read arguments by their WIT names with [`Call::args`] and change them with
//!   [`Call::args_mut`].
//! - [`Next::run`] returns a [`Response`]. Read it with [`Response::view`] or [`Response::get`],
//!   and rewrite it with [`Response::set_view`] or [`Response::set`].
//! - Answer a call without running the rest of the chain with [`Call::respond`], or refuse it
//!   with [`CallError::refused`].
//! - Observe loads, reloads and the end of each call with [`Middleware::event`].
//!
//! ```
//! use wasm_junction::{App, Call, CallError, Middleware, Next, Response};
//!
//! wasm_junction::bindgen!({ path: "tests/fixtures/greeter/wit" });
//!
//! use users::call::Lookup;
//!
//! /// Refuses lookups of user 0 and greets unknown users as guests.
//! struct Guard;
//!
//! impl Middleware for Guard {
//!     async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
//!         if call.view::<Lookup>()?.is_some_and(|lookup| lookup.id == 0) {
//!             return Err(CallError::refused("user 0 is reserved"));
//!         }
//!         let mut response = next.run(call).await?;
//!         let unknown_user = matches!(response.view::<Lookup>()?, Some(None));
//!         if unknown_user {
//!             let guest = users::User {
//!                 name: "guest".to_owned(),
//!                 language: "en".to_owned(),
//!             };
//!             response.set_view::<Lookup>(Some(guest))?;
//!         }
//!         Ok(response)
//!     }
//! }
//!
//! /// Logs every `id` argument, whatever the interface.
//! struct Audit;
//!
//! impl Middleware for Audit {
//!     async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
//!         if let Ok(id) = call.args().get_as::<u32>("id") {
//!             println!("{call} with id {id}");
//!         }
//!         next.run(call).await
//!     }
//! }
//!
//! # use wasm_junction::{CallContext, CallErrorKind, Component};
//! # use wasm_junction_test_guests::{GREETER, block_on};
//! # struct Users;
//! # impl users::Host for Users {
//! #     fn lookup(&self, _cx: &CallContext, id: u32) -> Result<Option<users::User>, CallError> {
//! #         Ok((id == 1).then(|| users::User {
//! #             name: "Ada".to_owned(),
//! #             language: "en".to_owned(),
//! #         }))
//! #     }
//! # }
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # #[cfg(feature = "wasmtime")]
//! # {
//! let app = App::builder().middleware(Audit).middleware(Guard).build()?;
//! #     let load = app.load("greeter", Component::from_bytes(GREETER)?);
//! #     let plugin = block_on(load.link(users::provider(Users)))?;
//! #     let greeter = plugin.get::<greeter::Greeter>()?;
//! #     assert_eq!(block_on(greeter.greet(1))?, Ok("Hello, Ada!".to_owned()));
//! #     assert_eq!(block_on(greeter.greet(2))?, Ok("Hello, guest!".to_owned()));
//! #     let refused = block_on(greeter.greet(0)).unwrap_err();
//! #     assert_eq!(refused.kind(), CallErrorKind::Refused, "{refused}");
//! # }
//! # Ok(())
//! # }
//! ```
//!
//! A caller can drop a call at any time, so middleware must be cancel-safe; see
//! [Cancellation](Middleware#cancellation).
//!
//! # Lifecycle
//!
//! A [`Loaded`] handle controls its component until you unload it; dropping the handle unloads
//! nothing.
//!
//! - [`Loaded::reload`] replaces the component while calls already inside it finish. Add links
//!   for new imports with [`Reload::link`] and [`Reload::link_component`].
//! - [`App::reload_all`] replaces several components at once, each [`Reload`] with its own links.
//! - [`Loaded::unload`] removes the component.
//! - [`Loaded::relink`] and [`Loaded::relink_component`] swap a link for the next call.
//!
//! Each step takes its own links: [`Load::link`] for a load, [`Reload::link`] for a replacement.
//!
//! A reload that removes an export, and an unload, fail with [`LifecycleError::InUse`] while
//! component links or live typed handles depend on the component, unless you choose
//! [`Reload::force`] or [`Unload::force`].
//!
//! # Engines
//!
//! [`AppBuilder::build`] picks the engine for the target, so the same application code runs in
//! both places:
//!
//! - natively, [Wasmtime](https://wasmtime.dev) runs components, with WASI;
//! - on `wasm32-unknown-unknown`, [jco](https://github.com/bytecodealliance/jco) runs them in
//!   the browser: Chromium, Firefox and Safari 27 or newer, which have JavaScript Promise
//!   Integration. It provides no WASI and refuses WASI links at load time.
//!
//! In the browser, at most 32 calls run at once by default. A call over the limit fails at once
//! with [`CallErrorKind::Unavailable`], after its middleware ran and before the guest runs. The
//! [`wasm-junction-jco`] documentation explains the limit.
//!
//! The facade re-exports each engine on its target, as [`wasmtime::WasmtimeEngine`] and
//! [`jco::JcoEngine`]. Only the browser engine has settings in 0.1, such as that limit: build a
//! [`jco::JcoEngine`] yourself and pass it to [`AppBuilder::engine`]. The native default needs
//! no setup, so an application that builds for both configures the browser engine under `cfg`.
//! The browser engine needs the `jco` feature and the `wasm32-unknown-unknown` target, which the
//! `cfg` names:
//!
//! ```
//! use std::num::NonZeroUsize;
//!
//! use wasm_junction::App;
//!
//! # fn main() -> Result<(), wasm_junction::BuildError> {
//! let builder = App::builder();
//! #[cfg(all(target_family = "wasm", target_os = "unknown"))]
//! let builder = builder.engine(
//!     wasm_junction::jco::JcoEngine::new().max_calls_in_flight(NonZeroUsize::new(64).unwrap()),
//! );
//! # #[cfg(feature = "wasmtime")]
//! let app = builder.build()?;
//! # #[cfg(feature = "wasmtime")]
//! # let _ = app;
//! # Ok(())
//! # }
//! ```
//!
//! [`wasm-junction-jco`]: https://docs.rs/wasm-junction-jco
//!
//! | Feature                | Default | Enables                                                                |
//! | ---------------------- | ------- | ---------------------------------------------------------------------- |
//! | `wasmtime`             | yes     | The Wasmtime engine on native targets.                                 |
//! | `parallel-compilation` | yes     | Wasmtime compiles on every core. Turn it off for steadier CPU use.     |
//! | `jco`                  | yes     | The jco engine on `wasm32-unknown-unknown`.                            |
//! | `wasi`                 | yes     | WASI Preview 2 on Wasmtime, linked with [`wasi::provider()`].          |
//! | `wasi-p3`              | no      | WASI Preview 3 interfaces on Wasmtime. Implies `wasi`.                 |
//! | `wasi-http`            | no      | Outgoing HTTP, linked with [`wasi::http::provider()`]. Implies `wasi`. |
//!
//! To turn off `parallel-compilation`, turn off the default features and list the ones you keep:
//!
//! ```toml
//! [dependencies]
//! wasm-junction = { version = "0.1", default-features = false, features = ["wasmtime", "jco", "wasi"] }
//! ```
//!
//! Without an engine for the target, [`AppBuilder::build`] fails with
//! [`BuildError::MissingEngine`].
//!
//! # Errors
//!
//! A failed call returns a [`CallError`]. Its [`kind`](CallError::kind) says what happened:
//!
//! | [`CallErrorKind`]                 | Meaning                                              |
//! | --------------------------------- | ---------------------------------------------------- |
//! | [`Trap`][kind-trap]               | The guest trapped, or the call failed while running. |
//! | [`Refused`][kind-refused]         | Middleware or a provider refused the call.           |
//! | [`Unavailable`][kind-unavailable] | Its target is gone, or the engine is at its limit.   |
//! | [`Cancelled`][kind-cancelled]     | The caller dropped the call, or a call enclosing it. |
//!
//! Loading and lifecycle steps fail with [`LifecycleError`], [`Loaded::get`] with
//! [`LookupError`], reading a component with [`ComponentError`], and building an app with
//! [`BuildError`].
//!
//! [kind-trap]: CallErrorKind::Trap
//! [kind-refused]: CallErrorKind::Refused
//! [kind-unavailable]: CallErrorKind::Unavailable
//! [kind-cancelled]: CallErrorKind::Cancelled
//!
//! # Design
//!
//! ## Guarantees
//!
//! Each of these is checked by the test suite.
//!
//! - **Nothing is linked by default.** A component reaches only what you link where you load it,
//!   and a load with an unlinked import fails before the component runs.
//! - **[Middleware](Middleware) sees every call.** Calls from the host to an export, from a
//!   component to the host, between components, and into WASI all go through the same
//!   dispatcher. A conformance suite checks the calls into, out of and between components on both
//!   engines, and WASI calls on the native engine, the only one that supplies WASI.
//! - **WASI starts empty.** A component sees no environment variables, arguments, directories or
//!   sockets until you [add them][`wasi::provider()`].
//! - **Calls are cancellable.** Dropping a call stops it on both engines, including the imports
//!   it is waiting on.
//! - **Reloads don't interrupt calls.** [Replacing a component](Loaded::reload) lets calls that
//!   already started finish on the old version.
//! - **The core is engine-neutral.** No Wasmtime, wasm-bindgen or JavaScript type appears in the
//!   public API, and the core builds for `wasm32-unknown-unknown`.
//!
//! ## Why middleware runs in the host
//!
//! Another way to intercept calls between components, which wasm-junction does not use, is
//! composition: a tool generates a wrapper component for each interface, and the wrapper is
//! composed in front of the component so that it relays the component's imports. wasm-junction
//! runs [middleware](AppBuilder::middleware) in the host instead:
//!
//! - It sees calls into a component's exports as well as calls out of its imports.
//! - wasm-junction owns the host on both engines, so middleware is written once, in Rust, and
//!   runs on both.
//! - wasm-junction owns the linker. An import can only be satisfied through the dispatcher, so
//!   middleware can't be bypassed.
//! - Middleware is ordinary Rust with direct access to the application's state, and there is no
//!   wrapper to generate for each interface.
//!
//! The trade-off is that middleware runs in the host process, outside the sandbox. A composed
//! wrapper keeps that code inside the sandbox, where a bug in it can't affect the host.
//!
//! # Examples
//!
//! Each example in the repository is self-contained, with its WIT, guests, host and README:
//!
//! - [`greeter`][ex-greeter]: a host provides users to a component that greets them.
//! - [`clock`][ex-clock]: middleware intercepts a guest's WASI clock and environment calls.
//! - [`files`][ex-files]: a guest reads only the directory it was given.
//! - [`http`][ex-http]: middleware sees an outgoing WASI HTTP request before it is sent.
//! - [`translate`][ex-translate]: one component's import is routed to either of two components.
//! - [`audit`][ex-audit]: host resources, byte streams and per-call data in one workflow.
//! - [`reload`][ex-reload]: a component is replaced while one of its calls is still running.
//! - [`streams`][ex-streams]: middleware redacts and filters streams.
//! - [`assistant`][ex-assistant]: an agent whose model, notes and web access are components.
//!
//! [ex-greeter]: https://github.com/luizribeiro/wasm-junction/tree/v0.1.0/examples/greeter
//! [ex-clock]: https://github.com/luizribeiro/wasm-junction/tree/v0.1.0/examples/clock
//! [ex-files]: https://github.com/luizribeiro/wasm-junction/tree/v0.1.0/examples/files
//! [ex-http]: https://github.com/luizribeiro/wasm-junction/tree/v0.1.0/examples/http
//! [ex-translate]: https://github.com/luizribeiro/wasm-junction/tree/v0.1.0/examples/translate
//! [ex-audit]: https://github.com/luizribeiro/wasm-junction/tree/v0.1.0/examples/audit
//! [ex-reload]: https://github.com/luizribeiro/wasm-junction/tree/v0.1.0/examples/reload
//! [ex-streams]: https://github.com/luizribeiro/wasm-junction/tree/v0.1.0/examples/streams
//! [ex-assistant]: https://github.com/luizribeiro/wasm-junction/tree/v0.1.0/examples/assistant
#![cfg_attr(feature = "wasi", doc = "[`wasi::provider()`]: crate::wasi::provider")]
#![cfg_attr(
    not(feature = "wasi"),
    doc = "[`wasi::provider()`]: https://docs.rs/wasm-junction/0.1.0/wasm_junction/wasi/fn.provider.html"
)]
#![cfg_attr(
    feature = "wasi-http",
    doc = "[`wasi::http::provider()`]: crate::wasi::http::provider"
)]
#![cfg_attr(
    all(feature = "wasmtime", not(target_family = "wasm")),
    doc = "[`wasmtime::WasmtimeEngine`]: crate::wasmtime::WasmtimeEngine"
)]
#![cfg_attr(
    not(all(feature = "wasmtime", not(target_family = "wasm"))),
    doc = "[`wasmtime::WasmtimeEngine`]: https://docs.rs/wasm-junction/0.1.0/wasm_junction/wasmtime/struct.WasmtimeEngine.html"
)]
#![cfg_attr(
    all(feature = "jco", target_family = "wasm", target_os = "unknown"),
    doc = "[`jco::JcoEngine`]: crate::jco::JcoEngine"
)]
#![cfg_attr(
    not(all(feature = "jco", target_family = "wasm", target_os = "unknown")),
    doc = "[`jco::JcoEngine`]: https://docs.rs/wasm-junction/0.1.0/wasm32-unknown-unknown/wasm_junction/jco/struct.JcoEngine.html"
)]
#![cfg_attr(
    not(feature = "wasi-http"),
    doc = "[`wasi::http::provider()`]: https://docs.rs/wasm-junction/0.1.0/wasm_junction/wasi/http/fn.provider.html"
)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod app;
mod app_engine;
mod call;
mod component;
mod context;
mod middleware;
mod provider;
mod response;
#[cfg(test)]
mod test_views;

/// Implementation details used by bindings generated with [`bindgen!`].
///
/// This module is not part of the public API and may change in any release.
///
/// ```compile_fail,E0432
/// use wasm_junction::Handle;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::ResourceTable;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::Provider;
/// ```
///
/// ```compile_fail,E0599
/// let _ = wasm_junction::Provided::new;
/// ```
///
/// ```compile_fail,E0599
/// let _ = wasm_junction::Resource::owned("example:notes/store@1.0.0", "note", 0);
/// ```
///
/// ```compile_fail,E0599
/// let _ = wasm_junction::Resource::borrowed("example:notes/store@1.0.0", "note", 0);
/// ```
#[doc(hidden)]
pub mod __private {
    pub use crate::app::{Handle, HostValues};
    pub use crate::provider::{Provider, provided, provided_with_signatures};
    pub use wasm_junction_core::{HostValueTable, ResourceTable};
}

/// Internal contracts between the facade and its selected engine.
///
/// This module is not part of the public API and may change in any release.
///
/// ```compile_fail,E0432
/// use wasm_junction::CompiledComponent;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::Engine;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::EngineEvent;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::ImportDispatcher;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::ImportTarget;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::InvocationContext;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::WASI_HTTP_PROVIDER_NAME;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::WASI_PROVIDER_NAME;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::Access;
/// ```
///
/// ```compile_fail,E0432
/// use wasm_junction::WasiSettings;
/// ```
#[doc(hidden)]
pub mod __engine {
    /// Returns type-only imports for engine and conformance checks.
    #[must_use]
    pub fn component_type_imports(component: &crate::Component) -> &[String] {
        component.type_imports()
    }

    /// Returns the dispatcher that serves a loaded component's guest imports.
    ///
    /// # Errors
    ///
    /// Returns [`LookupError::Unloaded`](crate::LookupError::Unloaded) once the component is
    /// unloaded.
    pub fn import_dispatcher(
        loaded: &crate::Loaded,
    ) -> Result<std::sync::Arc<dyn ImportDispatcher>, crate::LookupError> {
        loaded.import_dispatcher()
    }

    pub use wasm_junction_core::{
        Access, CompiledComponent, Engine, EngineCall, EngineCallParts, EngineEvent, EngineFacts,
        EngineTargetCall, ImportDispatcher, ImportTarget, InvocationContext, Liveness,
        WASI_HTTP_PROVIDER_NAME, WASI_PROVIDER_NAME, WasiHttpSettings, WasiSettings,
    };
}

#[cfg(feature = "wasi")]
pub mod wasi;

/// The Wasmtime engine, which runs components on native targets.
///
/// [`AppBuilder::build`] uses it natively, and it has no settings in 0.1, so applications
/// rarely name it. Passing one to [`AppBuilder::engine`] behaves like the default.
///
/// ```
/// use wasm_junction::wasmtime::WasmtimeEngine;
///
/// let engine = WasmtimeEngine::new()?;
/// # let _ = engine;
/// # Ok::<(), wasm_junction::EngineError>(())
/// ```
#[cfg(all(feature = "wasmtime", not(target_family = "wasm")))]
pub mod wasmtime {
    pub use wasm_junction_wasmtime::WasmtimeEngine;
}

/// The jco engine, which runs components in the browser.
///
/// [`AppBuilder::build`] uses it with its defaults. Build one yourself only to change its
/// settings, such as
/// [`JcoEngine::max_calls_in_flight`](jco::JcoEngine::max_calls_in_flight), and pass it to
/// [`AppBuilder::engine`].
#[cfg(all(feature = "jco", target_family = "wasm", target_os = "unknown"))]
pub mod jco {
    pub use wasm_junction_jco::JcoEngine;
}

pub use app::{
    App, AppBuilder, BuildError, InterfaceHandle, LifecycleError, Load, Loaded, LookupError,
    Reload, Unload,
};
pub use app_engine::AppEngine;
pub use call::{ArgError, ArgErrorKind, Args, ArgsMut, Call, Caller, TypedCall};
pub use component::{Component, ComponentError};
pub use context::CallContext;
pub use middleware::{Event, EventLink, InvocationOutcome, LinkTarget, Middleware, Next};
pub use provider::Provided;
pub use response::Response;
pub use wasm_junction_core::{
    BoxFuture, CallError, CallErrorKind, ChannelDirection, EditableFact, EngineError, Extensions,
    Facts, FutureHandle, GuestBacktrace, GuestFrame, HostBound, InputStream, InvocationId,
    MaybeSend, OutputStream, OutputStreamWriter, Resource, ResourceOwnership, Signature,
    StreamError, StreamHandle, TrapCode, TypeError, Val, ValType, Vals, interfaces_compatible,
};
/// Generates bindings for the interfaces of a local WIT package.
///
/// Each interface gets a module with a `Host` trait and a `provider(host)` function, to serve it
/// as an import, and a typed handle, to call it as an export. [Options](#options) at the end of
/// this page choose the package and the interfaces.
///
/// Generated WIT errors display enum and payload-free variant cases by their
/// kebab-case names. Variant payloads follow the case name, while record
/// errors display declaration-ordered `field: value` pairs. Values use
/// [`Display`](std::fmt::Display) when available and compact debug output otherwise.
///
/// Typed handles use the interface's `UpperCamelCase` name. When that name is reserved by the
/// generated surface, `Handle` is appended: `host` generates `host::HostHandle`, for example.
/// Function views use the function's `UpperCamelCase` name under the interface's `call` module;
/// resource functions flatten the resource and member names, such as `call::SessionProfile`.
/// Types remain directly under the interface module. Rust keywords become raw identifiers, and a
/// parameter named `cx` gains a trailing underscore.
///
/// A host provider accepts only resource handles that it issued itself, and each interface's
/// [`Provided`] is its own issuer. A host function whose parameter is a resource defined in
/// another host interface is therefore refused: every call passing such a handle fails with
/// [`CallErrorKind::Unavailable`], because a different provider issued it. Declare functions that
/// take a resource in the interface that defines it, for example as methods.
///
/// Typed handles pass the host's own values for resources that a host provider defines. A
/// method whose WIT function takes a `borrow<session>` lends an `&Arc<Session>`, one that takes
/// an `own<session>` gives a `Session`, and one that returns an `own<session>` returns a
/// `Session`. `Session` must be the type the provider keeps for that resource, its
/// `Host::Session`; another type fails the call with [`CallErrorKind::Refused`]. A value passed
/// in is filed in the table of the provider linked to the component, and a returned value is
/// taken from the table of the provider that issued it, so guests and middleware see only its
/// [`Resource`] id. A given value the guest neither returns nor drops is dropped at its provider
/// once, within the call; a lent value is never dropped there, and the guest can't keep it.
/// Resources inside options, results, lists or records still cross as [`Resource`] ids.
///
/// ```no_run
/// use std::sync::Arc;
///
/// // `host` defines `resource session`, and `client` exports
/// // `inspect: func(value: borrow<session>) -> string` and
/// // `round-trip: func(value: session) -> session`.
/// wasm_junction::bindgen!({ path: "tests/fixtures/app-hosted/wit" });
///
/// struct Sessions;
///
/// impl host::Host for Sessions {
///     type Session = String;
/// }
///
/// async fn run(app: wasm_junction::App) -> Result<(), Box<dyn std::error::Error>> {
///     let plugin = app
///         .load("plugin", wasm_junction::Component::from_file("plugin.wasm")?)
///         .link(host::provider(Sessions))
///         .await?
///         .get::<client::Client>()?;
///     let ada = Arc::new(String::from("Ada"));
///     let profile = plugin.inspect(&ada).await?;
///     let grace: String = plugin.round_trip(String::from("Grace")).await?;
///     println!("{profile}; {grace} is back");
///     Ok(())
/// }
/// # fn main() {}
/// ```
///
/// Generation fails when two interfaces, two types, two functions, or two cases, fields, or flags
/// map to the same Rust identifier. The diagnostic names both conflicting WIT items rather than
/// silently renaming either one.
///
/// Futures and streams nested beyond one `option` or `result` are rejected until their runtime
/// support is available.
///
/// ```compile_fail
/// wasm_junction::bindgen!({ path: "tests/fixtures/unsupported/wit" });
/// ```
pub use wasm_junction_macros::bindgen;
