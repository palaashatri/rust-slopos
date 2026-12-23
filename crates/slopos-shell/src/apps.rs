//! The installed applications, read once for the whole shell.
//!
//! The menu bar names the focused window's application and the Dock draws its
//! tile from the same list, so the two always agree.

use std::collections::HashSet;
use std::sync::Arc;

use slopos_core::desktop_entry::{scan_desktop_apps, DesktopApp};

/// The list, shared without copying it.
pub type Apps = Arc<Vec<DesktopApp>>;

/// A window's `WM_CLASS`: instance and class.
type WmClass = (String, String);

/// Read the installed applications.
pub fn installed() -> Apps {
    Arc::new(scan_desktop_apps())
}

pub struct Catalog {
    apps: Apps,
    scan: fn() -> Vec<DesktopApp>,
    /// Classes no application claimed, so each is looked for on disk once and
    /// not on every change. Only open windows' classes are kept.
    unclaimed: HashSet<WmClass>,
}

impl Catalog {
    /// Start from a list that was read already.
    pub fn starting_from(apps: Apps) -> Self {
        Self::with(apps, scan_desktop_apps)
    }

    fn with(apps: Apps, scan: fn() -> Vec<DesktopApp>) -> Self {
        Self {
            apps,
            scan,
            unclaimed: HashSet::new(),
        }
    }

    pub fn apps(&self) -> Apps {
        self.apps.clone()
    }

    /// The application a window belongs to. A class nobody claims may be an
    /// application installed since the list was read, so it is read again,
    /// once for that class.
    pub fn find(&mut self, instance: &str, class: &str) -> Option<&DesktopApp> {
        let position = |apps: &Apps| {
            apps.iter()
                .position(|app| app.matches_wm_class(instance, class))
        };
        if class.is_empty() {
            return None;
        }
        let mut found = position(&self.apps);
        if found.is_none() && self.unclaimed.insert((instance.into(), class.into())) {
            self.apps = Arc::new((self.scan)());
            found = position(&self.apps);
        }
        found.map(|index| &self.apps[index])
    }

    /// Forget the classes of windows that have closed. An application that is
    /// installed and opened again is then looked for again, and a long session
    /// does not collect every class it ever saw.
    pub fn keep_only<'a>(&mut self, open: impl Iterator<Item = (&'a str, &'a str)>) {
        if self.unclaimed.is_empty() {
            return;
        }
        let open: HashSet<WmClass> = open
            .map(|(instance, class)| (instance.to_owned(), class.to_owned()))
            .collect();
        self.unclaimed.retain(|class| open.contains(class));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static SCANS: Cell<usize> = const { Cell::new(0) };
    }

    fn app(id: &str) -> DesktopApp {
        DesktopApp {
            id: id.into(),
            name: format!("{id} (name)"),
            argv: vec!["/bin/true".into()],
            icon: String::new(),
            comment: String::new(),
            terminal: false,
            startup_wm_class: String::new(),
            mime_types: Vec::new(),
            exec: String::new(),
        }
    }

    /// "late" is installed after the first read.
    fn scan() -> Vec<DesktopApp> {
        SCANS.set(SCANS.get() + 1);
        let mut apps = vec![app("slopos-files")];
        if SCANS.get() > 1 {
            apps.push(app("late"));
        }
        apps
    }

    #[test]
    fn a_known_window_needs_no_second_read_and_a_new_application_is_found() {
        SCANS.set(0);
        let mut catalog = Catalog::with(Arc::new(scan()), scan);
        let before = catalog.apps();
        assert_eq!(
            catalog.find("slopos-files", "slopos-files").unwrap().id,
            "slopos-files"
        );
        assert_eq!(SCANS.get(), 1);
        assert!(Arc::ptr_eq(&before, &catalog.apps()));
        assert_eq!(catalog.find("late", "late").unwrap().id, "late");
        assert_eq!(SCANS.get(), 2);
        assert!(!Arc::ptr_eq(&before, &catalog.apps()));
    }

    #[test]
    fn an_unclaimed_class_is_looked_for_once_until_its_window_closes() {
        SCANS.set(0);
        let mut catalog = Catalog::with(Arc::new(scan()), scan);
        for _ in 0..5 {
            assert!(catalog.find("xeyes", "XEyes").is_none());
        }
        assert_eq!(SCANS.get(), 2, "one read at the start, one for the class");
        catalog.keep_only([("xeyes", "XEyes")].into_iter());
        assert!(catalog.find("xeyes", "XEyes").is_none());
        assert_eq!(SCANS.get(), 2, "its window is still open");
        catalog.keep_only([("slopos-files", "slopos-files")].into_iter());
        assert!(catalog.unclaimed.is_empty());
        assert!(catalog.find("xeyes", "XEyes").is_none());
        assert_eq!(SCANS.get(), 3, "opened again, looked for again");
    }

    #[test]
    fn a_window_without_a_class_never_causes_a_read() {
        SCANS.set(0);
        let mut catalog = Catalog::with(Arc::new(scan()), scan);
        assert!(catalog.find("", "").is_none());
        assert_eq!(SCANS.get(), 1);
    }
}
