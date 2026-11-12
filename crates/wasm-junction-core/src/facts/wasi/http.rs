use std::fmt;

use super::super::{EditableFact, sealed};

/// An outgoing HTTP request method.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Method {
    /// `GET`.
    Get,
    /// `HEAD`.
    Head,
    /// `POST`.
    Post,
    /// `PUT`.
    Put,
    /// `DELETE`.
    Delete,
    /// `CONNECT`.
    Connect,
    /// `OPTIONS`.
    Options,
    /// `TRACE`.
    Trace,
    /// `PATCH`.
    Patch,
    /// An extension method.
    Other(String),
}

impl fmt::Display for Method {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Get => "GET",
            Self::Head => "HEAD",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
            Self::Connect => "CONNECT",
            Self::Options => "OPTIONS",
            Self::Trace => "TRACE",
            Self::Patch => "PATCH",
            Self::Other(value) => value,
        })
    }
}

/// An outgoing HTTP request scheme.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scheme {
    /// Plain HTTP.
    Http,
    /// HTTP over TLS.
    Https,
    /// An extension scheme.
    Other(String),
}

/// The request metadata sent by an outgoing HTTP call.
///
/// Preview 2 `outgoing-handler.handle`, Preview 3 `client.send`, and calls on handles derived from
/// their requests and responses carry this fact. Middleware edits made on a send call are
/// validated and applied before network I/O.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct OutgoingRequest {
    /// Request method.
    pub method: Method,
    /// Optional request scheme.
    pub scheme: Option<Scheme>,
    /// Optional authority.
    pub authority: Option<String>,
    /// Optional path and query.
    pub path_with_query: Option<String>,
    /// Request header names and raw values.
    pub headers: Vec<(String, Vec<u8>)>,
}

impl OutgoingRequest {
    /// Creates the metadata fact for an outgoing HTTP request.
    #[must_use]
    pub const fn new(
        method: Method,
        scheme: Option<Scheme>,
        authority: Option<String>,
        path_with_query: Option<String>,
        headers: Vec<(String, Vec<u8>)>,
    ) -> Self {
        Self {
            method,
            scheme,
            authority,
            path_with_query,
            headers,
        }
    }
}

impl sealed::Sealed for OutgoingRequest {}
impl EditableFact for OutgoingRequest {}
