use wasm_junction_core::{CallError, Val};

pub(super) trait ValueWrapper: Sized {
    fn new(value: Val) -> Self;
    fn into_inner(self) -> Val;
}

pub(super) fn into_wrapped<W, T>(value: T) -> Val
where
    W: ValueWrapper + From<T>,
{
    W::from(value).into_inner()
}

pub(super) fn try_from_wrapped<W, T>(value: Val) -> Result<T, CallError>
where
    W: ValueWrapper,
    T: TryFrom<W, Error = CallError>,
{
    T::try_from(W::new(value))
}

macro_rules! value_codec {
    ($visibility:vis $value:ident, $into:ident, $try_from:ident) => {
        $visibility struct $value(wasm_junction_core::Val);

        impl $crate::wasi::gates::codec::ValueWrapper for $value {
            fn new(value: wasm_junction_core::Val) -> Self {
                Self(value)
            }

            fn into_inner(self) -> wasm_junction_core::Val {
                self.0
            }
        }

        $visibility fn $into<T>(value: T) -> wasm_junction_core::Val
        where
            $value: From<T>,
        {
            $crate::wasi::gates::codec::into_wrapped::<$value, T>(value)
        }

        $visibility fn $try_from<T>(
            value: wasm_junction_core::Val,
        ) -> Result<T, wasm_junction_core::CallError>
        where
            T: TryFrom<$value, Error = wasm_junction_core::CallError>,
        {
            $crate::wasi::gates::codec::try_from_wrapped::<$value, T>(value)
        }
    };
}

pub(super) use value_codec;
