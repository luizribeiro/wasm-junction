//! A deterministic host for a clock-reading WASI component.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod middleware;

use std::error::Error;

use middleware::{FixedClock, Trace};
use wasm_junction::{App, Component, Val, WasiSettings, wasi};

const COMPONENT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/clock.wasm"));
const CLOCK: &str = "example:clock/clock@0.1.0";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let app = App::builder()
        .middleware(Trace)
        .middleware(FixedClock)
        .build()?;
    let clock = app
        .load("clock", Component::from_bytes(COMPONENT)?)
        .link(wasi::provider())
        .await?;
    app.configure_wasi(
        "clock",
        WasiSettings::new().env("GREETING", "Hello from WASI"),
    )?;

    let values = clock.call(CLOCK, "run", Vec::new()).await?;
    let [Val::String(output)] = values.as_slice() else {
        return Err("clock guest returned the wrong shape".into());
    };
    println!("{output}");
    Ok(())
}
