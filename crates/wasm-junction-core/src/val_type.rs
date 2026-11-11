use std::fmt::{self, Display};
use std::sync::Arc;

use crate::ResourceOwnership;

/// The engine-neutral type of a WIT value.
///
/// Composite types retain every name that affects their value representation. WIT aliases are
/// structural and are therefore represented by the type they name.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ValType {
    /// A WIT `bool`.
    Bool,
    /// A WIT `s8`.
    S8,
    /// A WIT `u8`.
    U8,
    /// A WIT `s16`.
    S16,
    /// A WIT `u16`.
    U16,
    /// A WIT `s32`.
    S32,
    /// A WIT `u32`.
    U32,
    /// A WIT `s64`.
    S64,
    /// A WIT `u64`.
    U64,
    /// A WIT `f32`.
    F32,
    /// A WIT `f64`.
    F64,
    /// A WIT `char`.
    Char,
    /// A WIT `string`.
    String,
    /// A WIT `list<T>`.
    List(Box<Self>),
    /// A WIT tuple, in element order.
    Tuple(Vec<Self>),
    /// A WIT record, as named fields in declaration order.
    Record(Vec<(Arc<str>, Self)>),
    /// A WIT variant, as named cases and their optional payloads.
    Variant(Vec<(Arc<str>, Option<Self>)>),
    /// A WIT enum's cases in declaration order.
    Enum(Vec<Arc<str>>),
    /// A WIT flags type's names in declaration order.
    Flags(Vec<Arc<str>>),
    /// A WIT `option<T>`.
    Option(Box<Self>),
    /// A WIT `result<T, E>`.
    Result {
        /// The success payload, or `None` for `result<_, E>`.
        ok: Option<Box<Self>>,
        /// The error payload, or `None` for `result<T>`.
        err: Option<Box<Self>>,
    },
    /// A named WIT resource handle.
    Resource {
        /// The fully qualified interface defining the resource.
        interface: Arc<str>,
        /// The WIT resource name.
        name: Arc<str>,
        /// Whether the handle is owned or borrowed.
        ownership: ResourceOwnership,
    },
    /// A WIT stream and its optional item type.
    Stream(Option<Box<Self>>),
    /// A WIT future and its optional payload type.
    Future(Option<Box<Self>>),
}

impl ValType {
    /// Returns a copy with every resource interface transformed by `map`.
    ///
    /// Use this when an engine serves a semver-compatible interface version under a different
    /// fully qualified name. Non-resource structure and resource names are preserved.
    #[must_use]
    pub fn map_resources(&self, mut map: impl FnMut(&str) -> Arc<str>) -> Self {
        self.map_resources_with(&mut map)
    }

    fn map_resources_with(&self, map: &mut impl FnMut(&str) -> Arc<str>) -> Self {
        match self {
            Self::List(item) => Self::List(Box::new(item.map_resources_with(map))),
            Self::Tuple(items) => Self::Tuple(
                items
                    .iter()
                    .map(|item| item.map_resources_with(map))
                    .collect(),
            ),
            Self::Record(fields) => Self::Record(
                fields
                    .iter()
                    .map(|(name, ty)| (name.clone(), ty.map_resources_with(map)))
                    .collect(),
            ),
            Self::Variant(cases) => Self::Variant(
                cases
                    .iter()
                    .map(|(name, ty)| {
                        (
                            name.clone(),
                            ty.as_ref().map(|ty| ty.map_resources_with(map)),
                        )
                    })
                    .collect(),
            ),
            Self::Option(item) => Self::Option(Box::new(item.map_resources_with(map))),
            Self::Result { ok, err } => Self::Result {
                ok: ok.as_deref().map(|ty| Box::new(ty.map_resources_with(map))),
                err: err
                    .as_deref()
                    .map(|ty| Box::new(ty.map_resources_with(map))),
            },
            Self::Resource {
                interface,
                name,
                ownership,
            } => Self::Resource {
                interface: map(interface),
                name: name.clone(),
                ownership: *ownership,
            },
            Self::Stream(item) => Self::Stream(
                item.as_deref()
                    .map(|ty| Box::new(ty.map_resources_with(map))),
            ),
            Self::Future(item) => Self::Future(
                item.as_deref()
                    .map(|ty| Box::new(ty.map_resources_with(map))),
            ),
            ty => ty.clone(),
        }
    }

    #[doc(hidden)]
    pub fn matches(&self, other: &Self, interface_eq: &mut impl FnMut(&str, &str) -> bool) -> bool {
        match (self, other) {
            (Self::List(left), Self::List(right)) | (Self::Option(left), Self::Option(right)) => {
                left.matches(right, interface_eq)
            }
            (Self::Tuple(left), Self::Tuple(right)) => sequence_matches(left, right, interface_eq),
            (Self::Record(left), Self::Record(right)) => {
                named_types_match(left, right, interface_eq)
            }
            (Self::Variant(left), Self::Variant(right)) => {
                left.len() == right.len()
                    && left
                        .iter()
                        .zip(right)
                        .all(|((left_name, left), (right_name, right))| {
                            left_name == right_name
                                && optional_type_matches(
                                    left.as_ref(),
                                    right.as_ref(),
                                    interface_eq,
                                )
                        })
            }
            (Self::Enum(left), Self::Enum(right)) | (Self::Flags(left), Self::Flags(right)) => {
                left == right
            }
            (
                Self::Result {
                    ok: left_ok,
                    err: left_err,
                },
                Self::Result {
                    ok: right_ok,
                    err: right_err,
                },
            ) => {
                optional_type_matches(left_ok.as_deref(), right_ok.as_deref(), interface_eq)
                    && optional_type_matches(
                        left_err.as_deref(),
                        right_err.as_deref(),
                        interface_eq,
                    )
            }
            (
                Self::Resource {
                    interface: left_interface,
                    name: left_name,
                    ownership: left_ownership,
                },
                Self::Resource {
                    interface: right_interface,
                    name: right_name,
                    ownership: right_ownership,
                },
            ) => {
                left_name == right_name
                    && left_ownership == right_ownership
                    && interface_eq(left_interface, right_interface)
            }
            (Self::Stream(left), Self::Stream(right))
            | (Self::Future(left), Self::Future(right)) => {
                optional_type_matches(left.as_deref(), right.as_deref(), interface_eq)
            }
            _ => self == other,
        }
    }

    pub(crate) const fn kind(&self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::S8 => "s8",
            Self::U8 => "u8",
            Self::S16 => "s16",
            Self::U16 => "u16",
            Self::S32 => "s32",
            Self::U32 => "u32",
            Self::S64 => "s64",
            Self::U64 => "u64",
            Self::F32 => "f32",
            Self::F64 => "f64",
            Self::Char => "char",
            Self::String => "string",
            Self::List(_) => "list",
            Self::Tuple(_) => "tuple",
            Self::Record(_) => "record",
            Self::Variant(_) => "variant",
            Self::Enum(_) => "enum",
            Self::Flags(_) => "flags",
            Self::Option(_) => "option",
            Self::Result { .. } => "result",
            Self::Resource { .. } => "resource",
            Self::Stream(_) => "stream",
            Self::Future(_) => "future",
        }
    }
}

fn sequence_matches(
    left: &[ValType],
    right: &[ValType],
    interface_eq: &mut impl FnMut(&str, &str) -> bool,
) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| left.matches(right, interface_eq))
}

fn named_types_match(
    left: &[(Arc<str>, ValType)],
    right: &[(Arc<str>, ValType)],
    interface_eq: &mut impl FnMut(&str, &str) -> bool,
) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|((left_name, left), (right_name, right))| {
                left_name == right_name && left.matches(right, interface_eq)
            })
}

fn optional_type_matches(
    left: Option<&ValType>,
    right: Option<&ValType>,
    interface_eq: &mut impl FnMut(&str, &str) -> bool,
) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.matches(right, interface_eq),
        (None, None) => true,
        _ => false,
    }
}

/// Formats a type in a compact, WIT-like form for diagnostics.
///
/// Records, variants, enums, and flags are rendered with their shapes inline, and resource
/// handles include their fully qualified interface. Those forms are descriptive rather than
/// strict WIT source syntax, where these types are named in an interface.
impl Display for ValType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bool
            | Self::S8
            | Self::U8
            | Self::S16
            | Self::U16
            | Self::S32
            | Self::U32
            | Self::S64
            | Self::U64
            | Self::F32
            | Self::F64
            | Self::Char
            | Self::String => formatter.write_str(self.kind()),
            Self::List(item) => write!(formatter, "list<{item}>"),
            Self::Tuple(items) => display_sequence(formatter, "tuple<", items, ">"),
            Self::Record(fields) => display_named(formatter, "record { ", fields, " }"),
            Self::Variant(cases) => {
                formatter.write_str("variant { ")?;
                for (index, (name, ty)) in cases.iter().enumerate() {
                    if index != 0 {
                        formatter.write_str(", ")?;
                    }
                    formatter.write_str(name)?;
                    if let Some(ty) = ty {
                        write!(formatter, "({ty})")?;
                    }
                }
                formatter.write_str(" }")
            }
            Self::Enum(cases) => display_names(formatter, "enum { ", cases, " }"),
            Self::Flags(flags) => display_names(formatter, "flags { ", flags, " }"),
            Self::Option(item) => write!(formatter, "option<{item}>"),
            Self::Result { ok, err } => match (ok, err) {
                (Some(ok), Some(err)) => write!(formatter, "result<{ok}, {err}>"),
                (Some(ok), None) => write!(formatter, "result<{ok}>"),
                (None, Some(err)) => write!(formatter, "result<_, {err}>"),
                (None, None) => formatter.write_str("result"),
            },
            Self::Resource {
                interface,
                name,
                ownership,
            } => {
                let ownership = match ownership {
                    ResourceOwnership::Own => "own",
                    ResourceOwnership::Borrow => "borrow",
                };
                write!(formatter, "{ownership}<{interface}/{name}>")
            }
            Self::Stream(Some(item)) => write!(formatter, "stream<{item}>"),
            Self::Stream(None) => formatter.write_str("stream"),
            Self::Future(Some(item)) => write!(formatter, "future<{item}>"),
            Self::Future(None) => formatter.write_str("future"),
        }
    }
}

fn display_sequence(
    formatter: &mut fmt::Formatter<'_>,
    prefix: &str,
    items: &[ValType],
    suffix: &str,
) -> fmt::Result {
    formatter.write_str(prefix)?;
    for (index, item) in items.iter().enumerate() {
        if index != 0 {
            formatter.write_str(", ")?;
        }
        Display::fmt(item, formatter)?;
    }
    formatter.write_str(suffix)
}

fn display_named(
    formatter: &mut fmt::Formatter<'_>,
    prefix: &str,
    fields: &[(Arc<str>, ValType)],
    suffix: &str,
) -> fmt::Result {
    formatter.write_str(prefix)?;
    for (index, (name, ty)) in fields.iter().enumerate() {
        if index != 0 {
            formatter.write_str(", ")?;
        }
        write!(formatter, "{name}: {ty}")?;
    }
    formatter.write_str(suffix)
}

fn display_names(
    formatter: &mut fmt::Formatter<'_>,
    prefix: &str,
    names: &[Arc<str>],
    suffix: &str,
) -> fmt::Result {
    formatter.write_str(prefix)?;
    for (index, name) in names.iter().enumerate() {
        if index != 0 {
            formatter.write_str(", ")?;
        }
        formatter.write_str(name)?;
    }
    formatter.write_str(suffix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays_nested_wit_syntax() {
        let ty = ValType::List(Box::new(ValType::Result {
            ok: Some(Box::new(ValType::Record(vec![(
                Arc::from("title"),
                ValType::String,
            )]))),
            err: Some(Box::new(ValType::Enum(vec![Arc::from("denied")]))),
        }));
        assert_eq!(
            ty.to_string(),
            "list<result<record { title: string }, enum { denied }>>"
        );
    }

    #[test]
    fn maps_nested_resource_interfaces() {
        let ty = ValType::Future(Some(Box::new(ValType::Record(vec![(
            Arc::from("file"),
            ValType::Resource {
                interface: Arc::from("example:files/types@1.0.0"),
                name: Arc::from("file"),
                ownership: ResourceOwnership::Own,
            },
        )]))));
        let mapped = ty.map_resources(|_| Arc::from("example:files/types@1.0.1"));
        assert!(mapped.to_string().contains("types@1.0.1/file"));
    }
}
