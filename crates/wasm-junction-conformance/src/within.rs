use std::future::Future;
use std::sync::{Arc, Mutex};

use wasm_junction::__engine::Engine;
use wasm_junction::{App, AppBuilder, BoxFuture, CallContext, CallError, CallErrorKind};

use crate::cancel::drive_until;
use crate::host::lock_or_recover;
use crate::parked::{HELD, HeldCalls, drop_at_parked_decoration, expect_journal, holding};
use crate::relink_bindings::gate;
use crate::relink_bindings::session_client::SessionClient;
use crate::runner::{expect_resource_drops, expect_sessions, reload_component};
use crate::translator::Translator;
use crate::{
    FixtureError, RoutedHost, SessionId, SessionKeys, Trace, session_signer_component,
    translator_component,
};

/// How the gate's provider calls the translator.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Nesting {
    /// Awaits the translation as a fresh invocation.
    Fresh,
    /// Awaits the translation, continuing the signer's invocation.
    Continued,
    /// Starts the translation continuing the signer's invocation, then keeps it for the host to
    /// finish and waits on, as a host that hands work to another component in the background
    /// would.
    Kept,
}

type KeptTranslation = BoxFuture<'static, Result<String, CallError>>;

/// Opens the signer's gate once a translator has translated `text`, as a host provider that
/// consults another component before answering would.
#[derive(Clone)]
struct TranslatingGate {
    translator: Translator,
    text: &'static str,
    nesting: Nesting,
    translations: Arc<Mutex<Vec<String>>>,
    kept: Arc<Mutex<Option<KeptTranslation>>>,
}

impl gate::Host for TranslatingGate {
    fn wait(&self, context: &CallContext) -> impl Future<Output = Result<(), CallError>> {
        let translator = match self.nesting {
            Nesting::Fresh => self.translator.clone(),
            Nesting::Continued | Nesting::Kept => self.translator.within(context),
        };
        let text = self.text;
        let translation: KeptTranslation =
            Box::pin(async move { translator.translate(text).await });
        let (nesting, translations, kept) =
            (self.nesting, self.translations.clone(), self.kept.clone());
        async move {
            if nesting == Nesting::Kept {
                *lock_or_recover(&kept) = Some(translation);
                return std::future::pending().await;
            }
            let translation = translation.await?;
            lock_or_recover(&translations).push(translation);
            Ok(())
        }
    }
}

/// A signer whose gate is a [`TranslatingGate`] into a translator.
struct GatedSigner {
    signer: SessionClient,
    keys: SessionKeys,
    host: RoutedHost,
    translations: Arc<Mutex<Vec<String>>>,
    kept: Arc<Mutex<Option<KeptTranslation>>>,
    _app: App,
}

impl GatedSigner {
    async fn new(
        builder: AppBuilder,
        text: &'static str,
        nesting: Nesting,
    ) -> Result<Self, FixtureError> {
        let app = builder.build().map_err(FixtureError::source)?;
        let host = RoutedHost::default();
        let translator = app
            .load("translator", reload_component(translator_component())?)
            .link(host.clone().provided())
            .await
            .map_err(FixtureError::source)?
            .get::<Translator>()
            .map_err(FixtureError::source)?;
        let translations = Arc::<Mutex<Vec<String>>>::default();
        let kept = Arc::<Mutex<Option<KeptTranslation>>>::default();
        let gate = TranslatingGate {
            translator,
            text,
            nesting,
            translations: translations.clone(),
            kept: kept.clone(),
        };
        let keys = SessionKeys::new("key-1");
        let signer = app
            .load("signer", reload_component(session_signer_component())?)
            .link(gate::provider(gate))
            .link(keys.clone().provided())
            .await
            .map_err(FixtureError::source)?
            .get::<SessionClient>()
            .map_err(FixtureError::source)?;
        Ok(Self {
            signer,
            keys,
            host,
            translations,
            kept,
            _app: app,
        })
    }

    fn translations(&self) -> Vec<String> {
        lock_or_recover(&self.translations).clone()
    }

    fn has_kept_a_translation(&self) -> bool {
        lock_or_recover(&self.kept).is_some()
    }

    fn take_kept_translation(&self) -> Result<KeptTranslation, FixtureError> {
        lock_or_recover(&self.kept)
            .take()
            .ok_or_else(|| FixtureError::new("the gate's provider kept no translation"))
    }
}

/// Signs a memo for a caller that attached a session, through a gate whose provider calls the
/// translator, continuing the signer's invocation or not, and returns what the translator made of
/// the gate's draft.
async fn translations_behind_the_gate(
    engine: impl Engine + 'static,
    nesting: Nesting,
) -> Result<Vec<String>, FixtureError> {
    let gated = GatedSigner::new(App::builder().__custom_engine(engine), "draft", nesting).await?;
    let signature = gated
        .signer
        .with(SessionId(7))
        .sign_across_gate("memo")
        .await
        .map_err(FixtureError::source)?;
    if signature != "key-1:memo" {
        return Err(FixtureError::new(format!(
            "unexpected signature {signature:?}"
        )));
    }
    expect_sessions(&gated.keys, [1, 1, 1])?;
    Ok(gated.translations())
}

fn expect_inherited_session(translations: &[String]) -> Result<(), FixtureError> {
    if translations == ["host[session=7, hop=missing]: draft #1"] {
        Ok(())
    } else {
        Err(FixtureError::new(format!(
            "the provider's call into the translator did not carry the signer's session: \
             {translations:?}"
        )))
    }
}

/// Has a host provider call another component by continuing the invocation that called it.
///
/// The nested call must carry the session its caller attached to the outer call, so a provider
/// that forgot to continue the invocation would be caught.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup or the call fails, or the nested call lacks the session.
pub async fn run_provider_continuing_its_invocation(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    expect_inherited_session(&translations_behind_the_gate(engine, Nesting::Continued).await?)
}

/// Has a host provider call another component without continuing the invocation that called it.
///
/// The nested call must carry nothing from the outer call, so the check that
/// [`run_provider_continuing_its_invocation`] applies reports it.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup or the call fails, or the nested call inherited anything.
pub async fn run_provider_starting_a_fresh_invocation(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let translations = translations_behind_the_gate(engine, Nesting::Fresh).await?;
    if translations == ["host: draft #1"] {
        Ok(())
    } else {
        Err(FixtureError::new(format!(
            "a nested call made without continuing the invocation went unnoticed: \
             {translations:?}"
        )))
    }
}

/// Drops a signer's call while its gate provider awaits a translation whose decoration waits to be
/// reviewed.
///
/// The provider's future owns the translation, so dropping the signer's call drops it whether or
/// not the provider continued the invocation: its parked decoration is dropped and never reaches
/// the provider, the translator's invocation ends before the signer's, both as cancelled, and the
/// session the signer held is dropped once.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, the cleanup happens in another order, the provider
/// decorates the dropped text, or the session is not dropped exactly once.
pub async fn run_dropped_call_awaited_by_a_provider(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let held = HeldCalls::decorations();
    let trace = Trace::default();
    let gated = GatedSigner::new(
        holding(engine, &[&held]).middleware(trace.clone()),
        HELD,
        Nesting::Continued,
    )
    .await?;
    drop_at_parked_decoration(
        gated.signer.keep_across_gate(),
        &held,
        &gated.host,
        &[
            "decoration dropped",
            "end translator Cancelled",
            "end signer Cancelled",
        ],
    )
    .await?;
    expect_sessions(&gated.keys, [1, 0, 1])?;
    expect_resource_drops(&trace, 1)
}

/// Drops a signer's call while a translation its gate provider started, continuing the signer's
/// invocation, waits for its decoration to be reviewed, after the provider handed that
/// translation to the host instead of awaiting it.
///
/// The signer's call no longer owns the translation, so only the invocation it continues can
/// stop it: once the decoration is released, it must be refused rather than reach its provider,
/// and the translation must end cancelled after the signer. The session the signer held must be
/// dropped once.
///
/// # Errors
///
/// Returns [`FixtureError`] if setup fails, the kept translation is not cancelled, its decoration
/// reaches the provider, the invocations end in another order, or the session is not dropped
/// exactly once.
pub async fn run_dropped_call_cancelling_a_kept_nested_call(
    engine: impl Engine + 'static,
) -> Result<(), FixtureError> {
    let held = HeldCalls::decorations();
    let gated = GatedSigner::new(holding(engine, &[&held]), HELD, Nesting::Kept).await?;
    let mut translation = {
        let call = std::pin::pin!(gated.signer.keep_across_gate());
        drive_until(call, "the kept translation", || {
            gated.has_kept_a_translation()
        })
        .await?;
        let mut translation = gated.take_kept_translation()?;
        drive_until(translation.as_mut(), "the parked decoration", || {
            held.parked() == 1
        })
        .await?;
        translation
    };
    expect_journal(&held, &["end signer Cancelled"])?;
    held.release();
    match translation.as_mut().await {
        Err(error) if error.kind() == CallErrorKind::Cancelled => {}
        other => {
            return Err(FixtureError::new(format!(
                "the kept translation outlived the dropped call: {other:?}"
            )));
        }
    }
    expect_journal(&held, &["end signer Cancelled", "end translator Cancelled"])?;
    if !gated.host.callers().is_empty() {
        return Err(FixtureError::new(
            "the provider decorated the kept translation's text",
        ));
    }
    expect_sessions(&gated.keys, [1, 0, 1])
}
