use super::super::{codec::value_codec, into_val, result_payload, shape, try_from_val};
use wasm_junction_core::{
    CallError, CallErrorKind, Resource as JunctionResource, ResourceOwnership, Val, Vals,
};
use wasmtime::component::Resource;

use crate::engine::StoreData;
use wasmtime_wasi_http::p2::bindings::http::types::{ErrorCode, HeaderError, Method, Scheme};

pub(super) trait HttpResource: 'static {
    const INTERFACE: &'static str;
    const NAME: &'static str;
}

value_codec!(
    pub(super) HttpVal,
    into_http_val,
    try_from_http_val
);

macro_rules! through_core_codec {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl From<$ty> for HttpVal {
                fn from(value: $ty) -> Self {
                    Self(into_val(value))
                }
            }

            impl TryFrom<HttpVal> for $ty {
                type Error = CallError;

                fn try_from(value: HttpVal) -> Result<Self, Self::Error> {
                    try_from_val(value.0)
                }
            }
        )+
    };
}

through_core_codec!(
    String,
    bool,
    u8,
    u16,
    u32,
    u64,
    Vec<u8>,
    Vec<Vec<u8>>,
    Vec<(String, Vec<u8>)>,
    (),
    ErrorCode,
    Method,
    Scheme,
    HeaderError,
);

impl<T> From<Option<T>> for HttpVal
where
    HttpVal: From<T>,
{
    fn from(value: Option<T>) -> Self {
        Self(Val::Option(
            value.map(|value| Box::new(into_http_val(value))),
        ))
    }
}

impl<T> TryFrom<HttpVal> for Option<T>
where
    T: TryFrom<HttpVal, Error = CallError>,
{
    type Error = CallError;

    fn try_from(value: HttpVal) -> Result<Self, Self::Error> {
        let Val::Option(value) = value.0 else {
            return Err(shape("option"));
        };
        value.map(|value| try_from_http_val(*value)).transpose()
    }
}

impl<T, E> From<Result<T, E>> for HttpVal
where
    HttpVal: From<T> + From<E>,
    T: 'static,
    E: 'static,
{
    fn from(result: Result<T, E>) -> Self {
        Self(Val::Result(match result {
            Ok(value) => Ok(result_payload::<T>(into_http_val(value))),
            Err(error) => Err(result_payload::<E>(into_http_val(error))),
        }))
    }
}

impl<T, E> TryFrom<HttpVal> for Result<T, E>
where
    T: TryFrom<HttpVal, Error = CallError>,
    E: TryFrom<HttpVal, Error = CallError>,
{
    type Error = CallError;

    fn try_from(value: HttpVal) -> Result<Self, Self::Error> {
        let Val::Result(result) = value.0 else {
            return Err(shape("result"));
        };
        match result {
            Ok(value) => {
                try_from_http_val(value.map_or_else(|| Val::Tuple(Vec::new()), |value| *value))
                    .map(Ok)
            }
            Err(value) => {
                try_from_http_val(value.map_or_else(|| Val::Tuple(Vec::new()), |value| *value))
                    .map(Err)
            }
        }
    }
}

impl<T: HttpResource> From<Resource<T>> for HttpVal {
    fn from(value: Resource<T>) -> Self {
        let resource = if value.owned() {
            JunctionResource::__owned(T::INTERFACE, T::NAME, value.rep())
        } else {
            JunctionResource::__borrowed(T::INTERFACE, T::NAME, value.rep())
        };
        Self(Val::Resource(resource))
    }
}

impl<T: HttpResource> TryFrom<HttpVal> for Resource<T> {
    type Error = CallError;

    fn try_from(value: HttpVal) -> Result<Self, Self::Error> {
        let Val::Resource(resource) = value.0 else {
            return Err(shape(T::NAME));
        };
        if resource.interface() != T::INTERFACE || resource.name() != T::NAME {
            return Err(shape(T::NAME));
        }
        Ok(match resource.ownership() {
            ResourceOwnership::Own => Self::new_own(resource.id()),
            ResourceOwnership::Borrow => Self::new_borrow(resource.id()),
        })
    }
}

pub(super) fn validate_borrowed<T: HttpResource>(
    value: &Val,
    store: &mut StoreData,
) -> Result<(), CallError> {
    let Val::Resource(resource) = value else {
        return Err(CallError::refused(format!("expected {} handle", T::NAME)));
    };
    let invocation = store
        .context
        .invocation_id()
        .ok_or_else(|| CallError::trap("WASI call has no invocation id"))?;
    wasm_junction_core::validate_resource_for_invocation(
        resource,
        T::INTERFACE,
        T::NAME,
        ResourceOwnership::Borrow,
        invocation,
    )?;
    store
        .wasi_table()
        .get(&Resource::<T>::new_borrow(resource.id()))
        .map_err(|_| CallError::refused(format!("unknown {} handle {}", T::NAME, resource.id())))?;
    Ok(())
}

pub(super) fn validate_owned<T: HttpResource>(
    resource: &JunctionResource,
    store: &mut StoreData,
) -> Result<(), CallError> {
    let invocation = store
        .context
        .invocation_id()
        .ok_or_else(|| CallError::trap("WASI call has no invocation id"))?;
    wasm_junction_core::validate_resource_for_invocation(
        resource,
        T::INTERFACE,
        T::NAME,
        ResourceOwnership::Own,
        invocation,
    )?;
    store
        .wasi_table()
        .get(&Resource::<T>::new_borrow(resource.id()))
        .map_err(|_| CallError::refused(format!("unknown {} handle {}", T::NAME, resource.id())))?;
    Ok(())
}

pub(super) fn finish_http<T>(outcome: Result<Vals, CallError>) -> wasmtime::Result<T>
where
    T: TryFrom<HttpVal, Error = CallError>,
{
    let values = outcome.map_err(wasmtime::Error::new)?;
    let [value] = <[Val; 1]>::try_from(values).map_err(|_| shape("one result"))?;
    try_from_http_val(value).map_err(wasmtime::Error::new)
}

pub(super) fn convert_header<T>(
    result: Result<T, wasmtime_wasi_http::p2::HeaderError>,
) -> Result<Result<T, HeaderError>, CallError> {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(error) => error
            .downcast()
            .map(Err)
            .map_err(|error| CallError::trap(error.to_string())),
    }
}

pub(super) fn convert_http<T>(
    result: Result<T, wasmtime_wasi_http::p2::HttpError>,
) -> Result<Result<T, ErrorCode>, CallError> {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(error) => error
            .downcast()
            .map(Err)
            .map_err(|error| CallError::trap(error.to_string())),
    }
}

pub(super) fn convert_plain<T, E>(
    result: wasmtime::Result<Result<T, E>>,
) -> Result<Result<T, E>, CallError> {
    result.map_err(|error| CallError::trap(error.to_string()))
}

pub(super) fn finish_result<T, E>(
    outcome: Result<Vals, CallError>,
    denied: E,
) -> wasmtime::Result<Result<T, E>>
where
    T: TryFrom<HttpVal, Error = CallError>,
    E: TryFrom<HttpVal, Error = CallError>,
{
    match outcome {
        Err(error) if error.kind() == CallErrorKind::Refused => Ok(Err(denied)),
        other => finish_http(other),
    }
}

macro_rules! gate_http {
    ($linker:ident, $name:literal, $method:path, $validate:ident,
     ($($arg:ident: $ty:ty),*) -> $ok:ty) => {
        gate_http!(@define $linker, $name, http, $method, $validate,
            ($($arg: $ty),*) -> $ok);
    };
    ($linker:ident, $name:literal, store, $method:path, $validate:ident,
     ($($arg:ident: $ty:ty),*) -> $ok:ty) => {
        gate_http!(@define $linker, $name, store, $method, $validate,
            ($($arg: $ty),*) -> $ok);
    };
    (@define $linker:ident, $name:literal, $view:ident, $method:path, $validate:ident,
     ($($arg:ident: $ty:ty),*) -> $ok:ty) => {
        $linker.instance(TYPES)?.func_wrap_async(
            $name,
            |mut store, ($($arg,)*): ($($ty,)*)| Box::new(async move {
                let invocation = store.data().context.invocation_id()
                    .ok_or_else(|| wasmtime::Error::msg("WASI call has no invocation id"))?;
                let args = scope_values(
                    vec![$(codec::into_http_val($arg)),*],
                    invocation,
                );
                let facts = handle_facts(&args, store.data()).map_err(wasmtime::Error::new)?;
                let real: Real = |mut store, args| Box::pin(async move {
                    $validate(&args, store.data_mut())?;
                    #[allow(unused_mut, unused_variables)]
                    let mut args = args.into_iter();
                    $(let $arg = codec::try_from_http_val::<$ty>(
                        args.next().ok_or_else(|| shape("another argument"))?
                    )?;)*
                    let value = $method(&mut views::$view(store.data_mut()) $(, $arg)*)
                        .map_err(|error| CallError::trap(error.to_string()))?;
                    let invocation = store.data().context.invocation_id()
                        .ok_or_else(|| CallError::trap("WASI call has no invocation id"))?;
                    Ok(scope_values(vec![codec::into_http_val(value)], invocation))
                });
                let outcome = trampoline::gate_with_facts(
                    &mut store, TYPES, $name, args, facts, real,
                ).await;
                Ok((codec::finish_http::<$ok>(outcome)?,))
            }),
        )?;
    };
}

pub(super) use gate_http;

macro_rules! gate_http_unit {
    ($linker:ident, $name:literal, $method:path, $validate:ident,
     ($($arg:ident: $ty:ty),*)) => {
        $linker.instance(TYPES)?.func_wrap_async(
            $name,
            |mut store, ($($arg,)*): ($($ty,)*)| Box::new(async move {
                let invocation = store.data().context.invocation_id()
                    .ok_or_else(|| wasmtime::Error::msg("WASI call has no invocation id"))?;
                let args = scope_values(
                    vec![$(codec::into_http_val($arg)),*],
                    invocation,
                );
                let facts = handle_facts(&args, store.data()).map_err(wasmtime::Error::new)?;
                let real: Real = |mut store, args| Box::pin(async move {
                    $validate(&args, store.data_mut())?;
                    let mut args = args.into_iter();
                    $(let $arg = codec::try_from_http_val::<$ty>(
                        args.next().ok_or_else(|| shape("another argument"))?
                    )?;)*
                    $method(&mut views::http(store.data_mut()) $(, $arg)*)
                        .map_err(|error| CallError::trap(error.to_string()))?;
                    Ok(Vec::new())
                });
                let values = trampoline::gate_with_facts(
                    &mut store, TYPES, $name, args, facts, real,
                )
                    .await
                    .map_err(wasmtime::Error::new)?;
                if !values.is_empty() {
                    return Err(wasmtime::Error::new(shape("no results")));
                }
                Ok(())
            }),
        )?;
    };
}

pub(super) use gate_http_unit;

macro_rules! gate_http_result {
    ($linker:ident, $name:literal, $method:path, $validate:ident, $convert:path, $denied:expr,
     ($($arg:ident: $ty:ty),*) -> Result<$ok:ty, $error:ty>) => {
        gate_http_result!(@define $linker, $name, http, $method, $validate, $convert, $denied,
            ($($arg: $ty),*) -> Result<$ok, $error>);
    };
    ($linker:ident, $name:literal, store, $method:path, $validate:ident, $convert:path, $denied:expr,
     ($($arg:ident: $ty:ty),*) -> Result<$ok:ty, $error:ty>) => {
        gate_http_result!(@define $linker, $name, store, $method, $validate, $convert, $denied,
            ($($arg: $ty),*) -> Result<$ok, $error>);
    };
    (@define $linker:ident, $name:literal, $view:ident, $method:path, $validate:ident,
     $convert:path, $denied:expr,
     ($($arg:ident: $ty:ty),*) -> Result<$ok:ty, $error:ty>) => {
        $linker.instance(TYPES)?.func_wrap_async(
            $name,
            |mut store, ($($arg,)*): ($($ty,)*)| Box::new(async move {
                let invocation = store.data().context.invocation_id()
                    .ok_or_else(|| wasmtime::Error::msg("WASI call has no invocation id"))?;
                let args = scope_values(
                    vec![$(codec::into_http_val($arg)),*],
                    invocation,
                );
                let facts = handle_facts(&args, store.data()).map_err(wasmtime::Error::new)?;
                let real: Real = |mut store, args| Box::pin(async move {
                    $validate(&args, store.data_mut())?;
                    #[allow(unused_mut, unused_variables)]
                    let mut args = args.into_iter();
                    $(let $arg = codec::try_from_http_val::<$ty>(
                        args.next().ok_or_else(|| shape("another argument"))?
                    )?;)*
                    let result = $convert($method(&mut views::$view(store.data_mut()) $(, $arg)*))?;
                    let invocation = store.data().context.invocation_id()
                        .ok_or_else(|| CallError::trap("WASI call has no invocation id"))?;
                    Ok(scope_values(vec![codec::into_http_val(result)], invocation))
                });
                let outcome = trampoline::gate_with_facts(
                    &mut store, TYPES, $name, args, facts, real,
                ).await;
                Ok((codec::finish_result::<$ok, $error>(outcome, $denied)?,))
            }),
        )?;
    };
}

pub(super) use gate_http_result;

macro_rules! gate_http_drop {
    ($linker:ident, $name:literal, $ty:ty, $method:path) => {
        $linker.instance(TYPES)?.resource_async(
            $name,
            wasmtime::component::ResourceType::host::<$ty>(),
            |mut store, id| {
                Box::new(async move {
                    let invocation =
                        store.data().context.invocation_id().ok_or_else(|| {
                            wasmtime::Error::msg("WASI drop has no invocation id")
                        })?;
                    let resource =
                        JunctionResource::__owned_for_invocation(TYPES, $name, id, invocation);
                    store.data().imports.emit(EngineEvent::ResourceDrop {
                        invocation,
                        resource: resource.clone(),
                    });
                    let real: Real = |mut store, args| {
                        Box::pin(async move {
                            validate_handle_contexts(&args, store.data())?;
                            let Some(Val::Resource(resource)) = args.first() else {
                                return Err(shape($name));
                            };
                            codec::validate_owned::<$ty>(resource, store.data_mut())?;
                            $method(
                                &mut views::http(store.data_mut()),
                                Resource::<$ty>::new_own(resource.id()),
                            )
                            .map_err(|error| CallError::trap(error.to_string()))?;
                            Ok(Vec::new())
                        })
                    };
                    let args = vec![Val::Resource(resource)];
                    let facts = handle_facts(&args, store.data()).map_err(wasmtime::Error::new)?;
                    let values = trampoline::gate_with_facts(
                        &mut store,
                        TYPES,
                        concat!("[drop]", $name),
                        args,
                        facts,
                        real,
                    )
                    .await
                    .map_err(wasmtime::Error::new)?;
                    if !values.is_empty() {
                        return Err(wasmtime::Error::new(shape("no results")));
                    }
                    store.data_mut().remove_wasi_handle_context(id);
                    Ok(())
                })
            },
        )?;
    };
}

pub(super) use gate_http_drop;
