use std::net::SocketAddr;

/// A host-resolved network destination associated with a socket-derived handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Address {
    /// An IP socket address used for bind, connect, accept, or datagram traffic.
    Ip(SocketAddr),
    /// A name carried by a name-lookup stream or one of its derived handles.
    Name(String),
}

/// Host-resolved addresses for socket-derived handle arguments.
///
/// Preview 2 and Preview 3 socket calls carry this fact when one or more handle arguments have an
/// associated bind, peer, datagram, or name-lookup address.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Addresses {
    /// Addresses in handle-argument order.
    pub values: Vec<Address>,
}

impl Addresses {
    /// Creates the socket fact for host-resolved addresses in handle-argument order.
    #[must_use]
    pub const fn new(values: Vec<Address>) -> Self {
        Self { values }
    }
}
