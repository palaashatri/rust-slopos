//! Who may lock the session and who may unlock it (issue #221).
//!
//! The DRM compositor holds one `ext-session-lock-v1` lock at a time. The
//! rules live here, free of Wayland types, so they can be tested without a
//! display. `session_drm.rs` keeps the protocol objects and asks these rules
//! what to do.

/// Who holds the session lock. `T` identifies a lock object, in production
/// the `ext_session_lock_v1` resource.
#[derive(Debug)]
pub struct LockOwnership<T: PartialEq> {
    owner: Option<T>,
}

impl<T: PartialEq> Default for LockOwnership<T> {
    fn default() -> Self {
        Self { owner: None }
    }
}

impl<T: PartialEq> LockOwnership<T> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a lock is held, whether or not its client is still alive.
    pub fn is_locked(&self) -> bool {
        self.owner.is_some()
    }

    /// Whether `object` is the lock object that holds the session.
    pub fn is_owner(&self, object: &T) -> bool {
        self.owner.as_ref() == Some(object)
    }

    /// Take the lock for `object`. Refused while the session is already
    /// locked, whoever asks.
    pub fn try_lock(&mut self, object: T) -> bool {
        if self.owner.is_some() {
            return false;
        }
        self.owner = Some(object);
        true
    }

    /// Give the lock up. Called only for the owning object, when it asks to
    /// unlock. Returns whether the session was locked.
    pub fn release(&mut self) -> bool {
        self.owner.take().is_some()
    }
}

/// Whether a client may see the lock manager global. Only the lock client the
/// compositor itself started is trusted. Without a known pid nobody is.
pub fn client_is_trusted(client_pid: Option<i32>, trusted_pid: Option<i32>) -> bool {
    match (client_pid, trusted_pid) {
        (Some(client), Some(trusted)) => trusted > 0 && client == trusted,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unlocked_session_grants_the_first_lock() {
        let mut ownership = LockOwnership::new();
        assert!(!ownership.is_locked());
        assert!(ownership.try_lock(1u32));
        assert!(ownership.is_locked());
        assert!(ownership.is_owner(&1));
    }

    #[test]
    fn a_second_lock_is_refused_while_locked_and_the_owner_is_unchanged() {
        let mut ownership = LockOwnership::new();
        assert!(ownership.try_lock(1u32));
        assert!(!ownership.try_lock(2));
        assert!(!ownership.try_lock(1), "the owner cannot lock twice either");
        assert!(ownership.is_owner(&1));
        assert!(!ownership.is_owner(&2));
    }

    #[test]
    fn a_non_owner_cannot_release_the_lock_by_asking_for_it() {
        let mut ownership = LockOwnership::new();
        assert!(ownership.try_lock(1u32));
        // A refused lock object is not the owner; the session stays locked.
        assert!(!ownership.is_owner(&2));
        assert!(ownership.is_locked());
    }

    #[test]
    fn the_owner_releases_the_lock_and_then_a_new_lock_is_granted() {
        let mut ownership = LockOwnership::new();
        assert!(ownership.try_lock(1u32));
        assert!(ownership.release());
        assert!(!ownership.is_locked());
        assert!(!ownership.is_owner(&1));
        assert!(ownership.try_lock(2));
        assert!(ownership.is_owner(&2));
    }

    #[test]
    fn releasing_an_unlocked_session_changes_nothing() {
        let mut ownership: LockOwnership<u32> = LockOwnership::new();
        assert!(!ownership.release());
        assert!(!ownership.is_locked());
    }

    #[test]
    fn a_dead_lock_client_leaves_the_session_locked() {
        // The owner dies without unlocking: nothing calls release, so the
        // session stays locked and nobody else can take the lock.
        let mut ownership = LockOwnership::new();
        assert!(ownership.try_lock(7u32));
        assert!(ownership.is_locked());
        assert!(!ownership.try_lock(8));
        assert!(ownership.is_locked());
    }

    #[test]
    fn only_the_trusted_lock_client_may_see_the_lock_manager() {
        assert!(client_is_trusted(Some(4242), Some(4242)));
        assert!(!client_is_trusted(Some(4243), Some(4242)));
        assert!(!client_is_trusted(None, Some(4242)));
        assert!(!client_is_trusted(Some(4242), None));
        assert!(!client_is_trusted(None, None));
    }

    #[test]
    fn a_non_positive_pid_is_never_trusted() {
        assert!(!client_is_trusted(Some(0), Some(0)));
        assert!(!client_is_trusted(Some(-1), Some(-1)));
    }
}
