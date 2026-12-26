//! Software as the AUR helper's `sudo`.
//!
//! yay and paru put the sudo flags their user configured in front of the
//! command they elevate, and pkexec takes none of sudo's options. paru has no
//! way to clear them from the command line. So the helper runs this binary as
//! its `sudo`: the options are dropped and the command goes to pkexec.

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

/// What follows sudo's own options in `args`: the command to elevate.
fn command(args: &[String]) -> &[String] {
    let mut at = 0;
    while let Some(arg) = args.get(at) {
        if arg == "--" {
            at += 1;
            break;
        }
        if !arg.starts_with('-') {
            break;
        }
        let takes_next = if arg.starts_with("--") {
            LONG_WITH_VALUE.contains(&arg.as_str())
        } else {
            // In `-nu root` the value is the next word; in `-uroot` it is
            // attached.
            arg.char_indices()
                .skip(1)
                .find(|(_, letter)| SHORT_WITH_VALUE.contains(*letter))
                .is_some_and(|(index, _)| index + 1 == arg.len())
        };
        at += if takes_next { 2 } else { 1 };
    }
    args.get(at..).unwrap_or_default()
}

/// Replace this process with `pkexec <command>`. Returns only on failure.
pub fn run(args: &[String]) -> ExitCode {
    let command = command(args);
    if command.is_empty() {
        eprintln!("slopos-software: there is no command to elevate");
        return ExitCode::FAILURE;
    }
    let error = Command::new("pkexec").args(command).exec();
    eprintln!("slopos-software: pkexec: {error}");
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::command;

    fn left(args: &str) -> String {
        let args: Vec<String> = args.split_whitespace().map(str::to_owned).collect();
        command(&args).join(" ")
    }

    #[test]
    fn sudo_options_and_their_values_are_dropped() {
        for options in [
            "",
            "-n",
            "-n -E -S",
            "-u root",
            "-uroot",
            "-nu root",
            "--user root",
            "--user=root",
            "-p prompt:",
            "--",
            "-n --",
        ] {
            assert_eq!(
                left(&format!("{options} pacman -S x")),
                "pacman -S x",
                "{options}"
            );
        }
        // The command's own options are its own.
        assert_eq!(left("-n pacman -u root"), "pacman -u root");
        assert_eq!(left("-n -u"), "");
        assert_eq!(left("-n"), "");
    }
}
