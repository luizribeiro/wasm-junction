use std::sync::Arc;

use crate::{TypeError, Val, ValType};

/// The complete WIT signature of one component function.
///
/// Engines construct one signature per function and share it with calls through an [`Arc`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    interface: Arc<str>,
    function: Arc<str>,
    is_async: bool,
    params: Vec<(Arc<str>, ValType)>,
    result: Option<ValType>,
}

impl Signature {
    /// Creates a signature from its WIT names and value types.
    #[must_use]
    pub fn new(
        interface: impl Into<Arc<str>>,
        function: impl Into<Arc<str>>,
        is_async: bool,
        params: impl IntoIterator<Item = (Arc<str>, ValType)>,
        result: Option<ValType>,
    ) -> Self {
        Self {
            interface: interface.into(),
            function: function.into(),
            is_async,
            params: params.into_iter().collect(),
            result,
        }
    }

    /// Returns the fully qualified WIT interface name.
    #[must_use]
    pub fn interface(&self) -> &str {
        &self.interface
    }

    /// Returns the WIT function name.
    #[must_use]
    pub fn function(&self) -> &str {
        &self.function
    }

    /// Returns whether WIT declares this as an asynchronous function.
    #[must_use]
    pub const fn is_async(&self) -> bool {
        self.is_async
    }

    #[doc(hidden)]
    #[must_use]
    pub fn shared_interface(&self) -> Arc<str> {
        self.interface.clone()
    }

    #[doc(hidden)]
    #[must_use]
    pub fn shared_function(&self) -> Arc<str> {
        self.function.clone()
    }

    /// Returns parameters in declaration order.
    #[must_use]
    pub fn params(&self) -> &[(Arc<str>, ValType)] {
        &self.params
    }

    /// Returns the function's result type, or `None` when it has no result.
    #[must_use]
    pub const fn result(&self) -> Option<&ValType> {
        self.result.as_ref()
    }

    #[cfg(test)]
    fn check_args(&self, args: &[Val]) -> Result<(), TypeError> {
        if args.len() != self.params.len() {
            return Err(TypeError::new(format!(
                "{}.{}: expected {} arguments, found {}",
                self.interface,
                self.function,
                self.params.len(),
                args.len()
            )));
        }
        args.iter()
            .zip(&self.params)
            .try_for_each(|(value, (name, ty))| {
                value.check_type_at(ty, name).map_err(|error| {
                    TypeError::new(format!(
                        "{}.{}: argument {error}",
                        self.interface, self.function
                    ))
                })
            })
    }

    /// Checks result values against this signature.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] when the result count or value differs.
    pub fn check_result(&self, values: &[Val]) -> Result<(), TypeError> {
        match (&self.result, values) {
            (None, []) => Ok(()),
            (Some(expected), [value]) => value
                .check_type_at(expected, "result")
                .map_err(|error| self.result_error(&error)),
            (None, _) => Err(TypeError::new(format!(
                "{}.{}: expected no result, found {}",
                self.interface,
                self.function,
                values.len()
            ))),
            (Some(_), _) => Err(TypeError::new(format!(
                "{}.{}: expected one result, found {}",
                self.interface,
                self.function,
                values.len()
            ))),
        }
    }

    fn result_error(&self, error: &TypeError) -> TypeError {
        TypeError::new(format!("{}.{}: {error}", self.interface, self.function))
    }

    /// Returns whether this signature has the same WIT shape as `other`.
    ///
    /// `interface_eq` decides compatibility for the function and any nested resource interfaces.
    #[must_use]
    pub fn matches(&self, other: &Self, mut interface_eq: impl FnMut(&str, &str) -> bool) -> bool {
        interface_eq(self.interface(), other.interface())
            && self.function == other.function
            && self.is_async == other.is_async
            && self.params.len() == other.params.len()
            && self.params.iter().zip(&other.params).all(
                |((left_name, left), (right_name, right))| {
                    left_name == right_name && left.matches(right, &mut interface_eq)
                },
            )
            && match (&self.result, &other.result) {
                (Some(left), Some(right)) => left.matches(right, &mut interface_eq),
                (None, None) => true,
                _ => false,
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn notes_read_checks_named_arguments_and_result() {
        let signature = Signature::new(
            "example:notes/notes@1.0.0",
            "read",
            false,
            [(Arc::from("name"), ValType::String)],
            Some(ValType::String),
        );
        assert_eq!(signature.check_args(&[Val::from("draft")]), Ok(()));
        assert_eq!(signature.check_result(&[Val::from("summary")]), Ok(()));
        assert_eq!(
            signature.check_args(&[Val::U32(7)]),
            Err(TypeError::new(
                "example:notes/notes@1.0.0.read: argument name: expected string, found u32"
            ))
        );
        assert_eq!(
            signature.check_result(&[Val::U32(7)]),
            Err(TypeError::new(
                "example:notes/notes@1.0.0.read: result: expected string, found u32"
            ))
        );
    }

    #[test]
    fn matches_compatible_nested_resource_interfaces_and_function_mode() {
        let signature = |resource_interface: &str, is_async| {
            Signature::new(
                "example:notes/api@1.0.0",
                "read",
                is_async,
                [(
                    Arc::from("note"),
                    ValType::Option(Box::new(ValType::Resource {
                        interface: Arc::from(resource_interface),
                        name: Arc::from("note"),
                        ownership: crate::ResourceOwnership::Borrow,
                    })),
                )],
                None,
            )
        };
        let expected = signature("example:notes/resources@1.0.0", false);
        let compatible = signature("example:notes/resources@1.0.1", false);
        let asynchronous = signature("example:notes/resources@1.0.1", true);

        assert!(expected.matches(&compatible, crate::interfaces_compatible));
        assert!(!expected.matches(&asynchronous, crate::interfaces_compatible));
    }
}
