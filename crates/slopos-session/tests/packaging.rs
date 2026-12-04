//! The session starts components by name; every one of them must be in the
//! list the installers and packages read, or an installed desktop would be
//! missing its menu bar, desktop or authentication agent.

use std::fs;
use std::path::PathBuf;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn names(file: &str) -> Vec<String> {
    fs::read_to_string(root().join(file))
        .unwrap_or_else(|error| panic!("{file}: {error}"))
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

/// The string literals passed to `spawn_component("...")` in the session.
fn spawned_components() -> Vec<String> {
    let source = fs::read_to_string(root().join("crates/slopos-session/src/main.rs")).unwrap();
    let mut found = Vec::new();
    for part in source.split("spawn_component(\"").skip(1) {
        if let Some(name) = part.split('"').next() {
            found.push(name.to_owned());
        }
    }
    found
}

#[test]
fn every_component_the_session_starts_is_packaged() {
    let packaged = names("packaging/binaries.txt");
    let spawned = spawned_components();
    assert!(
        spawned.len() >= 4,
        "the session starts the top bar, desktop, Dock and polkit agent; found {spawned:?}"
    );
    for name in &spawned {
        assert!(
            packaged.contains(name),
            "{name} is started by slopos-session but is not in packaging/binaries.txt"
        );
    }
}

#[test]
fn the_list_has_no_duplicates_and_includes_the_session_itself() {
    let packaged = names("packaging/binaries.txt");
    let mut sorted = packaged.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), packaged.len(), "duplicate entries");
    assert!(packaged.iter().any(|name| name == "slopos-session"));
    assert!(packaged.iter().any(|name| name == "slopos-terminal"));
    let legacy = names("packaging/binaries-legacy.txt");
    assert!(
        legacy.iter().all(|name| !packaged.contains(name)),
        "a program is in both lists"
    );
}

#[test]
fn every_installer_reads_the_shared_list_instead_of_its_own() {
    for file in [
        "install.sh",
        "packaging/debian/rules",
        "packaging/arch/PKGBUILD",
        "packaging/iso/build-live-iso.sh",
    ] {
        let text = fs::read_to_string(root().join(file)).unwrap();
        assert!(
            text.contains("packaging/binaries.txt"),
            "{file} does not read packaging/binaries.txt"
        );
        assert!(
            !text.contains("BINARIES=(slopos-") && !text.contains("for binary in slopos-"),
            "{file} still carries its own binary list"
        );
    }
}
