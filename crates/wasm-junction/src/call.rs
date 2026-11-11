use std::error::Error;
use std::fmt::{self, Display};
use std::sync::Arc;

use crate::{CallError, Extensions, InvocationId, Signature, TypeError, Val, ValType, Vals};

/// The origin of an invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Caller {
    /// A call made directly by the host application.
    Host,
    /// A call made by a loaded component with the given application name.
    Component(Arc<str>),
}

/// The category of a named argument access failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ArgErrorKind {
    /// The signature has no parameter with the requested name.
    UnknownName,
    /// The call has no value for a declared parameter.
    MissingValue,
    /// The value does not match or convert from the declared WIT type.
    TypeMismatch,
}

/// A named call argument could not be read or replaced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArgError {
    kind: ArgErrorKind,
    message: String,
}

impl ArgError {
    /// Returns the category of this failure.
    #[must_use]
    pub const fn kind(&self) -> ArgErrorKind {
        self.kind
    }
}

impl Display for ArgError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for ArgError {}

impl From<ArgError> for CallError {
    fn from(error: ArgError) -> Self {
        Self::trap(error.to_string())
    }
}

/// Read-only access to a call's arguments by WIT parameter name.
#[derive(Clone, Copy, Debug)]
pub struct Args<'a> {
    signature: &'a Signature,
    values: &'a [Val],
}

impl<'a> Args<'a> {
    /// Returns the argument named `name` after checking its declared WIT type.
    ///
    /// # Errors
    ///
    /// Returns [`ArgError`] when the function has no such parameter, the call has no value for
    /// it, or the value does not match the signature.
    pub fn get(&self, name: &str) -> Result<&'a Val, ArgError> {
        let (index, expected) = locate(self.signature, name)?;
        let value = self
            .values
            .get(index)
            .ok_or_else(|| missing(self.signature, name))?;
        check(self.signature, name, value, expected)?;
        Ok(value)
    }

    /// Converts the argument named `name` to its Rust representation.
    ///
    /// # Errors
    ///
    /// Returns [`ArgError`] when lookup, WIT type checking, or conversion fails.
    pub fn get_as<T>(&self, name: &str) -> Result<T, ArgError>
    where
        for<'value> T: TryFrom<&'value Val, Error = TypeError>,
    {
        T::try_from(self.get(name)?).map_err(|error| argument_error(self.signature, name, &error))
    }

    /// Iterates over declared parameter names and their available values in declaration order.
    pub fn iter(&self) -> impl Iterator<Item = (&'a str, &'a Val)> + 'a {
        self.signature
            .params()
            .iter()
            .zip(self.values)
            .map(|((name, _), value)| (name.as_ref(), value))
    }

    /// Iterates read-only over every positional value for compatibility with generic tooling.
    ///
    /// This includes the temporary engine-appended policy context returned separately by
    /// [`Self::appended`]. Prefer [`Self::iter`] for declared parameters.
    pub fn values(&self) -> std::slice::Iter<'a, Val> {
        self.values.iter()
    }

    /// Returns the temporary engine policy context after the declared parameters.
    ///
    /// This compatibility accessor will be renamed when gate context gets its final API.
    #[must_use]
    pub fn appended(&self) -> &'a [Val] {
        self.values
            .get(self.signature.params().len()..)
            .unwrap_or_default()
    }
}

/// Mutable access to a call's arguments by WIT parameter name.
#[derive(Debug)]
pub struct ArgsMut<'a> {
    signature: &'a Signature,
    values: &'a mut [Val],
}

impl ArgsMut<'_> {
    /// Replaces the argument named `name` after checking its declared WIT type.
    ///
    /// # Errors
    ///
    /// Returns [`ArgError`] without changing the call when the name is unknown, its value is
    /// absent, or `value` has the wrong WIT type.
    pub fn set(&mut self, name: &str, value: impl Into<Val>) -> Result<(), ArgError> {
        let (index, expected) = locate(self.signature, name)?;
        let value = value.into();
        check(self.signature, name, &value, expected)?;
        let slot = self
            .values
            .get_mut(index)
            .ok_or_else(|| missing(self.signature, name))?;
        *slot = value;
        Ok(())
    }
}

fn locate<'a>(signature: &'a Signature, name: &str) -> Result<(usize, &'a ValType), ArgError> {
    signature
        .params()
        .iter()
        .enumerate()
        .find_map(|(index, (candidate, ty))| (candidate.as_ref() == name).then_some((index, ty)))
        .ok_or_else(|| ArgError {
            kind: ArgErrorKind::UnknownName,
            message: format!(
                "{}.{}: unknown argument `{name}`",
                signature.interface(),
                signature.function()
            ),
        })
}

fn missing(signature: &Signature, name: &str) -> ArgError {
    ArgError {
        kind: ArgErrorKind::MissingValue,
        message: format!(
            "{}.{}: argument `{name}` has no value",
            signature.interface(),
            signature.function()
        ),
    }
}

fn check(
    signature: &Signature,
    name: &str,
    value: &Val,
    expected: &ValType,
) -> Result<(), ArgError> {
    value
        .check_type(expected)
        .map_err(|error| argument_error(signature, name, &error))
}

fn argument_error(signature: &Signature, name: &str, error: &TypeError) -> ArgError {
    ArgError {
        kind: ArgErrorKind::TypeMismatch,
        message: format!(
            "{}.{}: argument `{name}`: {error}",
            signature.interface(),
            signature.function()
        ),
    }
}

impl Display for Caller {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Host => formatter.write_str("host"),
            Self::Component(name) => formatter.write_str(name),
        }
    }
}

/// One engine-neutral interface invocation.
///
/// Middleware uses the routing fields to identify a call and [`Call::view`] when it knows the
/// generated binding for a function. Unknown middleware can inspect or replace [`Call::args`].
/// Cloning a call shares its [`Extensions`] until either copy mutates them, then copies their
/// stored values so the calls remain independent.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Call {
    invocation: InvocationId,
    /// The host or component that initiated the call.
    pub caller: Caller,
    /// The application name of the component receiving the call.
    pub callee: Arc<str>,
    /// The fully qualified WIT interface name.
    pub interface: Arc<str>,
    /// The WIT function name.
    pub function: Arc<str>,
    signature: Arc<Signature>,
    /// The function arguments in declaration order.
    #[cfg_attr(
        feature = "wasi",
        doc = "\nWASI filesystem and socket calls append policy context as described by [`wasi::provider`](crate::wasi::provider)."
    )]
    #[cfg_attr(
        feature = "wasi-http",
        doc = "\nFor outgoing HTTP policy context, see [`wasi::http::provider`](crate::wasi::http::provider)."
    )]
    pub args: Vals,
    extensions: Extensions,
}

impl Call {
    /// Creates a call for dispatch or direct provider testing.
    ///
    /// This low-level constructor accepts values without validation because engines may append
    /// policy context after the declared arguments. Named access, rerouting, and typed views check
    /// the declared prefix against `signature` before using or replacing it.
    #[must_use]
    #[expect(
        clippy::similar_names,
        reason = "caller and callee are the routing terms in the public API"
    )]
    pub fn new(
        caller: Caller,
        callee: impl Into<Arc<str>>,
        signature: Arc<Signature>,
        args: Vals,
    ) -> Self {
        let interface = signature.interface_arc();
        let function = signature.function_arc();
        Self {
            invocation: InvocationId::__UNASSIGNED,
            caller,
            callee: callee.into(),
            interface,
            function,
            signature,
            args,
            extensions: Extensions::default(),
        }
    }

    /// Returns this function's shared WIT signature.
    #[must_use]
    pub fn signature(&self) -> &Signature {
        &self.signature
    }

    /// Returns the host or component that initiated this call.
    #[must_use]
    pub const fn caller(&self) -> &Caller {
        &self.caller
    }

    /// Returns the application name of the component receiving this call.
    #[must_use]
    pub fn callee(&self) -> &str {
        &self.callee
    }

    /// Returns the fully qualified WIT interface name from this call's signature.
    #[must_use]
    pub fn interface(&self) -> &str {
        self.signature.interface()
    }

    /// Returns the WIT function name from this call's signature.
    #[must_use]
    pub fn function(&self) -> &str {
        self.signature.function()
    }

    /// Returns read-only named access to this call's arguments.
    #[must_use]
    pub fn args(&self) -> Args<'_> {
        Args {
            signature: &self.signature,
            values: &self.args,
        }
    }

    /// Returns mutable named access to this call's arguments.
    pub fn args_mut(&mut self) -> ArgsMut<'_> {
        ArgsMut {
            signature: &self.signature,
            values: &mut self.args,
        }
    }

    /// Reroutes this call to the function described by `signature`.
    ///
    /// The caller, callee, and arguments are preserved. Replace the arguments separately when the
    /// target function has a different parameter shape.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] without changing the route when the current declared argument prefix
    /// does not match `signature`.
    pub fn reroute(&mut self, signature: Arc<Signature>) -> Result<(), TypeError> {
        signature.check_args(&self.args)?;
        self.interface = signature.interface_arc();
        self.function = signature.function_arc();
        self.signature = signature;
        Ok(())
    }

    pub(crate) fn shared_signature(&self) -> Arc<Signature> {
        self.signature.clone()
    }

    pub(crate) fn shared_callee(&self) -> Arc<str> {
        self.callee.clone()
    }

    pub(crate) fn raw_args(&self) -> &[Val] {
        &self.args
    }

    pub(crate) fn into_target_parts(self) -> (Arc<str>, Arc<str>, Vals) {
        (
            self.signature.interface_arc(),
            self.signature.function_arc(),
            self.args,
        )
    }

    pub(crate) fn into_args(self) -> Vals {
        self.args
    }

    /// Returns the invocation this call is made from or creates.
    ///
    /// A host call to an export carries the invocation it creates. A guest import carries the
    /// caller's invocation, including when the import is routed to another component.
    ///
    /// ```
    /// use wasm_junction::{Call, InvocationId};
    ///
    /// fn routed_ids(import: &Call, callee_invocation: InvocationId) {
    ///     let caller_invocation = import.invocation_id();
    ///     assert_ne!(caller_invocation, callee_invocation);
    /// }
    /// ```
    #[must_use]
    pub const fn invocation_id(&self) -> InvocationId {
        self.invocation
    }

    pub(crate) const fn set_invocation_id(&mut self, invocation: InvocationId) {
        self.invocation = invocation;
    }

    /// Returns the data attached to this call.
    #[must_use]
    pub const fn extensions(&self) -> &Extensions {
        &self.extensions
    }

    /// Returns the data attached to this call for mutation.
    ///
    /// ```
    /// use wasm_junction::{Call, CallError, Middleware, Next, Vals};
    ///
    /// #[derive(Clone)]
    /// struct SessionId(u64);
    /// struct AttachSession;
    ///
    /// impl Middleware for AttachSession {
    ///     async fn call(
    ///         &self,
    ///         mut call: Call,
    ///         next: Next,
    ///     ) -> Result<Vals, CallError> {
    ///         call.extensions_mut().insert(SessionId(42));
    ///         next.run(call).await
    ///     }
    /// }
    /// ```
    pub const fn extensions_mut(&mut self) -> &mut Extensions {
        &mut self.extensions
    }

    /// Decodes this call as `T`, or returns `None` when it names another function.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] when the call names `T` but its arguments have the wrong structure.
    pub fn view<T: TypedCall>(&self) -> Result<Option<T>, TypeError> {
        (self.interface() == T::INTERFACE && self.function() == T::FUNCTION)
            .then(|| {
                self.signature.check_args(&self.args)?;
                T::from_vals(&self.args[..self.signature.params().len()])
            })
            .transpose()
    }

    /// Replaces this call's arguments with a typed view.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] without changing the call when `T` names another function.
    pub fn set_view<T: TypedCall>(&mut self, view: T) -> Result<(), TypeError> {
        if self.interface() != T::INTERFACE || self.function() != T::FUNCTION {
            return Err(TypeError::new("typed view does not match the call"));
        }
        let mut declared = view.into_vals();
        self.signature.check_args(&declared)?;
        let parameter_count = self.signature.params().len();
        let appended = if self.args.len() >= parameter_count {
            self.args.split_off(parameter_count)
        } else {
            Vec::new()
        };
        declared.extend(appended);
        self.args = declared;
        Ok(())
    }
}

impl Display for Call {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} → {} {}.{}",
            self.caller(),
            self.callee(),
            self.interface(),
            self.function()
        )
    }
}

/// The conversion contract implemented by each generated function view.
pub trait TypedCall: Sized {
    /// The function's typed return value.
    type Output;

    /// The fully qualified WIT interface name.
    const INTERFACE: &'static str;
    /// The WIT function name.
    const FUNCTION: &'static str;

    /// Decodes function arguments from engine-neutral values.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] when the arguments have the wrong arity or structure.
    fn from_vals(values: &[Val]) -> Result<Self, TypeError>;

    /// Encodes this typed view as function arguments.
    fn into_vals(self) -> Vals;

    /// Encodes a typed function return value.
    fn output(value: Self::Output) -> Vals;

    /// Decodes a typed function return value.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] when the results have the wrong arity or structure.
    fn decode_output(values: &[Val]) -> Result<Self::Output, TypeError>;
}
