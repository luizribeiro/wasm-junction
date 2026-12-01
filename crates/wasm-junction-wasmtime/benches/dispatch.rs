//! Five-sample release measurements for the full application dispatcher.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

#[path = "../benchmark/support.rs"]
mod support;

use support::{
    CALLS, Counting, INSTANTIATIONS, block_on, collect_samples, imports, loaded, noop, print_ns,
    print_us,
};

fn main() {
    let empty = block_on(loaded(None));
    let counting = Counting::default();
    let with_middleware = block_on(loaded(Some(counting.clone())));

    block_on(imports(&empty, 1));
    block_on(imports(&with_middleware, 1));
    block_on(noop(&empty));

    let empty_samples = collect_samples(|| imports(&empty, CALLS));
    let middleware_samples = collect_samples(|| imports(&with_middleware, CALLS));
    assert!(counting.calls() >= u64::from(CALLS) * 5);

    let instantiation_samples = collect_samples(|| async {
        for _ in 0..INSTANTIATIONS {
            noop(&empty).await;
        }
    });

    print_ns("Val import, empty middleware", &empty_samples, CALLS);
    print_ns(
        "Val import, one counting middleware",
        &middleware_samples,
        CALLS,
    );
    print_us(
        "fresh instance + noop export",
        &instantiation_samples,
        INSTANTIATIONS,
    );
}
