//! Starting the screen locker. The shell never locks the screen itself: a
//! lock request starts the `slopos-lock` client, which takes the Wayland
//! session lock and checks the password with PAM (issue #216).

use std::path::{Path, PathBuf};

/// The first-party lock client binary.
pub const LOCKER_BINARY: &str = "slopos-lock";

/// The first candidate that `exists` accepts.
pub fn first_existing(candidates: &[PathBuf], exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    candidates
        .iter()
        .find(|candidate| exists(candidate.as_path()))
        .cloned()
}

/// What the shell tells the person when a locker ended without locking the
/// screen. `None` when it ended successfully (it unlocked).
pub fn exit_notice(success: bool, code: Option<i32>) -> Option<String> {
    if success {
        return None;
    }
    Some(match code {
        Some(code) => {
            format!("The screen was not locked: {LOCKER_BINARY} exited with status {code}.")
        }
        None => format!("The screen was not locked: {LOCKER_BINARY} was stopped."),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_locker_is_the_first_party_lock_binary() {
        assert_eq!(LOCKER_BINARY, "slopos-lock");
    }

    #[test]
    fn the_first_existing_candidate_is_the_locker() {
        let candidates = vec![
            PathBuf::from("/missing/slopos-lock"),
            PathBuf::from("/usr/local/bin/slopos-lock"),
            PathBuf::from("/later/slopos-lock"),
        ];
        let found = first_existing(&candidates, |path| {
            path != Path::new("/missing/slopos-lock")
        });
        assert_eq!(found, Some(PathBuf::from("/usr/local/bin/slopos-lock")));
    }

    #[test]
    fn no_existing_candidate_means_no_locker_so_the_shell_does_not_lock() {
        let candidates = vec![PathBuf::from("/missing/slopos-lock")];
        assert_eq!(first_existing(&candidates, |_| false), None);
    }

    #[test]
    fn a_locker_that_ends_without_success_is_reported() {
        let notice = exit_notice(false, Some(1)).expect("a failed locker must be reported");
        assert!(notice.contains("slopos-lock"), "{notice}");
        assert!(exit_notice(false, None).is_some(), "killed by a signal");
    }

    #[test]
    fn a_locker_that_unlocked_and_exited_is_not_reported() {
        assert_eq!(exit_notice(true, Some(0)), None);
    }
}
