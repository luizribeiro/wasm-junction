use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use wasm_junction::{CallContext, CallError, Provided};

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
