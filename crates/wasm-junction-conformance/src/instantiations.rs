use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use wasm_junction::__engine::{CompiledComponent, Engine, ImportDispatcher, InvocationContext};
use wasm_junction::{BoxFuture, CallError, EngineError, Signature, Vals};

/// One compilation, which counts the calls that instantiated it.
struct Compilation {
    instantiations: Arc<AtomicUsize>,
    compiled: Weak<dyn CompiledComponent>,
}

/// Wraps an engine to count how many times each compiled version was instantiated, and to tell
/// whether a version is still alive, as an operator auditing a hot reload would.
///
/// Use it to check that a lifecycle change never runs a version it retired, and that it frees
/// that version. Versions are numbered in the order they were compiled.
///
/// ```
/// # use wasm_junction::__engine::Engine;
/// # use wasm_junction_conformance::CountedEngine;
/// # fn audit(engine: impl Engine + 'static) {
/// let engine = CountedEngine::new(engine);
/// assert_eq!(engine.compilations(), 0);
/// assert_eq!(engine.instantiations(0), 0);
/// # }
/// ```
pub struct CountedEngine<E> {
    engine: Arc<E>,
    compilations: Arc<Mutex<Vec<Compilation>>>,
}

impl<E> std::fmt::Debug for CountedEngine<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CountedEngine")
            .field("compilations", &self.compilations())
            .finish_non_exhaustive()
    }
}

impl<E> Clone for CountedEngine<E> {
    fn clone(&self) -> Self {
        Self {
            engine: self.engine.clone(),
            compilations: self.compilations.clone(),
        }
    }
}

impl<E> CountedEngine<E> {
    /// Wraps `engine`.
    pub fn new(engine: E) -> Self {
        Self {
            engine: Arc::new(engine),
            compilations: Arc::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Compilation>> {
        match self.compilations.lock() {
            Ok(compilations) => compilations,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Returns how many versions have been compiled.
    #[must_use]
    pub fn compilations(&self) -> usize {
        self.lock().len()
    }

    /// Returns how many calls instantiated the version compiled `index`th, or zero for a version
    /// not compiled yet.
    #[must_use]
    pub fn instantiations(&self, index: usize) -> usize {
        self.lock().get(index).map_or(0, |compilation| {
            compilation.instantiations.load(Ordering::SeqCst)
        })
    }

    /// Reports whether the version compiled `index`th is still held by anything.
    #[must_use]
    pub fn is_alive(&self, index: usize) -> bool {
        self.lock()
            .get(index)
            .is_some_and(|compilation| compilation.compiled.strong_count() > 0)
    }
}

impl<E: Engine> Engine for CountedEngine<E> {
    fn provider_interfaces(&self, provider: &str) -> Option<&'static [&'static str]> {
        self.engine.provider_interfaces(provider)
    }

    #[cfg_attr(
        target_family = "wasm",
        allow(
            clippy::arc_with_non_send_sync,
            reason = "compiled components use the engine-neutral Arc contract while browser calls stay on one thread"
        )
    )]
    fn compile(
        &self,
        bytes: Arc<[u8]>,
    ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
        Box::pin(async move {
            let inner = self.engine.compile(bytes).await?;
            let instantiations = Arc::new(AtomicUsize::new(0));
            let compiled: Arc<dyn CompiledComponent> = Arc::new(Counted {
                inner,
                instantiations: instantiations.clone(),
            });
            self.lock().push(Compilation {
                instantiations,
                compiled: Arc::downgrade(&compiled),
            });
            Ok(compiled)
        })
    }
}

struct Counted {
    inner: Arc<dyn CompiledComponent>,
    instantiations: Arc<AtomicUsize>,
}

impl CompiledComponent for Counted {
    fn import_signatures(&self) -> Vec<Arc<Signature>> {
        self.inner.import_signatures()
    }

    fn export_signatures(&self) -> Vec<Arc<Signature>> {
        self.inner.export_signatures()
    }

    fn import_signature(&self, interface: &str, function: &str) -> Option<Arc<Signature>> {
        self.inner.import_signature(interface, function)
    }

    fn export_signature(&self, interface: &str, function: &str) -> Option<Arc<Signature>> {
        self.inner.export_signature(interface, function)
    }

    fn call(
        &self,
        imports: Arc<dyn ImportDispatcher>,
        context: InvocationContext,
        component: Arc<str>,
        interface: Arc<str>,
        function: Arc<str>,
        args: Vals,
    ) -> BoxFuture<'_, Result<Vals, CallError>> {
        // Every call into a compiled component runs in a fresh instance, so each call counts as
        // one instantiation.
        self.instantiations.fetch_add(1, Ordering::SeqCst);
        self.inner
            .call(imports, context, component, interface, function, args)
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;

    struct Greeter;

    impl CompiledComponent for Greeter {
        fn export_signatures(&self) -> Vec<Arc<Signature>> {
            Vec::new()
        }

        fn call(
            &self,
            _imports: Arc<dyn ImportDispatcher>,
            _context: InvocationContext,
            _component: Arc<str>,
            _interface: Arc<str>,
            _function: Arc<str>,
            _args: Vals,
        ) -> BoxFuture<'_, Result<Vals, CallError>> {
            Box::pin(async { Ok(vec![wasm_junction::Val::from("hello, Lin")]) })
        }
    }

    struct GreeterEngine;

    impl Engine for GreeterEngine {
        fn compile(
            &self,
            _bytes: Arc<[u8]>,
        ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
            Box::pin(async { Ok(Arc::new(Greeter) as Arc<dyn CompiledComponent>) })
        }
    }

    struct NoImports;

    impl ImportDispatcher for NoImports {
        fn call(
            &self,
            _context: InvocationContext,
            _caller: Arc<str>,
            _interface: Arc<str>,
            _function: Arc<str>,
            _args: Vals,
        ) -> BoxFuture<'_, Result<Vals, CallError>> {
            Box::pin(async { Err(CallError::refused("the greeter imports nothing")) })
        }

        fn call_engine(
            &self,
            _call: wasm_junction::__engine::EngineCall,
        ) -> BoxFuture<'_, Result<Vals, CallError>> {
            Box::pin(async { Err(CallError::refused("the greeter imports nothing")) })
        }

        fn drop_resource(
            &self,
            _context: InvocationContext,
            _caller: Arc<str>,
            _resource: wasm_junction::Resource,
        ) -> Result<(), CallError> {
            Ok(())
        }
    }

    fn ready<F: Future>(future: F) -> F::Output {
        match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("the fixture future is not ready"),
        }
    }

    fn greet(compiled: &Arc<dyn CompiledComponent>) {
        let greeting = ready(compiled.call(
            Arc::new(NoImports),
            InvocationContext::default(),
            Arc::from("greeter"),
            Arc::from("example:greeter/greet@0.1.0"),
            Arc::from("greet"),
            Vec::new(),
        ));
        assert_eq!(greeting.unwrap(), [wasm_junction::Val::from("hello, Lin")]);
    }

    #[test]
    fn counts_each_versions_instantiations_and_sees_it_freed() {
        let engine = CountedEngine::new(GreeterEngine);
        let first = ready(engine.compile(Arc::from([]))).unwrap();
        let second = ready(engine.compile(Arc::from([]))).unwrap();
        greet(&first);
        greet(&first);
        greet(&second);

        assert_eq!(engine.compilations(), 2);
        assert_eq!([engine.instantiations(0), engine.instantiations(1)], [2, 1]);
        drop(first);
        assert!(!engine.is_alive(0));
        assert!(engine.is_alive(1));
        assert_eq!(engine.instantiations(2), 0);
        assert!(!engine.is_alive(2));
    }
}
