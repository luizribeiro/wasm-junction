// Mirrors wasmtime-wasi-http's `default_send_request`, whose TLS roots are fixed to webpki-roots,
// so that a link's extra roots can be added. Re-compare it on every Wasmtime upgrade.
// TODO: delete this copy once wasmtime-wasi-http accepts a rustls `ClientConfig`
// (https://github.com/bytecodealliance/wasmtime/issues/8748).

use std::future::Future;
use std::io;
use std::sync::Arc;

use http::uri::{Authority, Scheme};
use http_body::Body;
use hyper::client::conn::http1::{Builder, SendRequest};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, TrustAnchor};
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use wasm_junction_core::WasiHttpSettings;
use wasmtime_wasi_http::Error;
use wasmtime_wasi_http::io::TokioIo;

trait Transport: AsyncRead + AsyncWrite + Send + Unpin + 'static {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> Transport for T {}

/// Opens the TCP connection, the TLS session for `https`, and the HTTP/1.1 handshake for `uri`.
///
/// The TLS session trusts the default roots plus the extra roots in `trust`. The returned future
/// drives the connection and must run until the response body ends.
pub(super) async fn connect<B>(
    uri: &http::Uri,
    trust: &WasiHttpSettings,
) -> Result<
    (
        SendRequest<B>,
        impl Future<Output = Result<(), Error>> + Send + 'static,
    ),
    Error,
>
where
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let authority = uri.authority().ok_or(Error::HttpRequestUriInvalid)?;
    let secure = uri.scheme() == Some(&Scheme::HTTPS);
    let port = authority
        .port_u16()
        .unwrap_or(if secure { 443 } else { 80 });
    let host = host(authority);
    let stream = TcpStream::connect((host, port))
        .await
        .map_err(Error::Connect)?;
    let stream: Box<dyn Transport> = if secure {
        let connector = TlsConnector::from(tls_config(trust)?);
        Box::new(
            connector
                .connect(ServerName::try_from(host)?.to_owned(), stream)
                .await
                .map_err(Error::Tls)?,
        )
    } else {
        Box::new(stream)
    };
    let (sender, connection) = Builder::new()
        .handshake(TokioIo::new(stream))
        .await
        .map_err(Error::from)?;
    Ok((
        sender,
        async move { connection.await.map_err(response_error) },
    ))
}

/// Maps a failure while the response is under way, so a stalled peer reads as a timeout.
pub(super) fn response_error(error: hyper::Error) -> Error {
    if error.is_timeout() {
        Error::HttpResponseTimeout
    } else {
        Error::from(error)
    }
}

fn tls_config(trust: &WasiHttpSettings) -> Result<Arc<ClientConfig>, Error> {
    let tls_error = |error| Error::Tls(io::Error::other(error));
    let roots = root_store(webpki_roots::TLS_SERVER_ROOTS, trust).map_err(tls_error)?;
    let provider = CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(tls_error)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Adds the link's extra roots to `defaults`, never in place of them.
fn root_store(
    defaults: &[TrustAnchor<'static>],
    trust: &WasiHttpSettings,
) -> Result<RootCertStore, rustls::Error> {
    let mut roots = RootCertStore {
        roots: defaults.to_vec(),
    };
    for der in trust.trust_roots() {
        roots.add(CertificateDer::from(der))?;
    }
    Ok(roots)
}

/// Returns the host to resolve and to verify, without the brackets of an IPv6 literal.
fn host(authority: &Authority) -> &str {
    let host = authority.host();
    host.strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
}

#[cfg(test)]
mod tests {
    use super::{host, root_store};
    use http::uri::Authority;
    use rcgen::{
        BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, Issuer, KeyPair,
    };
    use rustls::client::WebPkiServerVerifier;
    use rustls::client::danger::ServerCertVerifier;
    use rustls::pki_types::{CertificateDer, ServerName, TrustAnchor, UnixTime};
    use rustls::{CertificateError, Error};
    use std::net::{IpAddr, Ipv6Addr};
    use std::sync::Arc;
    use wasm_junction_core::WasiHttpSettings;

    fn certificate_authority(name: &str) -> CertifiedIssuer<'static, KeyPair> {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.distinguished_name.push(DnType::CommonName, name);
        CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap()
    }

    fn site_certificate(host: &str, issuer: &Issuer<'_, KeyPair>) -> CertificateDer<'static> {
        CertificateParams::new([host.to_owned()])
            .unwrap()
            .signed_by(&KeyPair::generate().unwrap(), issuer)
            .unwrap()
            .der()
            .clone()
    }

    fn anchors(authority: &CertifiedIssuer<'_, KeyPair>) -> Vec<TrustAnchor<'static>> {
        let only_authority = WasiHttpSettings::new().trust_root(authority.der().to_vec());
        root_store(&[], &only_authority).unwrap().roots
    }

    fn verify(
        defaults: &[TrustAnchor<'static>],
        trust: &WasiHttpSettings,
        site: &CertificateDer<'_>,
        host: &'static str,
    ) -> Result<(), Error> {
        let verifier = WebPkiServerVerifier::builder_with_provider(
            Arc::new(root_store(defaults, trust)?),
            Arc::new(rustls::crypto::ring::default_provider()),
        )
        .build()
        .unwrap();
        verifier
            .verify_server_cert(
                site,
                &[],
                &ServerName::try_from(host).unwrap(),
                &[],
                UnixTime::now(),
            )
            .map(|_| ())
    }

    #[test]
    fn extra_roots_add_to_the_default_set() {
        let public_ca = certificate_authority("Public Root CA");
        let test_ca = certificate_authority("Local Test CA");
        let defaults = anchors(&public_ca);
        let trust = WasiHttpSettings::new().trust_root(test_ca.der().to_vec());

        let public_site = site_certificate("notes.example.com", &public_ca);
        let local_site = site_certificate("localhost", &test_ca);

        assert!(verify(&defaults, &trust, &public_site, "notes.example.com").is_ok());
        assert!(verify(&defaults, &trust, &local_site, "localhost").is_ok());
        assert!(matches!(
            verify(
                &defaults,
                &WasiHttpSettings::new(),
                &local_site,
                "localhost"
            ),
            Err(Error::InvalidCertificate(CertificateError::UnknownIssuer))
        ));
    }

    #[test]
    fn a_malformed_extra_root_fails_the_root_store() {
        let trust = WasiHttpSettings::new().trust_root(b"not a certificate".to_vec());

        assert!(matches!(
            root_store(&[], &trust),
            Err(Error::InvalidCertificate(CertificateError::BadEncoding))
        ));
    }

    #[test]
    fn hosts_drop_the_port_and_ipv6_brackets() {
        let name = |authority| {
            ServerName::try_from(host(&Authority::from_static(authority)))
                .unwrap()
                .to_owned()
        };

        assert_eq!(
            name("notes.example.com:8443"),
            ServerName::try_from("notes.example.com").unwrap()
        );
        assert_eq!(
            name("[::1]:8443"),
            ServerName::from(IpAddr::V6(Ipv6Addr::LOCALHOST))
        );
    }
}
