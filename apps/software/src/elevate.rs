//! Software as the AUR helper's `sudo`.
//!
//! yay and paru put the sudo flags their user configured in front of the
//! command they elevate, and pkexec takes none of sudo's options. paru has no
//! way to clear them from the command line. So the helper runs this binary as
//! its `sudo`: options about prompting and the environment are dropped, ones
//! that change who or where the command runs are refused, and the command goes
//! to pkexec.

use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode};

/// Set for a helper run, so that this binary acts as the helper's `sudo`.
pub const AS_SUDO: &str = "SLOPOS_AUR_ELEVATE";

/// sudo's options that take a value, by letter and by name.
const SHORT_WITH_VALUE: &str = "ugphCrtDRTU";
const LONG_WITH_VALUE: [&str; 11] = [
    "--user",
    "--group",
    "--prompt",
    "--host",
    "--close-from",
    "--role",
    "--type",
    "--chdir",
    "--chroot",
    "--command-timeout",
    "--other-user",
];

/// Options that run the command as someone, or somewhere, else.
const REFUSED_SHORT: &str = "ugrtRDhUis";
const REFUSED_LONG: [&str; 10] = [
    "--user",
    "--group",
    "--role",
    "--type",
    "--chroot",
    "--chdir",
    "--host",
    "--other-user",
    "--login",
    "--shell",
];

/// What follows sudo's own options and `NAME=value` assignments in `args`:
/// the command to elevate. An option pkexec cannot honour is an error.
fn command(args: &[String]) -> Result<&[String], String> {
    let refused = |option: &str| {
        Err(format!(
            "pkexec cannot do what the sudo option {option} asks; \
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
            let name = arg.split('=').next().unwrap_or(arg);
            if REFUSED_LONG.contains(&name) {
                return refused(name);
            }
            LONG_WITH_VALUE.contains(&arg.as_str())
        } else if arg.starts_with('-') {
            // In `-np text` the value is the next word; in `-ptext` it is
            // attached.
            let mut takes_next = false;
            for (index, letter) in arg.char_indices().skip(1) {
                if REFUSED_SHORT.contains(letter) {
                    return refused(&format!("-{letter}"));
                }
                if SHORT_WITH_VALUE.contains(letter) {
                    takes_next = index + 1 == arg.len();
                    break;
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
        ] {
            assert!(
                command(&words(&format!("{options} pacman -S x"))).is_err(),
                "{options}"
            );
        }
    }
}
