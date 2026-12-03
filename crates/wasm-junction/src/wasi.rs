//! Per-component WASI links implemented by the selected component engine.
//!
//! Nothing is linked by default. A component can use only the WASI capabilities configured on the
//! [`WasiProvider`] linked at its load site, and middleware observes every resulting WASI call.
//!
//! WASI is native-only in 0.1: Wasmtime implements it and the browser engine does not. In the
//! browser, linking a WASI provider at a load, reload or relink fails with
//! [`LifecycleError::UnsupportedLink`](crate::LifecycleError::UnsupportedLink). Browser WASI is
//! tracked in [issue #20](https://github.com/luizribeiro/wasm-junction/issues/20).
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
    use std::fmt;
    use std::time::Duration;

    use rustls_pki_types::CertificateDer;
    use rustls_pki_types::pem::PemObject;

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

    impl HttpProvider {
        /// Trusts one more root certificate, given in DER, for the linked component's HTTPS
        /// requests.
        ///
        /// Use this when a component must reach a server whose certificate chains to a CA outside
        /// the engine's default roots: a local test server with its own CA, or a TLS-inspecting
        /// proxy. The root adds to the default set and never replaces it, so public servers still
        /// verify. It applies only to the component this provider is linked to. Junction never
        /// chooses or discovers roots itself.
        ///
        /// The Wasmtime engine honors these roots. In the browser, certificate trust belongs to the
        /// browser and the jco engine offers no outgoing HTTP link, so loading with any HTTP
        /// provider reports [`LifecycleError::UnsupportedLink`](crate::LifecycleError::UnsupportedLink)
        /// rather than ignoring the roots.
        ///
        /// ```
        /// use wasm_junction::{App, Component, Loaded, wasi};
        ///
        /// # async fn load(app: &App, component: Component, test_ca_der: Vec<u8>)
        /// #     -> Result<Loaded, Box<dyn std::error::Error>> {
        /// let http = wasi::http::provider().trust_root_der(test_ca_der)?;
        /// let loaded = app
        ///     .load("client", component)
        ///     .link(wasi::provider())
        ///     .link(http)
        ///     .await?;
        /// # Ok(loaded)
        /// # }
        /// ```
        ///
        /// # Errors
        ///
        /// Returns [`InvalidTrustRoot`] when `der` is not an X.509 certificate that can serve as a
        /// trust anchor.
        pub fn trust_root_der(mut self, der: impl Into<Vec<u8>>) -> Result<Self, InvalidTrustRoot> {
            let der = der.into();
            webpki::anchor_from_trusted_cert(&CertificateDer::from(der.as_slice()))
                .map_err(|error| InvalidTrustRoot(format!("not a usable certificate: {error}")))?;
            self.settings = self.settings.trust_root(der);
            Ok(self)
        }

        /// Trusts every certificate in a PEM bundle, such as a CA file, for the linked
        /// component's HTTPS requests.
        ///
        /// Each certificate is added as with [`HttpProvider::trust_root_der`]: on top of the
        /// default roots, never in place of them. Sections other than certificates, such as a
        /// private key in the same file, are skipped.
        ///
        /// ```
        /// use wasm_junction::{App, Component, Loaded, wasi};
        ///
        /// # async fn load(app: &App, component: Component)
        /// #     -> Result<Loaded, Box<dyn std::error::Error>> {
        /// let http = wasi::http::provider().trust_roots_pem(std::fs::read("test-ca.pem")?)?;
        /// let loaded = app
        ///     .load("client", component)
        ///     .link(wasi::provider())
        ///     .link(http)
        ///     .await?;
        /// # Ok(loaded)
        /// # }
        /// ```
        ///
        /// A bundle that is not valid PEM is refused before any component sees it:
        ///
        /// ```
        /// use wasm_junction::wasi;
        ///
        /// let truncated = "-----BEGIN CERTIFICATE-----\nMIIBszCCAVmgAwIBAgIU\n";
        /// assert!(wasi::http::provider().trust_roots_pem(truncated).is_err());
        /// ```
        ///
        /// # Errors
        ///
        /// Returns [`InvalidTrustRoot`] when the PEM text is malformed, holds no certificate, or
        /// holds a certificate that [`HttpProvider::trust_root_der`] refuses. No root from a
        /// refused bundle is added.
        pub fn trust_roots_pem(mut self, pem: impl AsRef<[u8]>) -> Result<Self, InvalidTrustRoot> {
            let mut found = false;
            for certificate in CertificateDer::pem_slice_iter(pem.as_ref()) {
                let certificate = certificate
                    .map_err(|error| InvalidTrustRoot(format!("malformed PEM: {error}")))?;
                self = self.trust_root_der(certificate.as_ref())?;
                found = true;
            }
            if found {
                Ok(self)
            } else {
                Err(InvalidTrustRoot(
                    "the PEM text holds no certificate".to_owned(),
                ))
            }
        }

        /// Caps how long each of the linked component's HTTP requests may wait to connect, for
        /// the first byte of the response, and between bytes of the response body.
        ///
        /// Use this to bound how long a link's requests can hang, even when the guest sets no
        /// timeouts or very long ones. HTTP request middleware sees the outgoing request but not
        /// its response body, so it cannot bound a body that stalls halfway; the ceiling does.
        ///
        /// A timeout the guest sets above `ceiling` is clamped to it, a shorter one still applies,
        /// and a timeout the guest leaves unset uses `ceiling`. Without a ceiling, unset timeouts
        /// use the engine's default. A zero ceiling times out every request as soon as it waits on
        /// the network. Calling this again replaces the previous ceiling.
        ///
        /// The ceiling applies only to the component this provider is linked to, and a relink
        /// applies it from the next call into that component. The Wasmtime engine enforces it. The
        /// jco engine offers no outgoing HTTP link, so loading with any HTTP provider reports
        /// [`LifecycleError::UnsupportedLink`](crate::LifecycleError::UnsupportedLink) rather than
        /// ignoring the ceiling.
        ///
        /// ```
        /// use std::time::Duration;
        /// use wasm_junction::{App, Component, Loaded, wasi};
        ///
        /// # async fn load(app: &App, component: Component)
        /// #     -> Result<Loaded, Box<dyn std::error::Error>> {
        /// let http = wasi::http::provider().timeout_ceiling(Duration::from_secs(30));
        /// let loaded = app
        ///     .load("client", component)
        ///     .link(wasi::provider())
        ///     .link(http)
        ///     .await?;
        /// # Ok(loaded)
        /// # }
        /// ```
        #[must_use]
        pub fn timeout_ceiling(mut self, ceiling: Duration) -> Self {
            self.settings = self.settings.timeout_ceiling(ceiling);
            self
        }
    }

    impl From<HttpProvider> for Provided {
        fn from(provider: HttpProvider) -> Self {
            Self::http(provider.settings)
        }
    }

    /// A trust root refused when configuring an [`HttpProvider`].
    ///
    /// The provider is not built, so a bad root never reaches a component.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct InvalidTrustRoot(String);

    impl fmt::Display for InvalidTrustRoot {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "invalid HTTPS trust root: {}", self.0)
        }
    }

    impl std::error::Error for InvalidTrustRoot {}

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

    #[cfg(test)]
    mod tests {
        use super::provider;

        #[test]
        fn der_bytes_that_are_not_a_certificate_are_refused() {
            let refused = provider()
                .trust_root_der(b"company proxy CA".to_vec())
                .unwrap_err();

            assert!(
                refused
                    .to_string()
                    .starts_with("invalid HTTPS trust root: not a usable certificate"),
                "{refused}"
            );
        }

        #[test]
        fn malformed_pem_is_refused() {
            let corrupted = "-----BEGIN CERTIFICATE-----\nnot*base64\n-----END CERTIFICATE-----\n";
            let truncated = "-----BEGIN CERTIFICATE-----\nMIIBszCCAVmgAwIBAgIU\n";

            for pem in [corrupted, truncated] {
                let refused = provider().trust_roots_pem(pem).unwrap_err();
                assert!(
                    refused
                        .to_string()
                        .starts_with("invalid HTTPS trust root: malformed PEM: "),
                    "{refused}"
                );
            }
        }

        #[test]
        fn pem_without_a_certificate_is_refused() {
            let key_only = "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n";

            for pem in ["", key_only] {
                assert_eq!(
                    provider().trust_roots_pem(pem).unwrap_err().to_string(),
                    "invalid HTTPS trust root: the PEM text holds no certificate"
                );
            }
        }
    }
}
