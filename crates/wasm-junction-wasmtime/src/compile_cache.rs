use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};
use wasmtime::Engine;
use wasmtime::component::Component;

static TEMPORARY_FILES: AtomicU64 = AtomicU64::new(0);

/// A directory of compiled components, each stored under a key of its bytes and of everything in
/// the engine that affects the code Wasmtime generates for it.
#[derive(Clone, Debug)]
pub(crate) struct CompileCache {
    directory: Arc<Path>,
}

impl CompileCache {
    pub(crate) fn new(directory: PathBuf) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    pub(crate) fn entry(&self, engine: &Engine, component: &[u8]) -> CacheEntry<'_> {
        let key = key(component, engine.precompile_compatibility_hash());
        CacheEntry {
            directory: &self.directory,
            path: self.directory.join(format!("{key}.cwasm")),
        }
    }
}

/// Where one component compiled by one engine configuration is cached.
pub(crate) struct CacheEntry<'a> {
    directory: &'a Path,
    path: PathBuf,
}

impl CacheEntry<'_> {
    /// Returns the cached component, or `None` when there is none that `engine` accepts.
    pub(crate) fn load(&self, engine: &Engine) -> Option<Component> {
        let contents = fs::read(&self.path).ok()?;
        deserialize(engine, unframe(&contents)?).ok()
    }

    /// Stores `component` for later loads.
    ///
    /// A component that could not be stored is compiled again by the next load.
    pub(crate) fn store(&self, component: &Component) {
        if let Ok(artifact) = component.serialize() {
            let _ = self.write(&frame(&artifact));
        }
    }

    fn write(&self, contents: &[u8]) -> io::Result<()> {
        fs::create_dir_all(self.directory)?;
        let temporary = self.path.with_extension(format!(
            "{}.{}.tmp",
            std::process::id(),
            TEMPORARY_FILES.fetch_add(1, Ordering::Relaxed)
        ));
        // Processes in separate containers sharing the directory can have the same id, so a
        // temporary name taken by another writer skips the store instead of interleaving writes.
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        let written = file.write_all(contents).and_then(|()| file.sync_all());
        drop(file);
        let stored = written.and_then(|()| fs::rename(&temporary, &self.path));
        if stored.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        stored
    }
}

/// Prefixes `artifact` with its SHA-256 digest, which [`unframe`] checks.
fn frame(artifact: &[u8]) -> Vec<u8> {
    let mut contents = Sha256::digest(artifact).to_vec();
    contents.extend_from_slice(artifact);
    contents
}

/// Returns the artifact in a cached file's `contents`, or `None` when they are shorter than its
/// digest or no longer match it.
fn unframe(contents: &[u8]) -> Option<&[u8]> {
    let (digest, artifact) = contents.split_at_checked(Sha256::output_size())?;
    (Sha256::digest(artifact).as_slice() == digest).then_some(artifact)
}

#[expect(
    unsafe_code,
    reason = "loading precompiled native code is unsafe in Wasmtime"
)]
fn deserialize(engine: &Engine, artifact: &[u8]) -> wasmtime::Result<Component> {
    // SAFETY: `artifact` comes from the cache directory, which the application must keep
    // unwritable by anything less trusted than itself, as `WasmtimeEngine::compile_cache`
    // documents, so only `CacheEntry::store` wrote it. Its SHA-256 digest matched, so a torn
    // write or a disk error did not damage it. Wasmtime still rejects artifacts from another
    // Wasmtime version or an incompatible engine configuration.
    unsafe { Component::deserialize(engine, artifact) }
}

fn key(component: &[u8], compatibility: impl Hash) -> String {
    let mut hasher = Sha256Hasher::default();
    (component, compatibility).hash(&mut hasher);
    hasher
        .0
        .finalize()
        .iter()
        .fold(String::new(), |mut key, byte| {
            let _ = write!(key, "{byte:02x}");
            key
        })
}

/// Feeds a [`Hash`] into SHA-256, for a key that is stable across processes and wide enough to
/// name a cached artifact.
#[derive(Default)]
struct Sha256Hasher(Sha256);

impl Hasher for Sha256Hasher {
    fn write(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    fn finish(&self) -> u64 {
        self.0
            .clone()
            .finalize()
            .iter()
            .take(8)
            .fold(0, |prefix, byte| prefix << 8 | u64::from(*byte))
    }
}

#[cfg(test)]
mod tests {
    use wasm_junction_conformance::component;
    use wasmtime::component::Component;
    use wasmtime::{Config, Engine, OptLevel};

    use sha2::{Digest, Sha256};

    use super::{CompileCache, deserialize, frame, key, unframe};

    const GREETER: &[u8] = b"\0asm\x0d\0\x01\0 greeter";

    fn async_engine(configure: impl FnOnce(&mut Config)) -> Engine {
        let mut config = Config::new();
        config
            .wasm_component_model_async(true)
            .concurrency_support(true);
        configure(&mut config);
        Engine::new(&config).unwrap()
    }

    #[test]
    fn a_key_stays_the_same_across_processes() {
        assert_eq!(
            key(GREETER, ("aarch64-apple-darwin", "51.0.0")),
            "f13ab6723897809e9d4e3175c0918bc9db5a3202d57e2388b44167b90549b260"
        );
    }

    #[test]
    fn a_changed_engine_configuration_changes_the_key() {
        let optimized = Engine::default();
        let unoptimized = Engine::new(Config::new().cranelift_opt_level(OptLevel::None)).unwrap();

        assert_ne!(
            key(GREETER, optimized.precompile_compatibility_hash()),
            key(GREETER, unoptimized.precompile_compatibility_hash())
        );
    }

    #[test]
    fn a_changed_component_changes_the_key() {
        let compatibility = ("aarch64-apple-darwin", "51.0.0");

        assert_ne!(
            key(GREETER, compatibility),
            key(b"\0asm\x0d\0\x01\0 greeter v2", compatibility)
        );
    }

    #[test]
    fn an_artifact_survives_its_frame() {
        let contents = frame(GREETER);

        assert_eq!(contents.len(), Sha256::output_size() + GREETER.len());
        assert_eq!(unframe(&contents), Some(GREETER));
    }

    #[test]
    fn a_flipped_byte_fails_the_digest() {
        let mut contents = frame(GREETER);
        let last = contents.len() - 1;
        contents[last] ^= 0xff;

        assert_eq!(unframe(&contents), None);
    }

    #[test]
    fn contents_shorter_than_a_digest_are_rejected() {
        let short = vec![0; Sha256::output_size() - 1];

        assert_eq!(unframe(&short), None);
        assert_eq!(unframe(&[]), None);
    }

    #[test]
    fn the_digest_of_an_empty_artifact_frames_it() {
        assert_eq!(unframe(&Sha256::digest([])), Some(&[][..]));
    }

    #[test]
    fn a_cached_summarizer_the_engine_rejects_is_replaced() {
        let directory = std::env::temp_dir().join(format!(
            "wasm-junction-compile-cache-rejected-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        let engine = async_engine(|_| {});
        let smaller_memories = async_engine(|config| {
            config.memory_reservation(1 << 20);
        });
        let cache = CompileCache::new(directory.clone());
        let entry = cache.entry(&engine, component());
        let foreign = Component::new(&smaller_memories, component())
            .unwrap()
            .serialize()
            .unwrap();
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(&entry.path, frame(&foreign)).unwrap();

        let cached = std::fs::read(&entry.path).unwrap();
        assert_eq!(unframe(&cached), Some(foreign.as_slice()));
        let rejection = deserialize(&engine, &foreign).unwrap_err();
        let rejected = entry.load(&engine);
        entry.store(&Component::new(&engine, component()).unwrap());
        let reloaded = entry.load(&engine);
        std::fs::remove_dir_all(&directory).unwrap();

        assert!(rejection.to_string().contains("memory reservation"));
        assert!(rejected.is_none());
        assert!(reloaded.is_some());
    }
}
