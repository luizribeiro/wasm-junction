use http::Method;
use http::header::{HeaderName, HeaderValue};
use http::uri::{Authority, PathAndQuery, Scheme};
use wasm_junction_core::CallError;
use wasm_junction_core::wasi::http::{Method as FactMethod, OutgoingRequest, Scheme as FactScheme};

pub(super) struct ValidatedRequest {
    pub(super) method: Method,
    pub(super) scheme: Option<Scheme>,
    pub(super) authority: Option<Authority>,
    pub(super) path_with_query: Option<PathAndQuery>,
    pub(super) headers: Vec<(String, Vec<u8>)>,
}

pub(super) fn validate(request: &OutgoingRequest) -> Result<ValidatedRequest, CallError> {
    let method = match &request.method {
        FactMethod::Get => Method::GET,
        FactMethod::Head => Method::HEAD,
        FactMethod::Post => Method::POST,
        FactMethod::Put => Method::PUT,
        FactMethod::Delete => Method::DELETE,
        FactMethod::Connect => Method::CONNECT,
        FactMethod::Options => Method::OPTIONS,
        FactMethod::Trace => Method::TRACE,
        FactMethod::Patch => Method::PATCH,
        FactMethod::Other(value) => Method::from_bytes(value.as_bytes()).map_err(invalid)?,
    };
    let scheme = request
        .scheme
        .as_ref()
        .map(|scheme| match scheme {
            FactScheme::Http => Ok(Scheme::HTTP),
            FactScheme::Https => Ok(Scheme::HTTPS),
            FactScheme::Other(value) => value.parse().map_err(invalid),
        })
        .transpose()?;
    let authority = request
        .authority
        .as_ref()
        .map(|value| parse_authority(value))
        .transpose()?;
    let path_with_query = request
        .path_with_query
        .as_ref()
        .map(|value| parse_path_with_query(value))
        .transpose()?;
    for (name, value) in &request.headers {
        HeaderName::from_bytes(name.as_bytes()).map_err(invalid)?;
        HeaderValue::from_bytes(value).map_err(invalid)?;
    }
    Ok(ValidatedRequest {
        method,
        scheme,
        authority,
        path_with_query,
        headers: request.headers.clone(),
    })
}

fn parse_authority(value: &str) -> Result<Authority, CallError> {
    let has_port = match value.rfind(']') {
        Some(index) => value[index..].contains(':'),
        None => value.contains(':'),
    };
    let authority = value.parse::<Authority>().map_err(invalid)?;
    if has_port && authority.port_u16().is_none() {
        return Err(invalid(()));
    }
    Ok(authority)
}

fn parse_path_with_query(value: &str) -> Result<PathAndQuery, CallError> {
    if !(value.is_empty() || value.starts_with('/') || value.starts_with('?')) {
        return Err(invalid(()));
    }
    http::Uri::builder()
        .path_and_query(value)
        .build()
        .ok()
        .and_then(|uri| uri.path_and_query().cloned())
        .ok_or_else(|| invalid(()))
}

fn invalid(_error: impl std::fmt::Debug) -> CallError {
    CallError::refused("middleware produced invalid HTTP request metadata")
}
