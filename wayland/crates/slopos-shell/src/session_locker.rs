//! Requesting the screen lock. The shell never locks the screen itself and
//! never starts a locker: a lock request is sent to the compositor, which
//! starts the trusted `slopos-lock` client and takes the Wayland session lock
//! (issues #216, #233).

/// Whether idle auto-lock should send a lock request now. It is sent at most
/// once per idle period: `already_requested` stays set until user input
/// clears it.
pub fn idle_lock_due(lock_recommended: bool, already_requested: bool) -> bool {
    lock_recommended && !already_requested
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_lock_is_requested_once_per_idle_period() {
        assert!(idle_lock_due(true, false), "first idle lock is requested");
        assert!(
            !idle_lock_due(true, true),
            "the same idle period must not request the lock again"
        );
    }

    #[test]
    fn no_idle_lock_request_unless_the_policy_recommends_one() {
        assert!(!idle_lock_due(false, false));
        assert!(!idle_lock_due(false, true));
    }
}
