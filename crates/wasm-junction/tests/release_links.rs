//! Links pinned to a release in the published crates' docs and READMEs name the version being
//! published.

#![cfg(not(target_family = "wasm"))]

use std::fs;
use std::path::{Path, PathBuf};

const PUBLISHED_CRATES: [&str; 5] = [
    "wasm-junction",
    "wasm-junction-core",
    "wasm-junction-macros",
    "wasm-junction-wasmtime",
    "wasm-junction-jco",
];

/// The files of a published crate that its docs.rs page or crates.io page renders.
fn rendered_files(krate: &Path) -> Vec<PathBuf> {
    let mut files = vec![krate.join("README.md")];
    let mut directories = vec![krate.join("src")];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                directories.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                files.push(path);
            }
        }
    }
    files
}

fn version_at(text: &str) -> &str {
    let end = text
        .find(|character: char| !(character.is_ascii_digit() || character == '.'))
        .unwrap_or(text.len());
    &text[..end]
}

/// The versions named by `tree/vX.Y.Z` and `blob/vX.Y.Z` links and versioned
/// `docs.rs/<crate>/X.Y.Z/` links.
fn pinned_versions(text: &str) -> Vec<&str> {
    let tags = ["/tree/v", "/blob/v"].into_iter().flat_map(|pattern| {
        text.match_indices(pattern)
            .map(|(start, pattern)| version_at(&text[start + pattern.len()..]))
    });
    let docs = text
        .match_indices("https://docs.rs/")
        .filter_map(|(start, pattern)| {
            let rest = &text[start + pattern.len()..];
            let name_end = rest.find(|character: char| {
                !(character.is_ascii_alphanumeric() || character == '-' || character == '_')
            })?;
            rest[name_end..].strip_prefix('/').map(version_at)
        })
        .filter(|version| !version.is_empty());
    tags.chain(docs).collect()
}

#[test]
fn pinned_release_links_name_the_published_version() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut pinned = 0;
    let mut stale = Vec::new();
    for krate in PUBLISHED_CRATES {
        for file in rendered_files(&crates.join(krate)) {
            let text = fs::read_to_string(&file).unwrap();
            for version in pinned_versions(&text) {
                pinned += 1;
                if version != env!("CARGO_PKG_VERSION") {
                    stale.push(format!("{} links to {version}", file.display()));
                }
            }
        }
    }

    assert!(pinned > 0, "found no pinned release links");
    assert_eq!(stale, Vec::<String>::new());
}

#[test]
fn reads_versions_from_tag_and_docs_links_only() {
    let text = "[a]: https://github.com/o/r/tree/v0.2.0/examples/greeter\n\
        [b]: https://docs.rs/wasm-junction/0.2.1/wasm_junction/\n\
        [c]: https://docs.rs/wasm-junction/latest/wasm_junction/\n\
        [d]: https://docs.rs/wasm-junction-core\n\
        [e]: https://github.com/o/r/tree/main/examples\n\
        [f]: https://github.com/o/r/blob/v0.2.2/README.md\n\
        [g]: https://github.com/o/r/blob/main/README.md";

    assert_eq!(pinned_versions(text), ["0.2.0", "0.2.2", "0.2.1"]);
}
