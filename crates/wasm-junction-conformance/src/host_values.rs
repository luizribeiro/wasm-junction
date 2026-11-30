use std::fmt::Debug;

use wasm_junction::__engine::Engine;
use wasm_junction::{App, CallError, CallErrorKind, Component, Loaded, Provided};

use crate::hooks::hooks;
use crate::{FixtureError, PausedCall, ToolHost, Trace, hook_component};

/// The hook, loaded with the tools host and a tracer.
struct Hook {
    hooks: hooks::Hooks,
    host: ToolHost,
    trace: Trace,
}

impl Hook {
    async fn load(engine: impl Engine + 'static) -> Result<Self, FixtureError> {
        let (host, trace) = (ToolHost::default(), Trace::default());
        let app = App::builder()
            .__custom_engine(engine)
            .middleware(trace.clone())
            .build()
            .map_err(FixtureError::source)?;
        let hooks = load(&app, "hook", hook_component(), host.clone().provided())
            .await?
            .get::<hooks::Hooks>()
            .map_err(FixtureError::source)?;
        Ok(Self { hooks, host, trace })
    }

    fn expect_events(&self, expected: &[&str]) -> Result<(), FixtureError> {
        expect_eq("tool events", &self.host.events(), expected)
    }
}

/// Gives the hook paused calls it resumes, drops and abandons, and checks that each reaches the
/// tools host once, and that a value of the wrong type is refused.
///
/// # Errors
///
/// Returns [`FixtureError`] if a call fails, a paused call is dropped twice or not at all, or the
/// trace differs.
pub async fn run_given_host_values(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let hook = Hook::load(engine).await?;
    let resumed = hook.hooks.resume_now(PausedCall::new("read-file")).await;
    expect_eq(
        "resume",
        &resumed.map_err(FixtureError::source)?,
        "resumed read-file",
    )?;
    hook.hooks
        .discard(PausedCall::new("write-file"))
        .await
        .map_err(FixtureError::source)?;
    hook.trace.clear();
    hook.hooks
        .abandon(PausedCall::new("delete-file"))
        .await
        .map_err(FixtureError::source)?;
    hook.expect_events(&[
        "resumed read-file",
        "dropped write-file",
        "dropped delete-file",
    ])?;
    expect_eq(
        "abandoned call trace",
        &hook.trace.entries(),
        &[
            "invocation start hook",
            "call host → hook example:hooks/hooks@0.1.0.abandon(call=own(example:hooks/tools@0.1.0/paused-call#2))",
            "resource drop example:hooks/tools@0.1.0/paused-call#2",
            "return host → hook example:hooks/hooks@0.1.0.abandon()",
            "invocation end hook",
        ],
    )?;

    let error = hook.hooks.discard(String::from("write-file")).await;
    expect_refusal(
        error,
        "`example:hooks/tools@0.1.0/paused-call` values are \
         `wasm_junction_conformance::hooks::PausedCall`, not `alloc::string::String`",
    )?;
    hook.expect_events(&[
        "resumed read-file",
        "dropped write-file",
        "dropped delete-file",
    ])
}

async fn load(
    app: &App,
    name: &str,
    bytes: &'static [u8],
    tools: Provided,
) -> Result<Loaded, FixtureError> {
    app.load(
        name,
        Component::from_bytes(bytes).map_err(FixtureError::source)?,
    )
    .link(tools)
    .await
    .map_err(FixtureError::source)
}

fn expect_refusal<T: Debug>(
    result: Result<T, CallError>,
    reason: &str,
) -> Result<(), FixtureError> {
    match result {
        Err(error)
            if error.kind() == CallErrorKind::Refused && error.message().contains(reason) =>
        {
            Ok(())
        }
        other => Err(FixtureError::new(format!(
            "expected a refusal naming {reason:?}, got {other:?}"
        ))),
    }
}

fn expect_eq<T: Debug + PartialEq<E>, E: Debug + ?Sized>(
    what: &str,
    actual: &T,
    expected: &E,
) -> Result<(), FixtureError> {
    if actual == expected {
        Ok(())
    } else {
        Err(FixtureError::new(format!(
            "unexpected {what}: {actual:?}, expected {expected:?}"
        )))
    }
}
