//! The shipped GTK 3 themes must parse, and the menu-bar label rules must not
//! reach the labels of an open dropdown.

use gtk::prelude::CssProviderExt as _;
use std::path::PathBuf;

const THEMES: &[&str] = &[
    "gtk.css",
    "gtk-classic.css",
    "gtk-oled.css",
    "gtk-graphite.css",
];

fn theme_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets/config/gtk-3.0")
}

/// Whether a selector line styles a bare descendant `label` under a menu-bar
/// item whose state can stay on while its dropdown is open (`:hover`,
/// `:active`, `:focus` or `:selected`), such as `menubar > menuitem:hover label,`.
/// A `:disabled` bar item cannot open its menu, so its rule is not flagged.
fn ends_in_descendant_label(selector: &str) -> bool {
    let trimmed = selector.trim_end_matches('{').trim_end_matches(',').trim();
    let mut parts = trimmed.split_whitespace().rev();
    let descendant = parts.next() == Some("label") && parts.next() != Some(">");
    let open_state = ["hover", "active", "focus", "selected"]
        .iter()
        .any(|state| selector.contains(&format!("menuitem:{state}")));
    descendant && open_state
}

#[test]
fn every_shipped_gtk_theme_parses() {
    if gtk::init().is_err() {
        eprintln!("NOT_RUN: no display; the GTK theme parse check was skipped");
        return;
    }
    for name in THEMES {
        let path = theme_dir().join(name);
        let provider = gtk::CssProvider::new();
        provider
            .load_from_path(path.to_str().expect("a UTF-8 path"))
            .unwrap_or_else(|error| panic!("{name} does not parse: {error}"));
    }
}

/// A menu-bar rule that ends in a bare `label` (a descendant selector) also
/// matches the labels of the open dropdown, because the title item stays
/// `:active` while its menu is open. Each such rule must use `> label`.
#[test]
fn menu_bar_label_rules_use_the_child_combinator() {
    for name in ["gtk.css", "gtk-classic.css"] {
        let text = std::fs::read_to_string(theme_dir().join(name)).expect("a readable theme");
        for (number, line) in text.lines().enumerate() {
            let selector = line.trim();
            let starts_a_menu_bar_rule =
                selector.starts_with("menubar") || selector.starts_with(".slopos-menu-bar");
            if starts_a_menu_bar_rule && ends_in_descendant_label(selector) {
                panic!(
                    "{name}:{} uses a descendant label selector, which colours the dropdown: {selector}",
                    number + 1
                );
            }
        }
    }
}
