#[allow(
    clippy::wildcard_imports,
    reason = "request context shares the parent HTTP value machinery"
)]
use super::*;

pub(super) type Headers = Vec<(String, Vec<u8>)>;
pub(super) type RequestContext = (
    Method,
    Option<Scheme>,
    Option<String>,
    Option<String>,
    Headers,
);

pub(super) fn fact(context: &RequestContext) -> wasm_junction_core::wasi::http::OutgoingRequest {
    use wasm_junction_core::wasi::http::{
        Method as FactMethod, OutgoingRequest, Scheme as FactScheme,
    };

    let method = match &context.0 {
        Method::Get => FactMethod::Get,
        Method::Head => FactMethod::Head,
        Method::Post => FactMethod::Post,
        Method::Put => FactMethod::Put,
        Method::Delete => FactMethod::Delete,
        Method::Connect => FactMethod::Connect,
        Method::Options => FactMethod::Options,
        Method::Trace => FactMethod::Trace,
        Method::Patch => FactMethod::Patch,
        Method::Other(value) => FactMethod::Other(value.clone()),
    };
    let scheme = context.1.as_ref().map(|scheme| match scheme {
        Scheme::Http => FactScheme::Http,
        Scheme::Https => FactScheme::Https,
        Scheme::Other(value) => FactScheme::Other(value.clone()),
    });
    OutgoingRequest::new(
        method,
        scheme,
        context.2.clone(),
        context.3.clone(),
        context.4.clone(),
    )
}

pub(super) fn read(
    store: &mut StoreData,
    request: &Resource<HostOutgoingRequest>,
) -> wasmtime::Result<RequestContext> {
    let id = request.rep();
    let mut view = views::http(store);
    let fields = OutgoingRequestApi::headers(&mut view, Resource::new_borrow(id))?;
    let context = (
        OutgoingRequestApi::method(&mut view, Resource::new_borrow(id))?,
        OutgoingRequestApi::scheme(&mut view, Resource::new_borrow(id))?,
        OutgoingRequestApi::authority(&mut view, Resource::new_borrow(id))?,
        OutgoingRequestApi::path_with_query(&mut view, Resource::new_borrow(id))?,
        HostFields::entries(&mut view, Resource::new_borrow(fields.rep()))?,
    );
    HostFields::drop(&mut view, fields)?;
    Ok(context)
}

pub(super) fn apply(
    store: &mut StoreData,
    request: &Resource<HostOutgoingRequest>,
    context: &RequestContext,
) -> Result<(), CallError> {
    let validated = super::super::http_validation::validate(&fact(context))?;
    let id = request.rep();
    let mut view = views::http(store);
    let fields = HostFields::from_list(&mut view, validated.headers)
        .map_err(|_| CallError::refused("middleware produced invalid HTTP request headers"))?;
    let fields = view
        .table
        .delete(fields)
        .map_err(|error| CallError::trap(error.to_string()))?;
    let request = view
        .table
        .get_mut(&Resource::<HostOutgoingRequest>::new_borrow(id))
        .map_err(|error| CallError::trap(error.to_string()))?;
    request.method = validated.method.into();
    request.scheme = validated.scheme.map(|scheme| match scheme.as_str() {
        "http" => Scheme::Http,
        "https" => Scheme::Https,
        _ => Scheme::Other(scheme.to_string()),
    });
    request.authority = validated.authority.map(|value| value.to_string());
    request.path_with_query = validated.path_with_query.map(|value| value.to_string());
    request.headers = fields;
    Ok(())
}

pub(super) fn value(context: RequestContext) -> Val {
    Val::Tuple(vec![
        into_http_val(context.0),
        into_http_val(context.1),
        into_http_val(context.2),
        into_http_val(context.3),
        into_http_val(context.4),
    ])
}
