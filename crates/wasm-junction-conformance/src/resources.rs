use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use wasm_junction::{CallContext, CallError, InputStream, OutputStream, Provided};

wasm_junction::bindgen!({
    path: "resource-stream-wit",
    interfaces: ["example:resources/host@1.0.0"],
});

/// Host-resource implementation used by engine conformance tests.
#[derive(Clone, Debug, Default)]
pub struct ResourceHost(Arc<ResourceState>);

#[derive(Debug, Default)]
struct ResourceState {
    active: AtomicUsize,
    profile_calls: AtomicUsize,
}

impl ResourceHost {
    /// Wraps this host as the resource fixture's provider.
    #[must_use]
    pub fn provided(self) -> Provided {
        host::provider(self)
    }

    /// Returns the number of session values still owned by guests.
    #[must_use]
    pub fn active_resources(&self) -> usize {
        self.0.active.load(Ordering::Relaxed)
    }

    /// Returns how many session profile calls reached the host implementation.
    #[must_use]
    pub fn profile_calls(&self) -> usize {
        self.0.profile_calls.load(Ordering::Relaxed)
    }
}

impl host::Host for ResourceHost {
    type File = String;
    type Session = String;

    fn open_file(&self, _cx: &CallContext, name: String) -> Result<String, CallError> {
        self.0.active.fetch_add(1, Ordering::Relaxed);
        Ok(name)
    }

    fn session_new(&self, _cx: &CallContext, user: String) -> Result<String, CallError> {
        self.0.active.fetch_add(1, Ordering::Relaxed);
        Ok(user)
    }

    fn session_profile(&self, _cx: &CallContext, session: &String) -> Result<String, CallError> {
        self.0.profile_calls.fetch_add(1, Ordering::Relaxed);
        if session == "refuse" {
            Err(CallError::refused("resource profile refused"))
        } else {
            Ok(format!("profile:{session}"))
        }
    }

    async fn session_hold(&self, _cx: &CallContext, _session: &String) -> Result<(), CallError> {
        std::future::pending().await
    }

    fn sessions(
        &self,
        _cx: &CallContext,
        users: Vec<String>,
    ) -> Result<OutputStream<String>, CallError> {
        self.0.active.fetch_add(users.len(), Ordering::Relaxed);
        Ok(OutputStream::from_items(users))
    }

    async fn accept_sessions(
        &self,
        _cx: &CallContext,
        values: InputStream<String>,
    ) -> Result<String, CallError> {
        let values = values.read_all().await?;
        self.0.active.fetch_sub(values.len(), Ordering::Relaxed);
        Ok(format!("accepted {} sessions", values.len()))
    }

    fn drop_file(&self, _cx: &CallContext, _file: String) -> Result<(), CallError> {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
        Ok(())
    }

    fn drop_session(&self, _cx: &CallContext, _session: String) -> Result<(), CallError> {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_tracks_resource_values_until_drop() {
        let host = ResourceHost::default();
        let context = CallContext::for_test("resource-client");
        let session = host::Host::session_new(&host, &context, "Ada".to_owned()).unwrap();
        assert_eq!(host.active_resources(), 1);
        assert_eq!(
            host::Host::session_profile(&host, &context, &session).unwrap(),
            "profile:Ada"
        );
        host::Host::drop_session(&host, &context, session).unwrap();
        assert_eq!(host.active_resources(), 0);
    }
}
