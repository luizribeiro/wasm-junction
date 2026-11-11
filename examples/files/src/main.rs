//! A policy-gated guest reading files from temporary preopened directories.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod middleware;

use std::error::Error;
use std::path::PathBuf;

use middleware::{PreopenPolicy, Trace};
use wasm_junction::{Access, App, Component, Loaded, Val, WasiSettings, wasi};

const COMPONENT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/files.wasm"));
const FILES: &str = "example:files/files@0.1.0";

struct TemporaryFiles(PathBuf);

impl TemporaryFiles {
    fn create() -> std::io::Result<Self> {
        let root = std::env::temp_dir().join(format!(
            "wasm-junction-files-example-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for (directory, contents) in [
            ("allowed", "a readable note"),
            ("blocked", "a private note"),
        ] {
            let path = root.join(directory);
            std::fs::create_dir_all(&path)?;
            std::fs::write(path.join("note.txt"), contents)?;
        }
        Ok(Self(root))
    }

    fn directory(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TemporaryFiles {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let files = TemporaryFiles::create()?;
    let app = App::builder()
        .middleware(Trace)
        .middleware(PreopenPolicy::deny("/blocked"))
        .build()?;
    let loaded = app
        .load("files", Component::from_bytes(COMPONENT)?)
        .link(wasi::provider())
        .await?;
    app.configure_wasi(
        "files",
        WasiSettings::new()
            .preopen(files.directory("allowed"), "/allowed", Access::ReadOnly)
            .preopen(files.directory("blocked"), "/blocked", Access::ReadOnly),
    )?;

    println!("allowed: {}", read(&loaded, "/allowed/note.txt").await?);
    println!("blocked: {}", read(&loaded, "/blocked/note.txt").await?);
    Ok(())
}

async fn read(component: &Loaded, path: &str) -> Result<String, Box<dyn Error>> {
    let values = component.call(FILES, "read", vec![Val::from(path)]).await?;
    let [Val::String(result)] = values.as_slice() else {
        return Err("files guest returned the wrong shape".into());
    };
    Ok(result.clone())
}
