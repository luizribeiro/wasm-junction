use std::error::Error;
use std::fmt::{self, Display};

use crate::{FutureHandle, Resource, ResourceOwnership, StreamHandle, ValType};

/// An engine-neutral representation of a plain WIT value.
///
/// Generated bindings convert their Rust types to and from this representation at call
/// boundaries. New framework value kinds may be added without a breaking change.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Val {
    /// A WIT `bool`.
    Bool(bool),
    /// A WIT `s8`.
    S8(i8),
    /// A WIT `u8`.
    U8(u8),
    /// A WIT `s16`.
    S16(i16),
    /// A WIT `u16`.
    U16(u16),
    /// A WIT `s32`.
    S32(i32),
    /// A WIT `u32`.
    U32(u32),
    /// A WIT `s64`.
    S64(i64),
    /// A WIT `u64`.
    U64(u64),
    /// A WIT `f32`.
    F32(f32),
    /// A WIT `f64`.
    F64(f64),
    /// A WIT `char`.
    Char(char),
    /// A WIT `string`.
    String(String),
    /// A WIT `list<u8>`.
    Bytes(Vec<u8>),
    /// A WIT `list`, in element order.
    List(Vec<Self>),
    /// A WIT `tuple`, in element order.
    Tuple(Vec<Self>),
    /// A WIT `record`, in field declaration order.
    Record(Vec<(String, Self)>),
    /// A WIT `variant` case with its optional payload.
    Variant {
        /// The case name from the WIT definition.
        case: String,
        /// The case payload, or `None` for a payload-free case.
        value: Option<Box<Self>>,
    },
    /// A WIT `enum` case name.
    Enum(String),
    /// The active names in a WIT `flags` value.
    Flags(Vec<String>),
    /// A WIT `option` payload.
    Option(Option<Box<Self>>),
    /// A WIT `result`, whose success and error payloads may each be absent.
    Result(Result<Option<Box<Self>>, Option<Box<Self>>>),
    /// A host-defined WIT resource handle.
    Resource(Resource),
    /// A WIT `stream<T>` handle, with a chunked representation for `stream<u8>`.
    Stream(StreamHandle),
    /// An invocation-scoped WIT `future<T>` handle.
    Future(FutureHandle),
}

/// A sequence of engine-neutral WIT values used for call arguments and results.
pub type Vals = Vec<Val>;

impl Val {
    /// Returns the owned resource handles in `values`, at any depth, in order.
    ///
    /// The app and engines use it to find the handles that must be dropped when values never
    /// reach their destination.
    #[doc(hidden)]
    #[must_use]
    pub fn __owned_resources(values: &[Self]) -> Vec<Resource> {
        let mut owned = Vec::new();
        collect_owned(values, &mut owned);
        owned
    }

    /// Checks that this value has the declared WIT type.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] with the nested value path at the first mismatch.
    pub fn check_type(&self, expected: &ValType) -> Result<(), TypeError> {
        self.check_type_at(expected, "value")
    }

    pub(crate) fn check_type_at(&self, expected: &ValType, path: &str) -> Result<(), TypeError> {
        self.check_type_inner(expected)
            .map_err(|mismatch| mismatch.at(path))
    }

    fn check_type_inner(&self, expected: &ValType) -> Result<(), ValueMismatch> {
        match (self, expected) {
            (Self::Bool(_), ValType::Bool)
            | (Self::S8(_), ValType::S8)
            | (Self::U8(_), ValType::U8)
            | (Self::S16(_), ValType::S16)
            | (Self::U16(_), ValType::U16)
            | (Self::S32(_), ValType::S32)
            | (Self::U32(_), ValType::U32)
            | (Self::S64(_), ValType::S64)
            | (Self::U64(_), ValType::U64)
            | (Self::F32(_), ValType::F32)
            | (Self::F64(_), ValType::F64)
            | (Self::Char(_), ValType::Char)
            | (Self::String(_), ValType::String)
            | (Self::Stream(_), ValType::Stream(_))
            | (Self::Future(_), ValType::Future(_)) => Ok(()),
            (Self::Bytes(_), ValType::List(item)) if **item == ValType::U8 => Ok(()),
            (Self::List(_), ValType::List(item)) if **item == ValType::U8 => Err(
                ValueMismatch::new("expected list<u8> bytes, found list values"),
            ),
            (Self::List(values), ValType::List(item)) => check_sequence(values, item),
            (Self::Bytes(_), ValType::List(_)) => Err(ValueMismatch::new(format!(
                "expected {expected}, found list<u8> bytes"
            ))),
            (Self::Tuple(values), ValType::Tuple(types)) => check_tuple(values, types),
            (Self::Record(values), ValType::Record(fields)) => check_record(values, fields),
            (Self::Variant { case, value }, ValType::Variant(cases)) => {
                check_variant(case, value.as_deref(), cases)
            }
            (Self::Enum(case), ValType::Enum(cases))
                if cases.iter().any(|name| name.as_ref() == case) =>
            {
                Ok(())
            }
            (Self::Enum(case), ValType::Enum(_)) => {
                Err(ValueMismatch::new(format!("unknown enum case `{case}`")))
            }
            (Self::Flags(active), ValType::Flags(names)) => {
                match active
                    .iter()
                    .find(|flag| !names.iter().any(|name| name.as_ref() == flag.as_str()))
                {
                    Some(flag) => Err(ValueMismatch::new(format!("unknown flag `{flag}`"))),
                    None => Ok(()),
                }
            }
            (Self::Option(value), ValType::Option(ty)) => value
                .as_deref()
                .map_or(Ok(()), |value| value.check_type_inner(ty)),
            (Self::Result(Ok(value)), ValType::Result { ok, .. }) => {
                check_optional(value.as_deref(), ok.as_deref()).map_err(|error| error.field("ok"))
            }
            (Self::Result(Err(value)), ValType::Result { err, .. }) => {
                check_optional(value.as_deref(), err.as_deref()).map_err(|error| error.field("err"))
            }
            (
                Self::Resource(resource),
                ValType::Resource {
                    interface,
                    name,
                    ownership,
                },
            ) => check_resource(resource, interface, name, *ownership),
            _ => Err(ValueMismatch::new(format!(
                "expected {expected}, found {}",
                self.kind()
            ))),
        }
    }

    const fn kind(&self) -> &'static str {
        match self {
            Self::Bool(_) => "bool",
            Self::S8(_) => "s8",
            Self::U8(_) => "u8",
            Self::S16(_) => "s16",
            Self::U16(_) => "u16",
            Self::S32(_) => "s32",
            Self::U32(_) => "u32",
            Self::S64(_) => "s64",
            Self::U64(_) => "u64",
            Self::F32(_) => "f32",
            Self::F64(_) => "f64",
            Self::Char(_) => "char",
            Self::String(_) => "string",
            Self::Bytes(_) | Self::List(_) => "list",
            Self::Tuple(_) => "tuple",
            Self::Record(_) => "record",
            Self::Variant { .. } => "variant",
            Self::Enum(_) => "enum",
            Self::Flags(_) => "flags",
            Self::Option(_) => "option",
            Self::Result(_) => "result",
            Self::Resource(_) => "resource",
            Self::Stream(_) => "stream",
            Self::Future(_) => "future",
        }
    }
}

fn check_optional(value: Option<&Val>, expected: Option<&ValType>) -> Result<(), ValueMismatch> {
    match (value, expected) {
        (Some(value), Some(expected)) => value.check_type_inner(expected),
        (None, None) => Ok(()),
        (Some(_), None) => Err(ValueMismatch::new("unexpected payload")),
        (None, Some(_)) => Err(ValueMismatch::new("missing payload")),
    }
}

fn check_sequence(values: &[Val], item: &ValType) -> Result<(), ValueMismatch> {
    values.iter().enumerate().try_for_each(|(index, value)| {
        value
            .check_type_inner(item)
            .map_err(|error| error.index(index))
    })
}

fn check_tuple(values: &[Val], types: &[ValType]) -> Result<(), ValueMismatch> {
    if values.len() != types.len() {
        return Err(ValueMismatch::new(format!(
            "expected tuple with {} fields, found {}",
            types.len(),
            values.len()
        )));
    }
    values
        .iter()
        .zip(types)
        .enumerate()
        .try_for_each(|(index, (value, ty))| {
            value
                .check_type_inner(ty)
                .map_err(|error| error.index(index))
        })
}

fn check_record(
    values: &[(String, Val)],
    fields: &[(std::sync::Arc<str>, ValType)],
) -> Result<(), ValueMismatch> {
    if values.len() != fields.len() {
        return Err(ValueMismatch::new(format!(
            "expected record with {} fields, found {}",
            fields.len(),
            values.len()
        )));
    }
    values
        .iter()
        .zip(fields)
        .try_for_each(|((name, value), (expected_name, ty))| {
            if name.as_str() != expected_name.as_ref() {
                return Err(ValueMismatch::new(format!(
                    "expected field `{expected_name}`, found `{name}`"
                )));
            }
            value
                .check_type_inner(ty)
                .map_err(|error| error.field(name))
        })
}

fn check_variant(
    case: &str,
    value: Option<&Val>,
    cases: &[(std::sync::Arc<str>, Option<ValType>)],
) -> Result<(), ValueMismatch> {
    let (_, payload) = cases
        .iter()
        .find(|(name, _)| name.as_ref() == case)
        .ok_or_else(|| ValueMismatch::new(format!("unknown variant case `{case}`")))?;
    check_optional(value, payload.as_ref()).map_err(|error| error.field(case))
}

fn check_resource(
    resource: &Resource,
    interface: &str,
    name: &str,
    ownership: crate::ResourceOwnership,
) -> Result<(), ValueMismatch> {
    if !resource.__has_type(interface, name) {
        return Err(ValueMismatch::new(format!(
            "resource `{}/{}` does not match `{interface}/{name}`",
            resource.interface(),
            resource.name()
        )));
    }
    if resource.ownership() != ownership {
        return Err(ValueMismatch::new(format!(
            "expected {ownership:?} resource ownership, found {:?}",
            resource.ownership()
        )));
    }
    Ok(())
}

struct ValueMismatch {
    path: String,
    message: String,
}

impl ValueMismatch {
    fn new(message: impl Into<String>) -> Self {
        Self {
            path: String::new(),
            message: message.into(),
        }
    }

    fn field(mut self, field: &str) -> Self {
        self.path.insert_str(0, field);
        self.path.insert(0, '.');
        self
    }

    fn index(mut self, index: usize) -> Self {
        self.path.insert_str(0, &format!("[{index}]"));
        self
    }

    fn at(self, root: &str) -> TypeError {
        TypeError::new(format!("{root}{}: {}", self.path, self.message))
    }
}

macro_rules! primitive_conversion {
    ($type:ty, $variant:ident, $wit:literal) => {
        impl From<$type> for Val {
            fn from(value: $type) -> Self {
                Self::$variant(value)
            }
        }

        impl TryFrom<Val> for $type {
            type Error = TypeError;

            fn try_from(value: Val) -> Result<Self, Self::Error> {
                if let Val::$variant(value) = value {
                    Ok(value)
                } else {
                    Err(TypeError::new(concat!("expected ", $wit)))
                }
            }
        }

        impl TryFrom<&Val> for $type {
            type Error = TypeError;

            fn try_from(value: &Val) -> Result<Self, Self::Error> {
                if let Val::$variant(value) = value {
                    Ok(value.clone())
                } else {
                    Err(TypeError::new(concat!("expected ", $wit)))
                }
            }
        }
    };
}

primitive_conversion!(bool, Bool, "bool");
primitive_conversion!(i8, S8, "s8");
primitive_conversion!(u8, U8, "u8");
primitive_conversion!(i16, S16, "s16");
primitive_conversion!(u16, U16, "u16");
primitive_conversion!(i32, S32, "s32");
primitive_conversion!(u32, U32, "u32");
primitive_conversion!(i64, S64, "s64");
primitive_conversion!(u64, U64, "u64");
primitive_conversion!(f32, F32, "f32");
primitive_conversion!(f64, F64, "f64");
primitive_conversion!(char, Char, "char");
primitive_conversion!(String, String, "string");

impl From<&str> for Val {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<Vec<u8>> for Val {
    fn from(value: Vec<u8>) -> Self {
        Self::Bytes(value)
    }
}

impl TryFrom<Val> for Vec<u8> {
    type Error = TypeError;

    fn try_from(value: Val) -> Result<Self, Self::Error> {
        if let Val::Bytes(value) = value {
            Ok(value)
        } else {
            Err(TypeError::new("expected list<u8>"))
        }
    }
}

impl TryFrom<&Val> for Vec<u8> {
    type Error = TypeError;

    fn try_from(value: &Val) -> Result<Self, Self::Error> {
        if let Val::Bytes(value) = value {
            Ok(value.clone())
        } else {
            Err(TypeError::new("expected list<u8>"))
        }
    }
}

impl From<Resource> for Val {
    fn from(value: Resource) -> Self {
        Self::Resource(value)
    }
}

impl TryFrom<Val> for Resource {
    type Error = TypeError;

    fn try_from(value: Val) -> Result<Self, Self::Error> {
        if let Val::Resource(value) = value {
            Ok(value)
        } else {
            Err(TypeError::new("expected resource"))
        }
    }
}

impl TryFrom<&Val> for Resource {
    type Error = TypeError;

    fn try_from(value: &Val) -> Result<Self, Self::Error> {
        if let Val::Resource(value) = value {
            Ok(value.clone())
        } else {
            Err(TypeError::new("expected resource"))
        }
    }
}

/// An error converting an engine-neutral value to its expected WIT type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeError(String);

impl TypeError {
    /// Creates an error describing why a value did not have the expected structure.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl Display for TypeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, formatter)
    }
}

impl Error for TypeError {}

fn collect_owned(values: &[Val], owned: &mut Vec<Resource>) {
    for value in values {
        match value {
            Val::List(values) | Val::Tuple(values) => collect_owned(values, owned),
            Val::Record(fields) => {
                for (_, value) in fields {
                    collect_owned(std::slice::from_ref(value), owned);
                }
            }
            Val::Variant { value, .. } | Val::Option(value) => {
                if let Some(value) = value {
                    collect_owned(std::slice::from_ref(value), owned);
                }
            }
            Val::Result(result) => {
                if let Some(value) = result
                    .as_ref()
                    .map_or_else(|error| error.as_deref(), |ok| ok.as_deref())
                {
                    collect_owned(std::slice::from_ref(value), owned);
                }
            }
            Val::Resource(resource) if resource.ownership() == ResourceOwnership::Own => {
                owned.push(resource.clone());
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{TypeError, Val};
    use crate::{Resource, ResourceOwnership, ValType};

    #[test]
    fn bytes_are_the_only_byte_list_shape() {
        let bytes = vec![0, 127, 255];
        assert_eq!(Vec::<u8>::try_from(Val::from(bytes.clone())), Ok(bytes));
        assert_eq!(
            Vec::<u8>::try_from(Val::List(vec![Val::U8(1)])),
            Err(TypeError::new("expected list<u8>"))
        );
    }

    #[test]
    fn checks_nested_record_paths() {
        let note = Val::Record(vec![
            ("title".to_owned(), Val::String("Shopping".to_owned())),
            (
                "tags".to_owned(),
                Val::List(vec![Val::String("todo".to_owned()), Val::U32(1)]),
            ),
        ]);
        let ty = ValType::Record(vec![
            (Arc::from("title"), ValType::String),
            (Arc::from("tags"), ValType::List(Box::new(ValType::String))),
        ]);
        assert_eq!(
            note.check_type(&ty),
            Err(TypeError::new("value.tags[1]: expected string, found u32"))
        );
    }

    #[test]
    fn checks_result_error_variants() {
        let error = Val::Result(Err(Some(Box::new(Val::Variant {
            case: "missing".to_owned(),
            value: Some(Box::new(Val::String("draft".to_owned()))),
        }))));
        let ty = ValType::Result {
            ok: Some(Box::new(ValType::String)),
            err: Some(Box::new(ValType::Variant(vec![
                (Arc::from("missing"), Some(ValType::String)),
                (Arc::from("denied"), None),
            ]))),
        };
        assert_eq!(error.check_type(&ty), Ok(()));
    }

    #[test]
    fn checks_named_cases_flags_and_record_fields() {
        assert_eq!(
            Val::Enum("paused".into()).check_type(&ValType::Enum(vec![Arc::from("ready")])),
            Err(TypeError::new("value: unknown enum case `paused`"))
        );
        assert_eq!(
            Val::Flags(vec!["write".into()]).check_type(&ValType::Flags(vec![Arc::from("read")])),
            Err(TypeError::new("value: unknown flag `write`"))
        );
        assert_eq!(
            Val::Variant {
                case: "missing".into(),
                value: None,
            }
            .check_type(&ValType::Variant(vec![(Arc::from("denied"), None)])),
            Err(TypeError::new("value: unknown variant case `missing`"))
        );
        assert_eq!(
            Val::Record(vec![("heading".into(), Val::from("Draft"))]).check_type(&ValType::Record(
                vec![(Arc::from("title"), ValType::String)]
            )),
            Err(TypeError::new(
                "value: expected field `title`, found `heading`"
            ))
        );
    }

    #[test]
    fn checks_resource_ownership_and_byte_list_representation() {
        let borrowed = Val::Resource(Resource::__borrowed("example:notes/notes@1.0.0", "note", 7));
        let owned = ValType::Resource {
            interface: Arc::from("example:notes/notes@1.0.0"),
            name: Arc::from("note"),
            ownership: ResourceOwnership::Own,
        };
        assert_eq!(
            borrowed.check_type(&owned),
            Err(TypeError::new(
                "value: expected Own resource ownership, found Borrow"
            ))
        );

        let bytes = ValType::List(Box::new(ValType::U8));
        assert_eq!(Val::Bytes(vec![1]).check_type(&bytes), Ok(()));
        assert_eq!(
            Val::List(vec![Val::U8(1)]).check_type(&bytes),
            Err(TypeError::new(
                "value: expected list<u8> bytes, found list values"
            ))
        );
        assert_eq!(
            Val::Bytes(vec![1]).check_type(&ValType::List(Box::new(ValType::String))),
            Err(TypeError::new(
                "value: expected list<string>, found list<u8> bytes"
            ))
        );
    }

    #[test]
    fn resources_match_types_of_a_compatible_release() {
        let note = |interface: &str| ValType::Resource {
            interface: Arc::from(interface),
            name: Arc::from("note"),
            ownership: ResourceOwnership::Own,
        };
        let newer = Val::Resource(Resource::__owned("example:notes/notes@1.2.0", "note", 7));

        assert_eq!(newer.check_type(&note("example:notes/notes@1.0.0")), Ok(()));
        assert_eq!(
            newer.check_type(&note("example:notes/notes@2.0.0")),
            Err(TypeError::new(
                "value: resource `example:notes/notes@1.2.0/note` does not match `example:notes/notes@2.0.0/note`"
            ))
        );
    }

    #[test]
    fn owned_resources_are_found_at_any_depth_and_borrows_are_not() {
        let file = Resource::__owned("example:files/host@1.0.0", "file", 3);
        let session = Resource::__owned("example:keys/sessions@1.0.0", "session", 7);
        let lent = Resource::__borrowed("example:keys/sessions@1.0.0", "session", 8);
        let values = [
            Val::Resource(file.clone()),
            Val::Record(vec![(
                "sessions".to_owned(),
                Val::List(vec![
                    Val::Result(Ok(Some(Box::new(Val::Resource(session.clone()))))),
                    Val::Option(Some(Box::new(Val::Resource(lent)))),
                ]),
            )]),
            Val::from("note"),
        ];

        assert_eq!(Val::__owned_resources(&values), [file, session]);
    }
}
