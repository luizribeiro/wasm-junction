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

/// The first incompatible part of two function signatures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignatureMismatch {
    /// The defining interfaces are incompatible.
    Interface,
    /// The function names differ.
    Function,
    /// One function is synchronous and the other is asynchronous.
    FunctionMode,
    /// The functions declare different numbers of parameters.
    ParameterCount,
    /// The parameter at this declaration-order index has a different name or type.
    Parameter(usize),
    /// The result types differ.
    Result,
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

    /// Returns the fully qualified WIT interface name as a shared string.
    #[must_use]
    pub fn interface_arc(&self) -> Arc<str> {
        self.interface.clone()
    }

    /// Returns the WIT function name as a shared string.
    #[must_use]
    pub fn function_arc(&self) -> Arc<str> {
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

    /// Checks the declared argument prefix against this signature.
    ///
    /// Values after the declared parameters are ignored because engines temporarily append policy
    /// context to some WASI calls.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] when a declared argument is absent or has the wrong type.
    #[doc(hidden)]
    pub fn check_args(&self, args: &[Val]) -> Result<(), TypeError> {
        if args.len() < self.params.len() {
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

    /// Returns the first way this signature differs from `other`.
    ///
    /// `interface_eq` decides compatibility for the function and any nested resource interfaces.
    #[must_use]
    pub fn mismatch(
        &self,
        other: &Self,
        mut interface_eq: impl FnMut(&str, &str) -> bool,
    ) -> Option<SignatureMismatch> {
        if !interface_eq(self.interface(), other.interface()) {
            return Some(SignatureMismatch::Interface);
        }
        if self.function != other.function {
            return Some(SignatureMismatch::Function);
        }
        if self.is_async != other.is_async {
            return Some(SignatureMismatch::FunctionMode);
        }
        if self.params.len() != other.params.len() {
            return Some(SignatureMismatch::ParameterCount);
        }
        for (index, ((left_name, left), (right_name, right))) in
            self.params.iter().zip(&other.params).enumerate()
        {
            if left_name != right_name || !left.matches(right, &mut interface_eq) {
                return Some(SignatureMismatch::Parameter(index));
            }
        }
        match (&self.result, &other.result) {
            (Some(left), Some(right)) if !left.matches(right, &mut interface_eq) => {
                Some(SignatureMismatch::Result)
            }
            (Some(_), Some(_)) | (None, None) => None,
            _ => Some(SignatureMismatch::Result),
        }
    }

    /// Returns whether this signature has the same WIT shape as `other`.
    ///
    /// `interface_eq` decides compatibility for the function and any nested resource interfaces.
    #[must_use]
    pub fn matches(&self, other: &Self, interface_eq: impl FnMut(&str, &str) -> bool) -> bool {
        self.mismatch(other, interface_eq).is_none()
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
        assert_eq!(
            signature.check_args(&[Val::from("draft"), Val::from("/data")]),
            Ok(())
        );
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

        assert_eq!(
            expected.mismatch(&compatible, crate::interfaces_compatible),
            None
        );
        assert_eq!(
            expected.mismatch(&asynchronous, crate::interfaces_compatible),
            Some(SignatureMismatch::FunctionMode)
        );
    }
}
