//! Per-component WASI links implemented by the selected component engine.
//!
//! Nothing is linked by default. A component can use only the WASI capabilities configured on the
//! [`WasiProvider`] linked at its load site, and middleware observes every resulting WASI call.
//!
#![cfg_attr(
    not(feature = "wasi-http"),
    doc = "Outgoing HTTP is absent unless its feature is enabled:\n\n```compile_fail\nlet _ = wasm_junction::wasi::http::provider();\n```"
)]

use std::fmt;
use std::path::PathBuf;

use crate::__engine::WasiSettings;
use crate::Provided;

pub use crate::__engine::Access;

/// Typed filesystem facts available to middleware.
pub mod filesystem {
    pub use wasm_junction_core::wasi::filesystem::Preopen;
}

/// Typed socket facts available to middleware.
pub mod sockets {
    pub use wasm_junction_core::wasi::sockets::{Address, Addresses};
}

/// A configurable link to the selected engine's WASI implementation.
///
/// Build one with [`provider`], then pass it directly to [`crate::Load::link`],
/// [`crate::Reload::link`], or [`crate::Loaded::relink`]. Configuration is copied when this value
/// is cloned, so changing one clone does not change another. Environment variables, arguments,
/// directories, and raw sockets are absent until explicitly added.
///
/// The current settings are captured when a call into the linked component starts. Relinking a
/// [`WasiProvider`] therefore affects the next call into that component and never changes a call
/// already in flight.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct WasiProvider {
    settings: WasiSettings,
}

impl fmt::Debug for WasiProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let environment = self
            .settings
            .environment()
            .map(|(name, _)| name)
            .collect::<Vec<_>>();
        let preopens = self
            .settings
            .preopens()
            .map(|(_, guest_path, access)| (guest_path, access))
            .collect::<Vec<_>>();
        formatter
            .debug_struct("WasiProvider")
            .field("environment", &environment)
            .field("arguments", &self.settings.arguments().len())
            .field("preopens", &preopens)
            .field("sockets", &self.settings.sockets_enabled())
            .finish()
    }
}

impl WasiProvider {
    /// Makes one environment variable visible to the component linked to this provider.
    ///
    /// A later value for the same name replaces the earlier one.
    #[must_use]
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.settings = self.settings.env(name, value);
        self
    }

    /// Appends one argument visible to the linked component through `wasi:cli/environment`.
    #[must_use]
    pub fn arg(mut self, argument: impl Into<String>) -> Self {
        self.settings = self.settings.arg(argument);
        self
    }

    /// Makes a host directory visible only to the linked component at `guest_path`.
    ///
    /// ```
    /// use wasm_junction::wasi::{self, Access};
    ///
    /// let provider = wasi::provider().preopen("./notes", "/notes", Access::ReadOnly);
    /// # let _ = provider;
    /// ```
    #[must_use]
    pub fn preopen(
        mut self,
        host_path: impl Into<PathBuf>,
        guest_path: impl Into<String>,
        access: Access,
    ) -> Self {
        self.settings = self.settings.preopen(host_path, guest_path, access);
        self
    }

    /// Enables or disables raw TCP, UDP, and name lookup for the linked component.
    ///
    /// This capability is off by default. It does not grant outgoing HTTP; link
    /// `wasi::http::provider()` separately for the outgoing HTTP grant when the `wasi-http` feature
    /// is enabled.
    #[must_use]
    pub fn sockets(mut self, enabled: bool) -> Self {
        self.settings = self.settings.sockets(enabled);
        self
    }
}

impl From<WasiProvider> for Provided {
    fn from(provider: WasiProvider) -> Self {
        Self::wasi(provider.settings)
    }
}

/// Returns a link to the selected engine's WASI Preview 2 implementation.
///
/// Use this when components import WASI. Without it, loading such a component reports
/// [`LifecycleError::MissingImports`](crate::LifecycleError::MissingImports). An engine without
/// WASI reports [`LifecycleError::UnsupportedLink`](crate::LifecycleError::UnsupportedLink).
/// With the `wasi-p3` feature, the same link also provides the supported Preview 3 interfaces.
/// The component receives only the capabilities configured on this link, and every WASI call
/// passes through application middleware.
///
/// Middleware reads host-resolved context through [`crate::Call::facts`]. Filesystem descriptor
/// calls carry [`filesystem::Preopen`], whose guest paths follow descriptor-argument order with a
/// method receiver first. Paths opened beneath a preopen are lexical: `.` and `..` are collapsed,
/// but symlinks are not resolved. Socket-derived handles carry [`sockets::Addresses`] in
/// handle-argument order, including the lookup name for name-resolution streams. CLI calls carry
/// no additional facts. A call's arguments always contain exactly its declared WIT parameters.
///
/// The jco browser engine does not currently implement these WASI links.
///
/// ```
/// use wasm_junction::{App, Component, LifecycleError, wasi};
///
/// # async fn load(app: &App, component: Component) -> Result<(), LifecycleError> {
/// let loaded = app
///     .load("plugin", component)
///     .link(wasi::provider().env("MODE", "preview").arg("notes.txt"))
///     .await?;
/// # let _ = loaded;
/// # Ok(())
/// # }
/// ```
#[must_use]
pub fn provider() -> WasiProvider {
    WasiProvider::default()
}

#[cfg(test)]
mod tests {
    use super::{Access, provider};

    #[test]
    fn debug_hides_environment_values() {
        let provider = provider()
            .env("API_KEY", "secret-value")
            .arg("notes.txt")
            .preopen("ignored-host-path", "/notes", Access::ReadOnly)
            .sockets(true);

        let debug = format!("{provider:?}");

        assert!(debug.contains("API_KEY"));
        assert!(debug.contains("/notes"));
        assert!(debug.contains("ReadOnly"));
        assert!(!debug.contains("secret-value"));
        assert!(!debug.contains("ignored-host-path"));
    }
}

/// Outgoing HTTP support implemented by the selected component engine.
#[cfg(feature = "wasi-http")]
pub mod http {
    use crate::__engine::WasiHttpSettings;
    use crate::Provided;

    pub use wasm_junction_core::wasi::http::{Method, OutgoingRequest, Scheme};

    /// A configurable link to the selected engine's outgoing HTTP implementation.
    ///
    /// Build one with [`provider`], then pass it directly to [`crate::Load::link`],
    /// [`crate::Reload::link`], or [`crate::Loaded::relink`]. Like [`super::WasiProvider`], its
    /// settings belong to the component it is linked to, and a relink applies them from the next
    /// call into that component.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct HttpProvider {
        settings: WasiHttpSettings,
    }

    impl From<HttpProvider> for Provided {
        fn from(provider: HttpProvider) -> Self {
            Self::http(provider.settings)
        }
    }

    /// Returns a link to the selected engine's WASI outgoing HTTP implementation.
    ///
    /// Linking this provider is the component's outgoing HTTP grant. Use it together with
    /// [`super::provider`] for components that import `wasi:http/outgoing-handler@0.2.12` or, with
    /// the `wasi-p3` feature, `wasi:http/client@0.3.0`. Without this link, loading a component that
    /// imports `wasi:http` reports
    /// [`LifecycleError::MissingImports`](crate::LifecycleError::MissingImports). An engine without
    /// outgoing HTTP support returns
    /// [`LifecycleError::UnsupportedLink`](crate::LifecycleError::UnsupportedLink).
    /// Raw TCP, UDP, and name lookup are a separate capability, enabled with
    /// [`super::WasiProvider::sockets`], and are off by default.
    ///
    /// The declared arguments are the request and optional request-options for Preview 2
    /// `outgoing-handler.handle`, or the request for Preview 3 `client.send`. Middleware reads the
    /// method, optional scheme, optional authority, optional path-with-query, and raw headers from
    /// [`OutgoingRequest`]. It may edit that fact; the engine validates and applies the edited
    /// request before network I/O.
    ///
    /// ```
    /// use wasm_junction::{App, Component, LifecycleError, Loaded, wasi};
    ///
    /// # async fn load(app: &App, component: Component) -> Result<Loaded, LifecycleError> {
    /// app.load("client", component)
    ///     .link(wasi::provider())
    ///     .link(wasi::http::provider())
    ///     .await
    /// # }
    /// ```
    #[must_use]
    pub const fn provider() -> HttpProvider {
        HttpProvider {
            settings: WasiHttpSettings::new(),
        }
    }
}
