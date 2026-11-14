use std::future::poll_fn;
use std::task::Poll;

use wasm_junction::__engine::Engine;
use wasm_junction::{CallError, Caller, Loaded, Val, Vals};

use crate::instantiations::CountedEngine;
use crate::parked::{HELD, HeldCalls, PendingCall, expect_journal, park_all, routed_app};
use crate::runner::{expect_unavailable, expect_values};
use crate::{FixtureError, RoutedHost, TRANSLATOR, WRITER};

const DRAFT: &str = "draft";
/// The translator is compiled first, then the writer, then any replacement translator.
const LOADED_TRANSLATOR: usize = 0;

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
    engine: CountedEngine<E>,
    writer: Loaded,
    translator: Loaded,
    host: RoutedHost,
}

impl<E: Engine + 'static> Parking<E> {
    async fn new(engine: E, held: &[&HeldCalls]) -> Result<Self, FixtureError> {
        let engine = CountedEngine::new(engine);
        let host = RoutedHost::default();
        let (writer, translator) = routed_app(engine.clone(), held, &host).await?;
        if engine.compilations() != 2 {
            return Err(FixtureError::new(format!(
                "{} versions compiled for the translator and writer",
                engine.compilations()
            )));
        }
        Ok(Self {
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
