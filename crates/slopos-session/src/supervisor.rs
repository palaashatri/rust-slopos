//! Restart policy for supervised session processes.

use std::os::unix::process::ExitStatusExt;
use std::process;
use std::time::{Duration, Instant};

/// A process that ran at least this long counts as healthy, which resets its
/// failure count.
const HEALTHY_RUNTIME: Duration = Duration::from_secs(30);
/// Consecutive quick failures after which a child is left alone for a while.
const MAX_FAST_FAILURES: u32 = 5;
/// How long an Important or Optional child that keeps crashing is left alone
/// before it gets a fresh set of attempts. The shell, Dock and desktop are
/// worth another try once a memory shortage or a bad moment has passed; the
/// wait is a single wake-up, not a polling timer. A Required child is not
/// retried: its loss ends the session.
const COOLDOWN: Duration = Duration::from_secs(300);

/// The pause before starting a child again that ended because of SIGTERM.
const ASKED_TO_STOP_DELAY: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// The session cannot continue without it (the window manager).
    Required,
    /// Restart on failure; if it keeps failing, give up but keep the session.
    Important,
    /// Nice to have: if it is not installed or fails to start, stop trying.
    Optional,
}

pub struct Child {
    name: &'static str,
    policy: Policy,
    spawn: fn() -> Option<process::Child>,
    process: Option<process::Child>,
    launched_at: Instant,
    fast_failures: u32,
    restart_after: Instant,
    given_up: bool,
}

impl Child {
    pub fn new(name: &'static str, policy: Policy, spawn: fn() -> Option<process::Child>) -> Self {
        let mut child = Self {
            name,
            policy,
            spawn,
            process: None,
            launched_at: Instant::now(),
            fast_failures: 0,
            restart_after: Instant::now(),
            given_up: false,
        };
        child.process = (child.spawn)();
        if child.process.is_none() && policy == Policy::Optional {
            child.given_up = true;
        }
        child
    }

    /// Restart the process if it exited. Returns an error once when the child
    /// is given up on; callers decide what that means for the session.
    pub fn supervise(&mut self) -> Result<(), String> {
        if self.given_up {
            return Ok(());
        }
        if let Some(process) = self.process.as_mut() {
            match process.try_wait() {
                Ok(None) => return Ok(()),
                Ok(Some(status)) => {
                    self.process = None;
                    self.forgive_after_a_healthy_run();
                    if self.policy == Policy::Required && status.success() {
                        self.given_up = true;
                        return Err(format!("{} exited normally; ending the session", self.name));
                    }
                    if self.policy != Policy::Required && status.signal() == Some(libc::SIGTERM) {
                        // Somebody asked it to stop: `slopos-appearance` does, so
                        // that the shell comes back in the new look. That is not
                        // a crash, however often it happens.
                        self.restart_after = Instant::now() + ASKED_TO_STOP_DELAY;
                        log::info!("{} was asked to stop; starting it again", self.name);
                    } else {
                        self.record_failure(&format!("exited with {status}"))?;
                    }
                }
                Err(error) => {
                    self.process = None;
                    self.record_failure(&format!("could not be waited on: {error}"))?;
                }
            }
        }
        if Instant::now() < self.restart_after {
            return Ok(());
        }
        self.launched_at = Instant::now();
        self.process = (self.spawn)();
        if self.process.is_none() {
            if self.policy == Policy::Optional {
                self.given_up = true;
                return Err(format!("{} could not be started", self.name));
            }
            self.record_failure("could not be started")?;
        }
        Ok(())
    }

    /// When this child next needs looking at without an exit to prompt it:
    /// the time its delayed restart is due, if one is waiting.
    pub fn next_wakeup(&self) -> Option<Instant> {
        (!self.given_up && self.process.is_none()).then_some(self.restart_after)
    }

    /// However a long run ends, it clears the failures from before it.
    fn forgive_after_a_healthy_run(&mut self) {
        if self.launched_at.elapsed() >= HEALTHY_RUNTIME {
            self.fast_failures = 0;
        }
    }

    fn record_failure(&mut self, reason: &str) -> Result<(), String> {
        self.forgive_after_a_healthy_run();
        self.fast_failures += 1;
        if self.fast_failures >= MAX_FAST_FAILURES {
            let failures = self.fast_failures;
            if self.policy == Policy::Required {
                self.given_up = true;
                return Err(format!(
                    "{} {reason}; it failed {failures} times in quick succession, so it will not be restarted",
                    self.name
                ));
            }
            self.fast_failures = 0;
            self.restart_after = Instant::now() + COOLDOWN;
            return Err(format!(
                "{} {reason}; it failed {failures} times in quick succession, so it is left alone for {} minutes before the next try",
                self.name,
                COOLDOWN.as_secs() / 60
            ));
        }
        let delay = Duration::from_millis(250 << self.fast_failures.min(4));
        self.restart_after = Instant::now() + delay;
        log::warn!(
            "{} {reason}; restarting in {} ms (attempt {} of {})",
            self.name,
            delay.as_millis(),
            self.fast_failures,
            MAX_FAST_FAILURES - 1
        );
        Ok(())
    }

    pub fn stop(&mut self) {
        if let Some(mut process) = self.process.take() {
            // SAFETY: SIGTERM to our own child lets it clean up; fall back to
            // SIGKILL if it is still running after a grace period.
            unsafe {
                libc::kill(process.id() as i32, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = process.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = process.kill();
            let _ = process.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn never_starts() -> Option<process::Child> {
        None
    }

    fn exits_at_once() -> Option<process::Child> {
        process::Command::new("/bin/sh")
            .args(["-c", "exit 3"])
            .spawn()
            .ok()
    }

    fn exits_cleanly() -> Option<process::Child> {
        process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .ok()
    }

    fn runs() -> Option<process::Child> {
        process::Command::new("/bin/sh")
            .args(["-c", "sleep 5"])
            .spawn()
            .ok()
    }

    #[test]
    fn only_a_child_waiting_to_restart_asks_to_be_woken() {
        let mut child = Child::new("test", Policy::Important, runs);
        assert_eq!(child.next_wakeup(), None, "a running child needs no timer");
        child.stop();
        child.restart_after = Instant::now() + Duration::from_secs(3);
        let due = child.next_wakeup().expect("a stopped child is restarted");
        assert!(due > Instant::now());
        child.given_up = true;
        assert_eq!(child.next_wakeup(), None, "a given-up child needs none");
    }

    #[test]
    fn a_child_told_to_stop_comes_back_every_time_and_is_never_left_alone() {
        fn told_to_stop() -> Option<process::Child> {
            process::Command::new("/bin/sh")
                .args(["-c", "kill -TERM $$"])
                .spawn()
                .ok()
        }
        let mut child = Child::new("shell", Policy::Important, told_to_stop);
        for _ in 0..3 * MAX_FAST_FAILURES {
            let status = child.process.as_mut().expect("it was started").wait();
            assert_eq!(status.unwrap().signal(), Some(libc::SIGTERM));
            assert!(child.supervise().is_ok());
            assert!(child.next_wakeup().unwrap() <= Instant::now() + ASKED_TO_STOP_DELAY);
            child.restart_after = Instant::now();
            assert!(child.supervise().is_ok());
        }
        assert_eq!(child.fast_failures, 0);

        // Being told to stop says nothing about earlier crashes, but a long
        // healthy run before it does.
        for (ran_for, failures_left) in [(Duration::ZERO, 4), (HEALTHY_RUNTIME, 0)] {
            child.fast_failures = 4;
            child.launched_at = Instant::now().checked_sub(ran_for).unwrap();
            child.process.as_mut().unwrap().wait().unwrap();
            assert!(child.supervise().is_ok());
            assert_eq!(child.fast_failures, failures_left);
            child.restart_after = Instant::now();
            assert!(child.supervise().is_ok());
        }
    }

    #[test]
    fn a_missing_optional_program_is_dropped_without_errors() {
        let mut child = Child::new("compositor", Policy::Optional, never_starts);
        assert!(child.given_up);
        for _ in 0..10 {
            assert!(child.supervise().is_ok());
        }
    }

    #[test]
    fn crash_loops_back_off_then_rest_for_the_cooldown_and_try_again() {
        let mut child = Child::new("shell", Policy::Important, exits_at_once);
        let mut errors = 0;
        for _ in 0..400 {
            child.restart_after = Instant::now();
            std::thread::sleep(Duration::from_millis(5));
            if child.supervise().is_err() {
                errors += 1;
                break;
            }
        }
        assert_eq!(errors, 1, "the rest is reported once");
        assert!(!child.given_up, "an Important child is not abandoned");
        let due = child.next_wakeup().expect("a retry is scheduled");
        assert!(due > Instant::now() + COOLDOWN - Duration::from_secs(5));
        // Until the cooldown ends, supervising neither errors nor restarts it.
        assert!(child.supervise().is_ok());
        assert!(child.process.is_none());
        // When it ends, the child is started again with a fresh failure count.
        child.restart_after = Instant::now();
        assert!(child.supervise().is_ok());
        assert!(child.process.is_some() || child.fast_failures > 0);
    }

    #[test]
    fn a_required_child_that_keeps_crashing_is_given_up_once() {
        let mut child = Child::new("Openbox", Policy::Required, exits_at_once);
        let mut errors = 0;
        for _ in 0..400 {
            child.restart_after = Instant::now();
            std::thread::sleep(Duration::from_millis(5));
            if child.supervise().is_err() {
                errors += 1;
            }
        }
        assert!(child.given_up);
        assert_eq!(errors, 1, "giving up must be reported exactly once");
    }

    #[test]
    fn a_required_child_that_exits_cleanly_ends_the_session() {
        let mut child = Child::new("Openbox", Policy::Required, exits_cleanly);
        let mut error = None;
        for _ in 0..200 {
            std::thread::sleep(Duration::from_millis(5));
            if let Err(reason) = child.supervise() {
                error = Some(reason);
                break;
            }
        }
        let error = error.expect("a clean exit must end the session");
        assert!(error.contains("exited normally"), "{error}");
        assert!(child.given_up);
        assert!(child.process.is_none());
        // Ending the session is reported once, not on every later poll.
        assert!(child.supervise().is_ok());
    }

    #[test]
    fn a_required_child_that_fails_is_still_restarted() {
        let mut child = Child::new("Openbox", Policy::Required, exits_at_once);
        let mut restarted = false;
        for _ in 0..200 {
            child.restart_after = Instant::now();
            std::thread::sleep(Duration::from_millis(5));
            assert!(child.supervise().is_ok());
            if child.fast_failures > 0 && child.process.is_some() {
                restarted = true;
                break;
            }
        }
        assert!(restarted, "the failed child was not restarted");
        assert!(!child.given_up);
        child.stop();
    }

    #[test]
    fn a_required_child_killed_by_a_signal_is_restarted_not_treated_as_logout() {
        // slopos-recovery stops Openbox with SIGKILL. A signal death is never a "normal"
        // exit, so the supervisor must restart the window manager, whatever status a
        // distribution's Openbox would have returned for SIGTERM (Arch returns 0, which
        // the supervisor treats as the user choosing Exit).
        let mut child = Child::new("Openbox", Policy::Required, runs);
        assert!(child.supervise().is_ok());
        let pid = child.process.as_ref().expect("started").id();
        // SAFETY: signalling a child process this test owns.
        assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
        let mut restarted = false;
        for _ in 0..400 {
            child.restart_after = Instant::now();
            std::thread::sleep(Duration::from_millis(5));
            assert!(
                child.supervise().is_ok(),
                "a killed WM must not end the session"
            );
            if child.process.as_ref().is_some_and(|p| p.id() != pid) {
                restarted = true;
                break;
            }
        }
        assert!(restarted, "the killed child was not restarted");
        assert!(!child.given_up);
        child.stop();
    }

    #[test]
    fn a_running_process_is_left_alone_and_stopped_cleanly() {
        let mut child = Child::new("wm", Policy::Required, runs);
        assert!(child.supervise().is_ok());
        assert_eq!(child.fast_failures, 0);
        child.stop();
        assert!(child.process.is_none());
    }
}
