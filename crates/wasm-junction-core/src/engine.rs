use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use std::{error::Error, fmt};

use crate::{
    BoxFuture, CallError, EngineFacts, HostBound, InvocationContext, InvocationId, Resource,
    Signature, Vals,
};

/// Name shared by applications and engines for the built-in WASI provider.
pub const WASI_PROVIDER_NAME: &str = "WASI";

/// Name shared by applications and engines for the built-in WASI HTTP provider.
pub const WASI_HTTP_PROVIDER_NAME: &str = "WASI HTTP";

/// Filesystem access recorded on one component's WASI preopen link.
///
/// Use [`Access::ReadOnly`] for input trees and [`Access::ReadWrite`] when the component must
/// modify the preopened directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Allows reading files and metadata without modifying them.
    ReadOnly,
    /// Allows reading and modifying files, directories, and metadata.
    ReadWrite,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Preopen {
    host_path: PathBuf,
    guest_path: String,
    access: Access,
}

/// Engine-neutral settings carried by one component's WASI provider link.
///
/// Engine implementations read this when an invocation starts. Application code configures it
/// through `wasm_junction::wasi::provider()` rather than constructing this type directly. Nothing
/// from the host environment is visible unless it is added explicitly.
///
/// ```
/// use wasm_junction_core::WasiSettings;
///
/// let settings = WasiSettings::new()
///     .env("MODE", "preview")
///     .arg("notes.txt")
///     .preopen("./notes", "/notes", Access::ReadOnly)
///     .sockets(true);
/// # use wasm_junction_core::Access;
/// assert_eq!(settings.environment().collect::<Vec<_>>(), [("MODE", "preview")]);
/// assert_eq!(settings.arguments().collect::<Vec<_>>(), ["notes.txt"]);
/// assert_eq!(settings.preopens().count(), 1);
/// assert!(settings.sockets_enabled());
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WasiSettings {
    environment: BTreeMap<String, String>,
    arguments: Vec<String>,
    preopens: Vec<Preopen>,
    sockets: bool,
}

impl WasiSettings {
    /// Creates settings with no environment variables or arguments.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            environment: BTreeMap::new(),
            arguments: Vec::new(),
            preopens: Vec::new(),
            sockets: false,
        }
    }

    /// Makes one environment variable visible, replacing an earlier value for its name.
    #[must_use]
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.environment.insert(name.into(), value.into());
        self
    }

    /// Appends one argument visible through `wasi:cli/environment`.
    #[must_use]
    pub fn arg(mut self, argument: impl Into<String>) -> Self {
        self.arguments.push(argument.into());
        self
    }

    /// Makes a host directory visible at `guest_path` with the requested access.
    ///
    /// Preopens are per component and absent by default. Relative host paths are resolved by the
    /// engine when an invocation starts. The directory is opened fresh for every invocation, so a
    /// missing or unreadable host path traps the next call to that component.
    #[must_use]
    pub fn preopen(
        mut self,
        host_path: impl Into<PathBuf>,
        guest_path: impl Into<String>,
        access: Access,
    ) -> Self {
        self.preopens.push(Preopen {
            host_path: host_path.into(),
            guest_path: guest_path.into(),
            access,
        });
        self
    }

    /// Enables or disables raw TCP, UDP, and name lookup for the component.
    ///
    /// Socket access is disabled by default. Middleware remains responsible for policy such as
    /// allowed addresses.
    #[must_use]
    pub const fn sockets(mut self, enabled: bool) -> Self {
        self.sockets = enabled;
        self
    }

    /// Returns the configured environment variables in name order.
    #[must_use]
    pub fn environment(&self) -> impl ExactSizeIterator<Item = (&str, &str)> {
        self.environment
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    /// Returns the configured arguments in insertion order.
    #[must_use]
    pub fn arguments(&self) -> impl ExactSizeIterator<Item = &str> {
        self.arguments.iter().map(String::as_str)
    }

    /// Returns the configured preopens in insertion order.
    #[doc(hidden)]
    #[must_use]
    pub fn preopens(&self) -> impl ExactSizeIterator<Item = (&Path, &str, Access)> {
        self.preopens.iter().map(|preopen| {
            (
                preopen.host_path.as_path(),
                preopen.guest_path.as_str(),
                preopen.access,
            )
        })
    }

    /// Reports whether raw sockets and name lookup are enabled.
    #[must_use]
    pub const fn sockets_enabled(&self) -> bool {
        self.sockets
    }
}

/// Engine-neutral settings carried by one component's outgoing HTTP link.
///
/// Engine implementations read this when an invocation starts. Application code configures it
/// through `wasm_junction::wasi::http::provider()`, which checks each root before it reaches this
/// type. The default adds nothing to the engine's own certificate trust and leaves request
/// timeouts to the guest and the engine.
///
/// ```
/// use std::time::Duration;
/// use wasm_junction_core::WasiHttpSettings;
///
/// # let test_ca_der = vec![0x30, 0x82];
/// let settings = WasiHttpSettings::new()
///     .trust_root(test_ca_der.clone())
///     .timeout_ceiling(Duration::from_secs(30));
/// assert_eq!(settings.trust_roots().collect::<Vec<_>>(), [test_ca_der.as_slice()]);
/// assert_eq!(settings.request_timeout_ceiling(), Some(Duration::from_secs(30)));
/// ```
#[derive(Clone, Default, PartialEq, Eq)]
pub struct WasiHttpSettings {
    trust_roots: Vec<Vec<u8>>,
    timeout_ceiling: Option<Duration>,
}

impl fmt::Debug for WasiHttpSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WasiHttpSettings")
            .field("trust_roots", &self.trust_roots.len())
            .field("timeout_ceiling", &self.timeout_ceiling)
            .finish()
    }
}

impl WasiHttpSettings {
    /// Creates settings that add no trust roots and cap no timeouts.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            trust_roots: Vec::new(),
            timeout_ceiling: None,
        }
    }

    /// Adds one DER-encoded certificate that the engine trusts as an HTTPS root.
    ///
    /// Extra roots add to the engine's default set and never replace it. An engine that cannot
    /// add roots, because the platform owns certificate trust, refuses the link instead of
    /// ignoring them.
    #[must_use]
    pub fn trust_root(mut self, der: impl Into<Vec<u8>>) -> Self {
        self.trust_roots.push(der.into());
        self
    }

    /// Returns the extra DER-encoded trust roots in insertion order.
    #[must_use]
    pub fn trust_roots(&self) -> impl ExactSizeIterator<Item = &[u8]> {
        self.trust_roots.iter().map(Vec::as_slice)
    }

    /// Caps the connect, first-byte, and between-bytes timeouts of every request on the link.
    ///
    /// The engine clamps a longer timeout set by the guest to `ceiling` and uses `ceiling` for
    /// any timeout the guest leaves unset. A shorter guest timeout still applies. A zero ceiling
    /// times out every request as soon as it waits on the network. Calling this again replaces
    /// the previous ceiling. An engine that cannot enforce the ceiling refuses the link instead
    /// of ignoring it.
    #[must_use]
    pub const fn timeout_ceiling(mut self, ceiling: Duration) -> Self {
        self.timeout_ceiling = Some(ceiling);
        self
    }

    /// Returns the ceiling set by [`WasiHttpSettings::timeout_ceiling`], if any.
    #[must_use]
    pub const fn request_timeout_ceiling(&self) -> Option<Duration> {
        self.timeout_ceiling
    }
}

#[cfg(test)]
mod wasi_http_settings_tests {
    use super::WasiHttpSettings;
    use std::time::Duration;

    #[test]
    fn settings_start_empty_and_trust_roots_keep_their_order() {
        assert_eq!(WasiHttpSettings::new().trust_roots().len(), 0);
        assert_eq!(WasiHttpSettings::new().request_timeout_ceiling(), None);
        let settings = WasiHttpSettings::new()
            .trust_root(b"company proxy CA".to_vec())
            .trust_root(b"local test CA".to_vec());

        assert_eq!(
            settings.trust_roots().collect::<Vec<_>>(),
            [&b"company proxy CA"[..], &b"local test CA"[..]]
        );
        assert_eq!(
            format!("{settings:?}"),
            "WasiHttpSettings { trust_roots: 2, timeout_ceiling: None }"
        );
    }

    #[test]
    fn the_last_timeout_ceiling_wins_and_keeps_the_trust_roots() {
        let settings = WasiHttpSettings::new()
            .trust_root(b"company proxy CA".to_vec())
            .timeout_ceiling(Duration::from_secs(600))
            .timeout_ceiling(Duration::from_secs(30));

        assert_eq!(
            settings.request_timeout_ceiling(),
            Some(Duration::from_secs(30))
        );
        assert_eq!(settings.trust_roots().len(), 1);
        assert_eq!(
            format!("{settings:?}"),
            "WasiHttpSettings { trust_roots: 1, timeout_ceiling: Some(30s) }"
        );
    }
}

#[cfg(test)]
mod wasi_settings_tests {
    use super::{Access, WasiSettings};

    #[test]
    fn preopens_are_empty_by_default_and_keep_their_access() {
        assert_eq!(WasiSettings::new().preopens().len(), 0);
        let settings = WasiSettings::new().preopen("notes", "/notes", Access::ReadOnly);
        assert_eq!(
            settings.preopens().collect::<Vec<_>>(),
            [(std::path::Path::new("notes"), "/notes", Access::ReadOnly)]
        );
    }

    #[test]
    fn sockets_are_off_by_default_and_can_be_enabled() {
        assert!(!WasiSettings::new().sockets_enabled());
        assert!(WasiSettings::new().sockets(true).sockets_enabled());
    }
}

/// The direction bytes travel across a component boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelDirection {
    /// Bytes are produced by the host and consumed by a guest.
    HostToGuest,
    /// Bytes are produced by a guest and consumed by the host.
    GuestToHost,
}

/// An engine lifecycle event forwarded to application middleware.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineEvent {
    /// An engine-provided resource is about to be dropped.
    ResourceDrop {
        /// The invocation that owns the resource.
        invocation: InvocationId,
        /// The resource being dropped.
        resource: Resource,
    },
    /// A stream began crossing an engine boundary.
    ChannelOpen {
        /// The invocation whose call opened the channel.
        invocation: InvocationId,
        /// The opaque stream identifier.
        stream: u64,
        /// The direction bytes travel.
        direction: ChannelDirection,
    },
    /// A stream stopped crossing an engine boundary.
    ChannelClose {
        /// The invocation whose call opened the channel.
        invocation: InvocationId,
        /// The opaque stream identifier.
        stream: u64,
        /// The direction bytes traveled.
        direction: ChannelDirection,
    },
}

/// One engine-provided import entering the application middleware chain.
#[doc(hidden)]
pub struct EngineCall {
    context: InvocationContext,
    caller: Arc<str>,
    interface: Arc<str>,
    function: Arc<str>,
    args: Vals,
    facts: EngineFacts,
    target: Arc<dyn ImportTarget>,
}

/// The routing, values, facts, and target carried by an [`EngineCall`].
#[doc(hidden)]
pub type EngineCallParts = (
    InvocationContext,
    Arc<str>,
    Arc<str>,
    Arc<str>,
    Vals,
    EngineFacts,
    Arc<dyn ImportTarget>,
);

impl std::fmt::Debug for EngineCall {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EngineCall")
            .field("context", &self.context)
            .field("caller", &self.caller)
            .field("interface", &self.interface)
            .field("function", &self.function)
            .field("args", &self.args)
            .field("facts", &self.facts)
            .field("target", &"<import target>")
            .finish()
    }
}

impl EngineCall {
    /// Groups the routing, values, facts, and target for one engine import.
    #[must_use]
    pub fn new(
        context: InvocationContext,
        caller: Arc<str>,
        interface: Arc<str>,
        function: Arc<str>,
        args: Vals,
        facts: EngineFacts,
        target: Arc<dyn ImportTarget>,
    ) -> Self {
        Self {
            context,
            caller,
            interface,
            function,
            args,
            facts,
            target,
        }
    }

    /// Separates this call for application dispatch.
    #[must_use]
    pub fn into_parts(self) -> EngineCallParts {
        (
            self.context,
            self.caller,
            self.interface,
            self.function,
            self.args,
            self.facts,
            self.target,
        )
    }
}

/// The final values and fact envelope returned to an engine import target.
#[doc(hidden)]
#[derive(Debug)]
pub struct EngineTargetCall {
    context: InvocationContext,
    args: Vals,
    facts: EngineFacts,
}

impl EngineTargetCall {
    /// Creates the target call after middleware has run.
    #[must_use]
    pub const fn new(context: InvocationContext, args: Vals, facts: EngineFacts) -> Self {
        Self {
            context,
            args,
            facts,
        }
    }

    /// Separates the final target values and facts.
    #[must_use]
    pub fn into_parts(self) -> (InvocationContext, Vals, EngineFacts) {
        (self.context, self.args, self.facts)
    }
}

/// The engine-provided implementation at the end of an imported call's middleware chain.
pub trait ImportTarget: HostBound {
    /// Invokes the implementation with middleware's final arguments and host facts.
    fn call(&self, call: EngineTargetCall) -> BoxFuture<'static, Result<Vals, CallError>>;
}

/// A compiled component whose exports can be invoked by an application dispatcher.
///
/// Implement this in an engine crate. Each call must run in a fresh component instance.
pub trait CompiledComponent: HostBound {
    /// Returns every shared imported function signature.
    fn import_signatures(&self) -> Vec<Arc<Signature>> {
        Vec::new()
    }

    /// Returns every shared exported function signature.
    fn export_signatures(&self) -> Vec<Arc<Signature>>;

    /// Returns the shared signature of an imported function.
    fn import_signature(&self, interface: &str, function: &str) -> Option<Arc<Signature>> {
        let _ = (interface, function);
        None
    }

    /// Returns the shared signature of an exported function.
    fn export_signature(&self, interface: &str, function: &str) -> Option<Arc<Signature>> {
        let _ = (interface, function);
        None
    }

    /// Invokes one exported function, routing its imports through `imports`.
    fn call(
        &self,
        imports: Arc<dyn ImportDispatcher>,
        context: InvocationContext,
        component: Arc<str>,
        interface: Arc<str>,
        function: Arc<str>,
        args: Vals,
    ) -> BoxFuture<'_, Result<Vals, CallError>>;
}

/// The engine-facing route from a guest import back into an application dispatcher.
pub trait ImportDispatcher: HostBound {
    /// Invokes one imported function on behalf of `caller`.
    fn call(
        &self,
        context: InvocationContext,
        caller: Arc<str>,
        interface: Arc<str>,
        function: Arc<str>,
        args: Vals,
    ) -> BoxFuture<'_, Result<Vals, CallError>>;

    /// Invokes an engine-provided import through the application middleware chain.
    fn call_engine(&self, call: EngineCall) -> BoxFuture<'_, Result<Vals, CallError>>;

    /// Drops a host resource owned by `caller` without passing through call middleware.
    ///
    /// This is synchronous, like [`Resource`] drops at their provider, so an engine can release
    /// resources while it drops an abandoned call. It must not block or panic.
    ///
    /// # Errors
    ///
    /// Returns the provider's error, or an error when no provider issued `resource`.
    fn drop_resource(
        &self,
        context: InvocationContext,
        caller: Arc<str>,
        resource: Resource,
    ) -> Result<(), CallError>;

    /// Reports an engine lifecycle event to the application.
    fn emit(&self, _event: EngineEvent) {}
}

/// Compiles WebAssembly components for an application dispatcher.
///
/// Engines live in separate crates so applications choose their runtime explicitly.
pub trait Engine: HostBound {
    /// Returns the interfaces supplied by a named engine-provided link.
    ///
    /// Engine and facade crates must use a shared provider-name constant, such as
    /// [`WASI_PROVIDER_NAME`]. The application matches the returned versioned interface names
    /// semver-compatibly against guest imports. Return `None` when the engine does not implement
    /// the named provider so a component using that link is rejected while its load is checked.
    fn provider_interfaces(&self, _provider: &str) -> Option<&'static [&'static str]> {
        None
    }

    /// Compiles component bytes into a reusable execution plan.
    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>>;
}

/// A failure to compile component bytes for an engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineError(String);

impl EngineError {
    /// Creates a compilation error with an engine-provided diagnostic.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for EngineError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Error for EngineError {}
