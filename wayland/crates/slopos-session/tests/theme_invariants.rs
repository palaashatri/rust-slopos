//! Theme-tree invariants. `themes/` at the repository root is the one copy the
//! X11 and Wayland products read and package. A byte-identical copy under
//! `wayland/themes/` is a second source of the same file that can drift, so
//! it must not exist.
//!
//! Files that exist only in one tree, or that differ between the two trees,
//! are not duplicates and are not checked here. Do not weaken this test to
//! keep an identical copy; delete the copy and point its consumers at
//! `themes/`.

use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

/// Every regular file under `dir`, as paths relative to `dir`, sorted.
fn files_under(dir: &Path) -> Vec<PathBuf> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
            .flatten()
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                walk(base, &path, out);
            } else if path.is_file() {
                out.push(path.strip_prefix(base).expect("under base").to_path_buf());
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out
}

#[test]
fn wayland_theme_tree_has_no_byte_identical_copy_of_root_themes() {
    let root_themes = repo_root().join("themes");
    let wayland_themes = repo_root().join("wayland/themes");
    assert!(root_themes.is_dir(), "missing {}", root_themes.display());

    let mut duplicates = Vec::new();
    for relative in files_under(&wayland_themes) {
        let root_copy = root_themes.join(&relative);
        if !root_copy.is_file() {
            continue;
        }
        let wayland_bytes = fs::read(wayland_themes.join(&relative)).expect("read wayland copy");
        let root_bytes = fs::read(&root_copy).expect("read root copy");
        if wayland_bytes == root_bytes {
            duplicates.push(relative.display().to_string());
        }
    }

    assert!(
        duplicates.is_empty(),
        "identical copies of root themes/ exist under wayland/themes/ (delete them and \
         use themes/ instead): {duplicates:?}"
    );
}
