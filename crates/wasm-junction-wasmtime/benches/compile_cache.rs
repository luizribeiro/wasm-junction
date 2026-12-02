//! Five-sample measurement of loading a component with and without the compile cache.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

#[path = "../benchmark/support.rs"]
#[allow(dead_code, reason = "shared support serves the dispatch benchmarks")]
mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use wasm_junction::__engine::Engine;
use wasm_junction_test_guests::WASI_TEST;
use wasm_junction_wasmtime::__engine::compilations;
use wasm_junction_wasmtime::WasmtimeEngine;

use support::{SAMPLES, block_on, median};

fn main() {
    let component: Arc<[u8]> = Arc::from(WASI_TEST);
    println!("component: {} KiB", component.len() / 1024);
    compile(&WasmtimeEngine::new().unwrap(), &component);

    let uncached = samples(|_| {
        let engine = WasmtimeEngine::new().unwrap();
        let elapsed = compile(&engine, &component);
        assert_eq!(compilations(&engine), 1);
        elapsed
    });
    let cold = samples(|sample| {
        let directory = CacheDirectory::new(&format!("cold-{sample}"));
        let engine = cached_engine(&directory.0);
        let elapsed = compile(&engine, &component);
        assert_eq!(compilations(&engine), 1);
        elapsed
    });
    let populated = CacheDirectory::new("warm");
    compile(&cached_engine(&populated.0), &component);
    let warm = samples(|_| {
        let engine = cached_engine(&populated.0);
        let elapsed = compile(&engine, &component);
        assert_eq!(compilations(&engine), 0);
        elapsed
    });

    print_ms("no cache", &uncached);
    print_ms("cold cache (compile + store)", &cold);
    print_ms("warm cache (load)", &warm);
    println!(
        "warm cache speed-up over no cache: {:.1}x",
        median(&uncached).as_secs_f64() / median(&warm).as_secs_f64()
    );
}

fn cached_engine(directory: &Path) -> WasmtimeEngine {
    WasmtimeEngine::new().unwrap().compile_cache(directory)
}

fn compile(engine: &WasmtimeEngine, component: &Arc<[u8]>) -> Duration {
    let start = Instant::now();
    block_on(engine.compile(component.clone())).unwrap();
    start.elapsed()
}

fn samples(mut run: impl FnMut(usize) -> Duration) -> Vec<Duration> {
    (0..SAMPLES).map(&mut run).collect()
}

fn print_ms(label: &str, samples: &[Duration]) {
    let millis = |sample: &Duration| sample.as_secs_f64() * 1_000.0;
    let values = samples.iter().map(millis).collect::<Vec<_>>();
    println!(
        "{label}: {:.1} ms; samples {values:.1?}",
        millis(&median(samples))
    );
}

struct CacheDirectory(PathBuf);

impl CacheDirectory {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "wasm-junction-compile-cache-bench-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for CacheDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
