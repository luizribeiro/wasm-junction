use std::cell::RefCell;
use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use wasm_bindgen::JsValue;
use wasm_bindgen_futures::spawn_local;
use wasm_junction_core::CleanupPanics;

/// The imports a call's guest is waiting on, and its reads of host streams, which it waits on the
/// same way.
///
/// Each import runs as its own task, so the guest can wait on several at once. Aborting drops
/// every import still running, with its middleware stopped at whatever `.await` it reached, and
/// rejects the promise its guest is waiting on.
///
/// Imports progress outside their call's future, so the call's poller is woken whenever one of
/// them is polled: a caller that polls the call to observe its middleware, as it would on an
/// engine that runs imports inside the call, sees each change.
#[derive(Clone, Default)]
pub(super) struct PendingImports(Rc<RefCell<PendingState>>);

#[derive(Default)]
struct PendingState {
    next_id: u64,
    imports: HashMap<u64, PendingImport>,
    observer: Option<Waker>,
    /// Why the imports were aborted, once they were.
    aborted: Option<JsValue>,
}

struct PendingImport {
    /// Absent while the import's task polls it.
    running: Option<Pin<Box<dyn Future<Output = ()>>>>,
    reject: js_sys::Function,
}

impl PendingImports {
    /// Runs `import`, which settles the guest's promise itself; `reject` rejects that promise if
    /// the import is aborted first. Once the imports were aborted, a new one never runs and its
    /// promise rejects at once.
    pub(super) fn start(
        &self,
        reject: js_sys::Function,
        import: impl Future<Output = ()> + 'static,
    ) {
        let id = {
            let mut state = self.0.borrow_mut();
            if let Some(reason) = &state.aborted {
                drop(reject.call1(&JsValue::UNDEFINED, reason));
                return;
            }
            let id = state.next_id;
            state.next_id += 1;
            state.imports.insert(
                id,
                PendingImport {
                    running: Some(Box::pin(import)),
                    reject,
                },
            );
            id
        };
        let pending = self.clone();
        spawn_local(poll_fn(move |context| pending.poll(id, context)));
    }

    fn poll(&self, id: u64, context: &mut Context<'_>) -> Poll<()> {
        let running = self
            .0
            .borrow_mut()
            .imports
            .get_mut(&id)
            .and_then(|import| import.running.take());
        let Some(mut running) = running else {
            return Poll::Ready(());
        };
        let poll = running.as_mut().poll(context);
        let observer = self.0.borrow().observer.clone();
        if let Some(observer) = observer {
            observer.wake();
        }
        let mut state = self.0.borrow_mut();
        if poll.is_pending()
            && let Some(import) = state.imports.get_mut(&id)
        {
            import.running = Some(running);
            return Poll::Pending;
        }
        state.imports.remove(&id);
        drop(state);
        let mut panics = CleanupPanics::default();
        panics.run(|| drop(running));
        panics.finish();
        Poll::Ready(())
    }

    /// Polls `call`, keeping the waker of whoever polls it to wake when an import progresses.
    pub(super) async fn observe<T>(&self, call: impl Future<Output = T>) -> T {
        let _forget = ForgetObserver(self);
        let mut call = std::pin::pin!(call);
        poll_fn(|context| {
            let mut state = self.0.borrow_mut();
            if !state
                .observer
                .as_ref()
                .is_some_and(|observer| observer.will_wake(context.waker()))
            {
                state.observer = Some(context.waker().clone());
            }
            drop(state);
            call.as_mut().poll(context)
        })
        .await
    }

    /// Drops every running import and rejects its guest's promise with `reason`.
    ///
    /// An import that is being polled is dropped by its task once the poll returns.
    pub(super) fn abort(&self, reason: &JsValue) {
        let imports = {
            let mut state = self.0.borrow_mut();
            state.aborted.get_or_insert_with(|| reason.clone());
            std::mem::take(&mut state.imports)
        };
        let mut panics = CleanupPanics::default();
        for import in imports.into_values() {
            panics.run(|| drop(import.running));
            drop(import.reject.call1(&JsValue::UNDEFINED, reason));
        }
        panics.finish();
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0.borrow().imports.len()
    }
}

/// Forgets the call's poller once the call finishes or is dropped.
struct ForgetObserver<'a>(&'a PendingImports);

impl Drop for ForgetObserver<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.0.try_borrow_mut() {
            state.observer = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use js_sys::Promise;
    use wasm_bindgen_futures::JsFuture;
    use wasm_bindgen_test::wasm_bindgen_test;

    use super::*;

    /// Records being dropped, as middleware waiting for consent would release its prompt.
    struct ConsentPrompt(Rc<Cell<bool>>);

    impl Drop for ConsentPrompt {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    fn guest_promise() -> (Promise, js_sys::Function, js_sys::Function) {
        let mut settle = None;
        let promise = Promise::new(&mut |resolve, reject| settle = Some((resolve, reject)));
        let (resolve, reject) = settle.unwrap();
        (promise, resolve, reject)
    }

    async fn next_turn() {
        JsFuture::from(Promise::resolve(&JsValue::UNDEFINED))
            .await
            .unwrap();
    }

    #[wasm_bindgen_test]
    async fn a_finished_import_settles_its_promise_and_leaves() {
        let pending = PendingImports::default();
        let (promise, resolve, reject) = guest_promise();
        pending.start(reject, async move {
            resolve.call1(&JsValue::UNDEFINED, &"Daily".into()).unwrap();
        });

        assert_eq!(JsFuture::from(promise).await.unwrap(), "Daily");
        assert_eq!(pending.len(), 0);
    }

    #[wasm_bindgen_test]
    async fn an_aborted_import_is_dropped_at_once_and_its_promise_rejects() {
        let pending = PendingImports::default();
        let dropped = Rc::new(Cell::new(false));
        let prompt = ConsentPrompt(dropped.clone());
        let (promise, _resolve, reject) = guest_promise();
        pending.start(reject, async move {
            let _prompt = prompt;
            std::future::pending::<()>().await;
        });
        next_turn().await;

        pending.abort(&js_sys::Error::new("the call was dropped").into());

        assert!(dropped.get());
        assert_eq!(pending.len(), 0);
        let error = JsFuture::from(promise).await.unwrap_err();
        assert_eq!(js_sys::Error::from(error).message(), "the call was dropped");
    }

    #[wasm_bindgen_test]
    async fn an_import_started_after_an_abort_never_runs() {
        let pending = PendingImports::default();
        pending.abort(&js_sys::Error::new("the call was dropped").into());
        let ran = Rc::new(Cell::new(false));
        let marked = ran.clone();
        let (promise, _resolve, reject) = guest_promise();

        pending.start(reject, async move { marked.set(true) });

        let error = JsFuture::from(promise).await.unwrap_err();
        assert_eq!(js_sys::Error::from(error).message(), "the call was dropped");
        next_turn().await;
        assert!(!ran.get());
        assert_eq!(pending.len(), 0);
    }

    #[wasm_bindgen_test]
    async fn a_poller_of_the_call_sees_its_import_progress() {
        let pending = PendingImports::default();
        let asked = Rc::new(Cell::new(false));
        let prompt = asked.clone();
        let (_promise, _resolve, reject) = guest_promise();
        pending.start(reject, async move {
            prompt.set(true);
            std::future::pending::<()>().await;
        });
        let mut call = std::pin::pin!(pending.observe(std::future::pending::<()>()));

        poll_fn(|context| {
            let _ = call.as_mut().poll(context);
            if asked.get() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    #[wasm_bindgen_test]
    async fn an_import_that_aborts_its_call_is_dropped_after_its_poll() {
        let pending = PendingImports::default();
        let sibling_dropped = Rc::new(Cell::new(false));
        let sibling_prompt = ConsentPrompt(sibling_dropped.clone());
        let (sibling, _resolve, reject) = guest_promise();
        pending.start(reject, async move {
            let _prompt = sibling_prompt;
            std::future::pending::<()>().await;
        });
        let failing_dropped = Rc::new(Cell::new(false));
        let failing_prompt = ConsentPrompt(failing_dropped.clone());
        let (failing, _resolve, reject) = guest_promise();
        let call = pending.clone();
        let observed = failing_dropped.clone();
        let dropped_during_poll = Rc::new(Cell::new(true));
        let seen = dropped_during_poll.clone();
        pending.start(reject, async move {
            let _prompt = failing_prompt;
            call.abort(&js_sys::Error::new("notes provider refused the call").into());
            seen.set(observed.get());
            std::future::pending::<()>().await;
        });

        assert!(JsFuture::from(failing).await.is_err());
        assert!(JsFuture::from(sibling).await.is_err());
        assert!(sibling_dropped.get());
        assert!(!dropped_during_poll.get());
        assert!(failing_dropped.get());
        assert_eq!(pending.len(), 0);
    }
}
