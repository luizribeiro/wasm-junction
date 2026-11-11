use super::super::{WasiVal, shape};
use wasm_junction_core::{CallError, Val};
use wasmtime_wasi_http::p2::bindings::http::types::HeaderError;

fn variant(case: &str) -> Val {
    Val::Variant {
        case: case.to_owned(),
        value: None,
    }
}

impl From<HeaderError> for WasiVal {
    fn from(error: HeaderError) -> Self {
        Self(variant(match error {
            HeaderError::InvalidSyntax => "invalid-syntax",
            HeaderError::Forbidden => "forbidden",
            HeaderError::Immutable => "immutable",
        }))
    }
}

impl TryFrom<WasiVal> for HeaderError {
    type Error = CallError;

    fn try_from(value: WasiVal) -> Result<Self, Self::Error> {
        let Val::Variant { case, value: None } = value.0 else {
            return Err(shape("header-error"));
        };
        match case.as_str() {
            "invalid-syntax" => Ok(Self::InvalidSyntax),
            "forbidden" => Ok(Self::Forbidden),
            "immutable" => Ok(Self::Immutable),
            _ => Err(shape("header-error case")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_error_round_trips() {
        assert!(matches!(
            HeaderError::try_from(WasiVal::from(HeaderError::Immutable)),
            Ok(HeaderError::Immutable)
        ));
    }
}
