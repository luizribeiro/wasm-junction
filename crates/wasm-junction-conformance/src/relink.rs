use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use wasm_junction::__private::{Provider, provided, provided_with_signatures};
use wasm_junction::{
    BoxFuture, Call, CallContext, CallError, Provided, Signature, Val, ValType, Vals,
};

use crate::relink_bindings::{gate, store};

/// Host gate that lets calls continue unless middleware parks them.
#[derive(Clone, Copy, Debug, Default)]
pub struct OpenGate;

impl OpenGate {
    /// Wraps the gate as the fixture's host provider.
    #[must_use]
    pub fn provided(self) -> Provided {
        gate::provider(self)
    }
}

impl gate::Host for OpenGate {
    fn wait(&self, _context: &CallContext) -> impl Future<Output = Result<(), CallError>> {
        std::future::ready(Ok(()))
    }
}

/// Signing-key provider used to observe live relinks.
#[derive(Clone, Debug)]
pub struct KeyStore {
    key: &'static str,
    denied: bool,
    calls: Arc<AtomicUsize>,
}

impl KeyStore {
    /// Creates a provider that prefixes signatures with `key`.
    #[must_use]
    pub fn new(key: &'static str) -> Self {
        Self {
            key,
            denied: false,
            calls: Arc::default(),
        }
    }

    /// Creates a provider that refuses every signing request.
    #[must_use]
    pub fn deny_all() -> Self {
        Self {
            key: "denied",
            denied: true,
            calls: Arc::default(),
        }
    }

    /// Wraps this key store as the fixture's host provider.
    #[must_use]
    pub fn provided(self) -> Provided {
        store::provider(self)
    }

    /// Returns the number of signing calls that reached this provider.
    #[must_use]
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }
}

impl store::Host for KeyStore {
    fn sign(&self, _context: &CallContext, value: String) -> Result<String, CallError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if self.denied {
            Err(CallError::refused("signing consent was revoked"))
        } else {
            Ok(format!("{}:{value}", self.key))
        }
    }
}

/// Raw `store@0.1.2` provider that records the parameter names of each signing call.
#[derive(Clone, Debug, Default)]
pub(crate) struct RecordingStore(Arc<Mutex<Vec<String>>>);

impl RecordingStore {
    pub(crate) fn provided(self) -> Provided {
        provided("example:keys/store@0.1.2", self)
    }

    pub(crate) fn parameters(&self) -> Vec<String> {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Vec<String>> {
        match self.0.lock() {
            Ok(calls) => calls,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl Provider for RecordingStore {
    fn call<'a>(
        &'a self,
        _context: &'a CallContext,
        call: Call,
    ) -> BoxFuture<'a, Result<Vals, CallError>> {
        let names: Vec<&str> = call.args().iter().map(|(name, _)| name).collect();
        self.lock().push(names.join(","));
        let value = match call.args().iter().next() {
            Some((_, Val::String(value))) => Ok(vec![Val::from(format!("signed:{value}"))]),
            _ => Err(CallError::trap("signing call had no value")),
        };
        Box::pin(std::future::ready(value))
    }
}

pub(crate) struct UncalledProvider;

impl Provider for UncalledProvider {
    fn call<'a>(
        &'a self,
        _context: &'a CallContext,
        _call: Call,
    ) -> BoxFuture<'a, Result<Vals, CallError>> {
        Box::pin(async { unreachable!() })
    }
}

pub(crate) fn mismatched_store(signatures: impl IntoIterator<Item = Signature>) -> Provided {
    provided_with_signatures(
        crate::KEY_STORE,
        UncalledProvider,
        signatures.into_iter().map(Arc::new),
    )
}

pub(crate) fn store_signature(
    is_async: bool,
    params: impl IntoIterator<Item = (&'static str, ValType)>,
    result: Option<ValType>,
) -> Signature {
    Signature::new(
        crate::KEY_STORE,
        "sign",
        is_async,
        params.into_iter().map(|(name, ty)| (Arc::from(name), ty)),
        result,
    )
}
