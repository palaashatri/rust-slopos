//! What the Software window lists: the verified catalogue's apps for this
//! machine plus every AppImage already installed, each with the action it
//! offers. Loading never trusts an unsigned or unverifiable catalogue; it
//! reports why instead and still lists installed apps so they can be removed.

use std::fs;
use std::path::{Path, PathBuf};

use crate::install::Layout;
use crate::trust::{self, CatalogueEntry, SignedCatalogue, TrustStore};

/// Where the trust store and catalogue come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sources {
    pub trust: PathBuf,
    pub catalogue: Option<PathBuf>,
}

impl Sources {
    /// `SLOPOS_SOFTWARE_TRUST` / `SLOPOS_SOFTWARE_CATALOGUE` when set (QA),
    /// else `/etc/slopos-i/software/trust.json` and the first
    /// `slopos-i/software/catalogue.json` under `$XDG_DATA_DIRS`.
    pub fn from_environment() -> Self {
        let trust = std::env::var_os("SLOPOS_SOFTWARE_TRUST")
            .map_or_else(|| "/etc/slopos-i/software/trust.json".into(), PathBuf::from);
        let catalogue = std::env::var_os("SLOPOS_SOFTWARE_CATALOGUE")
            .map(PathBuf::from)
            .or_else(|| {
                let dirs = std::env::var_os("XDG_DATA_DIRS")
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
                std::env::split_paths(&dirs)
                    .map(|dir| dir.join("slopos-i/software/catalogue.json"))
                    .find(|path| path.is_file())
            });
        Self { trust, catalogue }
    }
}

/// The catalogue's standing, shown above the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogueState {
    /// No trust store is configured (`SLOPOS_SOFTWARE_TRUST`, or
    /// `/etc/slopos-i/software/trust.json`), so nothing can be verified.
    NoPublisherKey,
    /// No catalogue file is installed.
    Missing,
    /// A catalogue exists but failed to load or verify; nothing from it is
    /// offered.
    Rejected(String),
    Verified {
        publisher: String,
        key_id: String,
    },
}

impl CatalogueState {
    pub fn describe(&self) -> String {
        match self {
            // Nothing is offered until the owner's publisher key signs a
            // catalogue; say so rather than invent one.
            Self::NoPublisherKey => "No trusted catalogue is shipped: no publisher key is configured, so nothing can be verified. Installed apps are listed below.".into(),
            Self::Missing => "No trusted catalogue is shipped with this build, so no apps are offered. Installed apps are listed below.".into(),
            Self::Rejected(why) => format!("The software catalogue was rejected: {why}"),
            Self::Verified { publisher, key_id } => {
                format!("Catalogue from {publisher}, signature verified (key {key_id}).")
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Install,
    Update,
    /// Installed and current (or not in the catalogue): only removal.
    UpToDate,
}

/// One listed application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub name: String,
    pub summary: String,
    pub description: String,
    pub category: String,
    pub icon: String,
    pub publisher: String,
    pub license: String,
    /// The verified catalogue entry, when the app is offered.
    pub entry: Option<CatalogueEntry>,
    pub installed_version: Option<String>,
    /// When the catalogue the installed version came from was signed; 0 when
    /// the install did not record it.
    pub installed_generated: u64,
    /// The version a native, Flatpak, Snap or AUR source lists, when it has one.
    pub version: String,
}

impl Row {
    pub fn action(&self) -> Action {
        match (&self.entry, &self.installed_version) {
            (Some(_), None) => Action::Install,
            (Some(entry), Some(installed)) if self.is_update(entry, installed) => Action::Update,
            _ => Action::UpToDate,
        }
    }

    /// A different version is an update only from a catalogue at least as new
    /// as the one the installed version came from, so that an old or replayed
    /// catalogue cannot offer a downgrade.
    fn is_update(&self, entry: &CatalogueEntry, installed: &str) -> bool {
        installed != entry.version && entry.catalogue_generated >= self.installed_generated
    }

    pub fn is_installed(&self) -> bool {
        self.installed_version.is_some()
    }

    /// The version line: "1.2", "1.0 installed, 1.2 available", ….
    pub fn version_text(&self) -> String {
        match (&self.entry, &self.installed_version) {
            (Some(entry), Some(installed)) if self.is_update(entry, installed) => {
                format!("{installed} installed, {} available", entry.version)
            }
            (Some(_), Some(installed)) => format!("{installed} (installed)"),
            (Some(entry), None) => entry.version.clone(),
            (None, Some(installed)) if installed.is_empty() => "installed".into(),
            (None, Some(installed)) => format!("{installed} (installed)"),
            (None, None) => self.version.clone(),
        }
    }
}

/// `std::env::consts::ARCH` in catalogue terms.
pub fn machine_architecture() -> &'static str {
    std::env::consts::ARCH
}

/// Load and verify the catalogue, then merge in installed AppImages.
pub fn load(sources: &Sources, layout: &Layout, architecture: &str) -> (CatalogueState, Vec<Row>) {
    // Without a trust store nothing can be verified, whatever catalogue is
    // there. An unreadable trust store is not "missing": it is reported by
    // verification below.
    let key_configured = fs::symlink_metadata(&sources.trust).is_ok();
    let (state, entries) = match &sources.catalogue {
        _ if !key_configured => (CatalogueState::NoPublisherKey, Vec::new()),
        None => (CatalogueState::Missing, Vec::new()),
        Some(path) => match verified(&sources.trust, path) {
            Ok(catalogue) => (
                CatalogueState::Verified {
                    publisher: catalogue.publisher.clone(),
                    key_id: catalogue.key_id.clone(),
                },
                catalogue
                    .for_architecture(architecture)
                    .into_iter()
                    .map(|entry| CatalogueEntry {
                        catalogue_generated: catalogue.generated,
                        ..entry.clone()
                    })
                    .collect(),
            ),
            Err(why) => (CatalogueState::Rejected(why), Vec::new()),
        },
    };
    let mut rows: Vec<Row> = entries
        .into_iter()
        .map(|entry| Row {
            id: entry.id.clone(),
            name: entry.name.clone(),
            summary: entry.summary.clone(),
            description: entry.description.clone(),
            category: entry.category.clone(),
            icon: entry.icon.clone(),
            publisher: entry.publisher.clone(),
            license: entry.license.clone(),
            installed_version: None,
            installed_generated: 0,
            version: String::new(),
            entry: Some(entry),
        })
        .collect();
    for installed in installed_apps(layout) {
        match rows.iter_mut().find(|row| row.id == installed.id) {
            Some(row) => {
                row.installed_version = installed.installed_version;
                row.installed_generated = installed.installed_generated;
            }
            None => rows.push(installed),
        }
    }
    rows.sort_by_key(|row| row.name.to_lowercase());
    (state, rows)
}

fn verified(trust_path: &Path, catalogue_path: &Path) -> Result<SignedCatalogue, String> {
    let trust = TrustStore::load(trust_path).map_err(|error| error.to_string())?;
    let bytes =
        trust::read_protected(catalogue_path, "catalogue").map_err(|error| error.to_string())?;
    let catalogue = SignedCatalogue::from_json(&bytes).map_err(|error| error.to_string())?;
    catalogue
        .verify(&trust)
        .map_err(|error| error.to_string())?;
    Ok(catalogue)
}

/// AppImages in the install folder, described by the desktop entries the
/// installer wrote.
fn installed_apps(layout: &Layout) -> Vec<Row> {
    let Ok(files) = fs::read_dir(&layout.apps) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for file in files.filter_map(Result::ok) {
        let name = file.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_suffix(".AppImage") else {
            continue;
        };
        if !layout.is_installed(id) {
            continue;
        }
        let entry = fs::read_to_string(layout.desktop_entry(id)).unwrap_or_default();
        let field = |key: &str| {
            entry
                .lines()
                .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
                .map(str::to_owned)
                .unwrap_or_default()
        };
        let display = field("Name");
        rows.push(Row {
            id: id.to_owned(),
            name: if display.is_empty() {
                id.to_owned()
            } else {
                display
            },
            summary: field("Comment"),
            description: String::new(),
            category: field("Categories").trim_end_matches(';').to_owned(),
            icon: field("Icon"),
            publisher: field("X-SLOPOS-Publisher"),
            license: String::new(),
            entry: None,
            installed_version: Some(field("X-SLOPOS-Version")),
            installed_generated: field("X-SLOPOS-Catalogue-Generated").parse().unwrap_or(0),
            version: String::new(),
        });
    }
    rows
}

/// "12.3 MB" for a byte count.
pub fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["bytes", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} bytes")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::install::{install_from, Progress};
    use crate::trust::tests::signed;
    use sha2::{Digest, Sha256};
    use std::io::Cursor;
    use std::os::unix::fs::PermissionsExt;

    /// Write a signed catalogue and trust store with safe permissions.
    pub fn write_sources(dir: &Path, catalogue: &SignedCatalogue, trust: &TrustStore) -> Sources {
        let sources = Sources {
            trust: dir.join("trust.json"),
            catalogue: Some(dir.join("catalogue.json")),
        };
        for (path, json) in [
            (&sources.trust, serde_json::to_vec(trust).unwrap()),
            (
                sources.catalogue.as_ref().unwrap(),
                serde_json::to_vec(catalogue).unwrap(),
            ),
        ] {
            fs::write(path, json).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        }
        sources
    }

    #[test]
    fn an_older_catalogue_offers_no_downgrade() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::for_home(&dir.path().join("home"));
        let (mut catalogue, trust) = signed(3);
        let mut data = b"\x7fELF".to_vec();
        data.resize(64, 1);
        catalogue.entries[0].sha256 = hex::encode(Sha256::digest(&data));
        catalogue.entries[0].size = data.len() as u64;
        let mut offer = |version: &str, generated: u64| {
            let key = crate::trust::tests::key(3);
            catalogue.entries[0].version = version.into();
            catalogue.generated = generated;
            crate::trust::signing::sign_catalogue(&mut catalogue, &key);
            let sources = write_sources(dir.path(), &catalogue, &trust);
            let (_, rows) = load(&sources, &layout, "x86_64");
            rows.into_iter().find(|row| row.id == "example").unwrap()
        };
        let first = offer("1.0", 200);
        install_from(
            first.entry.as_ref().unwrap(),
            &mut Cursor::new(&data),
            &layout,
            &Progress::default(),
        )
        .unwrap();

        // A replayed or stale catalogue, signed before the installed one.
        let stale = offer("0.9", 100);
        assert_eq!(stale.action(), Action::UpToDate);
        assert_eq!(stale.version_text(), "1.0 (installed)");

        // The publisher may still withdraw a release in a newer catalogue.
        let withdrawn = offer("0.9", 300);
        assert_eq!(withdrawn.action(), Action::Update);
    }

    #[test]
    fn verified_catalogue_merges_with_installed_apps() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::for_home(&dir.path().join("home"));
        let (mut catalogue, trust) = signed(3);
        // Install "example" 1.0 from a matching payload, plus an AppImage the
        // catalogue no longer offers.
        let mut data = b"\x7fELF".to_vec();
        data.resize(64, 1);
        let mut first = catalogue.entries[0].clone();
        first.sha256 = hex::encode(Sha256::digest(&data));
        first.size = data.len() as u64;
        install_from(
            &first,
            &mut Cursor::new(&data),
            &layout,
            &Progress::default(),
        )
        .unwrap();
        let mut gone = first.clone();
        gone.id = "retired".into();
        gone.name = "Retired Tool".into();
        install_from(
            &gone,
            &mut Cursor::new(&data),
            &layout,
            &Progress::default(),
        )
        .unwrap();
        // The catalogue now offers 2.0 of example; resign it.
        catalogue.entries[0].version = "2.0".into();
        crate::trust::signing::sign_catalogue(&mut catalogue, &crate::trust::tests::key(3));
        let sources = write_sources(dir.path(), &catalogue, &trust);

        let (state, rows) = load(&sources, &layout, "x86_64");
        assert_eq!(
            state,
            CatalogueState::Verified {
                publisher: "SLOPOS".into(),
                key_id: "slopos-2026".into()
            }
        );
        let by_id = |id: &str| rows.iter().find(|row| row.id == id).unwrap();
        assert_eq!(by_id("example").action(), Action::Update);
        assert_eq!(
            by_id("example").version_text(),
            "1.0 installed, 2.0 available"
        );
        assert_eq!(by_id("other").action(), Action::Install);
        let retired = by_id("retired");
        assert_eq!(retired.action(), Action::UpToDate);
        assert!(retired.entry.is_none() && retired.is_installed());
        assert_eq!(retired.name, "Retired Tool");
        // Other architectures are not offered.
        let (_, rows) = load(&sources, &layout, "aarch64");
        assert!(rows.iter().all(|row| row.entry.is_none()));
    }

    #[test]
    fn tampered_or_missing_catalogues_offer_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::for_home(&dir.path().join("home"));
        let (mut catalogue, trust) = signed(4);
        catalogue.entries[0].url = "https://evil.example/x.AppImage".into();
        let sources = write_sources(dir.path(), &catalogue, &trust);
        let (state, rows) = load(&sources, &layout, "x86_64");
        assert!(matches!(state, CatalogueState::Rejected(_)), "{state:?}");
        assert!(state
            .describe()
            .starts_with("The software catalogue was rejected"));
        assert!(rows.is_empty());
        // A group-writable catalogue is refused before parsing.
        let (catalogue, trust) = signed(4);
        let sources = write_sources(dir.path(), &catalogue, &trust);
        fs::set_permissions(
            sources.catalogue.as_ref().unwrap(),
            fs::Permissions::from_mode(0o666),
        )
        .unwrap();
        assert!(matches!(
            load(&sources, &layout, "x86_64").0,
            CatalogueState::Rejected(_)
        ));
        // No trust store at all: nothing can be verified, so say so first.
        let no_key = Sources {
            trust: dir.path().join("none.json"),
            catalogue: None,
        };
        assert_eq!(
            load(&no_key, &layout, "x86_64").0,
            CatalogueState::NoPublisherKey
        );
        let (catalogue, trust) = signed(4);
        let signed_sources = write_sources(dir.path(), &catalogue, &trust);
        let without_key = Sources {
            trust: dir.path().join("none.json"),
            catalogue: signed_sources.catalogue.clone(),
        };
        let (state, rows) = load(&without_key, &layout, "x86_64");
        assert_eq!(state, CatalogueState::NoPublisherKey);
        assert!(rows.is_empty(), "a catalogue without a key offers nothing");
        // A key but no catalogue is a different, narrower state.
        let no_catalogue = Sources {
            trust: signed_sources.trust.clone(),
            catalogue: None,
        };
        assert_eq!(
            load(&no_catalogue, &layout, "x86_64").0,
            CatalogueState::Missing
        );
    }

    #[test]
    fn an_unsigned_or_badly_signed_catalogue_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::for_home(&dir.path().join("home"));
        let (catalogue, trust) = signed(8);

        let mut unsigned = catalogue.clone();
        unsigned.signature.clear();
        let sources_unsigned = write_sources(dir.path(), &unsigned, &trust);
        let (state, rows) = load(&sources_unsigned, &layout, "x86_64");
        assert!(matches!(state, CatalogueState::Rejected(ref why) if why.contains("not signed")));
        assert!(rows.is_empty());

        let mut forged = catalogue.clone();
        forged.signature = "00".repeat(64);
        let sources_forged = write_sources(dir.path(), &forged, &trust);
        let (state, rows) = load(&sources_forged, &layout, "x86_64");
        assert!(matches!(state, CatalogueState::Rejected(ref why) if why.contains("not valid")));
        assert!(rows.is_empty());

        // The same paths hold the good catalogue again.
        let sources = write_sources(dir.path(), &catalogue, &trust);
        assert!(matches!(
            load(&sources, &layout, "x86_64").0,
            CatalogueState::Verified { .. }
        ));
    }

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(size_text(999), "999 bytes");
        assert_eq!(size_text(12_300_000), "12.3 MB");
        assert_eq!(size_text(1_500_000_000), "1.5 GB");
    }

    #[test]
    fn a_missing_catalogue_says_no_trusted_catalogue_is_shipped() {
        // SOFTWARE-SHIPPED-CATALOGUE is MISSING: no publisher key exists yet,
        // so this build ships no catalogue, and the UI must say so.
        assert_eq!(
            CatalogueState::Missing.describe(),
            "No trusted catalogue is shipped with this build, so no apps are offered. Installed apps are listed below."
        );
        assert_eq!(
            CatalogueState::NoPublisherKey.describe(),
            "No trusted catalogue is shipped: no publisher key is configured, so nothing can be verified. Installed apps are listed below."
        );
    }
}
