//! `themes/` at the repository root is the one theme tree. A second one under
//! `wayland/` had drifted from it and nothing read it.

use std::path::Path;

#[test]
fn there_is_one_theme_tree() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let themes = repo.join("themes");
    assert!(themes.is_dir(), "missing {}", themes.display());
    assert!(
        !repo.join("wayland/themes").exists(),
        "wayland/themes is back; use themes/ instead"
    );
}
