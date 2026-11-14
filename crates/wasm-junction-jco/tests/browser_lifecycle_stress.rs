//! Browser stress test of calls racing reloads and relinks, the slowest test, on its own page.

#![cfg(target_family = "wasm")]

mod support;

use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};
use wasm_junction_conformance::LifecycleStressShape;
use wasm_junction_jco::JcoEngine;

use support::ran_out_of_memory;

wasm_bindgen_test_configure!(run_in_dedicated_worker);

#[wasm_bindgen_test]
async fn concurrent_calls_reloads_and_relinks_stress() {
    let out_of_memory = wasm_junction_conformance::run_lifecycle_stress(
        JcoEngine::new(),
        LifecycleStressShape::new(8, 20, 10).tolerating(ran_out_of_memory),
    )
    .await
    .unwrap();
    wasm_bindgen_test::console_log!("stress 8 × 20: {out_of_memory} calls ran out of memory");
}
