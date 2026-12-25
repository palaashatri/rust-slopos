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

    /// Like [`Self::try_lock`], but a lock whose owner is gone (`owner_alive`
    /// says no) may be taken over: the session stays locked and the new
    /// object becomes the owner. A live owner is never replaced.
    pub fn try_lock_with(&mut self, object: T, owner_alive: impl Fn(&T) -> bool) -> bool {
        if let Some(current) = &self.owner {
            if owner_alive(current) {
                return false;
            }
        }
        self.owner = Some(object);
        true
    }
}

/// Whether a control request from the shell may run. While the session is
/// locked, nothing changes focus, workspace or outputs, and nothing is
/// captured (#233). The one exception is a lock request (see below).
pub fn control_request_allowed(locked: bool, request: &slopos_bus::SessionControlRequest) -> bool {
    if !locked {
        return true;
    }
    // While locked, only a lock request may pass: it starts a locker only when
    // none is running, so it can replace a dead one and nothing else.
    matches!(request, slopos_bus::SessionControlRequest::LockSession)
}

/// Whether a lock client must be started for a lock request. A locker the
/// compositor started and still tracks (`trusted_pid` set) is left alone.
pub fn locker_needed(trusted_pid: Option<i32>) -> bool {
    trusted_pid.is_none()
}

/// Index of the lock surface that takes keyboard focus: the first one whose
/// client is still alive. `alive[i]` says whether surface `i` is alive.
pub fn active_lock_index(alive: &[bool]) -> Option<usize> {
    alive.iter().position(|alive| *alive)
}

/// Forget the trusted lock pid when the process with that pid has exited. A
/// newer trusted pid is kept.
pub fn forget_trusted_pid(trusted: &mut Option<i32>, exited: i32) {
    if *trusted == Some(exited) {
        *trusted = None;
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
    fn a_dead_owner_is_replaced_and_the_session_stays_locked() {
        let mut ownership = LockOwnership::new();
        assert!(ownership.try_lock(1u32));
        assert!(
            ownership.try_lock_with(2, |owner| *owner != 1),
            "owner 1 is gone"
        );
        assert!(ownership.is_locked());
        assert!(ownership.is_owner(&2));
        assert!(!ownership.is_owner(&1));
    }

    #[test]
    fn a_live_owner_is_never_replaced() {
        let mut ownership = LockOwnership::new();
        assert!(ownership.try_lock(1u32));
        assert!(!ownership.try_lock_with(2, |_| true));
        assert!(ownership.is_owner(&1));
    }

    #[test]
    fn while_locked_no_control_request_is_allowed_and_while_unlocked_they_are() {
        let request = slopos_bus::SessionControlRequest::SwitchWorkspace { index: 0 };
        assert!(!control_request_allowed(true, &request));
        assert!(control_request_allowed(false, &request));
        let open = slopos_bus::SessionControlRequest::ActivateApplication {
            bundle_id: "com.slopos.calculator".into(),
        };
        assert!(!control_request_allowed(true, &open));
    }

    #[test]
    fn an_exited_trusted_lock_client_is_forgotten_but_a_newer_one_is_kept() {
        let mut trusted = Some(10);
        forget_trusted_pid(&mut trusted, 10);
        assert_eq!(trusted, None);

        let mut trusted = Some(11);
        forget_trusted_pid(&mut trusted, 10);
        assert_eq!(trusted, Some(11));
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
    fn a_lock_request_is_allowed_while_locked_so_a_dead_locker_can_be_replaced() {
        let lock = slopos_bus::SessionControlRequest::LockSession;
        assert!(control_request_allowed(true, &lock));
        assert!(control_request_allowed(false, &lock));
        let switch = slopos_bus::SessionControlRequest::SwitchWorkspace { index: 0 };
        assert!(!control_request_allowed(true, &switch));
    }

    #[test]
    fn a_locker_is_started_only_when_none_is_running() {
        assert!(locker_needed(None));
        assert!(!locker_needed(Some(4242)));
    }

    #[test]
    fn the_first_live_lock_surface_is_active_and_dead_ones_are_skipped() {
        assert_eq!(active_lock_index(&[]), None);
        assert_eq!(active_lock_index(&[true, false]), Some(0));
        assert_eq!(active_lock_index(&[false, true]), Some(1));
        assert_eq!(active_lock_index(&[false, false, true]), Some(2));
        assert_eq!(active_lock_index(&[false, false]), None);
    }

    #[test]
    fn a_non_positive_pid_is_never_trusted() {
        assert!(!client_is_trusted(Some(0), Some(0)));
        assert!(!client_is_trusted(Some(-1), Some(-1)));
    }
}
