//! Fails when the versions written by hand in README.md and CHANGELOG.md
//! differ from the workspace version in Cargo.toml.

use std::path::Path;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn read_from_root(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("could not read {}: {e}", path.display()))
}

/// Returns the text between `prefix` and `end` on the first line starting with `prefix`.
fn first_version<'a>(text: &'a str, prefix: &str, end: char) -> Option<&'a str> {
    text.lines()
        .find_map(|line| line.strip_prefix(prefix))
        .and_then(|rest| rest.split_once(end))
        .map(|(version, _)| version)
}

#[test]
fn readme_features_heading_matches_workspace_version() {
    let readme = read_from_root("README.md");
    assert_eq!(
        first_version(&readme, "## Features (v", ')'),
        Some(VERSION),
        "README.md must have the heading `## Features (v{VERSION})`"
    );
}

#[test]
fn latest_changelog_entry_matches_workspace_version() {
    let changelog = read_from_root("CHANGELOG.md");
    // An `## [Unreleased]` section may sit above the latest release.
    let releases = changelog.replace("## [Unreleased]", "");
    assert_eq!(
        first_version(&releases, "## [", ']'),
        Some(VERSION),
        "the latest release in CHANGELOG.md must be `## [{VERSION}]`"
    );
}
