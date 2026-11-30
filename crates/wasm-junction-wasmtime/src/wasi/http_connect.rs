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
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use wasmtime_wasi_http::Error;
use wasmtime_wasi_http::io::TokioIo;

trait Transport: AsyncRead + AsyncWrite + Send + Unpin + 'static {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> Transport for T {}

/// Opens the TCP connection, the TLS session for `https`, and the HTTP/1.1 handshake for `uri`.
///
/// The returned future drives the connection and must run until the response body ends.
pub(super) async fn connect<B>(
    uri: &http::Uri,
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
        let connector = TlsConnector::from(tls_config()?);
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

fn tls_config() -> Result<Arc<ClientConfig>, Error> {
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let provider = CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| Error::Tls(io::Error::other(error)))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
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
    use super::host;
    use http::uri::Authority;
    use rustls::pki_types::ServerName;
    use std::net::{IpAddr, Ipv6Addr};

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
