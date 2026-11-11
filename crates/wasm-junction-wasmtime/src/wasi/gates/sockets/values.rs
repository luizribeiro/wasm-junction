use wasmtime_wasi::p2::bindings::sockets::network::{
    ErrorCode, IpAddress, IpAddressFamily, IpSocketAddress, Ipv4SocketAddress, Ipv6SocketAddress,
};
use wasmtime_wasi::p2::bindings::sockets::tcp::ShutdownType;
use wasmtime_wasi::p2::bindings::sockets::udp::{IncomingDatagram, OutgoingDatagram};

use super::super::{FromVal, ToVal, WasiVal, shape};
use wasm_junction_core::{CallError, Val};

#[cfg(feature = "wasi-p3")]
pub(crate) fn encode_ip_address(address: std::net::IpAddr) -> Val {
    IpAddress::from(address).to_val()
}

#[expect(
    clippy::many_single_char_names,
    reason = "the names are positions in a fixed-size IPv6 address tuple"
)]
#[cfg(feature = "wasi-p3")]
pub(crate) fn decode_ip_address(value: Val) -> Result<std::net::IpAddr, CallError> {
    Ok(match IpAddress::from_val(value)? {
        IpAddress::Ipv4((a, b, c, d)) => std::net::Ipv4Addr::new(a, b, c, d).into(),
        IpAddress::Ipv6((a, b, c, d, e, f, g, h)) => {
            std::net::Ipv6Addr::new(a, b, c, d, e, f, g, h).into()
        }
    })
}

#[cfg(feature = "wasi-p3")]
pub(crate) fn encode_socket_address(address: std::net::SocketAddr) -> Val {
    IpSocketAddress::from(address).to_val()
}

#[cfg(feature = "wasi-p3")]
pub(crate) fn decode_socket_address(value: Val) -> Result<std::net::SocketAddr, CallError> {
    IpSocketAddress::from_val(value).map(Into::into)
}

macro_rules! enum_value {
    ($ty:ty { $($variant:ident => $name:literal),+ $(,)? }) => {
        impl From<$ty> for WasiVal {
            fn from(value: $ty) -> Self {
                Self(Val::Enum(
                    match value { $(<$ty>::$variant => $name),+ }.to_owned()
                ))
            }
        }

        impl TryFrom<WasiVal> for $ty {
            type Error = CallError;

            fn try_from(value: WasiVal) -> Result<Self, Self::Error> {
                let Val::Enum(value) = value.0 else { return Err(shape("enum")); };
                match value.as_str() {
                    $($name => Ok(Self::$variant),)+
                    _ => Err(shape(stringify!($ty))),
                }
            }
        }
    };
}

enum_value!(ErrorCode {
    Unknown => "unknown",
    AccessDenied => "access-denied",
    NotSupported => "not-supported",
    InvalidArgument => "invalid-argument",
    OutOfMemory => "out-of-memory",
    Timeout => "timeout",
    ConcurrencyConflict => "concurrency-conflict",
    NotInProgress => "not-in-progress",
    WouldBlock => "would-block",
    InvalidState => "invalid-state",
    NewSocketLimit => "new-socket-limit",
    AddressNotBindable => "address-not-bindable",
    AddressInUse => "address-in-use",
    RemoteUnreachable => "remote-unreachable",
    ConnectionRefused => "connection-refused",
    ConnectionReset => "connection-reset",
    ConnectionAborted => "connection-aborted",
    DatagramTooLarge => "datagram-too-large",
    NameUnresolvable => "name-unresolvable",
    TemporaryResolverFailure => "temporary-resolver-failure",
    PermanentResolverFailure => "permanent-resolver-failure",
});

enum_value!(IpAddressFamily { Ipv4 => "ipv4", Ipv6 => "ipv6" });

impl From<IpAddress> for WasiVal {
    fn from(address: IpAddress) -> Self {
        let (case, value) = match address {
            IpAddress::Ipv4(address) => (
                "ipv4",
                vec![address.0, address.1, address.2, address.3]
                    .into_iter()
                    .map(Val::U8)
                    .collect(),
            ),
            IpAddress::Ipv6(address) => (
                "ipv6",
                vec![
                    address.0, address.1, address.2, address.3, address.4, address.5, address.6,
                    address.7,
                ]
                .into_iter()
                .map(Val::U16)
                .collect(),
            ),
        };
        Self(Val::Variant {
            case: case.to_owned(),
            value: Some(Box::new(Val::Tuple(value))),
        })
    }
}

impl TryFrom<WasiVal> for IpAddress {
    type Error = CallError;

    #[expect(
        clippy::many_single_char_names,
        reason = "the names are positions in fixed-size IP address tuples"
    )]
    fn try_from(value: WasiVal) -> Result<Self, Self::Error> {
        let Val::Variant {
            case,
            value: Some(value),
        } = value.0
        else {
            return Err(shape("ip-address"));
        };
        let Val::Tuple(fields) = *value else {
            return Err(shape("ip-address tuple"));
        };
        match case.as_str() {
            "ipv4" => {
                let [a, b, c, d] = <[Val; 4]>::try_from(fields).map_err(|_| shape("ipv4"))?;
                Ok(Self::Ipv4((
                    u8::from_val(a)?,
                    u8::from_val(b)?,
                    u8::from_val(c)?,
                    u8::from_val(d)?,
                )))
            }
            "ipv6" => {
                let [a, b, c, d, e, f, g, h] =
                    <[Val; 8]>::try_from(fields).map_err(|_| shape("ipv6"))?;
                Ok(Self::Ipv6((
                    u16::from_val(a)?,
                    u16::from_val(b)?,
                    u16::from_val(c)?,
                    u16::from_val(d)?,
                    u16::from_val(e)?,
                    u16::from_val(f)?,
                    u16::from_val(g)?,
                    u16::from_val(h)?,
                )))
            }
            _ => Err(shape("ip-address case")),
        }
    }
}

impl From<Ipv4SocketAddress> for WasiVal {
    fn from(socket: Ipv4SocketAddress) -> Self {
        let address = Val::Tuple(
            [
                socket.address.0,
                socket.address.1,
                socket.address.2,
                socket.address.3,
            ]
            .into_iter()
            .map(Val::U8)
            .collect(),
        );
        Self(Val::Record(vec![
            ("port".to_owned(), socket.port.to_val()),
            ("address".to_owned(), address),
        ]))
    }
}

impl TryFrom<WasiVal> for Ipv4SocketAddress {
    type Error = CallError;

    fn try_from(value: WasiVal) -> Result<Self, Self::Error> {
        let Val::Record(fields) = value.0 else {
            return Err(shape("ipv4-socket-address"));
        };
        let [(_, port), (_, address)] =
            <[_; 2]>::try_from(fields).map_err(|_| shape("ipv4-socket-address fields"))?;
        let IpAddress::Ipv4(address) = IpAddress::from_val(Val::Variant {
            case: "ipv4".to_owned(),
            value: Some(Box::new(address)),
        })?
        else {
            return Err(shape("ipv4-address"));
        };
        Ok(Self {
            port: u16::from_val(port)?,
            address,
        })
    }
}

impl From<Ipv6SocketAddress> for WasiVal {
    fn from(socket: Ipv6SocketAddress) -> Self {
        let address = Val::Tuple(
            [
                socket.address.0,
                socket.address.1,
                socket.address.2,
                socket.address.3,
                socket.address.4,
                socket.address.5,
                socket.address.6,
                socket.address.7,
            ]
            .into_iter()
            .map(Val::U16)
            .collect(),
        );
        Self(Val::Record(vec![
            ("port".to_owned(), socket.port.to_val()),
            ("flow-info".to_owned(), socket.flow_info.to_val()),
            ("address".to_owned(), address),
            ("scope-id".to_owned(), socket.scope_id.to_val()),
        ]))
    }
}

impl TryFrom<WasiVal> for Ipv6SocketAddress {
    type Error = CallError;

    fn try_from(value: WasiVal) -> Result<Self, Self::Error> {
        let Val::Record(fields) = value.0 else {
            return Err(shape("ipv6-socket-address"));
        };
        let [(_, port), (_, flow_info), (_, address), (_, scope_id)] =
            <[_; 4]>::try_from(fields).map_err(|_| shape("ipv6-socket-address fields"))?;
        let IpAddress::Ipv6(address) = IpAddress::from_val(Val::Variant {
            case: "ipv6".to_owned(),
            value: Some(Box::new(address)),
        })?
        else {
            return Err(shape("ipv6-address"));
        };
        Ok(Self {
            port: u16::from_val(port)?,
            flow_info: u32::from_val(flow_info)?,
            address,
            scope_id: u32::from_val(scope_id)?,
        })
    }
}

impl From<IpSocketAddress> for WasiVal {
    fn from(address: IpSocketAddress) -> Self {
        let (case, value) = match address {
            IpSocketAddress::Ipv4(value) => ("ipv4", value.to_val()),
            IpSocketAddress::Ipv6(value) => ("ipv6", value.to_val()),
        };
        Self(Val::Variant {
            case: case.to_owned(),
            value: Some(Box::new(value)),
        })
    }
}

impl TryFrom<WasiVal> for IpSocketAddress {
    type Error = CallError;

    fn try_from(value: WasiVal) -> Result<Self, Self::Error> {
        match value.0 {
            Val::Variant {
                case,
                value: Some(value),
            } if case == "ipv4" => Ipv4SocketAddress::from_val(*value).map(Self::Ipv4),
            Val::Variant {
                case,
                value: Some(value),
            } if case == "ipv6" => Ipv6SocketAddress::from_val(*value).map(Self::Ipv6),
            _ => Err(shape("ip-socket-address")),
        }
    }
}

enum_value!(ShutdownType { Receive => "receive", Send => "send", Both => "both" });

impl From<IncomingDatagram> for WasiVal {
    fn from(datagram: IncomingDatagram) -> Self {
        Self(Val::Record(vec![
            ("data".to_owned(), datagram.data.to_val()),
            (
                "remote-address".to_owned(),
                datagram.remote_address.to_val(),
            ),
        ]))
    }
}

impl TryFrom<WasiVal> for IncomingDatagram {
    type Error = CallError;

    fn try_from(value: WasiVal) -> Result<Self, Self::Error> {
        let Val::Record(fields) = value.0 else {
            return Err(shape("incoming-datagram"));
        };
        let [(_, data), (_, remote_address)] =
            <[_; 2]>::try_from(fields).map_err(|_| shape("incoming-datagram fields"))?;
        Ok(Self {
            data: Vec::<u8>::from_val(data)?,
            remote_address: IpSocketAddress::from_val(remote_address)?,
        })
    }
}

impl From<OutgoingDatagram> for WasiVal {
    fn from(datagram: OutgoingDatagram) -> Self {
        Self(Val::Record(vec![
            ("data".to_owned(), datagram.data.to_val()),
            (
                "remote-address".to_owned(),
                datagram.remote_address.to_val(),
            ),
        ]))
    }
}

impl TryFrom<WasiVal> for OutgoingDatagram {
    type Error = CallError;

    fn try_from(value: WasiVal) -> Result<Self, Self::Error> {
        let Val::Record(fields) = value.0 else {
            return Err(shape("outgoing-datagram"));
        };
        let [(_, data), (_, remote_address)] =
            <[_; 2]>::try_from(fields).map_err(|_| shape("outgoing-datagram fields"))?;
        Ok(Self {
            data: Vec::<u8>::from_val(data)?,
            remote_address: Option::<IpSocketAddress>::from_val(remote_address)?,
        })
    }
}

list_value!(IncomingDatagram);
list_value!(OutgoingDatagram);

impl<T: ToVal> From<Result<T, ErrorCode>> for WasiVal {
    fn from(result: Result<T, ErrorCode>) -> Self {
        Self(Val::Result(match result {
            Ok(value) => Ok(Some(Box::new(value.to_val()))),
            Err(error) => Err(Some(Box::new(error.to_val()))),
        }))
    }
}

impl<T: FromVal> TryFrom<WasiVal> for Result<T, ErrorCode> {
    type Error = CallError;

    fn try_from(value: WasiVal) -> Result<Self, Self::Error> {
        match value.0 {
            Val::Result(Ok(Some(value))) => T::from_val(*value).map(Ok),
            Val::Result(Ok(None)) => T::from_val(Val::Tuple(Vec::new())).map(Ok),
            Val::Result(Err(Some(error))) => ErrorCode::from_val(*error).map(Err),
            _ => Err(shape("socket result")),
        }
    }
}
