use std::path::{Path, PathBuf};

#[derive(Debug)]
pub(crate) struct TestDirectory(pub(crate) PathBuf);

impl TestDirectory {
    pub(crate) fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("wasm-junction-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    #[allow(dead_code, reason = "only routing tests seed the directory")]
    pub(crate) fn with_contents(name: &str, contents: &str) -> Self {
        let directory = Self::new(name);
        std::fs::write(directory.0.join("note.txt"), contents).unwrap();
        directory
    }
}

impl AsRef<Path> for TestDirectory {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
