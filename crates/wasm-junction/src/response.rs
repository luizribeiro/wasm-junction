use std::sync::Arc;

use crate::call::{check_view_function, names_function};
use crate::{Signature, TypeError, TypedCall, Val, Vals};

/// The result of one call, checked against the signature its target received.
///
/// Middleware receives a response from [`Next::run`](crate::Next::run) and returns one from
/// [`Middleware::call`](crate::Middleware::call). Use [`Response::view`] when you have the
/// generated binding for the function, and [`Response::set_view`] to rewrite its result.
/// Middleware that can't know the interface, such as a tracer, reads and replaces the result value
/// with [`Response::get`] and [`Response::set`]. To answer a call without running the rest of the
/// chain, build a response with [`Call::respond`](crate::Call::respond).
///
/// Whatever middleware does, the result that leaves the chain is checked once more against the
/// signature of the function the response answers, so a response can never return a value of the
/// wrong type.
///
/// This middleware short-circuits reads of private notes, then reads each note it lets through
/// and rewrites the ones that mention a password:
///
/// ```
/// use wasm_junction::{Call, CallError, Middleware, Next, Response};
///
/// wasm_junction::bindgen!({ path: "tests/fixtures/host/wit" });
///
/// use notes::call::Read;
///
/// struct GuardNotes;
///
/// impl Middleware for GuardNotes {
///     async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
///         if let Some(read) = call.view::<Read>()?
///             && read.name.starts_with("private/")
///         {
///             return Ok(call.respond::<Read>(Err(notes::AccessError::Denied))?);
///         }
///         let mut response = next.run(call).await?;
///         if let Some(Ok(mut note)) = response.view::<Read>()?
///             && note.body.as_deref().is_some_and(|body| body.contains("password"))
///         {
///             note.body = Some("[redacted]".to_owned());
///             response.set_view::<Read>(Ok(note))?;
///         }
///         Ok(response)
///     }
/// }
/// # fn main() {}
/// ```
///
/// A tracer reads the result by its declared type instead:
///
/// ```
/// use wasm_junction::{Call, CallError, Middleware, Next, Response};
///
/// struct Trace;
///
/// impl Middleware for Trace {
///     async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
///         let label = call.to_string();
///         let response = next.run(call).await?;
///         println!("{label} returned {:?}", response.get()?);
///         Ok(response)
///     }
/// }
/// ```
#[derive(Clone, Debug)]
pub struct Response {
    signature: Arc<Signature>,
    values: Vals,
}

impl Response {
    pub(crate) const fn new(signature: Arc<Signature>, values: Vals) -> Self {
        Self { signature, values }
    }

    pub(crate) fn checked(signature: Arc<Signature>, values: Vals) -> Result<Self, TypeError> {
        signature.check_result(&values)?;
        Ok(Self::new(signature, values))
    }

    pub(crate) fn typed<F: TypedCall>(
        signature: Arc<Signature>,
        output: F::Output,
    ) -> Result<Self, TypeError> {
        check_view_function::<F>(&signature)?;
        Self::checked(signature, F::__encode_output(output))
    }

    pub(crate) fn values(&self) -> &[Val] {
        &self.values
    }

    pub(crate) fn values_mut(&mut self) -> &mut [Val] {
        &mut self.values
    }

    pub(crate) fn into_checked_values(self) -> Result<Vals, TypeError> {
        self.signature.check_result(&self.values)?;
        Ok(self.values)
    }

    /// Returns the signature of the function this response answers.
    #[must_use]
    pub fn signature(&self) -> &Signature {
        &self.signature
    }

    /// Decodes this response as the result of `F`, or returns `None` when it answers another
    /// function.
    ///
    /// The view is an owned copy: change it and pass it to [`Response::set_view`] to rewrite the
    /// result.
    ///
    /// A response answers the function its target received, so when an inner middleware
    /// [rerouted](crate::Call::reroute) the call, a view of the original function is `None`.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] when the response answers `F` but its value doesn't match the
    /// signature.
    pub fn view<F: TypedCall>(&self) -> Result<Option<F::Output>, TypeError> {
        names_function::<F>(&self.signature)
            .then(|| {
                self.signature.check_result(&self.values)?;
                F::__decode_output(&self.values)
            })
            .transpose()
    }

    /// Replaces this response's result with a typed value for `F`.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] without changing the response when it answers another function or
    /// `output` doesn't match the signature.
    pub fn set_view<F: TypedCall>(&mut self, output: F::Output) -> Result<(), TypeError> {
        *self = Self::typed::<F>(self.signature.clone(), output)?;
        Ok(())
    }

    /// Returns the result value, or `None` for a function that declares no result.
    ///
    /// Use this with [`Response::set`] in middleware that can't know the interface, such as a
    /// tracer; with a binding, [`Response::view`] is simpler.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] when the values don't match the signature's result type.
    pub fn get(&self) -> Result<Option<&Val>, TypeError> {
        self.signature.check_result(&self.values)?;
        Ok(self.values.first())
    }

    /// Converts the result value to its Rust representation.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] when the function declares no result, or when type checking or
    /// conversion fails.
    pub fn get_as<T>(&self) -> Result<T, TypeError>
    where
        for<'value> T: TryFrom<&'value Val, Error = TypeError>,
    {
        let value = self.get()?.ok_or_else(|| {
            TypeError::new(format!(
                "{}.{}: function has no result",
                self.signature.interface(),
                self.signature.function()
            ))
        })?;
        T::try_from(value)
    }

    /// Replaces the result value after checking it against the signature's result type.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError`] without changing the response when the function declares no result
    /// or `value` has the wrong WIT type.
    pub fn set(&mut self, value: impl Into<Val>) -> Result<(), TypeError> {
        *self = Self::checked(self.signature.clone(), vec![value.into()])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    use super::Response;
    use crate::test_views::{MisencodedSize, NOTES, Read};
    use crate::{InputStream, OutputStream, Signature, Val, ValType};

    fn signature(function: &str, result: ValType) -> Arc<Signature> {
        Arc::new(Signature::new(NOTES, function, false, [], Some(result)))
    }

    fn cleared() -> Response {
        Response::new(
            Arc::new(Signature::new(NOTES, "clear", false, [], None)),
            Vec::new(),
        )
    }

    fn summary() -> Response {
        Response::new(
            signature("read", ValType::String),
            vec![Val::from("buy tea")],
        )
    }

    #[test]
    fn a_view_decodes_the_result_of_its_function() {
        assert_eq!(summary().view::<Read>(), Ok(Some("buy tea".to_owned())));
    }

    #[test]
    fn a_view_of_another_function_is_none() {
        let size = Response::new(signature("size", ValType::U32), vec![Val::U32(3)]);

        assert_eq!(size.view::<Read>(), Ok(None));
    }

    #[test]
    fn a_view_of_a_mistyped_result_is_a_type_error() {
        let mistyped = Response::new(signature("read", ValType::String), vec![Val::U32(7)]);

        assert!(mistyped.view::<Read>().is_err());
    }

    #[test]
    fn set_view_rewrites_the_result() {
        let mut response = summary();

        response.set_view::<Read>("[redacted]".to_owned()).unwrap();

        assert_eq!(response.view::<Read>(), Ok(Some("[redacted]".to_owned())));
    }

    #[test]
    fn set_view_refuses_another_function_or_a_mistyped_value() {
        let mut other = summary();
        let mut size = Response::new(signature("size", ValType::U32), vec![Val::U32(3)]);

        let wrong_function = other.set_view::<MisencodedSize>(4).unwrap_err();
        let wrong_type = size.set_view::<MisencodedSize>(4).unwrap_err();

        assert!(
            wrong_function.to_string().contains("does not match"),
            "{wrong_function}"
        );
        assert!(
            wrong_type.to_string().contains("expected u32"),
            "{wrong_type}"
        );
        assert_eq!(other.view::<Read>(), Ok(Some("buy tea".to_owned())));
        assert_eq!(size.view::<MisencodedSize>(), Ok(Some(3)));
    }

    #[test]
    fn get_reads_the_result_by_its_declared_type() {
        let mistyped = Response::new(signature("read", ValType::String), vec![Val::U32(7)]);

        assert_eq!(summary().get(), Ok(Some(&Val::from("buy tea"))));
        assert_eq!(summary().get_as::<String>(), Ok("buy tea".to_owned()));
        assert_eq!(cleared().get(), Ok(None));
        assert!(mistyped.get().is_err());
        assert!(summary().get_as::<u32>().is_err());
        let error = cleared().get_as::<String>().unwrap_err();
        assert!(error.to_string().contains("has no result"), "{error}");
    }

    #[test]
    fn set_replaces_the_result_only_with_a_value_of_its_type() {
        let mut response = summary();
        let mut cleared = cleared();

        response.set("[redacted]").unwrap();
        let wrong_type = response.set(Val::U32(7)).unwrap_err();
        let no_result = cleared.set("unexpected").unwrap_err();

        assert!(
            wrong_type.to_string().contains("expected string"),
            "{wrong_type}"
        );
        assert!(
            no_result.to_string().contains("expected no result"),
            "{no_result}"
        );
        assert_eq!(response.get_as::<String>(), Ok("[redacted]".to_owned()));
        assert_eq!(cleared.get(), Ok(None));
    }

    fn ready<F: Future>(future: F) -> F::Output {
        match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("a finished stream was still pending"),
        }
    }

    #[test]
    fn a_refused_set_leaves_a_streamed_result_readable() {
        let tags = ValType::Stream(Some(Box::new(ValType::String)));
        let mut response = Response::new(
            signature("tags", tags),
            vec![Val::from(OutputStream::from_items([
                "rust".to_owned(),
                "wasm".to_owned(),
            ]))],
        );
        let Some(Val::Stream(stream)) = response.get().unwrap().cloned() else {
            panic!("tags returned no stream");
        };

        let refused = response.set(Val::List(vec![Val::Stream(stream.filter_items(|_| false))]));

        assert!(refused.is_err());
        let Some(Val::Stream(mut original)) = response.get().unwrap().cloned() else {
            panic!("the refused set replaced the stream");
        };
        let items = InputStream::<String>::from_handle(original.take()).unwrap();
        assert_eq!(ready(items.read_all()).unwrap(), ["rust", "wasm"]);
    }
}
