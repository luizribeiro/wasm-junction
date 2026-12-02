//! Compiled components kept on disk between applications.

#[path = "support/test_directory.rs"]
mod test_directory;

use std::future::IntoFuture;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use test_directory::TestDirectory;
use wasm_junction::__engine::Engine;
use wasm_junction_conformance::{component, reload_v1_component, reload_v2_component};
use wasm_junction_wasmtime::__engine::compilations;
use wasm_junction_wasmtime::WasmtimeEngine;

fn block_on<F: IntoFuture>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future.into_future());
    loop {
        if let Poll::Ready(output) = future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            return output;
        }
        std::thread::yield_now();
    }
}

fn cached_engine(directory: &Path) -> WasmtimeEngine {
    WasmtimeEngine::new().unwrap().compile_cache(directory)
}

fn compile(engine: &WasmtimeEngine, component: &[u8]) {
    block_on(engine.compile(Arc::from(component))).unwrap();
}

fn cached_artifacts(directory: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
}

#[test]
fn a_second_application_loads_the_summarizer_without_compiling_it() {
    let directory = TestDirectory::new("compile-cache-second-app");
    let first = cached_engine(&directory.0);
    let second = cached_engine(&directory.0);

    block_on(wasm_junction_conformance::run(first.clone())).unwrap();
    block_on(wasm_junction_conformance::run(second.clone())).unwrap();

    assert_eq!(compilations(&first), 1);
    assert_eq!(compilations(&second), 0);
    let artifacts = cached_artifacts(&directory.0);
    assert_eq!(artifacts.len(), 1);
    assert_eq!(artifacts[0].extension().unwrap(), "cwasm");
}

#[test]
fn a_new_version_of_a_component_is_compiled_again() {
    let directory = TestDirectory::new("compile-cache-new-version");
    compile(&cached_engine(&directory.0), reload_v1_component());

    let upgraded = cached_engine(&directory.0);
    compile(&upgraded, reload_v2_component());

    assert_eq!(compilations(&upgraded), 1);
    assert_eq!(cached_artifacts(&directory.0).len(), 2);
}

#[test]
fn without_a_cache_every_load_compiles() {
    let engine = WasmtimeEngine::new().unwrap();

    compile(&engine, component());
    compile(&engine, component());

    assert_eq!(compilations(&engine), 2);
}

#[test]
fn a_deleted_cache_is_rebuilt() {
    let directory = TestDirectory::new("compile-cache-deleted");
    let cache = directory.0.join("components");
    compile(&cached_engine(&cache), component());

    std::fs::remove_dir_all(&cache).unwrap();
    let after_deletion = cached_engine(&cache);
    compile(&after_deletion, component());

    assert_eq!(compilations(&after_deletion), 1);
    assert_eq!(cached_artifacts(&cache).len(), 1);
}

#[test]
fn a_cache_that_cannot_be_created_still_loads_the_summarizer() {
    let directory = TestDirectory::new("compile-cache-unwritable");
    let not_a_directory = directory.0.join("notes.txt");
    std::fs::write(&not_a_directory, "Daily: water the plants").unwrap();
    let engine = cached_engine(&not_a_directory.join("components"));

    block_on(wasm_junction_conformance::run(engine.clone())).unwrap();
    block_on(wasm_junction_conformance::run(engine.clone())).unwrap();

    assert_eq!(compilations(&engine), 2);
    assert_eq!(cached_artifacts(&directory.0), [not_a_directory]);
}

/// Damages the summarizer's cached artifact, then checks that the next application compiles it
/// again and stores a replacement that a third application loads.
fn damaged_artifact_is_replaced(name: &str, damage: impl FnOnce(&mut Vec<u8>)) {
    let directory = TestDirectory::new(name);
    block_on(wasm_junction_conformance::run(cached_engine(&directory.0))).unwrap();
    let [artifact] = <[PathBuf; 1]>::try_from(cached_artifacts(&directory.0)).unwrap();
    let mut bytes = std::fs::read(&artifact).unwrap();
    damage(&mut bytes);
    std::fs::write(&artifact, &bytes).unwrap();

    let after_damage = cached_engine(&directory.0);
    block_on(wasm_junction_conformance::run(after_damage.clone())).unwrap();
    let after_repair = cached_engine(&directory.0);
    block_on(wasm_junction_conformance::run(after_repair.clone())).unwrap();

    assert_eq!(compilations(&after_damage), 1);
    assert_eq!(compilations(&after_repair), 0);
}

#[test]
fn a_cached_summarizer_with_a_flipped_byte_is_compiled_again() {
    damaged_artifact_is_replaced("compile-cache-flipped", |bytes| {
        let middle = bytes.len() / 2;
        assert!(
            middle > 1024,
            "the artifact is too small to flip a byte past its headers"
        );
        bytes[middle] ^= 0xff;
    });
}

#[test]
fn a_cached_summarizer_cut_in_half_is_compiled_again() {
    damaged_artifact_is_replaced("compile-cache-halved", |bytes| {
        bytes.truncate(bytes.len() / 2);
    });
}
