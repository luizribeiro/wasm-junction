use std::future::poll_fn;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Poll, Waker};

use wasm_junction::{Call, CallError, Middleware, Next, Response};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum GatePhase {
    #[default]
    Idle,
    Armed,
    Waiting,
    Released,
}

#[derive(Debug, Default)]
struct GateState {
    phase: GatePhase,
    call_waker: Option<Waker>,
    observer_waker: Option<Waker>,
}

/// Middleware that parks the next selected call until the test releases it.
#[derive(Clone, Debug)]
pub struct ConsentGate {
    interface: Arc<str>,
    function: Arc<str>,
    state: Arc<Mutex<GateState>>,
}

impl ConsentGate {
    /// Selects the interface and function whose next call can be parked.
    #[must_use]
    pub fn new(interface: impl Into<Arc<str>>, function: impl Into<Arc<str>>) -> Self {
        Self {
            interface: interface.into(),
            function: function.into(),
            state: Arc::default(),
        }
    }

    /// Arms the gate to park the next selected call before it reaches [`Next`].
    ///
    /// # Errors
    ///
    /// Returns an error when a previously selected call is still parked.
    pub fn park_next(&self) -> Result<(), CallError> {
        let mut state = self.lock();
        if state.phase == GatePhase::Waiting {
            return Err(CallError::refused(
                "cannot rearm a consent gate while a call is parked",
            ));
        }
        *state = GateState::default();
        state.phase = GatePhase::Armed;
        Ok(())
    }

    /// Waits until the selected call is parked.
    pub async fn wait_until_entered(&self) {
        poll_fn(|context| {
            let mut state = self.lock();
            if matches!(state.phase, GatePhase::Waiting | GatePhase::Released) {
                Poll::Ready(())
            } else {
                state.observer_waker = Some(context.waker().clone());
                Poll::Pending
            }
        })
        .await;
    }

    /// Reports whether the selected call is parked.
    #[must_use]
    pub fn is_parked(&self) -> bool {
        self.lock().phase == GatePhase::Waiting
    }

    /// Releases the parked call to continue through the middleware chain.
    pub fn release(&self) {
        let mut state = self.lock();
        state.phase = GatePhase::Released;
        if let Some(waker) = state.call_waker.take() {
            waker.wake();
        }
    }

    fn lock(&self) -> MutexGuard<'_, GateState> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn take_if_selected(&self, call: &Call) -> bool {
        if call.interface() != self.interface.as_ref() || call.function() != self.function.as_ref()
        {
            return false;
        }
        let mut state = self.lock();
        let parks = state.phase == GatePhase::Armed;
        if parks {
            state.phase = GatePhase::Waiting;
            if let Some(waker) = state.observer_waker.take() {
                waker.wake();
            }
        }
        parks
    }
}

impl Middleware for ConsentGate {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if self.take_if_selected(&call) {
            poll_fn(|context| {
                let mut state = self.lock();
                if state.phase == GatePhase::Released {
                    state.phase = GatePhase::Idle;
                    state.call_waker = None;
                    Poll::Ready(())
                } else {
                    state.call_waker = Some(context.waker().clone());
                    Poll::Pending
                }
            })
            .await;
        }
        next.run(call).await
    }
}

#[cfg(test)]
mod tests {
    use wasm_junction::{Caller, Signature};

    use super::*;

    #[test]
    fn gate_parks_only_the_next_selected_call() {
        let gate = ConsentGate::new("example:keys/store@0.1.0", "sign");
        gate.park_next().unwrap();
        assert!(!gate.take_if_selected(&call("other")));
        assert!(gate.take_if_selected(&call("sign")));
        assert!(!gate.take_if_selected(&call("sign")));
        assert!(gate.park_next().is_err());
        gate.release();
    }

    fn call(function: &'static str) -> Call {
        Call::new(
            Caller::Host,
            Arc::from("summariser"),
            Arc::new(Signature::new(
                "example:keys/store@0.1.0",
                function,
                false,
                [],
                None,
            )),
            Vec::new(),
        )
    }
}
