//! Software as the AUR helper's `sudo`.
//!
//! yay and paru put the sudo flags their user configured in front of the
//! command they elevate, and pkexec takes none of sudo's options. paru has no
//! way to clear them from the command line. So the helper runs this binary as
//! its `sudo`: options about prompting and the environment are dropped, any
//! other is refused, and the command goes to pkexec.

use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode};

/// Set for a helper run, so that this binary acts as the helper's `sudo`.
pub const AS_SUDO: &str = "SLOPOS_AUR_ELEVATE";

/// sudo's options about prompting and the environment, which can be dropped:
/// letters taking no value, letters taking one, and the long forms of each.
const SHORT_DROPPED: &str = "nSEHAB";
const SHORT_DROPPED_WITH_VALUE: &str = "p";
const LONG_DROPPED: [&str; 6] = [
    "--non-interactive",
    "--stdin",
    "--preserve-env",
    "--set-home",
    "--askpass",
    "--bell",
];
const LONG_DROPPED_WITH_VALUE: [&str; 1] = ["--prompt"];

/// What follows sudo's own options and `NAME=value` assignments in `args`:
/// the command to elevate. Any option not listed above, an abbreviation
/// included, is an error: it may change who, where or for how long the command
/// runs, which pkexec cannot do.
fn command(args: &[String]) -> Result<&[String], String> {
    let refused = |option: &str| {
        Err(format!(
            "pkexec cannot do what the sudo option {option} may ask; \
             remove it from the AUR helper's sudo flags"
        ))
    };
    let mut at = 0;
    while let Some(arg) = args.get(at) {
        if arg == "--" {
            at += 1;
            break;
        }
        let takes_next = if arg.starts_with("--") {
            let (name, value) = match arg.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (arg.as_str(), None),
            };
            if LONG_DROPPED_WITH_VALUE.contains(&name) {
                value.is_none()
            } else if LONG_DROPPED.contains(&name) && (value.is_none() || name == "--preserve-env")
            {
                false
            } else {
                return refused(arg);
            }
        } else if arg.len() > 1 && arg.starts_with('-') {
            // In `-np text` the value is the next word; in `-ptext` it is
            // attached.
            let mut takes_next = false;
            for (index, letter) in arg.char_indices().skip(1) {
                if SHORT_DROPPED_WITH_VALUE.contains(letter) {
                    takes_next = index + 1 == arg.len();
                    break;
                }
                if !SHORT_DROPPED.contains(letter) {
                    return refused(&format!("-{letter}"));
                }
            }
            takes_next
        } else if arg.contains('=') {
            false
        } else {
            break;
        };
        at += if takes_next { 2 } else { 1 };
    }
    Ok(args.get(at..).unwrap_or_default())
}

/// Replace this process with `pkexec <command>`. Returns only on failure.
/// The working directory is kept, so a relative path in the command still
/// names the same file.
pub fn run(args: &[String]) -> ExitCode {
    let command = match command(args) {
        Ok([]) => Err("there is no command to elevate".to_owned()),
        command => command,
    };
    let command = match command {
        Ok(command) => command,
        Err(error) => {
            eprintln!("slopos-software: {error}");
            return ExitCode::FAILURE;
        }
    };
    let error = Command::new("pkexec")
        .arg("--keep-cwd")
        .args(command)
        .exec();
    eprintln!("slopos-software: pkexec: {error}");
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::command;

    fn words(args: &str) -> Vec<String> {
        args.split_whitespace().map(str::to_owned).collect()
    }

    fn left(args: &str) -> String {
        command(&words(args)).unwrap().join(" ")
    }

    #[test]
    fn sudo_options_and_assignments_are_dropped() {
        for options in [
            "",
            "-n",
            "-n -E -S",
            "-p prompt:",
            "-np prompt:",
            "--prompt=x",
            "--",
            "-n --",
            "FOO=bar",
            "-n FOO=bar BAZ=",
        ] {
            assert_eq!(
                left(&format!("{options} pacman -S x")),
                "pacman -S x",
                "{options}"
            );
        }
        // The command's own options and assignments are its own.
        assert_eq!(left("-n pacman -u root A=b"), "pacman -u root A=b");
        assert_eq!(left("-n"), "");
    }

    /// pkexec cannot do these, and running the command without them would run
    /// it as someone, or somewhere, the user did not ask for.
    #[test]
    fn a_lone_dash_is_the_command_and_an_environment_list_is_dropped() {
        let args = |line: &str| -> Vec<String> { line.split(' ').map(String::from).collect() };
        assert_eq!(command(&args("-n - x")).unwrap(), args("- x"));
        assert_eq!(
            command(&args("--preserve-env=PATH pacman")).unwrap(),
            args("pacman")
        );
    }

    #[test]
    fn options_that_change_who_or_where_are_refused() {
        for options in [
            "-u builder",
            "-ubuilder",
            "-nu builder",
            "--user builder",
            "--user=builder",
            "-g wheel",
            "-R /mnt",
            "--chroot=/mnt",
            "-D /tmp",
            "-i",
            "-ns",
            "--login",
            "-h other",
            // Abbreviations sudo accepts, and anything not known to be safe to
            // drop.
            "--us=builder",
            "--prom text",
            "-T 60",
            "--command-timeout=60",
            "-P",
            "--preserve-groups",
            "-b",
            "--made-up",
            "--non-interactive=yes",
            // Not reusing or keeping a password: polkit's policy decides that.
            "-k",
            "-nN",
            "--reset-timestamp",
            "--no-update",
            // Which descriptors stay open: pkexec has no such setting.
            "-C 5",
            "-nC 5",
            "--close-from=5",
        ] {
            assert!(
                command(&words(&format!("{options} pacman -S x"))).is_err(),
                "{options}"
            );
        }
    }
}
