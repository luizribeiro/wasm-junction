use std::error::Error;
use std::fmt::{self, Display};
use std::sync::Arc;

use crate::{
    CallError, EditableFact, Extensions, Facts, InvocationId, Response, Signature, TypeError, Val,
    ValType, Vals, interfaces_compatible,
};
use wasm_junction_core::EngineFacts;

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
/// Middleware uses the routing accessors to identify a call and [`Call::view`] when it knows the
/// generated binding for a function. Unknown middleware can inspect or replace [`Call::args`].
/// Host-resolved context is available separately through [`Call::facts`]. Cloning a call shares
/// its [`Extensions`] and facts until either copy mutates them, then copies their stored values so
/// the calls remain independent.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Call {
    invocation: InvocationId,
    caller: Caller,
    callee: Arc<str>,
    signature: Arc<Signature>,
    args: Vals,
    engine_facts: Option<EngineFacts>,
    extensions: Extensions,
}

impl Call {
    /// Creates a call for dispatch or direct provider testing.
    ///
    /// This low-level constructor accepts values without validation and creates no engine fact
    /// envelope. Named access, rerouting, and typed views check values against `signature` before
    /// using or replacing them. Passing a rebuilt call to an engine target is refused because its
    /// original host facts cannot be recovered safely.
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
        Self {
            invocation: InvocationId::__UNASSIGNED,
            caller,
            callee: callee.into(),
            signature,
            args,
            engine_facts: None,
            extensions: Extensions::default(),
        }
    }

    pub(crate) fn with_engine_facts(mut self, facts: EngineFacts) -> Self {
        self.engine_facts = Some(facts);
        self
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

    /// Returns the host-resolved facts for this call.
    ///
    /// Use [`Facts::get`] to inspect a typed fact and [`Facts::contains`] when only its presence
    /// matters. Facts are populated by the engine and cannot be constructed, inserted, removed, or
    /// replaced by middleware.
    ///
    /// ```compile_fail
    /// use wasm_junction::{Call, Facts};
    ///
    /// fn replace(call: &mut Call) {
    ///     *call.facts_mut() = Facts::default();
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// use wasm_junction::{Call, Facts};
    ///
    /// fn take(call: &mut Call) {
    ///     let _ = std::mem::take(call.facts_mut());
    /// }
    /// ```
    ///
    /// ```compile_fail
    /// use wasm_junction::{Call, __engine::EngineFacts};
    ///
    /// fn attach(call: Call) {
    ///     let _ = call.with_engine_facts(EngineFacts::none());
    /// }
    /// ```
    #[must_use]
    pub fn facts(&self) -> &Facts {
        match &self.engine_facts {
            Some(facts) => facts.facts(),
            None => Facts::empty(),
        }
    }

    /// Returns the editable host fact of type `T`, if this call permits editing it.
    ///
    /// Only outgoing HTTP send calls expose an editable fact. Facts on derived HTTP handles and
    /// all non-HTTP facts remain read-only.
    ///
    /// ```compile_fail
    /// use wasm_junction::{Call, wasi::filesystem::Preopen};
    ///
    /// fn edit(call: &mut Call) {
    ///     let _ = call.fact_mut::<Preopen>();
    /// }
    /// ```
    pub fn fact_mut<T: EditableFact>(&mut self) -> Option<&mut T> {
        self.engine_facts.as_mut()?.fact_mut()
    }

    /// Reroutes this call to the function described by `signature`.
    ///
    /// The caller, callee, and arguments are preserved. Replace the arguments separately when the
    /// target function has a different parameter shape.
    ///
    /// The result is checked against the rerouted function, but the caller still expects the
    /// original function's result. Reroute only to a function with the same result type: a guest
    /// handed a result of another type traps, on every engine.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] without changing the route when the current declared arguments do not
    /// match `signature`.
    pub fn reroute(&mut self, signature: Arc<Signature>) -> Result<(), TypeError> {
        signature.check_args(&self.args)?;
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

    pub(crate) fn raw_args_mut(&mut self) -> &mut [Val] {
        &mut self.args
    }

    pub(crate) fn into_target_parts(self) -> (Arc<str>, Arc<str>, Vals) {
        (
            self.signature.interface_arc(),
            self.signature.function_arc(),
            self.args,
        )
    }

    pub(crate) fn into_engine_parts(self) -> (Vals, Option<EngineFacts>) {
        (self.args, self.engine_facts)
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
    /// use wasm_junction::{Call, CallError, Middleware, Next, Response};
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
    ///     ) -> Result<Response, CallError> {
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
    /// A view generated from one release of an interface also reads calls to a compatible release,
    /// as [`interfaces_compatible`] decides, as long as the function there has a compatible
    /// signature; a call to a function of the same name in another shape is not `T`.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] when the call names `T` but its arguments have the wrong structure.
    pub fn view<T: TypedCall>(&self) -> Result<Option<T>, TypeError> {
        names_function::<T>(&self.signature)
            .then(|| {
                self.signature.check_args(&self.args)?;
                T::from_vals(&self.args)
            })
            .transpose()
    }

    /// Replaces this call's arguments with a typed view.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] without changing the call when `T` names another function.
    pub fn set_view<T: TypedCall>(&mut self, view: T) -> Result<(), TypeError> {
        check_view_function::<T>(&self.signature)?;
        let declared = view.into_vals();
        self.signature.check_args(&declared)?;
        self.args = declared;
        Ok(())
    }

    /// Answers this call with a typed result for `T`, so a middleware can return it without
    /// running the rest of the chain.
    ///
    /// Without a binding, use [`Call::respond_with`].
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] when `T` names another function or `output` doesn't match the
    /// signature.
    pub fn respond<T: TypedCall>(&self, output: T::Output) -> Result<Response, TypeError> {
        Response::typed::<T>(self.signature.clone(), output)
    }

    /// Answers this call with a result value, or `None` for a function without a result.
    ///
    /// `respond_with(None)` answers a function that declares no result.
    ///
    /// Use this to short-circuit calls in middleware that can't know the interface; with a
    /// binding, [`Call::respond`] is simpler.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] when `result` doesn't match the signature's result type.
    pub fn respond_with(&self, result: Option<Val>) -> Result<Response, TypeError> {
        Response::checked(self.signature.clone(), result.into_iter().collect())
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

/// Returns whether `signature` describes the function that `T` views: the same function, in a
/// compatible release of its interface and with a compatible shape.
pub(crate) fn names_function<T: TypedCall>(signature: &Signature) -> bool {
    T::__signature().map_or_else(
        || {
            interfaces_compatible(signature.interface(), T::INTERFACE)
                && signature.function() == T::FUNCTION
        },
        |expected| expected.matches(signature, interfaces_compatible),
    )
}

/// Refuses a typed view of `T` for a call or result of the function `signature` describes.
pub(crate) fn check_view_function<T: TypedCall>(signature: &Signature) -> Result<(), TypeError> {
    if names_function::<T>(signature) {
        Ok(())
    } else {
        Err(TypeError::new(format!(
            "typed view of `{}.{}` does not match `{}.{}`",
            T::INTERFACE,
            T::FUNCTION,
            signature.interface(),
            signature.function()
        )))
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

    /// Encodes a typed function return value; middleware uses [`Call::respond`] and
    /// [`Response::set_view`] instead.
    #[doc(hidden)]
    fn __encode_output(value: Self::Output) -> Vals;

    /// Decodes a typed function return value; middleware uses [`Response::view`] instead.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] when the results have the wrong arity or structure.
    #[doc(hidden)]
    fn __decode_output(values: &[Val]) -> Result<Self::Output, TypeError>;

    /// Returns the WIT signature of the function, when the view was generated from WIT.
    #[doc(hidden)]
    #[must_use]
    fn __signature() -> Option<&'static Signature> {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{Call, Caller, TypedCall};
    use crate::test_views;
    use crate::{Signature, TypeError, Val, ValType, Vals};
    use wasm_junction_core::EngineFacts;
    use wasm_junction_core::wasi::http::{Method, OutgoingRequest};

    struct TextView(String);

    impl TypedCall for TextView {
        type Output = ();

        const INTERFACE: &'static str = "test:calls/view@1.0.0";
        const FUNCTION: &'static str = "set";

        fn from_vals(values: &[Val]) -> Result<Self, TypeError> {
            let [Val::String(value)] = values else {
                return Err(TypeError::new("expected one string"));
            };
            Ok(Self(value.clone()))
        }

        fn into_vals(self) -> Vals {
            vec![Val::from(self.0)]
        }

        fn __encode_output((): Self::Output) -> Vals {
            Vec::new()
        }

        fn __decode_output(values: &[Val]) -> Result<Self::Output, TypeError> {
            values
                .is_empty()
                .then_some(())
                .ok_or_else(|| TypeError::new("expected no results"))
        }
    }

    fn request() -> OutgoingRequest {
        OutgoingRequest::new(
            Method::Post,
            None,
            Some("example.test".to_owned()),
            Some("/notes".to_owned()),
            Vec::new(),
        )
    }

    fn signature(function: &str) -> Arc<Signature> {
        Arc::new(Signature::new(
            TextView::INTERFACE,
            function,
            false,
            [(Arc::from("value"), ValType::String)],
            None,
        ))
    }

    #[test]
    fn facts_survive_clone_reroute_and_typed_view_updates() {
        let expected = request();
        let mut call = Call::new(
            Caller::Host,
            "service",
            signature(TextView::FUNCTION),
            vec![Val::from("before")],
        )
        .with_engine_facts(EngineFacts::outgoing_request(expected.clone()));

        let clone = call.clone();
        call.set_view(TextView("after".to_owned())).unwrap();
        call.reroute(signature("other")).unwrap();

        assert_eq!(clone.facts().get::<OutgoingRequest>(), Some(&expected));
        assert_eq!(call.facts().get::<OutgoingRequest>(), Some(&expected));
    }

    #[test]
    fn respond_answers_only_the_called_function() {
        let call = |function| {
            Call::new(
                Caller::Host,
                "service",
                signature(function),
                vec![Val::from("value")],
            )
        };

        let response = call(TextView::FUNCTION).respond::<TextView>(()).unwrap();
        let error = call("other").respond::<TextView>(()).unwrap_err();

        assert_eq!(response.view::<TextView>(), Ok(Some(())));
        assert!(error.to_string().contains("does not match"), "{error}");
    }

    #[test]
    fn respond_refuses_a_value_of_the_wrong_type() {
        let size = Call::new(
            Caller::Host,
            "notebook",
            Arc::new(Signature::new(
                test_views::NOTES,
                "size",
                false,
                [],
                Some(ValType::U32),
            )),
            Vec::new(),
        );

        let error = size.respond::<test_views::MisencodedSize>(4).unwrap_err();

        assert!(error.to_string().contains("expected u32"), "{error}");
    }

    #[test]
    fn respond_with_checks_the_value_against_the_result_type() {
        let read = Call::new(
            Caller::Host,
            "notebook",
            Arc::new(Signature::new(
                "example:notes/notes@1.0.0",
                "read",
                false,
                [(Arc::from("name"), ValType::String)],
                Some(ValType::String),
            )),
            vec![Val::from("daily")],
        );

        let response = read.respond_with(Some(Val::from("buy tea"))).unwrap();

        assert_eq!(response.get(), Ok(Some(&Val::from("buy tea"))));
        assert!(read.respond_with(Some(Val::U32(7))).is_err());
        assert!(read.respond_with(None).is_err());
    }

    #[test]
    fn views_read_calls_of_a_compatible_release_only() {
        let read = |interface| {
            Call::new(
                Caller::Host,
                "notebook",
                Arc::new(Signature::new(
                    interface,
                    "read",
                    false,
                    [(Arc::from("name"), ValType::String)],
                    Some(ValType::String),
                )),
                vec![Val::from("daily")],
            )
        };

        let newer = read("example:notes/notes@1.2.0");
        let incompatible = read("example:notes/notes@2.0.0");

        assert_eq!(
            newer.view::<test_views::Read>().unwrap().map(|read| read.0),
            Some("daily".to_owned())
        );
        let response = newer.respond::<test_views::Read>("buy tea".to_owned());
        assert_eq!(
            response.unwrap().view::<test_views::Read>(),
            Ok(Some("buy tea".to_owned()))
        );
        assert!(incompatible.view::<test_views::Read>().unwrap().is_none());
        assert!(
            incompatible
                .respond::<test_views::Read>("buy tea".to_owned())
                .is_err()
        );
    }

    #[test]
    fn derived_http_facts_are_read_only() {
        let mut call = Call::new(
            Caller::Host,
            "service",
            signature(TextView::FUNCTION),
            vec![Val::from("value")],
        )
        .with_engine_facts(EngineFacts::http_context(request(), 1));

        assert!(call.fact_mut::<OutgoingRequest>().is_none());
    }
}
