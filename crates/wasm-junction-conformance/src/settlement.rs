use std::sync::Arc;

use wasm_junction::__engine::{Engine, ImportDispatcher, InvocationContext, import_dispatcher};
use wasm_junction::{
    App, Call, CallError, CallErrorKind, Caller, Component, Middleware, Next, Response, Val,
};

use crate::{
    FixtureError, RESOURCE_CLIENT, RESOURCE_HOST, ResourceHost, Trace, resource_component,
};

/// Hides the sessions a component returns from the host, and refuses the host's round trips
/// without calling the component.
struct Intercept;

impl Middleware for Intercept {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if *call.caller() != Caller::Host {
            return next.run(call).await;
        }
        match call.function() {
            "round-trip" => Err(CallError::refused("round trips are refused")),
            "return-sessions" => {
                let mut response = next.run(call).await?;
                response.set(Val::List(Vec::new()))?;
                Ok(response)
            }
            _ => next.run(call).await,
        }
    }
}

/// Checks that the handles of a host call to a component's export are dropped at their issuers,
/// within the call's invocation, when middleware replaces the result that holds them, answers
/// without reaching the component, or when the call names a function the component lacks.
///
/// # Errors
///
/// Returns [`FixtureError`] if a handle leaks, or is dropped after its invocation ended.
pub async fn run_settled_export_handles(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let host = ResourceHost::default();
    let trace = Trace::default();
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(trace.clone())
        .middleware(Intercept)
        .build()
        .map_err(FixtureError::source)?;
    let component = Component::from_bytes(resource_component()).map_err(FixtureError::source)?;
    let component = app
        .load("resource-client", component)
        .link(host.clone().provided())
        .await
        .map_err(FixtureError::source)?;

    let sessions = component
        .call(RESOURCE_CLIENT, "return-sessions", Vec::new())
        .await
        .map_err(FixtureError::source)?;
    if sessions != [Val::List(Vec::new())] || host.active_resources() != 0 {
        return Err(FixtureError::new(format!(
            "replaced sessions leaked: {sessions:?}, {} still active",
            host.active_resources()
        )));
    }
    let entries = trace.entries();
    let drops = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.starts_with("resource drop "))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let end = entries
        .iter()
        .position(|entry| entry == "invocation end resource-client");
    if drops.len() != 2 || end.is_none_or(|end| drops.iter().any(|drop| *drop > end)) {
        return Err(FixtureError::new(format!(
            "replaced sessions were not dropped within their invocation: {entries:#?}"
        )));
    }

    let imports = import_dispatcher(&component).map_err(FixtureError::source)?;
    for function in ["round-trip", "no-such-function"] {
        let session = ImportDispatcher::call(
            &*imports,
            InvocationContext::default(),
            Arc::from("resource-client"),
            Arc::from(RESOURCE_HOST),
            Arc::from("[constructor]session"),
            vec![Val::from("Lin")],
        )
        .await
        .map_err(FixtureError::source)?;
        let refused = component.call(RESOURCE_CLIENT, function, session).await;
        if !refused
            .as_ref()
            .is_err_and(|error| error.kind() == CallErrorKind::Refused)
            || host.active_resources() != 0
        {
            return Err(FixtureError::new(format!(
                "a session the host passed to `{function}` leaked when the call was refused: \
                 {refused:?}, {} still active",
                host.active_resources()
            )));
        }
    }
    Ok(())
}
