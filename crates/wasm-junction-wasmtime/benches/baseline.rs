//! Five-sample release measurements for the dispatch guest on plain Wasmtime, the baseline that
//! the application dispatcher's measurements compare against.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

#[path = "../benchmark/support.rs"]
#[allow(dead_code, reason = "shared support serves the dispatch benchmarks")]
mod support;

use support::{CALLS, INSTANTIATIONS, block_on, collect_samples, print_ns, print_us};
use wasm_junction_conformance::{DISPATCH_RUNNER, dispatch_component};
use wasmtime::component::{
    Component, ComponentExportIndex, ComponentNamedList, InstancePre, Linker, LinkerInstance,
    Lower, Val,
};
use wasmtime::{Config, Engine, Store};

const PINGER: &str = "example:dispatch/pinger@0.1.0";

struct Baseline {
    pre: InstancePre<()>,
    imports: ComponentExportIndex,
    noop: ComponentExportIndex,
}

impl Baseline {
    fn new(engine: &Engine, define_ping: impl FnOnce(&mut LinkerInstance<'_, ()>)) -> Self {
        let component = Component::new(engine, dispatch_component()).unwrap();
        let mut linker = Linker::new(engine);
        define_ping(&mut linker.instance(PINGER).unwrap());
        let runner = component.get_export_index(None, DISPATCH_RUNNER).unwrap();
        let export = |name| component.get_export_index(Some(&runner), name).unwrap();
        Self {
            pre: linker.instantiate_pre(&component).unwrap(),
            imports: export("imports"),
            noop: export("noop"),
        }
    }

    async fn imports(&self, iterations: u32) {
        assert_eq!(self.call(&self.imports, (iterations,)).await, iterations);
    }

    async fn noop(&self) {
        assert_eq!(self.call(&self.noop, ()).await, 0);
    }

    async fn call<P>(&self, export: &ComponentExportIndex, params: P) -> u32
    where
        P: ComponentNamedList + Lower + Send + Sync + 'static,
    {
        let mut store = Store::new(self.pre.engine(), ());
        let instance = self.pre.instantiate_async(&mut store).await.unwrap();
        let function = instance
            .get_typed_func::<P, (u32,)>(&mut store, export)
            .unwrap();
        function.call_async(&mut store, params).await.unwrap().0
    }
}

fn engine() -> Engine {
    let mut config = Config::new();
    config
        .wasm_component_model_async(true)
        .concurrency_support(true);
    Engine::new(&config).unwrap()
}

fn define_typed_ping(pinger: &mut LinkerInstance<'_, ()>) {
    pinger
        .func_wrap_async("ping", |_store, (value,): (u32,)| {
            Box::new(async move { Ok((value + 1,)) })
        })
        .unwrap();
}

fn define_val_ping(pinger: &mut LinkerInstance<'_, ()>) {
    pinger
        .func_new_async("ping", |_store, _type, params, results| {
            Box::new(async move {
                let [Val::U32(value)] = params else {
                    panic!("ping takes one u32")
                };
                results[0] = Val::U32(value + 1);
                Ok(())
            })
        })
        .unwrap();
}

fn main() {
    let engine = engine();
    let typed = Baseline::new(&engine, define_typed_ping);
    let dynamic = Baseline::new(&engine, define_val_ping);

    block_on(typed.imports(1));
    block_on(dynamic.imports(1));
    block_on(typed.noop());

    let typed_samples = collect_samples(|| typed.imports(CALLS));
    let dynamic_samples = collect_samples(|| dynamic.imports(CALLS));
    let instantiation_samples = collect_samples(|| async {
        for _ in 0..INSTANTIATIONS {
            typed.noop().await;
        }
    });

    print_ns("Wasmtime typed import", &typed_samples, CALLS);
    print_ns("Wasmtime Val import", &dynamic_samples, CALLS);
    print_us(
        "Wasmtime fresh instance + noop export",
        &instantiation_samples,
        INSTANTIATIONS,
    );
}
