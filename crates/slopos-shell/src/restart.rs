//! Starting a part of the shell again when it ends, with the same backoff the
//! session uses for whole programs.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

/// A part that ran this long was healthy; its next failure is a first one.
const HEALTHY: Duration = Duration::from_secs(30);
/// Quick failures in a row before the part is left alone for a while.
const MAX_QUICK_FAILURES: u32 = 5;
/// How long it is then left alone. Matches the session's own policy.
const COOLDOWN: Duration = Duration::from_secs(300);

/// Run `run` for as long as the program lives, starting it again whenever it
/// ends: a lost X connection, a closed window or a panic. `name` is how the
/// log calls it.
pub fn keep_running(name: &str, run: impl Fn() -> Result<(), String>) {
    let mut failures = 0;
    loop {
        let started = Instant::now();
        // What `run` owns is dropped whole when it unwinds, and what it shares
        // with the rest of the shell is behind locks that tolerate a panic.
        let reason = match catch_unwind(AssertUnwindSafe(&run)) {
            Ok(Ok(())) => "ended".to_owned(),
            Ok(Err(error)) => format!("stopped: {error}"),
            Err(_) => "crashed".to_owned(),
        };
        if started.elapsed() >= HEALTHY {
            failures = 0;
        }
        let delay = restart_delay(&mut failures);
        log::warn!("{name} {reason}; starting it again in {delay:?}");
        std::thread::sleep(delay);
    }
}

/// How long to wait after one more failure. Quick failures wait longer each
/// time; after [`MAX_QUICK_FAILURES`] the part rests and the count starts over.
fn restart_delay(failures: &mut u32) -> Duration {
    *failures += 1;
    if *failures >= MAX_QUICK_FAILURES {
        *failures = 0;
        return COOLDOWN;
    }
    Duration::from_millis(250 << (*failures).min(4))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_failures_back_off_then_rest_and_get_new_attempts() {
        let mut failures = 0;
        let delays: Vec<Duration> = (0..6).map(|_| restart_delay(&mut failures)).collect();
        let millis = Duration::from_millis;
        assert_eq!(
            delays,
            [
                millis(500),
                millis(1000),
                millis(2000),
                millis(4000),
                COOLDOWN,
                millis(500)
            ]
        );
    }

    #[test]
    fn a_part_that_panics_is_started_again_and_the_program_lives_on() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let (sender, receiver) = std::sync::mpsc::channel();
        let runs = AtomicU32::new(0);
        std::thread::spawn(move || {
            keep_running("the test part", || {
                let run = runs.fetch_add(1, Ordering::SeqCst);
                sender.send(run).unwrap();
                assert_ne!(run, 0, "the first run crashes on purpose");
                loop {
                    std::thread::park();
                }
            })
        });
        let wait = Duration::from_secs(10);
        assert_eq!(receiver.recv_timeout(wait), Ok(0));
        assert_eq!(receiver.recv_timeout(wait), Ok(1));
    }
}
