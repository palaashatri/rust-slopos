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
        spawned.len() >= 3,
        "the session starts the shell, polkit agent and session agents; found {spawned:?}"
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
    // The GTK 3 settings and catalogue programs are replaced by Control Panels
    // and Software, and the separate menu bar, Dock and desktop by
    // slopos-shell; no installer ships them.
    for retired in [
        "slopos-topbar",
        "slopos-dock",
        "slopos-desktop",
        "slopos-settings",
        "slopos-catalogue",
    ] {
        assert!(
            !packaged.iter().any(|name| name == retired),
            "{retired} is retired and must not be packaged"
        );
    }
}

#[test]
fn every_installer_reads_the_shared_list_instead_of_its_own() {
    for file in [
        "install.sh",
        "packaging/debian/rules",
        "packaging/arch/PKGBUILD",
        "packaging/iso/build-live-iso.sh",
        "packaging/iso/build-iso.sh",
        "packaging/iso/build-debian-iso.sh",
        "packaging/iso/build-ubuntu-iso.sh",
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

#[test]
fn every_desktop_entry_that_names_a_workspace_binary_is_packaged() {
    let packaged = names("packaging/binaries.txt");
    let mut checked = 0;
    for entry in fs::read_dir(root().join("packaging")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap();
        let Some(exec) = text.lines().find_map(|l| l.strip_prefix("Exec=")) else {
            continue;
        };
        let command = exec.split_whitespace().next().unwrap_or("");
        // Launcher scripts (start-slopos-*) are not workspace binaries.
        if !command.starts_with("slopos-") {
            continue;
        }
        checked += 1;
        assert!(
            packaged.iter().any(|n| n == command),
            "{} runs {command}, which no installer ships",
            path.display()
        );
    }
    assert!(checked > 10, "only {checked} desktop entries were checked");
}
