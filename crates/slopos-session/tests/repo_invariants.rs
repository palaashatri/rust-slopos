//! Repository-level invariants that used to live in the retired GTK shell
//! crate's tests. They read source and packaging files, so they keep the
//! shipping tree honest without a display: no obsolete scope, native apps as
//! the only defaults, real providers instead of invented state.
//!
//! Each test names the thing it protects. Do not weaken one to get a build
//! green; if a file moved, point the test at its new home.

use std::fs;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(relative: &str) -> String {
    let path = root().join(relative);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Every `.rs` file under `relative`, concatenated.
fn rust_sources(relative: &str) -> String {
    fn walk(dir: &Path, out: &mut String) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
            .flatten()
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push_str(&fs::read_to_string(&path).unwrap_or_default());
                out.push('\n');
            }
        }
    }
    let mut out = String::new();
    walk(&root().join(relative), &mut out);
    out
}

// ----- workspace and scope --------------------------------------------------

#[test]
fn workspace_has_no_gtk_crates_and_no_obsolete_scope() {
    let cargo = read("Cargo.toml").to_ascii_lowercase();
    assert!(cargo.contains("crates/slopos-session"));
    // The GTK 3 programs were retired; nothing may bring them back.
    for retired in ["crates/slopos-settings", "crates/slopos-catalogue"] {
        assert!(
            !cargo.contains(retired),
            "retired crate returned: {retired}"
        );
        assert!(
            !root().join(retired).exists(),
            "retired crate directory returned: {retired}"
        );
    }
    for obsolete in [
        "slopos-compositor",
        "slopos-vision",
        "smithay",
        "wlroots",
        "xwayland",
    ] {
        assert!(
            !cargo.contains(obsolete),
            "obsolete scope returned: {obsolete}"
        );
    }
    // No first-party crate, app or tool links GTK.
    for dir in ["crates", "apps", "tools"] {
        for entry in fs::read_dir(root().join(dir)).unwrap().flatten() {
            let manifest = entry.path().join("Cargo.toml");
            let Ok(text) = fs::read_to_string(&manifest) else {
                continue;
            };
            let linked = text.lines().any(|line| {
                let line = line.trim();
                // `gtk = ...` or a table header such as `[dependencies.gtk]`.
                let key = if let Some(header) = line.strip_prefix('[') {
                    header
                        .trim_end_matches(']')
                        .rsplit('.')
                        .next()
                        .unwrap_or("")
                } else {
                    line.split(['=', ' ', '.', '\t']).next().unwrap_or("")
                };
                let key = key.trim_matches('"');
                [
                    "gtk",
                    "gtk4",
                    "gtk-sys",
                    "gdk",
                    "gdk4",
                    "gdk-pixbuf",
                    "pango",
                    "pango-sys",
                    "atk",
                    "libadwaita",
                ]
                .contains(&key)
                    || key.starts_with("gtk-")
                    || key.starts_with("gdk-")
                    || key.starts_with("pango-")
            });
            assert!(!linked, "{} depends on GTK", manifest.display());
        }
    }
}

#[test]
fn shipping_sources_do_not_reintroduce_wayland_or_vision() {
    for source in [
        read("install.sh"),
        read("packaging/arch/PKGBUILD"),
        read("packaging/debian/rules"),
        read("packaging/vm/arch-install.sh"),
    ] {
        let lower = source.to_ascii_lowercase();
        for obsolete in [
            "smithay",
            "wlroots",
            "xwayland",
            "slopos-compositor",
            "slopos-vision",
        ] {
            assert!(
                !lower.contains(obsolete),
                "shipping source contains {obsolete}"
            );
        }
    }
}

// ----- the shell's desktop ----------------------------------------------------

#[test]
fn the_desktop_is_a_surface_of_the_shell_and_can_still_be_left_out() {
    let session = read("crates/slopos-session/src/main.rs");
    assert!(
        !session.contains("spawn_component(\"slopos-desktop\")"),
        "the session must not start a second desktop"
    );
    let shell = read("crates/slopos-shell/src/main.rs");
    assert!(shell.contains("var_os(\"SLOPOS_NO_DESKTOP\")"));
    assert!(shell.contains("desktop::run"));
    // Window rules and scripts match the class the program had.
    let desktop = read("crates/slopos-shell/src/desktop/mod.rs");
    assert!(desktop.contains("const APP_ID: &str = \"slopos-desktop\";"));
}

// ----- the native top bar ---------------------------------------------------

#[test]
fn search_hotkey_targets_the_running_shell() {
    for openbox in [
        read("assets/config/openbox/rc.xml"),
        read("assets/config/openbox/rc-graphite.xml"),
    ] {
        assert!(openbox.contains("pkill -USR1 -x slopos-shell"));
        assert!(!openbox.contains("-x slopos-topbar"));
    }
    let signals = read("crates/slopos-shell/src/signals.rs");
    assert!(signals.contains("libc::SIGUSR1 => WANT_LAUNCHER"));
    let shell = read("crates/slopos-shell/src/main.rs");
    assert!(shell.contains("Refusing to start a second SLOPOS shell"));
}

#[test]
fn bar_battery_status_uses_the_shared_power_provider_without_sysfs_fallbacks() {
    let status = read("crates/slopos-shell/src/bar/status.rs");
    assert!(status.contains("PowerClient::connect()"));
    assert!(status.contains("PowerEvent"));
    let provider = read("crates/slopos-services/src/power.rs");
    assert!(provider.contains("org.freedesktop.UPower"));
    assert!(provider.contains("CanSuspend"));
    assert!(!status.contains("/sys/class/power_supply"));
}

#[test]
fn bar_blocks_on_x11_events_instead_of_polling() {
    let windows = read("crates/slopos-shell/src/windows.rs");
    let workspaces = read("crates/slopos-shell/src/bar/workspaces.rs");
    for source in [&windows, &workspaces] {
        assert!(source.contains("wait_for_event"));
        let shipped = source.split("#[cfg(test)]").next().unwrap();
        assert!(!shipped.contains("sleep("));
        assert!(!source.contains("query_pointer"));
    }
    // The window watcher blocks first and only then takes what else has already
    // arrived, so a burst of changes is read once.
    let wait = windows.find("wait_for_event").unwrap();
    let drain = windows.find("poll_for_event").unwrap();
    assert!(wait < drain);
    assert_eq!(windows.matches("poll_for_event").count(), 1);
    let bar = read("crates/slopos-shell/src/bar/mod.rs");
    assert!(!bar.contains("pactl"));
    assert!(!bar.contains("wpctl"));
}

#[test]
fn bar_announces_the_global_menu_name_toolkit_apps_watch() {
    let bar = read("crates/slopos-shell/src/bar/mod.rs");
    let toolkit = read("crates/slopos-ui/src/platform/global_menu.rs");
    let name = "\"org.slopos.GlobalMenu\"";
    assert!(bar.contains(&format!("GLOBAL_MENU_NAME: &str = {name}")));
    assert!(toolkit.contains(&format!("SHELL_NAME: &str = {name}")));
    // Toolkit apps advertise the same window properties the bar reads.
    let host = read("crates/slopos-ui/src/platform/x11.rs");
    let windows = read("crates/slopos-shell/src/windows.rs");
    for property in [
        "_GTK_UNIQUE_BUS_NAME",
        "_GTK_MENUBAR_OBJECT_PATH",
        "_GTK_APPLICATION_OBJECT_PATH",
    ] {
        assert!(host.contains(property), "toolkit host lacks {property}");
        assert!(windows.contains(property), "top bar lacks {property}");
    }
}

#[test]
fn settings_entry_points_open_native_control_panels_never_gtk() {
    let bar = read("crates/slopos-shell/src/bar/mod.rs");
    let pins = read("crates/slopos-shell/src/dock/pins.rs");
    let desktop_menu = read("assets/config/openbox/menu.xml");
    for (name, source) in [
        ("top bar", &bar),
        ("dock pins", &pins),
        ("desktop menu", &desktop_menu),
    ] {
        for gtk in ["slopos-settings", "slopos-wallpaper", "pcmanfm"] {
            assert!(!source.contains(gtk), "{name} still launches {gtk}");
        }
    }
    assert!(bar.contains("const CONTROL_PANELS: &str = \"slopos-control-panels\";"));
    assert!(desktop_menu.contains("slopos-control-panels --desktop"));
    // The session paints the desktop itself; nothing shells out to feh.
    let environment = read("crates/slopos-session/src/environment.rs");
    assert!(environment.contains("set_root_background"));
    assert!(!environment.contains("\"feh\""));
}

// ----- no invented state in the native panels -------------------------------

#[test]
fn control_panels_do_not_invent_devices_connections_or_inert_controls() {
    let panels = rust_sources("apps/control-panels/src");
    for fabricated in [
        // Network.
        "SLOPOS-Fast-5G",
        "Home-Network-Guest",
        "CoffeeShop_Free_WiFi",
        "192.168.1.100",
        "1000 Mbps Full Duplex",
        // Sound, and the old command-line bypasses.
        "Built-in Analog Stereo Speakers",
        "Headphones / Line Out",
        "Digital Output (HDMI / DisplayPort)",
        "set-sink-volume",
        "set-sink-mute",
        "amixer",
    ] {
        assert!(
            !panels.contains(fabricated),
            "Control Panels fabricate or bypass state: {fabricated}"
        );
    }
}

#[test]
fn software_never_ships_a_stub_installer() {
    let software = rust_sources("apps/software/src");
    assert!(!software.contains("create_stub_appimage"));
}

// ----- appearances, themes and packaging ------------------------------------

#[test]
fn gtk_is_configured_for_a_shell_owned_global_menubar() {
    let settings = read("assets/config/gtk-3.0/settings.ini");
    assert!(settings.contains("gtk-icon-theme-name = SLOPOS-Platinum"));
    assert!(settings.contains("gtk-shell-shows-menubar = 1"));
    assert!(settings.contains("gtk-shell-shows-app-menu = 0"));
}

#[test]
fn slopos_freedesktop_icon_theme_covers_core_file_manager_vocabulary() {
    let theme = root().join("themes/platinum/icon-theme");
    assert!(theme.join("index.theme").is_file());
    for relative in [
        "scalable/places/folder.svg",
        "scalable/places/user-home.svg",
        "scalable/places/user-desktop.svg",
        "scalable/places/computer.svg",
        "scalable/mimetypes/text-x-generic.svg",
        "scalable/devices/drive-harddisk.svg",
        "scalable/status/user-trash.svg",
        "scalable/actions/go-previous.svg",
        "scalable/actions/go-next.svg",
        "scalable/actions/go-up.svg",
        "scalable/actions/go-home.svg",
        "scalable/actions/view-refresh.svg",
        "scalable/actions/edit-find.svg",
    ] {
        assert!(
            theme.join(relative).is_file(),
            "missing SLOPOS icon {relative}"
        );
    }
    let index = read("themes/platinum/icon-theme/index.theme");
    assert!(index.contains("Name=SLOPOS Platinum"));
    assert!(index.contains("Context=Places"));
    assert!(index.contains("Context=MimeTypes"));
    assert!(index.contains("Context=Actions"));
}

/// An icon that stands for a state is useless when two states share a picture:
/// Wi-Fi, wired and offline were once the same drawing, and so were an empty
/// and a full Trash.
#[test]
fn icons_for_different_states_are_different_pictures() {
    let icon = |name: &str| read(&format!("themes/platinum/icon-theme/scalable/{name}.svg"));
    for group in [
        &[
            "status/network-wireless-symbolic",
            "status/network-wired-symbolic",
            "status/network-offline-symbolic",
        ][..],
        &[
            "status/audio-volume-muted-symbolic",
            "status/audio-volume-low-symbolic",
            "status/audio-volume-medium-symbolic",
            "status/audio-volume-high-symbolic",
        ],
        &[
            "status/battery-empty-symbolic",
            "status/battery-low-symbolic",
            "status/battery-good-symbolic",
            "status/battery-full-symbolic",
            "status/battery-charging-symbolic",
            "status/battery-missing-symbolic",
        ],
        &[
            "status/bluetooth-symbolic",
            "status/bluetooth-active-symbolic",
            "status/bluetooth-disabled-symbolic",
        ],
        &["status/user-trash", "status/user-trash-full"],
        &[
            "places/folder",
            "places/folder-documents",
            "places/folder-download",
            "places/folder-music",
            "places/folder-pictures",
            "places/folder-videos",
        ],
    ] {
        let mut seen = std::collections::BTreeSet::new();
        for name in group {
            assert!(
                seen.insert(icon(name)),
                "{name} repeats another state's icon"
            );
        }
    }
}

/// Issue #163: every toolkit theme dataset has a row in the provenance record,
/// each row has a known status, and no row names a missing dataset.
#[test]
fn every_theme_dataset_has_a_provenance_entry() {
    let record = read("docs/theme-provenance.md");
    // Only the Colour sets table is a record of datasets. Every data row in it
    // must parse: a malformed row is an error, never silently skipped.
    let section = record
        .split("## Colour sets")
        .nth(1)
        .and_then(|rest| rest.split("\n**Not used.").next())
        .expect("the record has a Colour sets section");
    let mut rows = std::collections::BTreeMap::new();
    for line in section
        .lines()
        .filter(|line| line.trim_start().starts_with('|'))
    {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        // `| `file.theme` | Theme | Source | Status | Notes |` splits into
        // seven pieces: an empty one at each end.
        let first = cells.get(1).copied().unwrap_or("");
        if first == "Dataset" || first.starts_with("---") {
            continue; // the header and the separator
        }
        assert!(
            cells.len() == 7 && first.starts_with('`') && first.ends_with(".theme`"),
            "malformed provenance row (want `| `file.theme` | Theme | Source | Status | Notes |`): {line}"
        );
        let file = first.trim_matches('`').to_string();
        assert!(
            rows.insert(file.clone(), cells[4].to_string()).is_none(),
            "{file} has two provenance rows"
        );
    }
    let themes_dir = root().join("crates/slopos-ui/themes");
    let mut datasets: Vec<String> = fs::read_dir(&themes_dir)
        .expect("the theme directory exists")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".theme"))
        .collect();
    datasets.sort();
    let recorded: Vec<String> = rows.keys().cloned().collect();
    assert_eq!(
        datasets, recorded,
        "datasets and provenance rows differ (add or remove a row in docs/theme-provenance.md)"
    );
    for (file, status) in &rows {
        assert!(
            ["AUTHORED", "MIT-VALUES", "REFERENCE-VALUES", "UNVERIFIED"].contains(&status.as_str()),
            "{file} has the unknown status {status:?}"
        );
    }
}

/// `scripts/slopos-appearance` is shell and cannot share the Rust table, so
/// this keeps its accepted ids and its base mapping equal to
/// `slopos_core::appearance::APPEARANCES`.
#[test]
fn the_switcher_script_matches_the_appearance_table() {
    let script = read("scripts/slopos-appearance");
    // The accepted ids: the first `case "$mode" in` arm ending in `status) ;;`.
    let accepted: Vec<&str> = script
        .lines()
        .map(str::trim)
        .find(|line| line.ends_with("|custom|status) ;;"))
        .expect("the script lists the ids it accepts")
        .trim_end_matches(") ;;")
        .split('|')
        .collect();
    let mut expected: Vec<&str> = slopos_core::appearance::APPEARANCES
        .iter()
        .map(|choice| choice.id)
        .collect();
    expected.extend(["custom", "status"]);
    let (mut accepted_sorted, mut expected_sorted) = (accepted.clone(), expected.clone());
    accepted_sorted.sort_unstable();
    expected_sorted.sort_unstable();
    assert_eq!(accepted_sorted, expected_sorted, "ids differ");

    // The base each id uses: `ids) base=NAME ;;` arms; an id with no arm is
    // its own base.
    let mut bases = std::collections::BTreeMap::new();
    for line in script.lines().map(str::trim) {
        if let Some((ids, rest)) = line.split_once(") base=") {
            let base = rest.trim_end_matches(" ;;").trim_matches('"');
            for id in ids.split('|') {
                bases.insert(id, base);
            }
        }
    }
    for choice in slopos_core::appearance::APPEARANCES {
        let in_script = bases.get(choice.id).copied().unwrap_or(choice.id);
        assert_eq!(in_script, choice.base, "base of {}", choice.id);
    }
}

#[test]
fn appearances_are_complete_runtime_themes() {
    // The GTK themes are for third-party GTK programs a person may run; the
    // native toolkit reads the session's appearance instead.
    let css = [
        read("assets/config/gtk-3.0/gtk.css"),
        read("assets/config/gtk-3.0/gtk-classic.css"),
        read("assets/config/gtk-3.0/gtk-graphite.css"),
        read("assets/config/gtk-3.0/gtk-oled.css"),
    ];
    let window_themes = [
        read("themes/slopos-openbox/openbox-3/themerc"),
        read("themes/slopos-openbox-classic/openbox-3/themerc"),
        read("themes/slopos-openbox-graphite/openbox-3/themerc"),
        read("themes/slopos-openbox-oled/openbox-3/themerc"),
    ];
    let classic_rc = read("assets/config/openbox/rc-classic.xml");
    let dark_rc = read("assets/config/openbox/rc-graphite.xml");
    let oled_rc = read("assets/config/openbox/rc-oled.xml");
    let switcher = read("scripts/slopos-appearance");

    for css in &css {
        for selector in [
            ".slopos-topbar",
            "menubar > menuitem",
            "menu menuitem",
            "button",
            "entry",
            "scrollbar",
        ] {
            assert!(
                css.contains(selector),
                "appearance misses selector {selector}"
            );
        }
    }
    for theme in &window_themes {
        assert!(theme.contains("window.active.title.bg"));
    }
    assert!(classic_rc.contains("slopos-openbox-classic"));
    assert!(dark_rc.contains("slopos-openbox-graphite"));
    assert!(oled_rc.contains("slopos-openbox-oled"));
    // The four original ids still lead the usage line; the full id list is
    // checked against the appearance table in the test above.
    assert!(switcher.contains("{classic|platinum|graphite|oled|"));
    assert!(switcher.contains("|custom|status}"));
    assert!(switcher.contains("gtk-theme-name = $gtk_theme"));
    assert!(switcher.contains("legacy_gtk2"));
    assert!(switcher.contains("gtkrc-2.0.legacy"));
    assert!(switcher.contains("cp -f \"$legacy_gtk2\" \"$legacy_copy\""));
    assert!(switcher.contains("SLOPOS_SESSION_MANAGED"));
    assert!(switcher.contains("gtk-shell-shows-menubar = 1"));
    assert!(switcher.contains("pkill -TERM -x slopos-shell"));
    assert!(switcher.contains("pkill -TERM -x openbox"));
}

#[test]
fn platinum_controls_have_dense_classic_interaction_states() {
    let css = read("assets/config/gtk-3.0/gtk.css");
    for required in [
        "border-radius: 0",
        "button:active",
        "button:focus",
        "button:disabled",
        "menu menuitem:hover",
        "menubar > menuitem:hover",
        "check:checked",
        "radio:checked",
        "entry:focus",
        "row:selected",
        ".slopos-alert-box",
        ".slopos-control-panel",
        "tooltip",
    ] {
        assert!(css.contains(required), "Platinum CSS misses {required}");
    }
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

/// A menu-bar rule that ends in a bare `label` (a descendant selector) also
/// matches the labels of the open dropdown, because the title item stays
/// `:active` while its menu is open. Each such rule must use `> label`.
#[test]
fn menu_bar_label_rules_use_the_child_combinator() {
    for name in ["gtk.css", "gtk-classic.css"] {
        let text = read(&format!("assets/config/gtk-3.0/{name}"));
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

#[test]
fn the_label_rule_check_flags_the_bad_selector_and_passes_the_good_one() {
    assert!(ends_in_descendant_label("menubar > menuitem:hover label,"));
    assert!(!ends_in_descendant_label(
        "menubar > menuitem:hover > label,"
    ));
    assert!(!ends_in_descendant_label(
        "menubar > menuitem:disabled label,"
    ));
}

#[test]
fn shipping_dependency_manifests_include_real_service_backends() {
    for manifest in [
        read("packaging/deps/arch.txt"),
        read("packaging/deps/ubuntu.txt"),
        read("packaging/iso/packages.x86_64"),
        read("packaging/vm/arch-install.sh"),
    ] {
        // The services the native Control Panels and the bar talk to.
        for required in ["pipewire-pulse", "bluez", "upower", "xfce4-power-manager"] {
            assert!(
                manifest.contains(required),
                "shipping dependency set misses {required}"
            );
        }
        assert!(manifest.contains("network-manager") || manifest.contains("networkmanager"));
        // GTK donor apps that duplicate SLOPOS's own apps are not shipped.
        let packages: Vec<&str> = manifest
            .split(|c: char| c.is_whitespace() || c == '\\')
            .collect();
        for donor in [
            "pcmanfm",
            "ristretto",
            "galculator",
            "mpv",
            "pavucontrol",
            "blueman",
            "arandr",
            "lxappearance",
            "xfce4-settings",
            "network-manager-gnome",
            "network-manager-applet",
        ] {
            assert!(!packages.contains(&donor), "{donor} is still shipped");
        }
    }
}

/// The Debian and Arch packages must not require what the installer and the
/// ISOs already leave out, or a game. The same names may be optional.
#[test]
fn native_packages_require_no_replaced_app() {
    let control = read("packaging/debian/control");
    let debian = control
        .lines()
        .find_map(|line| line.strip_prefix("Depends:"))
        .expect("a Depends line");
    let pkgbuild = read("packaging/arch/PKGBUILD");
    let arch = pkgbuild
        .split_once("\ndepends=(")
        .and_then(|(_, rest)| rest.split_once(')'))
        .expect("a depends array")
        .0;
    for (manifest, required) in [("debian/control", debian), ("arch/PKGBUILD", arch)] {
        let packages: Vec<&str> = required
            .split(|c: char| c.is_whitespace() || c == ',')
            .collect();
        for donor in [
            "pcmanfm",
            "ristretto",
            "galculator",
            "mpv",
            "pavucontrol",
            "blueman",
            "arandr",
            "lxappearance",
            "xfce4-settings",
            "network-manager-gnome",
            "network-manager-applet",
            "feh",
            "supertux",
        ] {
            assert!(
                !packages.contains(&donor),
                "{manifest} still requires {donor}"
            );
        }
        // Blueman used to bring the Bluetooth daemon the bar talks to.
        assert!(packages.contains(&"bluez"), "{manifest} misses bluez");
    }
}

#[test]
fn install_and_native_packages_ship_icons_and_both_appearances() {
    for manifest in [
        read("install.sh"),
        read("packaging/arch/PKGBUILD"),
        read("packaging/debian/rules"),
    ] {
        for required in [
            "slopos-appearance",
            "SLOPOS-Platinum",
            "gtk-graphite.css",
            "slopos-openbox-graphite",
            "rc-graphite.xml",
        ] {
            assert!(manifest.contains(required), "package misses {required}");
        }
    }
}

#[test]
fn session_reloads_appearance_without_reintroducing_display_stack_scope() {
    let main = read("crates/slopos-session/src/main.rs");
    let environment = read("crates/slopos-session/src/environment.rs");
    assert!(environment.contains("pub fn appearance()"));
    assert!(environment.contains("rc-graphite.xml"));
    assert!(environment.contains("pub fn openbox_config()"));
    // The session must not write other desktops' configuration files. It does
    // read ~/.gtkrc-2.0 to include legacy GTK 2 settings in its managed config,
    // so check that the legacy lookup stays read-only.
    let legacy = environment
        .split("fn legacy_gtk2_rc()")
        .nth(1)
        .and_then(|rest| rest.split("\n}").next())
        .expect("legacy_gtk2_rc must exist");
    assert!(legacy.contains(".is_file()"));
    for writer in [
        "fs::write",
        "OpenOptions",
        "File::create",
        "create_dir",
        "set_len",
    ] {
        assert!(
            !legacy.contains(writer),
            "the session must not write ~/.gtkrc-2.0 ({writer})"
        );
    }
    assert!(!environment.contains("\"openbox\").join(\"rc.xml\")"));
    for source in [main, environment] {
        for obsolete in ["wayland", "smithay", "wlroots", "xwayland"] {
            assert!(!source.to_ascii_lowercase().contains(obsolete));
        }
    }
}

#[test]
fn browser_and_upstream_apps_remain_integrated_not_forked() {
    let browser = read("scripts/start-slopos-browser");
    let mimeapps = read("assets/config/mimeapps.list");
    assert!(browser.contains("firefox"));
    assert!(browser.contains("chromium"));
    assert!(browser.contains("GDK_BACKEND=\"x11\""));
    assert!(mimeapps.contains("text/html=slopos-browser.desktop"));
    // Native SLOPOS apps are the only defaults for what they handle; no GTK
    // donor app is listed as a fallback.
    assert!(mimeapps.contains("image/png=slopos-image-viewer.desktop\n"));
    assert!(mimeapps.contains("video/mp4=slopos-media.desktop\n"));
    assert!(mimeapps.contains("inode/directory=slopos-files.desktop\n"));
    for donor in ["ristretto", "mpv", "pcmanfm"] {
        assert!(!mimeapps.contains(donor), "mimeapps still names {donor}");
    }
}

#[test]
fn custom_prefix_installation_forwards_all_desktop_resources() {
    let installer = read("install.sh");
    let launcher = read("scripts/start-slopos-i");
    assert!(installer.contains("XSESSION_DIR"));
    assert!(installer.contains("must be an absolute path"));
    assert!(installer.contains("SLOPOS-Platinum"));
    assert!(launcher.contains("SLOPOS_INSTALL_PREFIX"));
    assert!(launcher.contains("SLOPOS_SHARE_DIR"));
    assert!(launcher.contains("XDG_DATA_DIRS"));
    assert!(launcher.contains("SLOPOS_APPEARANCE"));
}

// ----- release gates and session scripts ------------------------------------

#[test]
fn x11_resolution_and_accessibility_acceptance_remain_release_gates() {
    let resolution = read("scripts/run-resolution-qa.sh");
    let atspi = read("scripts/run-atspi-qa.sh");
    assert!(resolution.contains("SLOPOS_RESOLUTION"));
    assert!(resolution.contains("SLOPOS_SCALE"));
    assert!(resolution.contains("RESOLUTION_QA_STATUS_0"));
    assert!(atspi.contains("at-spi-bus-launcher --launch-immediately"));
    assert!(atspi.contains("python3 scripts/qa-atspi.py --extended"));
    assert!(atspi.contains("AT_SPI_SCREEN_READER_ORCA_STATUS_0"));
}

#[test]
fn qa_gates_launch_native_apps_not_the_retired_gtk_ones() {
    for script in [
        "scripts/run-release-qa.sh",
        "scripts/run-catalogue-qa.sh",
        "scripts/run-settings-service-qa.sh",
        "scripts/run-clean-install-qa.sh",
        "scripts/run-docker-qa.sh",
        "scripts/run-atspi-qa.sh",
        "scripts/run-canonical-visual-qa.sh",
    ] {
        let text = read(script);
        for retired in [
            "target/release/slopos-settings",
            "target/release/slopos-catalogue",
            "-p slopos-settings",
            "-p slopos-catalogue",
        ] {
            assert!(!text.contains(retired), "{script} still uses {retired}");
        }
    }
    assert!(read("scripts/run-catalogue-qa.sh").contains("slopos-software"));
    assert!(read("scripts/run-settings-service-qa.sh").contains("slopos-control-panels"));
}

#[test]
fn openbox_contract_is_floating_x11_with_four_desktops() {
    let rc = read("assets/config/openbox/rc.xml");
    assert!(rc.contains("<name>slopos-openbox</name>"));
    assert!(rc.contains("<number>4</number>"));
    assert!(rc.contains("<top>26</top>"));
    assert!(rc.contains("<bottom>0</bottom>"));
    assert!(!rc.contains("Application Strip"));
    assert!(rc.contains("ToggleMaximize"));
}

#[test]
fn install_script_is_x11_only_and_installs_native_apps() {
    let installer = read("install.sh");
    assert!(installer.contains("slopos-session"));
    assert!(installer.contains("slopos-shell"));
    assert!(installer.contains("slopos-software"));
    assert!(installer.contains("slopos-control-panels"));
    assert!(!installer.contains("slopos-catalogue"));
    assert!(!installer.contains("slopos-settings"));
    assert!(!installer.contains("slopos-compositor"));
    assert!(!installer.contains("share/wayland-sessions"));
}

#[test]
fn classic_session_has_a_real_desktop_object_manager() {
    let start = read("scripts/start-slopos-i");
    // The PCManFM desktop is opt-in; by default the session paints its own.
    assert!(start.contains("[ \"${SLOPOS_DESKTOP_MANAGER:-native}\" = pcmanfm ]"));
    assert!(start.contains("if ! legacy_desktop_wanted; then"));
    assert!(start.contains("pcmanfm --profile=\"$SLOPOS_DESKTOP_PROFILE\" --desktop"));
    assert!(start.contains("desktop-items-0.conf"));
    assert!(start.contains("desktop_bg=\u{24}desktop_bg"));
    assert!(start.contains("desktop_font=Liberation Sans 10"));
    assert!(start.contains("show_wm_menu=1"));
    assert!(start.contains("[slopos-home.desktop]"));
    assert!(start.contains("[slopos-network.desktop]"));
    assert!(start.contains("[slopos-documents.desktop]"));
    assert!(start.contains("[slopos-trash.desktop]"));
    assert!(start.contains("Name=$name"));
    assert!(start.contains("\"My Home\""));
    assert!(start.contains("\"Network\""));
    assert!(start.contains("\"Documents\""));
    assert!(start.contains("\"Trash\""));
    assert!(start.contains("x=$right_x"));
    assert!(start.contains("pcmanfm --profile=\"$SLOPOS_DESKTOP_PROFILE\" --desktop-off"));
}

#[test]
fn wallpaper_updates_target_the_visible_desktop_surface() {
    let wallpaper = read("scripts/slopos-wallpaper");
    assert!(wallpaper.contains("SLOPOS_DESKTOP_PROFILE"));
    assert!(wallpaper.contains("--set-wallpaper=\"$image_path\""));
    assert!(wallpaper.contains("--wallpaper-mode=\"$pcm_mode\""));
    assert!(wallpaper.contains("pgrep -x pcmanfm"));
}

#[test]
fn docker_qa_does_not_ignore_required_screenshots() {
    let qa = read("scripts/run-docker-qa.sh");
    assert!(qa.contains("rm -f artifacts/qa/screenshots/*.png"));
    assert!(qa.contains("capture_screenshot artifacts/qa/screenshots/clean_desktop_1280x800.png"));
    assert!(!qa.contains("scrot -z artifacts/qa/screenshots/clean_desktop_1280x800.png || true"));
    assert!(qa.contains("Visual acceptance remains a separate human/vision review gate"));
}

#[test]
fn session_shares_one_dbus_session_bus_for_global_menus() {
    let start = read("scripts/start-slopos-i");
    let deps = read("packaging/deps/ubuntu.txt");
    assert!(start.contains("export DBUS_SESSION_BUS_ADDRESS=\"unix:path=$XDG_RUNTIME_DIR/bus\""));
    assert!(start.contains("exec dbus-run-session -- \"$0\" \"$@\""));
    assert!(deps.lines().any(|line| line == "dbus-user-session"));
}

#[test]
fn every_openbox_configuration_can_roll_a_window_up() {
    for name in ["rc.xml", "rc-classic.xml", "rc-graphite.xml", "rc-oled.xml"] {
        let text = fs::read_to_string(root().join("assets/config/openbox").join(name)).unwrap();
        assert!(
            text.contains("<keybind key=\"W-r\"><action name=\"ToggleShade\"/></keybind>"),
            "{name}: Super+R"
        );
        assert!(
            text.contains("<titleLayout>CLSMI</titleLayout>")
                && text.contains("<context name=\"Shade\">"),
            "{name}: the Shade button"
        );
    }
}

/// Recovery stages the default appearance, and the package checks look for it.
#[test]
fn packages_and_their_checks_agree_on_the_recovery_appearance() {
    let id = slopos_core::appearance::DEFAULT_ID;
    for (path, line) in [
        ("packaging/debian/rules", format!("printf '%s\\n' {id} >")),
        ("packaging/arch/PKGBUILD", format!("printf '%s\\n' {id} >")),
        (
            ".github/workflows/debian-package.yml",
            format!("grep -Fqx {id} "),
        ),
        (
            ".github/workflows/arch-package.yml",
            format!("grep -Fqx {id} "),
        ),
        (
            "scripts/run-debian-package-qa.sh",
            format!("grep -Fqx {id} "),
        ),
    ] {
        let text = fs::read_to_string(root().join(path)).unwrap();
        assert!(
            text.lines()
                .any(|l| l.contains(&line) && l.contains("recovery/appearance")),
            "{path} does not use {id}"
        );
    }
}

/// `set -e` ignores a command that starts with `!`, so a check written that way
/// can never fail its script. It has to feed `||`, `&&` or a condition.
#[test]
fn no_check_is_a_bare_negated_command_that_set_e_ignores() {
    fn walk(path: &Path, out: &mut Vec<PathBuf>) {
        if path.is_dir() {
            for entry in fs::read_dir(path).unwrap().flatten() {
                walk(&entry.path(), out);
            }
        } else {
            out.push(path.to_owned());
        }
    }
    let mut files = vec![root().join("install.sh")];
    for dir in ["scripts", "packaging", ".github/workflows"] {
        walk(&root().join(dir), &mut files);
    }

    let mut dead = Vec::new();
    for path in files {
        let shell = path.extension().is_some_and(|e| e == "sh" || e == "yml")
            || path.file_name().is_some_and(|n| n == "start-slopos-i");
        if !shell {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap();
        let mut continued = false;
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        for (number, line) in lines.iter().enumerate() {
            let negated = line.starts_with("! ") || line.starts_with("run: ! ");
            let used = continued
                || line.contains("||")
                || line.ends_with("&&")
                || line.ends_with('\\')
                // The status is read on the next line.
                || lines.get(number + 1).is_some_and(|next| next.contains("$?"));
            if negated && !used {
                dead.push(format!("{}:{}: {line}", path.display(), number + 1));
            }
            continued = line.ends_with('\\') || line.ends_with("&&") || line.ends_with("||");
        }
    }
    dead.sort();
    assert!(
        dead.is_empty(),
        "these can never fail:\n{}",
        dead.join("\n")
    );
}

/// A checksum file that holds the builder's absolute path verifies nowhere
/// else: not on the CI host after a container build, and not after a download.
#[test]
fn iso_checksum_files_name_the_image_without_a_directory() {
    let mut written = 0;
    for entry in fs::read_dir(root().join("packaging/iso")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "sh") {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap();
        for line in text.lines() {
            let Some((command, _)) = line.split_once(".sha256\"") else {
                continue;
            };
            if command.contains("sha256sum ") && command.contains('>') {
                written += 1;
                assert!(
                    !command.split('>').next().unwrap().contains('/'),
                    "{} checksums a path: {}",
                    path.display(),
                    line.trim()
                );
            }
        }
    }
    assert!(written >= 3, "found only {written} checksum writers");
}

/// A journey nobody runs rots unnoticed. CI parses every script in
/// `scripts/qa`, and each one is either run by CI or listed in
/// docs/development.md with where it does run.
#[test]
fn every_qa_script_is_parsed_and_accounted_for() {
    let ci = read(".github/workflows/ci.yml");
    assert!(
        ci.contains("scripts/qa/*.sh"),
        "ci.yml does not syntax-check scripts/qa"
    );
    let runners = [
        ci,
        read(".github/workflows/qa.yml"),
        read("scripts/smoke-session.sh"),
    ];
    let docs = read("docs/development.md");
    let mut unlisted = Vec::new();
    for entry in fs::read_dir(root().join("scripts/qa")).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".sh") || name.ends_with("-lib.sh") {
            continue;
        }
        let run = runners
            .iter()
            .any(|text| text.contains(&format!("qa/{name}")));
        if !docs.contains(&format!("`{name}`")) {
            unlisted.push(format!("{name} is not listed in docs/development.md"));
        } else if !run && !docs.contains(&format!("| `{name}` | by hand")) {
            unlisted.push(format!("{name} is not run by CI and not marked `by hand`"));
        }
    }
    unlisted.sort();
    assert!(unlisted.is_empty(), "{}", unlisted.join("\n"));
}

// ----- wayland/ safety -------------------------------------------------------

/// Every regular file under `dir`, skipping build output. Binary files are
/// skipped by the caller (`read_to_string` fails on them).
fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
        .flatten()
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    for path in entries {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name == "target" || name == ".git" {
            continue;
        }
        if path.is_dir() {
            files_under(&path, out);
        } else {
            out.push(path);
        }
    }
}

/// True when a line feeds a `curl` or `wget` download straight into a shell,
/// as in `curl -sL url | bash`, `wget -O- url | sudo sh`, or
/// `sh -c "$(curl url)"`.
fn line_pipes_download_into_shell(line: &str) -> bool {
    let line = line.trim();
    if !(line.contains("curl") || line.contains("wget")) {
        return false;
    }
    let is_shell = |word: &str| matches!(word, "sh" | "bash" | "zsh" | "dash" | "ksh");
    let piped = line.split('|').skip(1).any(|segment| {
        segment
            .split_whitespace()
            .find(|word| !matches!(*word, "sudo" | "-E" | "env" | "-s" | "--"))
            .is_some_and(is_shell)
    });
    let substituted = (line.contains("$(curl") || line.contains("$(wget"))
        && ["sh -c", "bash -c", "zsh -c"]
            .iter()
            .any(|flag| line.contains(flag));
    piped || substituted
}

#[test]
fn wayland_tree_never_pipes_downloads_into_a_shell_or_grants_nopasswd_sudo() {
    let mut files = Vec::new();
    files_under(&root().join("wayland"), &mut files);
    let mut offences = Vec::new();
    for path in files {
        let Ok(text) = fs::read_to_string(&path) else {
            continue; // binary asset
        };
        let shown = path.strip_prefix(root()).unwrap_or(&path).display();
        for (number, line) in text.lines().enumerate() {
            if line.contains("NOPASSWD") {
                offences.push(format!("{shown}:{} grants passwordless sudo", number + 1));
            }
            if line_pipes_download_into_shell(line) {
                offences.push(format!(
                    "{shown}:{} pipes a download into a shell",
                    number + 1
                ));
            }
        }
    }
    assert!(offences.is_empty(), "{}", offences.join("\n"));
}
