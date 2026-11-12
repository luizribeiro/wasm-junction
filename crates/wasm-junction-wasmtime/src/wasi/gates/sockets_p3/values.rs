use std::net::{IpAddr, SocketAddr};

use wasm_junction_core::{CallError, Val};
use wasmtime::component::Resource;
use wasmtime_wasi::p3::bindings::sockets::{ip_name_lookup, types};

use super::{INTERFACE, TCP_SOCKET, TcpSocket, WasiVal, into_val, shape, try_from_val};
use crate::engine::StoreData;

macro_rules! variant_value {
    ($ty:ty { $($variant:ident => $name:literal),+; $other:ident => $other_name:literal }) => {
        impl From<$ty> for WasiVal {
            fn from(value: $ty) -> Self {
                type Value = $ty;
                let (case, value) = match value {
                    $(Value::$variant => ($name, None),)+
                    Value::$other(value) => ($other_name, Some(Box::new(into_val(value)))),
                };
                Self(Val::Variant { case: case.to_owned(), value })
            }
        }

        impl TryFrom<WasiVal> for $ty {
            type Error = CallError;

            fn try_from(value: WasiVal) -> Result<Self, Self::Error> {
                let Val::Variant { case, value } = value.0 else { return Err(shape("variant")); };
                match (case.as_str(), value) {
                    $(($name, None) => Ok(Self::$variant),)+
                    ($other_name, Some(value)) => try_from_val(*value).map(Self::$other),
                    _ => Err(shape(stringify!($ty))),
                }
            }
        }
    };
}

variant_value!(types::ErrorCode {
    AccessDenied => "access-denied", NotSupported => "not-supported",
    InvalidArgument => "invalid-argument", OutOfMemory => "out-of-memory",
    Timeout => "timeout", InvalidState => "invalid-state",
    AddressNotBindable => "address-not-bindable", AddressInUse => "address-in-use",
    RemoteUnreachable => "remote-unreachable", ConnectionRefused => "connection-refused",
    ConnectionBroken => "connection-broken", ConnectionReset => "connection-reset",
    ConnectionAborted => "connection-aborted", DatagramTooLarge => "datagram-too-large";
    Other => "other"
});

variant_value!(ip_name_lookup::ErrorCode {
    AccessDenied => "access-denied", InvalidArgument => "invalid-argument",
    NameUnresolvable => "name-unresolvable",
    TemporaryResolverFailure => "temporary-resolver-failure",
    PermanentResolverFailure => "permanent-resolver-failure";
    Other => "other"
});

enum_value!(types::IpAddressFamily { Ipv4 => "ipv4", Ipv6 => "ipv6" });

impl From<types::IpAddress> for WasiVal {
    fn from(address: types::IpAddress) -> Self {
        Self(super::super::sockets::values::encode_ip_address(
            IpAddr::from(address),
        ))
    }
}

impl TryFrom<WasiVal> for types::IpAddress {
    type Error = CallError;

    fn try_from(value: WasiVal) -> Result<Self, Self::Error> {
        super::super::sockets::values::decode_ip_address(value.0).map(Into::into)
    }
}

impl From<types::IpSocketAddress> for WasiVal {
    fn from(address: types::IpSocketAddress) -> Self {
        Self(super::super::sockets::values::encode_socket_address(
            SocketAddr::from(address),
        ))
    }
}

impl TryFrom<WasiVal> for types::IpSocketAddress {
    type Error = CallError;

    fn try_from(value: WasiVal) -> Result<Self, Self::Error> {
        super::super::sockets::values::decode_socket_address(value.0).map(Into::into)
    }
}

impl crate::stream_values::StreamValue for Resource<TcpSocket> {
    fn into_val(
        self,
        _ty: Option<&wasmtime::component::Type>,
        store: &mut wasmtime::StoreContextMut<'_, StoreData>,
    ) -> Result<Option<Val>, wasmtime::Error> {
        let invocation = store
            .data()
            .context
            .invocation_id()
            .ok_or_else(|| wasmtime::Error::msg("WASI call has no invocation id"))?;
        let id = self.rep();
        let address = types::HostTcpSocket::get_remote_address(
            &mut super::views::sockets(store.data_mut()),
            Resource::new_borrow(id),
        )
        .map_err(|error| wasmtime::Error::msg(error.to_string()))?;
        store
            .data_mut()
            .set_wasi_handle_context(id, into_val(address));
        let resource = wasm_junction_core::Resource::__owned_for_invocation(
            INTERFACE, TCP_SOCKET, id, invocation,
        );
        store
            .data_mut()
            .held_resources
            .insert_owned(resource.clone());
        Ok(Some(Val::Resource(resource)))
    }

    fn from_val(
        value: Option<Val>,
        _ty: Option<&wasmtime::component::Type>,
        store: &mut wasmtime::StoreContextMut<'_, StoreData>,
    ) -> Result<Self, wasmtime::Error> {
        let Some(Val::Resource(resource)) = value else {
            return Err(wasmtime::Error::new(CallError::refused(
                "expected tcp-socket stream item",
            )));
        };
        super::validate_owned_resource::<TcpSocket>(
            &resource,
            INTERFACE,
            TCP_SOCKET,
            store.data_mut(),
        )
        .map_err(wasmtime::Error::new)?;
        if store
            .data_mut()
            .held_resources
            .take_owned(&resource)
            .is_none()
        {
            return Err(wasmtime::Error::new(CallError::refused(format!(
                "resource `{}/{}` id {} is no longer owned by this invocation",
                resource.interface(),
                resource.name(),
                resource.id()
            ))));
        }
        Ok(Resource::new_own(resource.id()))
    }
}

list_value!(types::IpAddress);
