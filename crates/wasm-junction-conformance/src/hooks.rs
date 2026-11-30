use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use wasm_junction::{CallContext, CallError, Provided};

wasm_junction::bindgen!({ path: "hooks-wit" });

/// A tool call the host paused until a hook rules on it.
#[derive(Debug, PartialEq, Eq)]
pub struct PausedCall {
    tool: String,
}

impl PausedCall {
    /// Pauses a call to `tool`.
    #[must_use]
    pub fn new(tool: &str) -> Self {
        Self {
            tool: tool.to_owned(),
        }
    }

    /// Returns the name of the paused tool.
    #[must_use]
    pub fn tool(&self) -> &str {
        &self.tool
    }
}

/// The hook fixture's tools provider, which records what became of each paused call.
#[derive(Clone, Debug, Default)]
pub struct ToolHost(Arc<Mutex<ToolLog>>);

#[derive(Debug, Default)]
struct ToolLog {
    events: Vec<String>,
    reviewed: Vec<usize>,
}

impl ToolHost {
    /// Wraps this host as the hook fixture's tools provider.
    #[must_use]
    pub fn provided(self) -> Provided {
        tools::provider(self)
    }

    /// Returns each resume and drop, in order.
    #[must_use]
    pub fn events(&self) -> Vec<String> {
        self.lock().events.clone()
    }

    /// Returns the address of each paused call whose tool a guest read.
    #[must_use]
    pub fn reviewed(&self) -> Vec<usize> {
        self.lock().reviewed.clone()
    }

    fn lock(&self) -> MutexGuard<'_, ToolLog> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl tools::Host for ToolHost {
    type PausedCall = PausedCall;

    fn paused_call_new(&self, _cx: &CallContext, tool: String) -> Result<PausedCall, CallError> {
        Ok(PausedCall::new(&tool))
    }

    fn paused_call_tool(&self, _cx: &CallContext, call: &PausedCall) -> Result<String, CallError> {
        self.lock().reviewed.push(std::ptr::from_ref(call).addr());
        Ok(call.tool.clone())
    }

    fn resume(&self, _cx: &CallContext, call: PausedCall) -> Result<String, CallError> {
        let resumed = format!("resumed {}", call.tool);
        self.lock().events.push(resumed.clone());
        Ok(resumed)
    }

    fn drop_paused_call(&self, _cx: &CallContext, call: PausedCall) -> Result<(), CallError> {
        self.lock().events.push(format!("dropped {}", call.tool));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_records_resumed_and_dropped_calls() {
        let host = ToolHost::default();
        let cx = CallContext::for_test("hook");
        let read = tools::Host::paused_call_new(&host, &cx, "read-file".to_owned()).unwrap();
        let write = tools::Host::paused_call_new(&host, &cx, "write-file".to_owned()).unwrap();

        assert_eq!(
            tools::Host::paused_call_tool(&host, &cx, &read).unwrap(),
            "read-file"
        );
        assert_eq!(host.reviewed(), [std::ptr::from_ref(&read).addr()]);
        tools::Host::resume(&host, &cx, read).unwrap();
        tools::Host::drop_paused_call(&host, &cx, write).unwrap();
        assert_eq!(host.events(), ["resumed read-file", "dropped write-file"]);
    }
}
