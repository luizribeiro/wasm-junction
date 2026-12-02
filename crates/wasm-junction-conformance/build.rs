//! Builds the WebAssembly component used by the conformance fixture.

use std::env::var_os;
use std::io;
use std::path::PathBuf;
use std::process::Command;

use wasm_junction_guest_build::build;

fn main() -> io::Result<()> {
    println!("cargo::rerun-if-changed=guest");
    println!("cargo::rerun-if-changed=assistant-wit");
    println!("cargo::rerun-if-changed=dispatch-wit");
    println!("cargo::rerun-if-changed=evolve-wit");
    println!("cargo::rerun-if-changed=evolve-v2-wit");
    println!("cargo::rerun-if-changed=hooks-wit");
    println!("cargo::rerun-if-changed=resource-wit");
    println!("cargo::rerun-if-changed=resource-stream-wit");
    println!("cargo::rerun-if-changed=reload-wit");
    println!("cargo::rerun-if-changed=reload-shape-wit");
    println!("cargo::rerun-if-changed=relink-wit");
    println!("cargo::rerun-if-changed=relink-v2-wit");
    println!("cargo::rerun-if-changed=stream-wit");
    println!("cargo::rerun-if-changed=value-stream-wit");
    println!("cargo::rerun-if-changed=named-value-stream-wit");
    println!("cargo::rerun-if-changed=wit");
    println!("cargo::rerun-if-changed=trap-component.wat");
    println!("cargo::rerun-if-changed=resource-forger.wat");
    println!("cargo::rerun-if-changed=owned-resource.wat");
    println!("cargo::rerun-if-changed=hook-tricks.wat");
    println!("cargo::rerun-if-changed=unstartable-hook.wat");
    parse_component("trap-component.wat", "trap-component.wasm")?;
    parse_component("resource-forger.wat", "resource-forger.wasm")?;
    parse_component("owned-resource.wat", "owned-resource.wasm")?;
    parse_component("hook-tricks.wat", "hook-tricks.wasm")?;
    parse_component("unstartable-hook.wat", "unstartable-hook.wasm")?;
    build(
        "guest/Cargo.toml",
        "notes_summary_guest.wasm",
        "notes-summary.wasm",
    )?;
    build("guest/Cargo.toml", "dispatch_guest.wasm", "dispatch.wasm")?;
    build(
        "guest/Cargo.toml",
        "translator_guest.wasm",
        "translator.wasm",
    )?;
    build(
        "guest/Cargo.toml",
        "translator_v2_guest.wasm",
        "translator-v2.wasm",
    )?;
    build("guest/Cargo.toml", "writer_guest.wasm", "writer.wasm")?;
    build("guest/Cargo.toml", "cycle_a_guest.wasm", "cycle-a.wasm")?;
    build(
        "guest/Cargo.toml",
        "cycle_a_v2_guest.wasm",
        "cycle-a-v2.wasm",
    )?;
    build("guest/Cargo.toml", "cycle_b_guest.wasm", "cycle-b.wasm").and_then(|()| {
        build(
            "guest/Cargo.toml",
            "resource_client_guest.wasm",
            "resource-client.wasm",
        )
    })?;
    build("guest/Cargo.toml", "streams_guest.wasm", "streams.wasm")?;
    build(
        "guest/Cargo.toml",
        "value_streams_guest.wasm",
        "value-streams.wasm",
    )?;
    build(
        "guest/Cargo.toml",
        "named_value_streams_guest.wasm",
        "named-value-streams.wasm",
    )?;
    build(
        "guest/Cargo.toml",
        "resource_stream_guest.wasm",
        "resource-stream.wasm",
    )?;
    for (binary, output) in [
        ("relink_summariser_guest.wasm", "relink-summariser.wasm"),
        (
            "relink_summariser_v2_guest.wasm",
            "relink-summariser-v2.wasm",
        ),
        ("reload_v1_guest.wasm", "reload-v1.wasm"),
        ("reload_v2_guest.wasm", "reload-v2.wasm"),
        ("reload_v3_guest.wasm", "reload-v3.wasm"),
        ("reload_breaking_guest.wasm", "reload-breaking.wasm"),
        ("reload_shape_guest.wasm", "reload-shape.wasm"),
        ("reload_shape_writer_guest.wasm", "reload-shape-writer.wasm"),
        ("reload_writer_guest.wasm", "reload-writer.wasm"),
        ("session_signer_guest.wasm", "session-signer.wasm"),
        ("abandoner_guest.wasm", "abandoner.wasm"),
        ("assistant_guest.wasm", "assistant.wasm"),
        ("hook_guest.wasm", "hook.wasm"),
        ("evolve_summariser_guest.wasm", "evolve-summariser.wasm"),
        ("evolve_counter_guest.wasm", "evolve-counter.wasm"),
        ("evolve_reader_guest.wasm", "evolve-reader.wasm"),
    ] {
        build("guest/Cargo.toml", binary, output)?;
    }
    Ok(())
}

fn parse_component(source: &str, output: &str) -> io::Result<()> {
    let output = PathBuf::from(var_os("OUT_DIR").ok_or(io::ErrorKind::NotFound)?).join(output);
    Command::new("wasm-tools")
        .args(["parse", source, "-o"])
        .arg(output)
        .status()?
        .success()
        .then_some(())
        .ok_or(io::ErrorKind::Other.into())
}
