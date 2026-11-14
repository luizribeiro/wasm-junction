use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;

use wasm_junction::__engine::Engine;
use wasm_junction::{
    App, AppBuilder, Call, CallError, CallErrorKind, Caller, Loaded, Middleware, Next, Response,
    Val, Vals,
};

use crate::cancel::drive_until;
use crate::instantiations::CountedEngine;
use crate::parked::{HELD, HeldCalls, PendingCall, expect_journal, holding, park_all, routed_app};
use crate::runner::{expect_unavailable, expect_values, reload_component};
use crate::{
    FixtureError, ReloadHost, RoutedHost, TRANSLATOR, WRITER, reload_breaking_component,
    translator_v2_component,
};

const DRAFT: &str = "draft";
/// The translator is compiled first, then the writer, then any replacement translator.
const LOADED_TRANSLATOR: usize = 0;
const REPLACEMENT: usize = 2;

/// Where a parked call to the translator comes from.
#[derive(Clone, Copy)]
enum Route {
    Host,
    Writer,
}

impl Route {
    /// Holds this route's calls to the translator before they reach it.
    fn held(self) -> HeldCalls {
        match self {
            Self::Host => HeldCalls::new("host call", |call| {
                call.interface() == TRANSLATOR && matches!(call.caller(), Caller::Host)
            }),
            Self::Writer => HeldCalls::new("hop", |call| {
                call.interface() == TRANSLATOR && matches!(call.caller(), Caller::Component(_))
            }),
        }
    }

    fn call<'a, E>(self, parking: &'a Parking<E>, text: &str) -> PendingCall<'a> {
        match self {
            Self::Host => Box::pin(parking.translator.call(
                TRANSLATOR,
                "translate",
                vec![Val::from(text)],
            )),
            Self::Writer => Box::pin(parking.writer.call(WRITER, "write", vec![Val::from(text)])),
        }
    }
}

/// A writer and translator whose engine counts each version's instantiations.
struct Parking<E> {
    app: App,
    engine: CountedEngine<E>,
    writer: Loaded,
    translator: Loaded,
    host: RoutedHost,
}

impl<E: Engine + 'static> Parking<E> {
    async fn new(engine: E, held: &[&HeldCalls]) -> Result<Self, FixtureError> {
        Self::with_middleware(engine, |engine| holding(engine, held)).await
    }

    async fn with_middleware(
        engine: E,
        builder: impl FnOnce(CountedEngine<E>) -> AppBuilder,
    ) -> Result<Self, FixtureError> {
        let engine = CountedEngine::new(engine);
        let host = RoutedHost::default();
        let (app, writer, translator) = routed_app(builder(engine.clone()), &host).await?;
        if engine.compilations() != 2 {
            return Err(FixtureError::new(format!(
                "{} versions compiled for the translator and writer",
                engine.compilations()
            )));
        }
        Ok(Self {
            app,
            engine,
            writer,
            translator,
            host,
        })
    }
}

impl<E> Parking<E> {
    fn expect_instantiations(&self, version: usize, expected: usize) -> Result<(), FixtureError> {
        let instantiations = self.engine.instantiations(version);
        if instantiations == expected {
            Ok(())
        } else {
            Err(FixtureError::new(format!(
                "translator version {version} was instantiated {instantiations} times, expected \
                 {expected}"
            )))
        }
    }

    fn expect_freed(&self, version: usize) -> Result<(), FixtureError> {
        if self.engine.is_alive(version) {
            Err(FixtureError::new(format!(
                "translator version {version} is still held"
            )))
        } else {
            Ok(())
        }
    }
}

/// Polls every call to its end and returns their results in order.
pub(crate) async fn finish_all(mut calls: Vec<PendingCall<'_>>) -> Vec<Result<Vals, CallError>> {
    let mut results = calls.iter().map(|_| None).collect::<Vec<_>>();
    poll_fn(|context| {
        for (call, result) in calls.iter_mut().zip(results.iter_mut()) {
            if result.is_none()
                && let Poll::Ready(finished) = call.as_mut().poll(context)
            {
                *result = Some(finished);
            }
        }
        if results.iter().all(Option::is_some) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    results.into_iter().flatten().collect()
}

/// Parks a writer's call to its translator in middleware, force-unloads the translator, then
/// releases the call.
///
/// The released call must fail Unavailable naming the unloaded translator, never instantiate
/// it, end the translator's invocation as failed rather than cancelled, and leave nothing holding
/// the unloaded version.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, the call reaches the translator or ends any other way,
/// or the unloaded version stays alive.
pub async fn run_parked_hop_to_unloaded_component(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    unload_while_parked(
        engine,
        Route::Writer,
        &[
            "end translator Failed(Unavailable)",
            "end writer Failed(Unavailable)",
        ],
    )
    .await
}

/// Parks the host's call to a translator in middleware, force-unloads the translator, then
/// releases the call.
///
/// The released call must fail Unavailable naming the unloaded translator, never instantiate
/// it, end as failed rather than cancelled, and leave nothing holding the unloaded version.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, the call reaches the translator or ends any other way,
/// or the unloaded version stays alive.
pub async fn run_parked_host_call_to_unloaded_component(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    unload_while_parked(engine, Route::Host, &["end translator Failed(Unavailable)"]).await
}

async fn unload_while_parked(
    engine: impl Engine + 'static,
    route: Route,
    journal: &[&str],
) -> Result<(), FixtureError> {
    let held = route.held();
    let parking = Parking::new(engine, &[&held]).await?;
    let mut calls = vec![route.call(&parking, DRAFT)];
    park_all(&mut calls, || held.parked() == 1).await?;
    parking
        .translator
        .unload()
        .force()
        .await
        .map_err(FixtureError::source)?;
    held.release();

    for result in finish_all(calls).await {
        expect_unavailable(result, &["component `translator` was unloaded"])?;
    }
    parking.expect_instantiations(LOADED_TRANSLATOR, 0)?;
    parking.expect_freed(LOADED_TRANSLATOR)?;
    if !parking.host.callers().is_empty() {
        return Err(FixtureError::new(
            "the unloaded translator's decoration reached the provider",
        ));
    }
    expect_journal(&held, journal)
}

/// Parks translations inside a translator at their decoration and writers' hops before it,
/// force-unloads the translator, then releases both.
///
/// The translations already inside must finish on the unloaded version, while the hops that
/// had not reached it and later writer calls fail Unavailable. Nothing deadlocks, and the
/// unloaded version is freed once its last translation ends.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, a translation inside fails, a hop or later call
/// reaches the translator, or the unloaded version stays alive.
pub async fn run_many_parked_sync_calls_then_unload(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    unload_with_many_parked(engine, "translate", "write").await
}

/// Runs [`run_many_parked_sync_calls_then_unload`] through asynchronous exports and imports.
///
/// # Errors
///
/// Returns [`FixtureError`] under the same conditions.
pub async fn run_many_parked_async_calls_then_unload(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    unload_with_many_parked(engine, "translate-async", "write-async").await
}

async fn unload_with_many_parked(
    engine: impl Engine + 'static,
    translate: &str,
    write: &str,
) -> Result<(), FixtureError> {
    const INSIDE: usize = 12;
    const HOPS: usize = 12;
    const LATER: usize = 5;
    let decorations = HeldCalls::decorations();
    let hops = Route::Writer.held();
    let parking = Parking::new(engine, &[&decorations, &hops]).await?;
    let mut inside = (0..INSIDE)
        .map(|_| -> PendingCall<'_> {
            Box::pin(
                parking
                    .translator
                    .call(TRANSLATOR, translate, vec![Val::from(HELD)]),
            )
        })
        .collect::<Vec<_>>();
    park_all(&mut inside, || decorations.parked() == INSIDE).await?;
    let mut hopping = (0..HOPS)
        .map(|_| -> PendingCall<'_> {
            Box::pin(parking.writer.call(WRITER, write, vec![Val::from(DRAFT)]))
        })
        .collect::<Vec<_>>();
    park_all(&mut hopping, || hops.parked() == HOPS).await?;
    parking
        .translator
        .unload()
        .force()
        .await
        .map_err(FixtureError::source)?;
    decorations.release();
    hops.release();

    for result in finish_all(inside).await {
        expect_values(result, &format!("host: {HELD} #1"))?;
    }
    for result in finish_all(hopping).await {
        expect_unavailable(result, &["component `translator` was unloaded"])?;
    }
    for _ in 0..LATER {
        expect_unavailable(
            parking
                .writer
                .call(WRITER, write, vec![Val::from(DRAFT)])
                .await,
            &["component `translator` was unloaded"],
        )?;
    }
    parking.expect_instantiations(LOADED_TRANSLATOR, INSIDE)?;
    parking.expect_freed(LOADED_TRANSLATOR)
}

/// Parks a host call and a writer's hop to a translator in middleware, reloads the translator,
/// then releases both.
///
/// Both must run the new version, which they reach only after the reload, and the replaced
/// version must never run and be freed.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, a call runs the replaced version, or the replaced
/// version stays alive.
pub async fn run_reload_while_parked_before_instantiation(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let (parking, held, results) = reload_while_parked(engine, |translator| {
        Box::pin(async move {
            translator
                .reload(reload_component(translator_v2_component())?)
                .await
                .map_err(FixtureError::source)
        })
    })
    .await?;
    for result in results {
        expect_values(result, "v2:host: draft")?;
    }
    parking.expect_instantiations(REPLACEMENT, 2)?;
    expect_journal(
        &held,
        &[
            "end translator Returned",
            "end translator Returned",
            "end writer Returned",
        ],
    )
}

/// Parks a host call and a writer's hop to a translator in middleware, force-reloads the
/// translator with a version that no longer exports it, then releases both.
///
/// Both must fail Unavailable naming the missing export, and neither version may run.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, a call runs either version or ends any other way, or
/// the replaced version stays alive.
pub async fn run_forced_reload_while_parked_before_instantiation(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let (parking, held, results) = reload_while_parked(engine, |translator| {
        Box::pin(async move {
            translator
                .reload(reload_component(reload_breaking_component())?)
                .link(ReloadHost::default().provided())
                .force()
                .await
                .map_err(FixtureError::source)
        })
    })
    .await?;
    for result in results {
        expect_unavailable(result, &["`translator` no longer exports", TRANSLATOR])?;
    }
    parking.expect_instantiations(REPLACEMENT, 0)?;
    let unavailable = "Failed(Unavailable)";
    expect_journal(
        &held,
        &[
            &format!("end translator {unavailable}"),
            &format!("end translator {unavailable}"),
            &format!("end writer {unavailable}"),
        ],
    )
}

type Change<'a> = Pin<Box<dyn Future<Output = Result<(), FixtureError>> + 'a>>;

/// Parks a host call and a writer's hop to the translator, applies `change` to it, then
/// releases and finishes both calls, checking the replaced version never ran and was freed.
async fn reload_while_parked<E: Engine + 'static>(
    engine: E,
    change: impl for<'a> FnOnce(&'a Loaded) -> Change<'a>,
) -> Result<(Parking<E>, HeldCalls, Vec<Result<Vals, CallError>>), FixtureError> {
    let held = HeldCalls::new("translation", |call| call.interface() == TRANSLATOR);
    let parking = Parking::new(engine, &[&held]).await?;
    let results = {
        let mut calls = vec![
            Route::Host.call(&parking, DRAFT),
            Route::Writer.call(&parking, DRAFT),
        ];
        park_all(&mut calls, || held.parked() == 2).await?;
        change(&parking.translator).await?;
        held.release();
        finish_all(calls).await
    };
    parking.expect_instantiations(LOADED_TRANSLATOR, 0)?;
    parking.expect_freed(LOADED_TRANSLATOR)?;
    Ok((parking, held, results))
}

/// Drops a writer's call while the translator it reached waits for its decoration, after the
/// translator was reloaded.
///
/// The replaced translator must end before the writer, both as cancelled, and its decoration must
/// never reach the provider. New writer calls run the new translator, and once one has finished
/// the replaced translator must be freed: an engine may let a dropped guest stop on its own, but
/// not keep it.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, the cleanup happens in another order, the provider
/// decorates the dropped text, the replaced version stays alive, or a new call misses the
/// reload.
pub async fn run_dropped_call_into_a_reloaded_component(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let decorations = HeldCalls::decorations();
    let parking = Parking::new(engine, &[&decorations]).await?;
    {
        let mut calls = vec![Route::Writer.call(&parking, HELD)];
        park_all(&mut calls, || decorations.parked() == 1).await?;
        parking
            .translator
            .reload(reload_component(translator_v2_component())?)
            .await
            .map_err(FixtureError::source)?;
    }
    expect_journal(
        &decorations,
        &[
            "decoration dropped",
            "end translator Cancelled",
            "end writer Cancelled",
        ],
    )?;
    decorations.release();
    if !parking.host.callers().is_empty() {
        return Err(FixtureError::new(
            "the provider decorated the dropped call's text",
        ));
    }
    expect_values(Route::Writer.call(&parking, DRAFT).await, "v2:host: draft")?;
    parking.expect_freed(LOADED_TRANSLATOR)
}

type KeptHop = Arc<Mutex<Option<(Call, Next)>>>;

/// Keeps writers' hops to run later, as batching middleware would, and never answers them.
#[derive(Clone, Default)]
struct BatchedHops(KeptHop);

impl BatchedHops {
    fn take(&self) -> Option<(Call, Next)> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl Middleware for BatchedHops {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == TRANSLATOR && matches!(call.caller(), Caller::Component(_)) {
            *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some((call, next));
            std::future::pending().await
        } else {
            next.run(call).await
        }
    }
}

/// Keeps a writer's hop to its translator in batching middleware, drops the writer's call, then
/// runs the kept hop.
///
/// The hop must be refused as cancelled without instantiating the translator.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, the hop is not kept, or running it does anything but
/// refuse as cancelled.
pub async fn run_stored_next_after_outer_drop(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    run_kept_hop(engine, false).await
}

/// Runs [`run_stored_next_after_outer_drop`] with the translator force-unloaded before the kept
/// hop runs, which must still be refused as cancelled.
///
/// # Errors
///
/// Returns [`FixtureError`] under the same conditions.
pub async fn run_stored_next_after_outer_drop_and_unload(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    run_kept_hop(engine, true).await
}

async fn run_kept_hop(engine: impl Engine + 'static, unload: bool) -> Result<(), FixtureError> {
    let batched = BatchedHops::default();
    let middleware = batched.clone();
    let parking = Parking::with_middleware(engine, |engine| {
        App::builder()
            .__custom_engine(engine)
            .middleware(middleware)
    })
    .await?;
    {
        let call = Route::Writer.call(&parking, DRAFT);
        let mut call = std::pin::pin!(call);
        drive_until(call.as_mut(), "the kept hop", || {
            batched
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_some()
        })
        .await?;
    }
    if unload {
        parking
            .translator
            .unload()
            .force()
            .await
            .map_err(FixtureError::source)?;
    }
    let (call, next) = batched
        .take()
        .ok_or_else(|| FixtureError::new("the hop was not kept"))?;
    match next.run(call).await {
        Err(error) if error.kind() == CallErrorKind::Cancelled => {}
        other => {
            return Err(FixtureError::new(format!(
                "the kept hop of a dropped call was not cancelled: {other:?}"
            )));
        }
    }
    parking.expect_instantiations(LOADED_TRANSLATOR, 0)
}

/// Parks a writer's hop to its translator in middleware, relinks the writer to a replacement
/// translator, then releases the hop.
///
/// The parked hop must keep the translator it resolved, and the writer's next call must go to
/// the replacement.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, the parked hop follows the relink, or the next call
/// misses it.
pub async fn run_parked_hop_keeps_its_link_across_a_relink(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let hops = Route::Writer.held();
    let parking = Parking::new(engine, &[&hops]).await?;
    let replacement = parking
        .app
        .load("replacement", reload_component(translator_v2_component())?)
        .link(parking.host.clone().provided())
        .await
        .map_err(FixtureError::source)?;
    let results = {
        let mut calls = vec![Route::Writer.call(&parking, DRAFT)];
        park_all(&mut calls, || hops.parked() == 1).await?;
        parking
            .writer
            .relink_component(&replacement)
            .map_err(FixtureError::source)?;
        hops.release();
        finish_all(calls).await
    };
    for result in results {
        expect_values(result, "host: draft #1")?;
    }
    expect_values(Route::Writer.call(&parking, DRAFT).await, "v2:host: draft")
}
