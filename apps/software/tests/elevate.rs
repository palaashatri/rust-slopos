//! The AUR helper is given Software's own binary as its `sudo`, so that
//! whatever sudo options the user configured never reach pkexec.

use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn run_as_the_helpers_sudo_it_hands_only_the_command_to_pkexec() {
    let dir = tempfile::tempdir().unwrap();
    let pkexec = dir.path().join("pkexec");
    std::fs::write(&pkexec, "#!/bin/sh\necho \"$*\"\n").unwrap();
    std::fs::set_permissions(&pkexec, std::fs::Permissions::from_mode(0o755)).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_slopos-software"))
        .args(["-n", "FOO=bar", "pacman", "-U", "--needed", "x.pkg"])
        .env("SLOPOS_AUR_ELEVATE", "1")
        .env("PATH", dir.path())
        .env_remove("DISPLAY")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "--keep-cwd pacman -U --needed x.pkg\n"
    );
}
