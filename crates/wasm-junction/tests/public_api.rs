//! The facade's public API, re-exports included, names no engine or browser runtime type.

#![cfg(not(target_family = "wasm"))]

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

const FORBIDDEN_CRATE_PREFIXES: [&str; 5] = [
    "wasmtime",
    "wasm_bindgen",
    "js_sys",
    "web_sys",
    "js_component_bindgen",
];

/// The rustdoc JSON `format_version` this walk understands.
const RUSTDOC_JSON_FORMAT: u64 = 60;

const CHILD_LISTS: [&str; 5] = ["items", "impls", "fields", "variants", "implementations"];

/// Rustdoc's JSON output for the crates whose items the facade re-exports, on one target.
struct PublicApi {
    docs: HashMap<String, Value>,
}

impl PublicApi {
    fn build(target: &str, packages: &[&str]) -> Self {
        let target_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("public-api");
        let docs = packages
            .iter()
            .map(|package| {
                let doc = rustdoc_json(package, target, &target_dir);
                (package.replace('-', "_"), doc)
            })
            .collect();
        Self { docs }
    }

    /// Walks the facade's public items, following every re-export into the crate that defines
    /// it.
    fn walk(&self) -> Walk<'_> {
        let mut walk = Walk {
            api: self,
            visited: HashSet::new(),
            reached: BTreeSet::new(),
            violations: BTreeSet::new(),
        };
        let facade = &self.docs["wasm_junction"];
        walk.visit(
            "wasm_junction",
            &facade["root"],
            &Place::At("wasm_junction".to_owned()),
        );
        walk
    }
}

/// Where an item sits in the facade, which names it in violations.
enum Place<'a> {
    Inside(&'a str),
    At(String),
}

struct Walk<'a> {
    api: &'a PublicApi,
    visited: HashSet<(String, String)>,
    /// The facade path of every item the walk checked.
    reached: BTreeSet<String>,
    /// Every public item that names a type from a forbidden crate, and every re-export from a
    /// crate this listing didn't document.
    violations: BTreeSet<String>,
}

impl Walk<'_> {
    fn visit(&mut self, krate: &str, id: &Value, place: &Place<'_>) {
        let id = id_key(id);
        if !self.visited.insert((krate.to_owned(), id.clone())) {
            return;
        }
        let doc = &self.api.docs[krate];
        let Some(item) = doc["index"].get(&id) else {
            return;
        };
        if is_generated_impl(item) {
            return;
        }
        let label = match place {
            Place::Inside(parent) => facade_path(item, parent),
            Place::At(label) => label.clone(),
        };
        self.reached.insert(label.clone());
        let mut referenced = Vec::new();
        collect_ids(&item["inner"], &mut referenced);
        for reference in &referenced {
            if let Some((owner, path)) = external_path(doc, reference)
                && is_forbidden(owner)
            {
                self.violations.insert(format!("{label} names {path}"));
            }
        }
        for child in children(&item["inner"]) {
            self.visit(krate, child, &Place::Inside(&label));
        }
        if let Some(source) = item["inner"]["use"]["id"].as_u64() {
            self.follow_reexport(krate, label, source);
        }
    }

    fn follow_reexport(&mut self, krate: &str, label: String, source: u64) {
        let doc = &self.api.docs[krate];
        if doc["index"].get(source.to_string()).is_some() {
            self.visit(krate, &Value::from(source), &Place::At(label));
            return;
        }
        let entry = &doc["paths"][source.to_string()];
        if entry.is_null() {
            self.violations.insert(format!(
                "{label} re-exports an item rustdoc doesn't resolve"
            ));
            return;
        }
        let owner = crate_name(doc, &entry["crate_id"]).to_owned();
        if is_forbidden(&owner) || entry["kind"] == "macro" {
            return;
        }
        let Some(owner_doc) = self.api.docs.get(&owner) else {
            self.violations
                .insert(format!("{label} re-exports from unchecked crate {owner}"));
            return;
        };
        match local_id_of(owner_doc, entry) {
            Some(id) => self.visit(&owner, &Value::String(id), &Place::At(label)),
            None => {
                self.violations
                    .insert(format!("{label} re-exports an item {owner} doesn't list"));
            }
        }
    }
}

fn rustdoc_json(package: &str, target: &str, target_dir: &Path) -> Value {
    let output = Command::new(env!("CARGO"))
        .args([
            "rustdoc",
            "--locked",
            "--all-features",
            "--package",
            package,
        ])
        .args(["--target", target, "--target-dir"])
        .arg(target_dir)
        .args(["--", "-Z", "unstable-options", "--output-format", "json"])
        .env("RUSTC_BOOTSTRAP", "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("target may not be installed"),
        "the {target} target isn't installed in this toolchain; this test needs it"
    );
    assert!(
        output.status.success(),
        "rustdoc failed for {package} on {target}: {stderr}"
    );
    let file = target_dir
        .join(target)
        .join("doc")
        .join(format!("{}.json", package.replace('-', "_")));
    let doc: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    assert_eq!(
        doc["format_version"], RUSTDOC_JSON_FORMAT,
        "rustdoc JSON format changed; update this test"
    );
    doc
}

fn id_key(id: &Value) -> String {
    id.as_u64()
        .map_or_else(|| id.as_str().unwrap().to_owned(), |id| id.to_string())
}

fn is_forbidden(krate: &str) -> bool {
    FORBIDDEN_CRATE_PREFIXES
        .iter()
        .any(|prefix| krate.starts_with(prefix))
}

fn is_generated_impl(item: &Value) -> bool {
    let inner = &item["inner"]["impl"];
    inner["is_synthetic"] == true || (inner.is_object() && !inner["blanket_impl"].is_null())
}

fn crate_name<'a>(doc: &'a Value, crate_id: &Value) -> &'a str {
    if crate_id == 0 {
        let root = id_key(&doc["root"]);
        doc["index"][root]["name"].as_str().unwrap()
    } else {
        doc["external_crates"][id_key(crate_id)]["name"]
            .as_str()
            .unwrap()
    }
}

fn external_path<'a>(doc: &'a Value, id: &Value) -> Option<(&'a str, String)> {
    let entry = doc["paths"].get(id_key(id))?;
    let path = entry["path"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("::");
    Some((crate_name(doc, &entry["crate_id"]), path))
}

/// Names a child of `parent` by the path a user of the facade writes.
fn facade_path(item: &Value, parent: &str) -> String {
    let reexport = &item["inner"]["use"];
    let name = if reexport["is_glob"] == true {
        None
    } else {
        reexport["name"].as_str().or_else(|| item["name"].as_str())
    };
    name.map_or_else(|| parent.to_owned(), |name| format!("{parent}::{name}"))
}

/// Finds the item `external` names in the crate that defines it. Paths are unique only within a
/// namespace, so the kind must match too.
fn local_id_of(doc: &Value, external: &Value) -> Option<String> {
    doc["paths"]
        .as_object()?
        .iter()
        .find(|(_, entry)| {
            entry["crate_id"] == 0
                && entry["path"] == external["path"]
                && entry["kind"] == external["kind"]
        })
        .map(|(id, _)| id.clone())
}

/// Collects every item id the JSON refers to by an `id` field, such as the types in a signature.
fn collect_ids<'a>(value: &'a Value, ids: &mut Vec<&'a Value>) {
    match value {
        Value::Object(fields) => {
            for (key, field) in fields {
                if key == "id" && field.is_u64() {
                    ids.push(field);
                } else {
                    collect_ids(field, ids);
                }
            }
        }
        Value::Array(values) => values.iter().for_each(|value| collect_ids(value, ids)),
        _ => {}
    }
}

fn children(inner: &Value) -> Vec<&Value> {
    inner
        .as_object()
        .into_iter()
        .flat_map(|kinds| kinds.values())
        .flat_map(|kind| {
            CHILD_LISTS.iter().filter_map(|list| kind.get(*list)).chain(
                kind.get("kind")
                    .and_then(|kind| kind.get("plain"))
                    .map(|plain| &plain["fields"]),
            )
        })
        .filter_map(Value::as_array)
        .flatten()
        .collect()
}

#[test]
fn native_public_api_names_no_engine_type() {
    let api = PublicApi::build(
        env!("WASM_JUNCTION_TARGET"),
        &[
            "wasm-junction",
            "wasm-junction-core",
            "wasm-junction-wasmtime",
        ],
    );

    let walk = api.walk();

    assert_reached(
        &walk,
        &[
            "wasm_junction::App",
            "wasm_junction::wasmtime::WasmtimeEngine",
        ],
    );
    assert_eq!(walk.violations, BTreeSet::new());
}

#[test]
fn browser_public_api_names_no_engine_or_javascript_type() {
    let api = PublicApi::build(
        "wasm32-unknown-unknown",
        &["wasm-junction", "wasm-junction-core", "wasm-junction-jco"],
    );

    let walk = api.walk();

    assert_reached(
        &walk,
        &["wasm_junction::App", "wasm_junction::jco::JcoEngine"],
    );
    assert_eq!(walk.violations, BTreeSet::new());
}

fn assert_reached(walk: &Walk<'_>, items: &[&str]) {
    for item in items {
        assert!(
            walk.reached.contains(*item),
            "the walk never reached {item}; rustdoc JSON may have changed shape"
        );
    }
}

/// A facade whose root lists `items`, with `wasmtime::Engine` as external item 90.
fn facade_json(items: &[u64], index: Value) -> PublicApi {
    let mut index = index;
    index["0"] = json!({ "name": "wasm_junction", "inner": { "module": { "items": items } } });
    let doc = json!({
        "root": 0,
        "format_version": RUSTDOC_JSON_FORMAT,
        "index": index,
        "paths": {
            "90": { "crate_id": 1, "path": ["wasmtime", "Engine"], "kind": "struct" },
        },
        "external_crates": { "1": { "name": "wasmtime" } },
    });
    PublicApi {
        docs: HashMap::from([("wasm_junction".to_owned(), doc)]),
    }
}

fn returns_engine(name: &str) -> Value {
    json!({
        "name": name,
        "inner": { "function": { "sig": {
            "inputs": [],
            "output": { "resolved_path": { "path": "Engine", "id": 90, "args": null } },
        } } },
    })
}

#[test]
fn walk_reports_a_public_function_returning_an_engine_type() {
    let api = facade_json(&[1], json!({ "1": returns_engine("engine") }));

    assert_eq!(
        api.walk().violations,
        BTreeSet::from(["wasm_junction::engine names wasmtime::Engine".to_owned()])
    );
}

#[test]
fn walk_reports_a_reexported_engine_type() {
    let api = facade_json(
        &[1],
        json!({ "1": { "name": null, "inner": { "use": {
            "source": "wasmtime::Engine", "name": "Engine", "id": 90, "is_glob": false,
        } } } }),
    );

    assert_eq!(
        api.walk().violations,
        BTreeSet::from(["wasm_junction::Engine names wasmtime::Engine".to_owned()])
    );
}

#[test]
fn walk_reports_an_engine_type_reexported_from_a_private_module() {
    let api = facade_json(
        &[1],
        json!({
            "1": { "name": null, "inner": { "use": {
                "source": "hidden::engine", "name": "engine", "id": 2, "is_glob": false,
            } } },
            "2": returns_engine("engine"),
        }),
    );

    assert_eq!(
        api.walk().violations,
        BTreeSet::from(["wasm_junction::engine names wasmtime::Engine".to_owned()])
    );
}

#[test]
fn walk_reports_a_reexport_rustdoc_doesnt_resolve() {
    let api = facade_json(
        &[1],
        json!({ "1": { "name": null, "inner": { "use": {
            "source": "elsewhere::Thing", "name": "Thing", "id": 7, "is_glob": false,
        } } } }),
    );

    assert_eq!(
        api.walk().violations,
        BTreeSet::from([
            "wasm_junction::Thing re-exports an item rustdoc doesn't resolve".to_owned()
        ])
    );
}
