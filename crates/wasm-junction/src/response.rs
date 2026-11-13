use std::sync::Arc;

use crate::call::{check_view_function, names_function};
use crate::{Signature, TypeError, TypedCall, Vals};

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
/// signature the target received, so a response can never return a value of the wrong type.
#[derive(Clone, Debug)]
pub struct Response {
    signature: Arc<Signature>,
    values: Vals,
}

impl Response {
    pub(crate) const fn new(signature: Arc<Signature>, values: Vals) -> Self {
        Self { signature, values }
    }

    pub(crate) fn typed<F: TypedCall>(
        signature: Arc<Signature>,
        output: F::Output,
    ) -> Result<Self, TypeError> {
        check_view_function::<F>(&signature)?;
        let values = F::output(output);
        signature.check_result(&values)?;
        Ok(Self::new(signature, values))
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
                F::decode_output(&self.values)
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
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::Response;
    use crate::test_views::{MisencodedSize, NOTES, Read};
    use crate::{Signature, Val, ValType};

    fn signature(function: &str, result: ValType) -> Arc<Signature> {
        Arc::new(Signature::new(NOTES, function, false, [], Some(result)))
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
}
