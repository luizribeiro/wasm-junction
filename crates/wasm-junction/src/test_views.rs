//! Typed views shared by the unit tests of calls, responses and middleware.

use crate::{TypeError, TypedCall, Val, Vals};

pub(crate) const NOTES: &str = "example:notes/notes@1.0.0";

/// `read: func(name: string) -> string`.
pub(crate) struct Read(pub(crate) String);

impl TypedCall for Read {
    type Output = String;
    const INTERFACE: &'static str = NOTES;
    const FUNCTION: &'static str = "read";

    fn from_vals(values: &[Val]) -> Result<Self, TypeError> {
        let [Val::String(name)] = values else {
            return Err(TypeError::new("expected one string"));
        };
        Ok(Self(name.clone()))
    }

    fn into_vals(self) -> Vals {
        vec![Val::from(self.0)]
    }

    fn __encode_output(value: String) -> Vals {
        vec![Val::from(value)]
    }

    fn __decode_output(values: &[Val]) -> Result<String, TypeError> {
        let [Val::String(text)] = values else {
            return Err(TypeError::new("expected one string"));
        };
        Ok(text.clone())
    }
}

/// `size: func() -> u32`, with a binding that encodes the size as text.
pub(crate) struct MisencodedSize;

impl TypedCall for MisencodedSize {
    type Output = u32;
    const INTERFACE: &'static str = NOTES;
    const FUNCTION: &'static str = "size";

    fn from_vals(_values: &[Val]) -> Result<Self, TypeError> {
        Ok(Self)
    }

    fn into_vals(self) -> Vals {
        Vec::new()
    }

    fn __encode_output(value: u32) -> Vals {
        vec![Val::from(value.to_string())]
    }

    fn __decode_output(values: &[Val]) -> Result<u32, TypeError> {
        let [Val::U32(size)] = values else {
            return Err(TypeError::new("expected one u32"));
        };
        Ok(*size)
    }
}
