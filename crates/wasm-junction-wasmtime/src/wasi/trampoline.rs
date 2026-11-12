use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};
use wasm_junction_core::{
    BoxFuture, CallError, EngineCall, EngineFacts, EngineTargetCall, ImportDispatcher,
    ImportTarget, InvocationContext, Vals,
};
#[cfg(feature = "wasi-p3")]
use wasmtime::component::Accessor;
use wasmtime::{AsContextMut, StoreContextMut};

use crate::engine::StoreData;

type Reply = oneshot::Sender<Result<Vals, CallError>>;
type Pending = mpsc::UnboundedReceiver<(Vals, EngineFacts, Reply)>;

struct StoreAccess(mpsc::UnboundedSender<(Vals, EngineFacts, Reply)>);

impl ImportTarget for StoreAccess {
    fn call(&self, call: EngineTargetCall) -> BoxFuture<'static, Result<Vals, CallError>> {
        let (_context, args, facts) = call.into_parts();
        let requests = self.0.clone();
        Box::pin(async move {
            let (reply, response) = oneshot::channel();
            requests
                .send((args, facts, reply))
                .map_err(|_| CallError::unavailable("the WASI call has already returned"))?;
            response
                .await
                .map_err(|_| CallError::unavailable("the WASI call was abandoned"))?
        })
    }
}

pub(super) type Real =
    for<'a> fn(StoreContextMut<'a, StoreData>, Vals) -> BoxFuture<'a, Result<Vals, CallError>>;

pub(super) async fn gate(
    store: &mut StoreContextMut<'_, StoreData>,
    interface: &'static str,
    function: &'static str,
    args: Vals,
    real: Real,
) -> Result<Vals, CallError> {
    gate_with_facts(store, interface, function, args, EngineFacts::none(), real).await
}

pub(super) async fn gate_with_facts(
    store: &mut StoreContextMut<'_, StoreData>,
    interface: &'static str,
    function: &'static str,
    args: Vals,
    facts: EngineFacts,
    real: Real,
) -> Result<Vals, CallError> {
    let (imports, context, component) = {
        let data = store.data();
        (
            data.imports.clone(),
            data.context.clone(),
            data.component.clone(),
        )
    };
    let (mut chain, mut pending) = start(
        imports, context, component, interface, function, args, facts,
    );
    loop {
        tokio::select! {
            result = &mut chain => return result,
            Some((mut args, facts, reply)) = pending.recv() => {
                crate::wasi::gates::apply_fact_context(&mut args, &facts);
                let mut real_call = real(store.as_context_mut(), args);
                // Middleware may refuse or otherwise finish without ever invoking `next`.
                let outcome = tokio::select! {
                    outcome = &mut real_call => outcome,
                    result = &mut chain => return result,
                };
                drop(real_call);
                let _ = reply.send(outcome);
            }
        }
    }
}

fn start(
    imports: Arc<dyn ImportDispatcher>,
    context: InvocationContext,
    component: Arc<str>,
    interface: &'static str,
    function: &'static str,
    args: Vals,
    facts: EngineFacts,
) -> (BoxFuture<'static, Result<Vals, CallError>>, Pending) {
    let (requests, pending) = mpsc::unbounded_channel();
    // Wasmtime's wrapper future owns this borrowed store, while middleware futures must be
    // `'static`; the target asks this stack frame to perform each real call on its behalf.
    let chain: BoxFuture<'static, _> = Box::pin(async move {
        imports
            .call_engine(EngineCall::new(
                context,
                component,
                Arc::from(interface),
                Arc::from(function),
                args,
                facts,
                Arc::new(StoreAccess(requests)),
            ))
            .await
    });
    (chain, pending)
}

#[cfg(feature = "wasi-p3")]
pub(super) type RealConcurrent =
    for<'a> fn(&'a Accessor<StoreData>, Vals) -> BoxFuture<'a, Result<Vals, CallError>>;

#[cfg(feature = "wasi-p3")]
pub(super) async fn gate_concurrent(
    accessor: &Accessor<StoreData>,
    interface: &'static str,
    function: &'static str,
    args: Vals,
    real: RealConcurrent,
) -> Result<Vals, CallError> {
    gate_concurrent_with_facts(
        accessor,
        interface,
        function,
        args,
        EngineFacts::none(),
        real,
    )
    .await
}

#[cfg(feature = "wasi-p3")]
pub(super) async fn gate_concurrent_with_facts(
    accessor: &Accessor<StoreData>,
    interface: &'static str,
    function: &'static str,
    args: Vals,
    facts: EngineFacts,
    real: RealConcurrent,
) -> Result<Vals, CallError> {
    let (imports, context, component) = accessor.with(|mut access| {
        let data = access.get();
        (
            data.imports.clone(),
            data.context.clone(),
            data.component.clone(),
        )
    });
    let (mut chain, mut pending) = start(
        imports, context, component, interface, function, args, facts,
    );
    loop {
        tokio::select! {
            result = &mut chain => return result,
            Some((mut args, facts, reply)) = pending.recv() => {
                crate::wasi::gates::apply_fact_context(&mut args, &facts);
                let mut real_call = real(accessor, args);
                let outcome = tokio::select! {
                    outcome = &mut real_call => outcome,
                    result = &mut chain => return result,
                };
                drop(real_call);
                let _ = reply.send(outcome);
            }
        }
    }
}
