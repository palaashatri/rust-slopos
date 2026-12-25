//! Requesting the screen lock. The shell never locks the screen itself and
//! never starts a locker: a lock request is sent to the compositor, which
//! starts the trusted `slopos-lock` client and takes the Wayland session lock
//! (issues #216, #233).

/// Whether idle auto-lock should send a lock request now: once when the
/// policy first recommends it, then once per further `period` seconds. Input
/// typed into the lock screen never reaches the shell, so the shell cannot
/// tell that the session was unlocked, and must ask again.
pub fn idle_lock_due(recommended: bool, idle: u64, requested_at: Option<u64>, period: u64) -> bool {
    recommended && requested_at.is_none_or(|at| idle >= at.saturating_add(period.max(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_lock_is_not_requested_on_every_update() {
        assert!(idle_lock_due(true, 600, None, 600), "first idle lock");
        assert!(!idle_lock_due(true, 601, Some(600), 600));
        assert!(!idle_lock_due(true, 1199, Some(600), 600));
    }

    #[test]
    fn idle_lock_is_requested_again_after_another_whole_period() {
        // Unlocking happens in slopos-lock, so the shell sees no input then.
        assert!(idle_lock_due(true, 1200, Some(600), 600));
    }

    #[test]
    fn no_idle_lock_request_unless_the_policy_recommends_one() {
        assert!(!idle_lock_due(false, 600, None, 600));
        assert!(!idle_lock_due(false, 1200, Some(600), 600));
    }
}
