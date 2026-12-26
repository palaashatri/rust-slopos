//! Starting a tool for a search or an install, and stopping it on request.
//!
//! The child's stdout and stderr are read on two scoped threads that hand
//! each line to the caller as it arrives, so nothing polls. [`Cancel::cancel`]
//! kills the child and what it started; the readers then reach end of file and
//! the run reports
//! [`CANCELLED`] instead of an exit status. A child that finished on its own,
//! or whose kill failed, reports its real exit status.

use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Mutex, MutexGuard, PoisonError};
use std::thread;

/// The error text for a run that was cancelled.
pub const CANCELLED: &str = "cancelled";

/// The error when the child was stopped but a step it had started as another
/// user could not be: what that step did is unknown.
pub const OUTLIVED: &str = "cancelled while a step was running as administrator";

/// Stops one running child. The window keeps one per job and the worker
/// thread runs the job with it.
#[derive(Default)]
pub struct Cancel {
    cancelled: AtomicBool,
    /// Set once a kill was delivered to the child.
    killed: AtomicBool,
    /// Set once the caller has committed to a step that must finish; cancel is
    /// refused from then on.
    locked: AtomicBool,
    /// Serialises [`Cancel::cancel`] and [`Cancel::lock`], so a cancel is either
    /// accepted before the lock (and stops the step) or refused after it.
    gate: Mutex<()>,
    /// How many children have been spawned under this cancel. A caller compares
    /// it before and after a step to learn whether that step's command started.
    spawns: AtomicU64,
    child: Mutex<Option<Child>>,
    /// Set when the group held another user's process at the kill.
    outlived: AtomicBool,
    /// Stands in for this process's user in a test.
    #[cfg(test)]
    own_uid: Option<u32>,
}

/// The error when a cancel arrives after [`Cancel::lock`].
pub const LOCKED: &str = "the last step has started and cannot be stopped; setup will finish";

impl Cancel {
    /// Mark the run cancelled and kill its child if it has started. A cancel
    /// that arrives before the spawn is honoured as soon as the child exists.
    /// An error means the child could not be killed: it may still be running,
    /// and the run reports its real outcome when it ends. After [`Cancel::lock`]
    /// a cancel is refused with [`LOCKED`] and changes nothing.
    pub fn cancel(&self) -> Result<(), String> {
        let _gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        if self.locked.load(Ordering::SeqCst) {
            return Err(LOCKED.to_owned());
        }
        self.cancelled.store(true, Ordering::SeqCst);
        match self.slot().as_mut() {
            Some(child) => self.kill(child),
            None => Ok(()),
        }
    }

    /// Refuse any further cancel: the caller is about to run a step that must
    /// finish once it starts. Returns false, locking nothing, when a cancel was
    /// already accepted: the step must then not start.
    #[must_use]
    pub fn lock(&self) -> bool {
        let _gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        if self.cancelled.load(Ordering::SeqCst) {
            return false;
        }
        self.locked.store(true, Ordering::SeqCst);
        true
    }

    /// How many children have been spawned so far under this cancel.
    pub fn spawn_count(&self) -> u64 {
        self.spawns.load(Ordering::SeqCst)
    }

    fn kill(&self, child: &mut Child) -> Result<(), String> {
        self.kill_seen_by(child, self.own_uid())
    }

    fn kill_seen_by(&self, child: &mut Child, uid: u32) -> Result<(), String> {
        // Looked at before the kill, while every process is still there.
        let outlived = holds_another_users(child.id(), uid);
        kill_group(child.id())
            .map_err(|error| format!("Could not stop the running command: {error}"))?;
        // Kept: a later Cancel finds the step already gone.
        self.outlived.fetch_or(outlived, Ordering::SeqCst);
        self.killed.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn own_uid(&self) -> u32 {
        #[cfg(test)]
        if let Some(uid) = self.own_uid {
            return uid;
        }
        // SAFETY: getuid takes nothing and cannot fail.
        unsafe { libc::getuid() }
    }

    #[cfg(test)]
    fn own_uid_really(&self) -> u32 {
        // SAFETY: getuid takes nothing and cannot fail.
        unsafe { libc::getuid() }
    }

    /// Kill again as `uid`, as a later Cancel would.
    #[cfg(test)]
    fn cancel_as(&self, uid: u32) {
        if let Some(child) = self.slot().as_mut() {
            self.kill_seen_by(child, uid).unwrap();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    fn slot(&self) -> MutexGuard<'_, Option<Child>> {
        self.child.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Kill the group a running child leads: itself and everything it started that
/// this user may signal. A pkexec still waiting at its password dialog is one;
/// a command already running as root is not.
fn kill_group(leader: u32) -> std::io::Result<()> {
    let group = libc::pid_t::try_from(leader).map_err(std::io::Error::other)?;
    // SAFETY: killpg takes no pointers. The leader has not been waited for, so
    // its number cannot name another group yet.
    if unsafe { libc::killpg(group, libc::SIGKILL) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Whether a process of `group` has a real user id other than `uid`: one this
/// user cannot signal, such as a command pkexec has already started as root.
/// A pkexec still at its dialog keeps the user's real id and does not count.
fn holds_another_users(group: u32, uid: u32) -> bool {
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return false;
    };
    processes.flatten().any(|entry| {
        let read = |name: &str| std::fs::read_to_string(entry.path().join(name)).ok();
        // `pid (name) state ppid pgrp …`; the name may hold spaces.
        let in_group = read("stat").is_some_and(|stat| {
            stat.rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().nth(2)?.parse().ok())
                == Some(group)
        });
        in_group
            && read("status").is_some_and(|status| {
                status
                    .lines()
                    .find_map(|line| line.strip_prefix("Uid:"))
                    .and_then(|ids| ids.split_whitespace().next()?.parse().ok())
                    .is_some_and(|real: u32| real != uid)
            })
    })
}

/// Which pipe a line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Out,
    Err,
}

/// Run `argv` with `env` added to the environment. `argv[0]` is looked up on
/// `PATH`; the arguments are never passed through a shell. Stdin is closed.
/// Each output line goes to `on_line` as it arrives. Returns the exit status,
/// or [`CANCELLED`] when [`Cancel::cancel`] was called during the run.
pub fn run(
    argv: &[String],
    env: &[(&str, &str)],
    cancel: &Cancel,
    on_line: &mut dyn FnMut(Stream, &str),
) -> Result<ExitStatus, String> {
    let Some((program, args)) = argv.split_first() else {
        return Err("there is no command to run".into());
    };
    if cancel.is_cancelled() {
        return Err(CANCELLED.into());
    }
    let path = slopos_core::process::resolve_program(program)
        .ok_or_else(|| format!("{program} not found"))?;
    let mut child = Command::new(path)
        .args(args)
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own group, so that a cancel reaches what it starts as well.
        .process_group(0)
        .spawn()
        .map_err(|error| format!("{program}: {error}"))?;
    cancel.spawns.fetch_add(1, Ordering::SeqCst);
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    {
        // Register the child under the lock and check the flag there, so a
        // cancel that raced the spawn still kills it. If that kill fails the
        // child runs to its own end, and its real status is returned below.
        let mut slot = cancel.slot();
        if cancel.is_cancelled() {
            // A failed stop is reported at once on the output stream. The run
            // keeps draining and waits for the child's real exit status.
            if let Err(error) = cancel.kill(&mut child) {
                on_line(Stream::Err, &error);
            }
        }
        *slot = Some(child);
    }

    let (sender, lines) = mpsc::channel::<(Stream, String)>();
    thread::scope(|scope| {
        if let Some(pipe) = stdout {
            let sender = sender.clone();
            scope.spawn(move || pump(pipe, Stream::Out, &sender));
        }
        if let Some(pipe) = stderr {
            let sender = sender.clone();
            scope.spawn(move || pump(pipe, Stream::Err, &sender));
        }
        drop(sender);
        // Ends once both pipes have reached end of file.
        for (stream, line) in lines {
            on_line(stream, &line);
        }
    });

    // Take the child out before waiting, so a cancel never blocks on it.
    let child = cancel.slot().take();
    let mut child = child.ok_or_else(|| format!("{program}: the process was not registered"))?;
    let status = child
        .wait()
        .map_err(|error| format!("{program}: {error}"))?;
    // Only a child that our kill ended is reported as cancelled. One that
    // finished on its own keeps its real status, even when a cancel came too
    // late to stop it.
    if cancel.killed.load(Ordering::SeqCst) && status.code().is_none() {
        return Err(if cancel.outlived.load(Ordering::SeqCst) {
            OUTLIVED.into()
        } else {
            CANCELLED.into()
        });
    }
    Ok(status)
}

/// Send each line of `pipe` until end of file. Progress output ends its lines
/// with carriage returns, so only the last piece of each line is kept.
fn pump(pipe: impl Read, stream: Stream, sender: &mpsc::Sender<(Stream, String)>) {
    let mut reader = BufReader::new(pipe);
    let mut raw = Vec::new();
    loop {
        raw.clear();
        match reader.read_until(b'\n', &mut raw) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let text = String::from_utf8_lossy(&raw);
        let line = text
            .trim_end_matches(['\r', '\n'])
            .rsplit('\r')
            .next()
            .unwrap_or("");
        if sender.send((stream, line.to_owned())).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_owned()).collect()
    }

    #[test]
    fn output_lines_are_passed_on_by_stream_with_the_exit_status() {
        let cancel = Cancel::default();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let status = run(
            &argv(&[
                "sh",
                "-c",
                "echo one; echo two >&2; printf 'a\\rb\\n'; exit 3",
            ]),
            &[("SLOPOS_TEST", "1")],
            &cancel,
            &mut |stream, line| match stream {
                Stream::Out => out.push(line.to_owned()),
                Stream::Err => err.push(line.to_owned()),
            },
        )
        .unwrap();
        assert_eq!(status.code(), Some(3));
        assert_eq!(out, ["one", "b"], "a carriage return keeps the last piece");
        assert_eq!(err, ["two"]);
    }

    #[test]
    fn a_missing_program_is_named() {
        let cancel = Cancel::default();
        let error = run(
            &argv(&["slopos-no-such-tool-xyz"]),
            &[],
            &cancel,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(error, "slopos-no-such-tool-xyz not found");
        assert!(run(&[], &[], &cancel, &mut |_, _| {}).is_err());
    }

    #[test]
    fn cancelling_stops_the_child_promptly() {
        let cancel = std::sync::Arc::new(Cancel::default());
        let stopper = cancel.clone();
        let started = Instant::now();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            stopper.cancel().unwrap();
        });
        let result = run(&argv(&["sleep", "30"]), &[], &cancel, &mut |_, _| {});
        canceller.join().unwrap();
        assert_eq!(result, Err(CANCELLED.to_owned()));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the child was not killed"
        );
    }

    /// A helper's own child, such as a pkexec waiting at its dialog, holds the
    /// output open and must not outlive the cancel.
    #[test]
    fn cancelling_stops_what_the_child_started_too() {
        let cancel = std::sync::Arc::new(Cancel::default());
        let stopper = cancel.clone();
        let started = Instant::now();
        let result = run(
            &argv(&["sh", "-c", "sleep 30 & echo up; wait"]),
            &[],
            &cancel,
            &mut |_, _| stopper.cancel().unwrap(),
        );
        assert_eq!(result, Err(CANCELLED.to_owned()));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "a grandchild kept running"
        );
    }

    /// A step running as another user cannot be signalled, so the run must not
    /// claim the whole thing was stopped. Tests cannot start such a process
    /// without root, so the run is told it is someone else instead.
    #[test]
    fn a_step_out_of_reach_is_not_reported_as_cancelled() {
        let cancel = std::sync::Arc::new(Cancel {
            own_uid: Some(u32::MAX),
            ..Cancel::default()
        });
        let stopper = cancel.clone();
        let result = run(
            &argv(&["sh", "-c", "sleep 30 & echo up; wait"]),
            &[],
            &cancel,
            &mut |_, _| {
                stopper.cancel().unwrap();
                // A second Cancel, after the step has gone, sees nothing.
                stopper.cancel_as(stopper.own_uid_really());
            },
        );
        assert_eq!(result, Err(OUTLIVED.to_owned()));
    }

    #[test]
    fn a_child_that_dies_on_its_own_is_not_reported_as_cancelled() {
        let cancel = Cancel::default();
        let status = run(
            &argv(&["sh", "-c", "kill -KILL $$"]),
            &[],
            &cancel,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(status.code(), None, "it was stopped by a signal");
        assert!(cancel.cancel().is_ok(), "an idle cancel is fine");
    }

    #[test]
    fn a_cancel_before_the_run_starts_nothing() {
        let cancel = Cancel::default();
        cancel.cancel().unwrap();
        assert_eq!(
            run(&argv(&["sleep", "30"]), &[], &cancel, &mut |_, _| {}),
            Err(CANCELLED.to_owned())
        );
    }

    #[test]
    fn a_cancel_before_the_spawn_starts_no_command() {
        let cancel = Cancel::default();
        cancel.cancel().unwrap();
        let before = cancel.spawn_count();
        let result = run(&["true".to_owned()], &[], &cancel, &mut |_, _| {});
        assert_eq!(result, Err(CANCELLED.to_owned()));
        assert_eq!(cancel.spawn_count(), before, "no child was spawned");
    }

    #[test]
    fn a_cancel_accepted_before_the_lock_stops_the_step_from_starting() {
        let cancel = Cancel::default();
        cancel.cancel().unwrap();
        assert!(!cancel.lock(), "the lock is not taken after a cancel");
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn a_locked_step_refuses_cancel_and_finishes() {
        let cancel = Cancel::default();
        assert!(cancel.lock(), "nothing was cancelled, so the lock is taken");
        assert_eq!(cancel.cancel(), Err(LOCKED.to_owned()));
        assert!(!cancel.is_cancelled(), "a refused cancel changes nothing");
        let status = run(&["true".to_owned()], &[], &cancel, &mut |_, _| {});
        assert!(
            status.is_ok(),
            "the locked command runs to its end: {status:?}"
        );
    }
}
