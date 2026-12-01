//! Keeps the README's quick start and middleware example identical to the crate documentation's.

const CRATE_SOURCE: &str = include_str!("../src/lib.rs");
const README: &str = include_str!("../../../README.md");
const GREETER_WIT: &str = include_str!("fixtures/greeter/wit/package.wit");

fn crate_docs() -> String {
    CRATE_SOURCE
        .lines()
        .map_while(|line| line.strip_prefix("//!"))
        .map(|line| line.strip_prefix(' ').unwrap_or(line))
        .fold(String::new(), |mut docs, line| {
            docs.push_str(line);
            docs.push('\n');
            docs
        })
}

fn is_hidden_doctest_line(line: &str) -> bool {
    line == "#" || line.starts_with("# ")
}

/// Returns the visible lines of every fenced block between `heading` and the next heading.
fn fenced_blocks_under(markdown: &str, heading: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut open: Option<String> = None;
    for line in markdown.lines().skip_while(|line| *line != heading).skip(1) {
        match (open.as_mut(), line.starts_with("```")) {
            (None, true) => open = Some(String::new()),
            (Some(_), true) => blocks.extend(open.take()),
            (Some(block), false) if !is_hidden_doctest_line(line) => {
                block.push_str(line);
                block.push('\n');
            }
            (None, false) if line.starts_with('#') => break,
            _ => {}
        }
    }
    blocks
}

#[test]
fn readme_quick_start_matches_crate_docs() {
    let docs = fenced_blocks_under(&crate_docs(), "# Quick start");
    let readme = fenced_blocks_under(README, "## Quick start");

    assert_eq!(
        docs.len(),
        2,
        "expected the WIT package and the host program"
    );
    assert_eq!(readme, docs);
}

#[test]
fn readme_middleware_starts_the_crate_docs_middleware_example() {
    let docs = fenced_blocks_under(&crate_docs(), "# Middleware");
    let readme = fenced_blocks_under(README, "### Add middleware");

    assert_eq!(readme.len(), 1, "expected one middleware example");
    let example = docs
        .first()
        .expect("the crate docs show a middleware example");
    assert!(
        example.starts_with(&readme[0]),
        "the README's middleware is not the start of the crate docs' example"
    );
}

#[test]
fn quick_start_wit_is_the_package_bindgen_reads() {
    let docs = fenced_blocks_under(&crate_docs(), "# Quick start");

    assert_eq!(docs.first().map(String::as_str), Some(GREETER_WIT));
}
