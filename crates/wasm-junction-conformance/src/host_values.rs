use std::fmt::Debug;
use std::sync::{Arc, Mutex, PoisonError};

use wasm_junction::__engine::Engine;
use wasm_junction::{
    App, Call, CallError, CallErrorKind, Component, Loaded, Middleware, Next, Provided, Resource,
    Response, Val,
};

use crate::hooks::{hooks, tools, tricks};
use crate::runner::expect_pending;
use crate::{
    ConsentGate, FixtureError, PausedCall, ToolHost, Trace, hook_component, hook_tricks_component,
    unstartable_hook_component,
};

/// Refuses the calls to one function, once told which.
#[derive(Clone, Default)]
struct Veto(Arc<Mutex<Option<&'static str>>>);

impl Veto {
    fn refuse(&self, function: &'static str) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(function);
    }
}

impl Middleware for Veto {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let vetoed = *self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if vetoed.is_some_and(|vetoed| vetoed == call.function()) {
            return Err(CallError::refused(format!(
                "`{}` is vetoed",
                call.function()
            )));
        }
        next.run(call).await
    }
}

/// The hook and the trickster, loaded with one tools host and middleware that traces, vetoes and
/// parks their calls.
struct Hook {
    hooks: hooks::Hooks,
    tricks: tricks::Tricks,
    host: ToolHost,
    trace: Trace,
    veto: Veto,
    discard_gate: ConsentGate,
    resume_gate: ConsentGate,
    review_gate: ConsentGate,
}

impl Hook {
    async fn load(engine: impl Engine + 'static) -> Result<Self, FixtureError> {
        let (host, trace, veto) = (ToolHost::default(), Trace::default(), Veto::default());
        let discard_gate = ConsentGate::new(hooks::INTERFACE, "discard");
        let resume_gate = ConsentGate::new(tools::INTERFACE, "resume");
        let review_gate = ConsentGate::new(tools::INTERFACE, "[method]paused-call.tool");
        let app = App::builder()
            .__custom_engine(engine)
            .middleware(trace.clone())
            .middleware(veto.clone())
            .middleware(discard_gate.clone())
            .middleware(resume_gate.clone())
            .middleware(review_gate.clone())
            .build()
            .map_err(FixtureError::source)?;
        let tools = host.clone().provided();
        let hooks = load(&app, "hook", hook_component(), tools.clone())
            .await?
            .get::<hooks::Hooks>()
            .map_err(FixtureError::source)?;
        let tricks = load(&app, "tricks", hook_tricks_component(), tools)
            .await?
            .get::<tricks::Tricks>()
            .map_err(FixtureError::source)?;
        Ok(Self {
            hooks,
            tricks,
            host,
            trace,
            veto,
            discard_gate,
            resume_gate,
            review_gate,
        })
    }

    fn expect_events(&self, expected: &[&str]) -> Result<(), FixtureError> {
        expect_eq("tool events", &self.host.events(), expected)
    }

    /// Checks that each paused call was dropped within the invocation that owned it, where
    /// audit middleware still sees it, and returns how many were.
    fn drops_within_invocations(&self) -> Result<usize, FixtureError> {
        let entries = self.trace.entries();
        let (mut open, mut drops) = (false, 0);
        for entry in &entries {
            if entry.starts_with("invocation start ") {
                open = true;
            } else if entry.starts_with("invocation end ") {
                open = false;
            } else if entry.starts_with("resource drop ") {
                if !open {
                    return Err(FixtureError::new(format!(
                        "a paused call was dropped outside its invocation: {entries:#?}"
                    )));
                }
                drops += 1;
            }
        }
        Ok(drops)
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

/// Gives the hook paused calls that the call never consumes: one middleware refuses, one dropped
/// before it reaches the guest, one dropped while the guest passes it on, and one dropped while
/// the guest still holds it. Checks that each is dropped at the tools host exactly once, within
/// its invocation.
///
/// # Errors
///
/// Returns [`FixtureError`] if a paused call is dropped twice, not at all, or after its invocation
/// ended.
pub async fn run_unconsumed_host_values(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let hook = Hook::load(engine).await?;
    hook.veto.refuse("abandon");
    let vetoed = hook.hooks.abandon(PausedCall::new("write-file")).await;
    expect_refusal(vetoed, "`abandon` is vetoed")?;
    let discard = hook.hooks.discard(PausedCall::new("read-file"));
    drop_parked(&hook.discard_gate, discard).await?;
    let resume = hook.hooks.resume_now(PausedCall::new("list-files"));
    drop_parked(&hook.resume_gate, resume).await?;
    let review = hook.hooks.review_owned(PausedCall::new("delete-file"));
    drop_parked(&hook.review_gate, review).await?;

    hook.expect_events(&[
        "dropped write-file",
        "dropped read-file",
        "dropped list-files",
        "dropped delete-file",
    ])?;
    expect_eq("resource drops", &hook.drops_within_invocations()?, &4)
}

/// Checks that a paused call the hook returns comes back as the same value, that one the hook
/// creates comes back as the tools host's value, and that a result of the wrong type is refused
/// and dropped at the tools host.
///
/// # Errors
///
/// Returns [`FixtureError`] if a returned value is a copy, or a paused call is dropped wrongly.
pub async fn run_returned_host_values(engine: impl Engine + 'static) -> Result<(), FixtureError> {
    let hook = Hook::load(engine).await?;
    let call = PausedCall::new("read-file");
    let address = call.tool().as_ptr();
    let returned = hook
        .hooks
        .pass_through(call)
        .await
        .map_err(FixtureError::source)?;
    expect_eq(
        "returned call",
        &(returned.tool(), returned.tool().as_ptr()),
        &("read-file", address),
    )?;
    let paused: PausedCall = hook
        .hooks
        .pause("list-files")
        .await
        .map_err(FixtureError::source)?;
    expect_eq("paused call", &paused, &PausedCall::new("list-files"))?;
    hook.expect_events(&[])?;

    let mistyped = hook.hooks.pause::<String>("write-file").await;
    expect_refusal(
        mistyped,
        "values are `wasm_junction_conformance::hooks::PausedCall`",
    )?;
    hook.expect_events(&["dropped write-file"])
}

/// Lends the hook a paused call to review, and checks that the guest reads the host's own value
/// and can neither take nor keep it, and that the host's value is intact and never dropped, even
/// when the review is dropped while the guest reads it.
///
/// `enforces_borrow_scope` says whether the engine enforces the component model's borrow rules
/// itself. Wasmtime does, and traps a guest that passes a borrow on as owned, or that returns
/// still holding one. jco does not: the framework then refuses the borrow passed on as owned,
/// since the call only lent it, and a borrow the guest keeps ends with its instance and the call.
///
/// # Errors
///
/// Returns [`FixtureError`] if the guest reads a copy, takes or keeps the loan, the engine
/// enforces borrows otherwise than `enforces_borrow_scope` says, or the loan outlives a call.
pub async fn run_lent_host_values(
    engine: impl Engine + 'static,
    enforces_borrow_scope: bool,
) -> Result<(), FixtureError> {
    let hook = Hook::load(engine).await?;
    let call = Arc::new(PausedCall::new("read-file"));
    let verdict = hook.hooks.review(&call).await;
    expect_eq(
        "verdict",
        &verdict.map_err(FixtureError::source)?,
        "allow read-file",
    )?;
    expect_eq(
        "reviewed calls",
        &hook.host.reviewed(),
        &[Arc::as_ptr(&call).addr()],
    )?;
    expect_eq(
        "review trace",
        &hook.trace.entries(),
        &[
            "invocation start hook",
            "call host → hook example:hooks/hooks@0.1.0.review(call=borrow(example:hooks/tools@0.1.0/paused-call#0))",
            "call hook → host example:hooks/tools@0.1.0.[method]paused-call.tool(self=borrow(example:hooks/tools@0.1.0/paused-call#0))",
            "return hook → host example:hooks/tools@0.1.0.[method]paused-call.tool(\"read-file\")",
            "return host → hook example:hooks/hooks@0.1.0.review(\"allow read-file\")",
            "invocation end hook",
        ],
    )?;

    let stolen = hook.tricks.steal(&call).await;
    let kept = hook.tricks.keep(&call).await;
    if enforces_borrow_scope {
        expect_failure(
            stolen,
            CallErrorKind::Trap,
            "cannot lift own resource from a borrow",
        )?;
        expect_failure(kept, CallErrorKind::Trap, "borrow handles still remain")?;
    } else {
        expect_failure(stolen, CallErrorKind::Refused, "is no longer owned")?;
        expect_eq("kept borrow", &kept.map_err(FixtureError::source)?, &())?;
    }
    expect_eq("loans after the tricks", &Arc::strong_count(&call), &1)?;
    drop_parked(&hook.review_gate, hook.hooks.review(&call)).await?;
    expect_eq(
        "loans after a dropped review",
        &Arc::strong_count(&call),
        &1,
    )?;
    hook.expect_events(&[])?;
    expect_eq("resource drops", &hook.drops_within_invocations()?, &0)
}

/// Replaces the paused call that the hook named `hook` returns with another, once given one.
#[derive(Clone, Default)]
struct Swap(Arc<Mutex<Option<Resource>>>);

impl Swap {
    fn replace_next(&self, replacement: Resource) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(replacement);
    }
}

impl Middleware for Swap {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        let pause = call.callee() == "hook" && call.function() == "pause";
        let mut response = next.run(call).await?;
        if pause
            && let Some(replacement) = self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
        {
            response.set(Val::Resource(replacement))?;
        }
        Ok(response)
    }
}

/// Checks which paused calls a hook's result brings back: one the guest forges never does, one
/// another tools host issued comes back from that host, and one no host issued is refused. The
/// paused call that middleware replaced is dropped at the tools host that issued it.
///
/// # Errors
///
/// Returns [`FixtureError`] if a forged or unissued paused call comes back, a foreign one doesn't,
/// or a replaced one leaks.
pub async fn run_host_value_results_by_issuer(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let (ours, theirs, swap) = (ToolHost::default(), ToolHost::default(), Swap::default());
    let app = App::builder()
        .__custom_engine(engine)
        .middleware(swap.clone())
        .build()
        .map_err(FixtureError::source)?;
    let our_tools = ours.clone().provided();
    let tricks = load(&app, "tricks", hook_tricks_component(), our_tools.clone()).await?;
    let forged = tricks
        .get::<tricks::Tricks>()
        .map_err(FixtureError::source)?
        .forge::<PausedCall>()
        .await;
    expect_failure(forged, CallErrorKind::Trap, "")?;

    let their_hook = load(
        &app,
        "their-hook",
        hook_component(),
        theirs.clone().provided(),
    )
    .await?;
    let paused = their_hook
        .call(hooks::INTERFACE, "pause", vec![Val::from("foreign")])
        .await
        .map_err(FixtureError::source)?;
    let [Val::Resource(foreign)] = paused.as_slice() else {
        return Err(FixtureError::new(format!("no paused call: {paused:?}")));
    };
    let hooks = load(&app, "hook", hook_component(), our_tools)
        .await?
        .get::<hooks::Hooks>()
        .map_err(FixtureError::source)?;
    swap.replace_next(foreign.clone());
    let swapped = hooks.pause::<PausedCall>("mine").await;
    expect_eq(
        "foreign call",
        &swapped.map_err(FixtureError::source)?,
        &PausedCall::new("foreign"),
    )?;

    swap.replace_next(Resource::__owned(tools::INTERFACE, "paused-call", 0));
    let unissued = hooks.pause::<PausedCall>("also-mine").await;
    expect_failure(
        unissued,
        CallErrorKind::Unavailable,
        "was not issued by a host provider",
    )?;
    expect_eq("foreign tool events", &theirs.events(), &[] as &[&str])?;
    expect_eq(
        "our tool events",
        &ours.events(),
        &["dropped mine", "dropped also-mine"],
    )
}

/// Gives paused calls to calls that fail before the guest holds them, to a hook that traps while
/// it starts and with arguments that don't fit the export, and checks that the tools host drops
/// each given call once and never a lent one.
///
/// A stray argument after a paused call fails once the engine has lowered the paused call: on
/// Wasmtime, which lowers every argument before it checks their count, when calling the hook,
/// and on jco, which lowers them before it instantiates, when calling the unstartable hook.
///
/// # Errors
///
/// Returns [`FixtureError`] if a call succeeds or its cleanup fails, a given paused call leaks or
/// is dropped twice, or a lent one is dropped or kept.
pub async fn run_host_values_of_failed_calls(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let host = ToolHost::default();
    let app = App::builder()
        .__custom_engine(engine)
        .build()
        .map_err(FixtureError::source)?;
    let tools = host.clone().provided();
    let unstartable = load(
        &app,
        "unstartable",
        unstartable_hook_component(),
        tools.clone(),
    )
    .await?;
    let hooks = unstartable
        .get::<hooks::Hooks>()
        .map_err(FixtureError::source)?;
    expect_clean_failure(hooks.abandon(PausedCall::new("write-file")).await)?;
    let lent = Arc::new(PausedCall::new("list-files"));
    expect_clean_failure(hooks.review(&lent).await)?;
    expect_eq("lent call references", &Arc::strong_count(&lent), &1)?;
    expect_eq("tool events", &host.events(), &["dropped write-file"])?;

    let hook = load(&app, "hook", hook_component(), tools).await?;
    let stray = || Val::from("stray");
    let read = pause(&hook, "read-file").await?;
    expect_clean_failure(
        hook.call(hooks::INTERFACE, "abandon", vec![stray(), read])
            .await,
    )?;
    let delete = pause(&hook, "delete-file").await?;
    expect_clean_failure(
        hook.call(hooks::INTERFACE, "abandon", vec![delete, stray()])
            .await,
    )?;
    let rename = pause(&hook, "rename-file").await?;
    let both = vec![rename, stray()];
    expect_clean_failure(
        unstartable
            .call(hooks::INTERFACE, "abandon-both", both)
            .await,
    )?;
    expect_eq(
        "tool events",
        &host.events(),
        &[
            "dropped write-file",
            "dropped read-file",
            "dropped delete-file",
            "dropped rename-file",
        ],
    )
}

/// Has `hook` pause a call to `tool`, and returns the paused call.
async fn pause(hook: &Loaded, tool: &str) -> Result<Val, FixtureError> {
    let paused = hook
        .call(hooks::INTERFACE, "pause", vec![Val::from(tool)])
        .await
        .map_err(FixtureError::source)?;
    paused
        .into_iter()
        .next()
        .ok_or_else(|| FixtureError::new("the hook paused no call"))
}

/// Checks that a call failed, and that its cleanup dropped nothing its provider refused, such as a
/// lent value or one already dropped.
fn expect_clean_failure<T: Debug>(result: Result<T, CallError>) -> Result<(), FixtureError> {
    match result {
        Err(error) if error.cleanup_error().is_none() => Ok(()),
        other => Err(FixtureError::new(format!(
            "expected a failure with a clean cleanup, got {other:?}"
        ))),
    }
}

/// Drops `call` once `gate` parks it.
async fn drop_parked<T: Debug>(
    gate: &ConsentGate,
    call: impl Future<Output = Result<T, CallError>>,
) -> Result<(), FixtureError> {
    gate.park_next().map_err(FixtureError::source)?;
    {
        let mut call = std::pin::pin!(call);
        expect_pending(call.as_mut(), "the gate").await?;
        gate.wait_until_entered().await;
    }
    gate.release();
    Ok(())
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
    expect_failure(result, CallErrorKind::Refused, reason)
}

fn expect_failure<T: Debug>(
    result: Result<T, CallError>,
    kind: CallErrorKind,
    reason: &str,
) -> Result<(), FixtureError> {
    match result {
        Err(error) if error.kind() == kind && error.message().contains(reason) => Ok(()),
        other => Err(FixtureError::new(format!(
            "expected a {kind:?} failure naming {reason:?}, got {other:?}"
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
