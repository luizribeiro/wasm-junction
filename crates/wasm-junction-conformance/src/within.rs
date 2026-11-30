use std::future::Future;
use std::sync::{Arc, Mutex};

use wasm_junction::__engine::Engine;
use wasm_junction::{App, AppBuilder, CallContext, CallError};

use crate::host::lock_or_recover;
use crate::relink_bindings::gate;
use crate::relink_bindings::session_client::SessionClient;
use crate::runner::{expect_sessions, reload_component};
use crate::translator::Translator;
use crate::{
    FixtureError, RoutedHost, SessionId, SessionKeys, session_signer_component,
    translator_component,
};

/// Opens the signer's gate once a translator has translated `text`, as a host provider that
/// consults another component before answering would.
#[derive(Clone)]
struct TranslatingGate {
    translator: Translator,
    text: &'static str,
    continues_the_invocation: bool,
    translations: Arc<Mutex<Vec<String>>>,
}

impl gate::Host for TranslatingGate {
    fn wait(&self, context: &CallContext) -> impl Future<Output = Result<(), CallError>> {
        let translator = if self.continues_the_invocation {
            self.translator.within(context)
        } else {
            self.translator.clone()
        };
        let (text, translations) = (self.text, self.translations.clone());
        async move {
            let translation = translator.translate(text).await?;
            lock_or_recover(&translations).push(translation);
            Ok(())
        }
    }
}

/// A signer whose gate is a [`TranslatingGate`] into a translator.
struct GatedSigner {
    signer: SessionClient,
    keys: SessionKeys,
    translations: Arc<Mutex<Vec<String>>>,
    _app: App,
}

impl GatedSigner {
    async fn new(
        builder: AppBuilder,
        text: &'static str,
        continues_the_invocation: bool,
    ) -> Result<Self, FixtureError> {
        let app = builder.build().map_err(FixtureError::source)?;
        let translator = app
            .load("translator", reload_component(translator_component())?)
            .link(RoutedHost::default().provided())
            .await
            .map_err(FixtureError::source)?
            .get::<Translator>()
            .map_err(FixtureError::source)?;
        let translations = Arc::<Mutex<Vec<String>>>::default();
        let gate = TranslatingGate {
            translator,
            text,
            continues_the_invocation,
            translations: translations.clone(),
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
            translations,
            _app: app,
        })
    }

    fn translations(&self) -> Vec<String> {
        lock_or_recover(&self.translations).clone()
    }
}

/// Signs a memo for a caller that attached a session, through a gate whose provider calls the
/// translator, continuing the signer's invocation or not, and returns what the translator made of
/// the gate's draft.
async fn translations_behind_the_gate(
    engine: impl Engine + 'static,
    continues_the_invocation: bool,
) -> Result<Vec<String>, FixtureError> {
    let gated = GatedSigner::new(
        App::builder().__custom_engine(engine),
        "draft",
        continues_the_invocation,
    )
    .await?;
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
    expect_inherited_session(&translations_behind_the_gate(engine, true).await?)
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
    let translations = translations_behind_the_gate(engine, false).await?;
    if translations == ["host: draft #1"] {
        Ok(())
    } else {
        Err(FixtureError::new(format!(
            "a nested call made without continuing the invocation went unnoticed: \
             {translations:?}"
        )))
    }
}
