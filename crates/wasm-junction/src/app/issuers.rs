use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use wasm_junction_core::{CleanupPanics, InvocationContext, ResourceIssuer, StreamHandle};

use super::nested::{find_leaf, try_for_each_leaf_mut};
use super::{App, lock_or_recover};
use crate::provider::HostProvider;
use crate::{CallContext, CallError, Caller, Resource, Response, Val, ValType, Vals};

/// What became of a call's owned handles on their way to its callee and back.
#[derive(Clone, Default)]
pub(super) struct Delivery(Arc<Mutex<Handoff>>);

#[derive(Default)]
struct Handoff {
    reached_provider: bool,
    returned: Vec<Resource>,
}

impl Delivery {
    /// Records that the call reached its callee, which then owns the call's handles.
    pub(super) fn mark(&self) {
        lock_or_recover(&self.0).reached_provider = true;
    }

    pub(super) fn happened(&self) -> bool {
        lock_or_recover(&self.0).reached_provider
    }

    /// Records the owned handles in a callee's result, which no one owns until the result
    /// reaches the caller.
    pub(super) fn record_returned(&self, values: &[Val]) {
        let returned = Val::__owned_resources(values);
        lock_or_recover(&self.0).returned.extend(returned);
    }

    /// Takes the owned handles the provider returned, for a call that will not pass them on.
    ///
    /// A provider may return the same handle to several attempts at one call, but it is dropped
    /// once.
    pub(super) fn take_returned(&self) -> Vec<Resource> {
        let mut unique = Vec::new();
        for returned in std::mem::take(&mut lock_or_recover(&self.0).returned) {
            if !unique.iter().any(|kept| same_handle(kept, &returned)) {
                unique.push(returned);
            }
        }
        unique
    }
}

/// The owned handles of one call, until it settles: an import on its way to a provider, or a
/// host call on its way to a component's export.
///
/// A handle the caller passed belongs to the callee once the call reaches it, and the framework
/// never drops it after that, even if the callee's future is dropped. Until then, and for every
/// handle the callee returns, the call is responsible:
///
/// - if the call fails, or is dropped before it settles, the caller's handles that never reached
///   the callee and every handle the callee returned are dropped at their issuers;
/// - if the call returns, the handles missing from the final result are dropped at their
///   issuers: those the callee returned, when middleware retried the call or replaced its
///   response, and the caller's handles, when middleware answered without reaching the callee.
///
/// Each handle is dropped once. A drop that panics leaves the others to run.
pub(super) struct InFlight {
    app: App,
    cx: CallContext,
    arguments: Vec<Resource>,
    delivery: Delivery,
    settled: bool,
}

/// A call's result, whose owned handles reach the caller.
pub(super) trait Settled {
    fn values(&self) -> &[Val];
}

impl Settled for Vals {
    fn values(&self) -> &[Val] {
        self
    }
}

impl Settled for Response {
    fn values(&self) -> &[Val] {
        Response::values(self)
    }
}

impl InFlight {
    pub(super) fn new(app: App, cx: CallContext, args: &[Val]) -> Self {
        Self {
            app,
            cx,
            arguments: Val::__owned_resources(args),
            delivery: Delivery::default(),
            settled: false,
        }
    }

    pub(super) const fn delivery(&self) -> &Delivery {
        &self.delivery
    }

    /// Passes a returned result on, or releases the stranded handles of a failed one.
    pub(super) fn settle<R: Settled>(
        mut self,
        result: Result<R, CallError>,
    ) -> Result<R, CallError> {
        self.settled = true;
        match result {
            Ok(values) => {
                let delivered = Val::__owned_resources(values.values());
                let discarded = self
                    .stranded()
                    .into_iter()
                    .filter(|stranded| !delivered.iter().any(|value| same_handle(value, stranded)))
                    .collect();
                self.drop_unreported(discarded);
                Ok(values)
            }
            Err(error) => {
                let stranded = self.stranded();
                Err(self.app.release_resources(&self.cx, stranded, error))
            }
        }
    }

    fn stranded(&mut self) -> Vec<Resource> {
        let mut stranded = if self.delivery.happened() {
            Vec::new()
        } else {
            std::mem::take(&mut self.arguments)
        };
        stranded.extend(self.delivery.take_returned());
        stranded
    }

    /// Drops handles when there is no error left to report a failed drop in; middleware still
    /// sees each drop attempted.
    fn drop_unreported(&self, resources: Vec<Resource>) {
        let mut panics = CleanupPanics::default();
        drop(self.app.drop_stranded(&self.cx, resources, &mut panics));
        panics.finish();
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if !self.settled {
            let stranded = self.stranded();
            self.drop_unreported(stranded);
        }
    }
}

fn same_handle(left: &Resource, right: &Resource) -> bool {
    left == right && left.__issuer() == right.__issuer()
}

/// Checks the handles a host provider receives against the provider that issued them.
///
/// A handle's id means something only in the table of the provider that issued it, so every
/// handle passed to a host provider must come from that provider, whatever interface defines it.
#[derive(Clone)]
pub(super) struct IssuerCheck {
    pub(super) app: App,
    pub(super) host: HostProvider,
    pub(super) caller: Caller,
    pub(super) invocation: InvocationContext,
}

impl IssuerCheck {
    /// Fails `Unavailable` naming the first handle this provider did not issue, including a handle
    /// with no recorded issuer.
    pub(super) fn refuse_foreign(&self, interface: &str, values: &[Val]) -> Result<(), CallError> {
        let foreign = find_leaf(values, &|value| {
            matches!(value, Val::Resource(resource)
                if resource.__issuer() != Some(self.host.issuer()))
        });
        match foreign {
            Some(Val::Resource(resource)) => Err(CallError::unavailable(format!(
                "resource `{}/{}#{}` was not issued by the provider linked to `{interface}`",
                resource.interface(),
                resource.name(),
                resource.id()
            ))),
            _ => Ok(()),
        }
    }

    /// Checks the items of each argument stream that can carry handles as the provider reads them.
    ///
    /// A refused item fails the read, and its owned handles are dropped at their issuers.
    pub(super) fn check_streams<'a>(
        &self,
        interface: &str,
        args: &mut [Val],
        types: impl Iterator<Item = &'a ValType>,
    ) {
        for (value, ty) in args.iter_mut().zip(types) {
            for_each_resource_stream(value, ty, &mut |stream, item| {
                let check = self.clone();
                let interface: Arc<str> = Arc::from(interface);
                let item = item.clone();
                *stream = stream.take().__check_items(move |mut value| {
                    if let Err(error) =
                        check.refuse_foreign(&interface, std::slice::from_ref(&value))
                    {
                        let cx = CallContext::new(check.caller.clone(), check.invocation.clone());
                        return Err(check.app.release_resources(
                            &cx,
                            Val::__owned_resources(std::slice::from_ref(&value)),
                            error,
                        ));
                    }
                    check.check_streams(
                        &interface,
                        std::slice::from_mut(&mut value),
                        [&item].into_iter(),
                    );
                    Ok(value)
                });
            });
        }
    }
}

/// Records `issuer` on each handle in `values`, including those that streams of type `ty` yield.
pub(super) fn record_issuer(values: &mut [Val], ty: Option<&ValType>, issuer: &ResourceIssuer) {
    let Ok(()) = try_for_each_leaf_mut(values, &mut |value| {
        if let Val::Resource(resource) = value {
            *resource = resource.clone().__with_issuer(issuer.clone());
        }
        Ok::<(), Infallible>(())
    });
    if let (Some(ty), [value]) = (ty, values) {
        for_each_resource_stream(value, ty, &mut |stream, item| {
            let (issuer, item) = (issuer.clone(), item.clone());
            *stream = stream.take().map_items(move |mut value| {
                record_issuer(std::slice::from_mut(&mut value), Some(&item), &issuer);
                value
            });
        });
    }
}

/// Visits each stream in `value` whose items, according to `ty`, can carry handles.
fn for_each_resource_stream(
    value: &mut Val,
    ty: &ValType,
    visit: &mut impl FnMut(&mut StreamHandle, &ValType),
) {
    if !may_hold_resource(ty) {
        return;
    }
    match (value, ty) {
        (Val::Stream(stream), ValType::Stream(Some(item))) => visit(stream, item),
        (Val::List(values), ValType::List(item)) => {
            for value in values {
                for_each_resource_stream(value, item, visit);
            }
        }
        (Val::Tuple(values), ValType::Tuple(types)) => {
            for (value, ty) in values.iter_mut().zip(types) {
                for_each_resource_stream(value, ty, visit);
            }
        }
        (Val::Record(fields), ValType::Record(types)) => {
            for ((_, value), (_, ty)) in fields.iter_mut().zip(types) {
                for_each_resource_stream(value, ty, visit);
            }
        }
        (
            Val::Variant {
                case,
                value: Some(value),
            },
            ValType::Variant(cases),
        ) => {
            if let Some((_, Some(ty))) = cases.iter().find(|(name, _)| name.as_ref() == case) {
                for_each_resource_stream(value, ty, visit);
            }
        }
        (Val::Option(Some(value)), ValType::Option(ty))
        | (Val::Result(Ok(Some(value))), ValType::Result { ok: Some(ty), .. })
        | (Val::Result(Err(Some(value))), ValType::Result { err: Some(ty), .. }) => {
            for_each_resource_stream(value, ty, visit);
        }
        _ => {}
    }
}

fn may_hold_resource(ty: &ValType) -> bool {
    match ty {
        ValType::Resource { .. } => true,
        ValType::List(item) | ValType::Option(item) => may_hold_resource(item),
        ValType::Tuple(types) => types.iter().any(may_hold_resource),
        ValType::Record(fields) => fields.iter().any(|(_, ty)| may_hold_resource(ty)),
        ValType::Variant(cases) => cases
            .iter()
            .any(|(_, ty)| ty.as_ref().is_some_and(may_hold_resource)),
        ValType::Result { ok, err } => [ok, err]
            .into_iter()
            .any(|ty| ty.as_deref().is_some_and(may_hold_resource)),
        ValType::Stream(item) | ValType::Future(item) => {
            item.as_deref().is_some_and(may_hold_resource)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    use wasm_junction_core::{CompiledComponent, Engine, EngineError};

    use super::*;
    use crate::ResourceOwnership;
    use crate::{BoxFuture, Call, CallErrorKind, InputStream, OutputStream, Response};

    const KEYS: &str = "example:keys/sessions@0.1.0";
    const NOTES: &str = "example:notes/files@0.1.0";

    struct Keys;

    impl crate::provider::Provider for Keys {
        fn call<'a>(
            &'a self,
            _cx: &'a CallContext,
            call: Call,
        ) -> BoxFuture<'a, Result<Response, CallError>> {
            Box::pin(async move { Ok(call.respond_with(None)?) })
        }
    }

    struct UnusedEngine;

    impl Engine for UnusedEngine {
        fn compile(
            &self,
            _bytes: Arc<[u8]>,
        ) -> BoxFuture<'_, Result<Arc<dyn CompiledComponent>, EngineError>> {
            Box::pin(async { Err(EngineError::new("unused engine")) })
        }
    }

    fn ready<F: Future>(future: F) -> F::Output {
        match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("a finished stream was still pending"),
        }
    }

    fn session(id: u32) -> Val {
        Val::Resource(Resource::__owned(KEYS, "session", id))
    }

    fn session_type() -> ValType {
        ValType::Resource {
            interface: Arc::from(KEYS),
            name: Arc::from("session"),
            ownership: ResourceOwnership::Own,
        }
    }

    fn check(host: &HostProvider) -> IssuerCheck {
        IssuerCheck {
            app: App::builder()
                .__custom_engine(UnusedEngine)
                .build()
                .unwrap(),
            host: host.clone(),
            caller: Caller::Component(Arc::from("signer")),
            invocation: InvocationContext::default(),
        }
    }

    fn issuer_of(value: &Val) -> Option<&ResourceIssuer> {
        let Val::Resource(resource) = value else {
            panic!("expected a resource, got {value:?}");
        };
        resource.__issuer()
    }

    #[test]
    fn issuer_is_recorded_on_nested_handles() {
        let keys = HostProvider::new(Arc::new(Keys));
        let mut values = vec![Val::Option(Some(Box::new(session(0))))];

        record_issuer(&mut values, None, keys.issuer());

        let [Val::Option(Some(value))] = values.as_slice() else {
            panic!("option was replaced");
        };
        assert_eq!(issuer_of(value), Some(keys.issuer()));
    }

    #[test]
    fn issuer_is_recorded_only_on_streams_typed_to_carry_handles() {
        let keys = HostProvider::new(Arc::new(Keys));
        let streamed = |ty| {
            let mut values = vec![Val::from(OutputStream::from_items([session(0)]))];
            record_issuer(&mut values, Some(&ty), keys.issuer());
            let [Val::Stream(stream)] = values.as_mut_slice() else {
                panic!("stream was replaced");
            };
            let items = InputStream::<Resource>::from_handle(stream.take()).unwrap();
            ready(items.read_all()).unwrap()
        };

        let sessions = streamed(ValType::Stream(Some(Box::new(session_type()))));
        let untyped = streamed(ValType::Stream(Some(Box::new(ValType::String))));

        assert_eq!(sessions[0].__issuer(), Some(keys.issuer()));
        assert_eq!(untyped[0].__issuer(), None);
    }

    #[test]
    fn every_handle_from_another_issuer_is_refused() {
        let (keys, relinked) = (
            HostProvider::new(Arc::new(Keys)),
            HostProvider::new(Arc::new(Keys)),
        );
        let mut held = vec![
            session(0),
            Val::Resource(Resource::__borrowed(NOTES, "file", 0)),
        ];
        record_issuer(&mut held, None, keys.issuer());

        assert!(check(&keys).refuse_foreign(KEYS, &held).is_ok());
        for value in &held {
            let error = check(&relinked)
                .refuse_foreign(KEYS, std::slice::from_ref(value))
                .unwrap_err();
            assert_eq!(error.kind(), CallErrorKind::Unavailable);
            assert!(error.to_string().contains("#0"), "{error}");
        }
    }

    #[test]
    fn a_handle_without_an_issuer_is_refused() {
        let keys = HostProvider::new(Arc::new(Keys));

        let error = check(&keys)
            .refuse_foreign(KEYS, &[session(0)])
            .unwrap_err();

        assert_eq!(error.kind(), CallErrorKind::Unavailable);
        assert!(error.to_string().contains("session#0"), "{error}");
    }

    #[test]
    fn a_streamed_handle_from_another_issuer_fails_the_read() {
        let (keys, relinked) = (
            HostProvider::new(Arc::new(Keys)),
            HostProvider::new(Arc::new(Keys)),
        );
        let mut items = vec![session(0)];
        record_issuer(&mut items, None, keys.issuer());
        let mut args = vec![Val::from(OutputStream::from_items(items))];

        check(&relinked).check_streams(
            KEYS,
            &mut args,
            [&ValType::Stream(Some(Box::new(session_type())))].into_iter(),
        );

        let [Val::Stream(stream)] = args.as_mut_slice() else {
            panic!("stream was replaced");
        };
        let items = InputStream::<Resource>::from_handle(stream.take()).unwrap();
        let error = ready(items.read_all()).unwrap_err();
        assert!(
            error.to_string().contains("not issued by the provider"),
            "{error}"
        );
    }
}
