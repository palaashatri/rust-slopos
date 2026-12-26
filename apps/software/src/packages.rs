//! Install commands for the native, Flatpak, Snap and AUR sources.
//!
//! Each command is built by a pure function that returns argv, so the
//! arguments can be tested without running anything. No shell is involved,
//! and a package name is accepted only if it cannot be read as an option.
//!
//! Who asks for authority:
//! - native (apt, dnf, pacman) and Snap run through `pkexec`, because they
//!   change the whole system and need root;
//! - Flatpak runs as the user and lets flatpak itself ask through polkit for
//!   a system install;
//! - AUR helpers refuse to run as root, so they run as the user and call
//!   sudo themselves.

use crate::run::{self, Cancel, Stream};
use crate::sources::{Family, Source, Status, FLATHUB};
use std::path::{Path, PathBuf};

/// Where the Flathub remote is downloaded from.
pub const FLATHUB_URL: &str = "https://dl.flathub.org/repo/flathub.flatpakrepo";

/// Longest package name accepted.
const MAX_NAME: usize = 255;

/// Accept a name a source reports: an ASCII letter or digit first, then
/// letters, digits and `+ . _ -`, not ending in `-`. A leading dash can never reach the tool.
pub fn validate_name(name: &str) -> Result<&str, String> {
    let first_ok = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    let rest_ok = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '_' | '-'));
    // apt reads `name-` as "remove name" and `name+` as "install name", so a
    // trailing dash would turn an install into a removal.
    if first_ok && rest_ok && !name.ends_with('-') && name.len() <= MAX_NAME {
        Ok(name)
    } else {
        Err(format!(
            "“{name}” is not a package name that can be installed."
        ))
    }
}

/// Tools an install needs besides the tab's own search tool.
pub fn extra_tools(source: Source) -> &'static [&'static str] {
    match source {
        // The AUR helper runs as the user and calls pkexec for pacman.
        Source::Native | Source::Snap | Source::Aur => &["pkexec"],
        Source::Flatpak | Source::Slopos | Source::Sources => &[],
    }
}

/// The install command for `name` from `source`. `family` is the native
/// package manager; `program` is the AUR helper (yay or paru) for AUR.
pub fn install_argv(
    source: Source,
    family: Option<Family>,
    program: &str,
    name: &str,
) -> Result<Vec<String>, String> {
    let name = validate_name(name)?;
    let argv: Vec<&str> = match source {
        Source::Native => match family {
            Some(Family::Apt) => vec![
                "pkexec",
                "env",
                "DEBIAN_FRONTEND=noninteractive",
                "apt-get",
                "install",
                "-y",
                name,
            ],
            Some(Family::Dnf) => vec!["pkexec", "dnf", "install", "-y", name],
            // Installing one package without a full sync is a partial
            // upgrade on Arch; the user should run a full upgrade first.
            Some(Family::Pacman) => {
                vec!["pkexec", "pacman", "-S", "--needed", "--noconfirm", name]
            }
            None => return Err("unavailable: no native package manager".into()),
        },
        Source::Flatpak => vec!["flatpak", "install", "--noninteractive", "-y", name],
        Source::Snap => vec!["pkexec", "snap", "install", name],
        Source::Aur => match program {
            // There is no terminal for sudo to ask in, so the helper elevates
            // with pkexec and the session's password dialog answers. A "sudo
            // loop" turned on in the user's settings would run `pkexec -v`
            // forever, so it is turned off for this run.
            "yay" => vec![
                program,
                "-S",
                "--needed",
                "--noconfirm",
                "--sudo",
                "pkexec",
                // Flags set for sudo would reach pkexec, which takes none of
                // them. paru's are handled by `keep_configured_sudo`.
                "--sudoflags=",
                "--sudoloop=false",
                name,
            ],
            "paru" => vec![
                program,
                "-S",
                "--needed",
                "--noconfirm",
                "--sudo",
                "pkexec",
                "--nosudoloop",
                name,
            ],
            other => return Err(format!("unavailable: {other} is not an AUR helper")),
        },
        Source::Slopos => return Err("the SLOPOS catalogue installs its own signed entries".into()),
        Source::Sources => return Err("the Sources tab has nothing to install".into()),
    };
    Ok(argv.into_iter().map(str::to_owned).collect())
}

/// paru adds `--sudoflags` to the configured ones and has no way to clear
/// them, and pkexec takes none of sudo's options. A user whose paru config
/// sets them keeps their own sudo setup.
fn keep_configured_sudo(mut argv: Vec<String>, configs: &[PathBuf]) -> Vec<String> {
    let paru = argv
        .first()
        .and_then(|program| Path::new(program).file_name());
    if paru.is_some_and(|name| name == "paru") {
        let mut set = false;
        for config in configs {
            read_sudo_flags(config, &mut Vec::new(), &mut set);
        }
        // `--sudo pkexec --nosudoloop`, by position: a package may have
        // any of these names.
        if let Some(at) = argv.iter().position(|arg| arg == "--sudo").filter(|_| set) {
            argv.drain(at..at + 3);
        }
    }
    argv
}

/// Whether `SudoFlags` is set after reading `path` and what it includes. As in
/// paru, a later empty assignment clears the earlier ones.
fn read_sudo_flags(path: &Path, reading: &mut Vec<PathBuf>, set: &mut bool) {
    let file = path.canonicalize().unwrap_or_else(|_| path.into());
    // A file that includes itself, directly or not, is read once.
    if reading.contains(&file) {
        return;
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    reading.push(file);
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "SudoFlags" => *set = !value.trim().is_empty(),
            "Include" => read_sudo_flags(Path::new(value.trim()), reading, set),
            _ => {}
        }
    }
    reading.pop();
}

/// The config files paru reads: `PARU_CONF` alone when it is set, else the
/// system file and then the user's.
fn paru_configs() -> Vec<PathBuf> {
    if let Some(path) = std::env::var_os("PARU_CONF") {
        return vec![path.into()];
    }
    let user = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
    std::iter::once(PathBuf::from("/etc/paru.conf"))
        .chain(user.map(|dir| dir.join("paru/paru.conf")))
        .collect()
}

/// The line a setup step prints when the change it would make is already in
/// place. Such a step changes nothing, so the setup does not record it and its
/// undo never removes what was there before the attempt.
pub const ALREADY_IN_PLACE: &str = "Already in place: this step changed nothing.";

/// A change one Flatpak setup step made to the machine. The setup records one
/// for each step that succeeds, so a failed or cancelled attempt undoes exactly
/// what it changed and nothing that was there before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// The attempt installed Flatpak with the native manager `family`.
    FlatpakInstalled(Family),
    /// The attempt added the Flathub remote.
    FlathubAdded,
}

impl Change {
    /// The report's words once the step has finished.
    pub fn done(self) -> &'static str {
        match self {
            Change::FlatpakInstalled(_) => "Flatpak installed",
            Change::FlathubAdded => "Flathub added",
        }
    }

    /// The report's words once its undo has finished.
    pub fn undone(self) -> &'static str {
        match self {
            // apt-get remove leaves the dependencies the install brought in.
            Change::FlatpakInstalled(Family::Apt) => {
                "Flatpak removed (packages installed with it may remain)"
            }
            Change::FlatpakInstalled(_) => "Flatpak removed",
            Change::FlathubAdded => "Flathub removed",
        }
    }

    /// The report's words when the step found the change already in place.
    pub fn already_in_place(self) -> &'static str {
        match self {
            Change::FlatpakInstalled(_) => "Flatpak was already installed",
            Change::FlathubAdded => "Flathub was already configured",
        }
    }
}

/// One step of the Flatpak setup: the change it makes and its command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupStep {
    pub change: Change,
    pub argv: Vec<String>,
}

/// The commands that make Flatpak ready: install it when it is missing, then
/// add the Flathub remote when it is not configured. Empty when both are in
/// place. Installing needs a native manager and its install program; every
/// step asks for authority through `pkexec`, so the command fails cleanly
/// when that is missing.
pub fn flatpak_setup_steps(
    family: Option<Family>,
    status: &Status,
    tool_present: &dyn Fn(&str) -> bool,
) -> Result<Vec<SetupStep>, String> {
    let mut steps = Vec::new();
    if !status.flatpak_installed {
        let family =
            family.ok_or("unavailable: no apt, dnf or pacman found to install Flatpak with")?;
        if !tool_present(family.install_tool()) {
            return Err(format!("unavailable: {} not found", family.install_tool()));
        }
        steps.push(SetupStep {
            change: Change::FlatpakInstalled(family),
            argv: flatpak_install_argv(family),
        });
    }
    if !status.flathub {
        steps.push(SetupStep {
            change: Change::FlathubAdded,
            argv: flathub_add_argv(),
        });
    }
    if !steps.is_empty() {
        for tool in extra_tools(Source::Native) {
            if !tool_present(tool) {
                return Err(format!("unavailable: {tool} not found"));
            }
        }
    }
    Ok(steps)
}

/// The command that undoes one [`Change`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoStep {
    pub change: Change,
    pub argv: Vec<String>,
}

/// The undo commands for the changes an attempt made, last change first, so
/// the remote goes before the Flatpak it was added to. Only changes in
/// `completed` are undone: anything that existed before the attempt is never
/// recorded, so it is never removed.
pub fn rollback_steps(completed: &[Change]) -> Vec<UndoStep> {
    completed
        .iter()
        .rev()
        .map(|&change| UndoStep {
            change,
            argv: undo_argv(change),
        })
        .collect()
}

fn undo_argv(change: Change) -> Vec<String> {
    match change {
        Change::FlatpakInstalled(family) => remove_flatpak_argv(family),
        Change::FlathubAdded => flathub_undo_argv(),
    }
}

/// The script that removes the Flathub remote. It succeeds when the remote is
/// absent, so a failed add that wrote nothing does not stop the rollback. It
/// names only the Flathub remote.
pub const FLATHUB_UNDO_SCRIPT: &str = r#"names=$(flatpak remote-list --system --columns=name) || exit 1; printf '%s\n' "$names" | grep -qx flathub || exit 0; exec flatpak remote-delete --system flathub"#;

fn flathub_undo_argv() -> Vec<String> {
    ["pkexec", "sh", "-c", FLATHUB_UNDO_SCRIPT, "flathub-undo"]
        .map(str::to_owned)
        .to_vec()
}

/// The command that adds the Flathub remote, as root through `pkexec`. It
/// checks the system remotes first. A remote that is already there is left
/// alone, and the command prints [`ALREADY_IN_PLACE`]. A failed listing stops
/// the command before anything is added.
fn flathub_add_argv() -> Vec<String> {
    let script = format!(
        "names=$(flatpak remote-list --system --columns=name) || exit 1; \
         if printf '%s\\n' \"$names\" | grep -qx {FLATHUB}; then echo '{ALREADY_IN_PLACE}'; exit 0; fi; \
         exec flatpak remote-add --if-not-exists {FLATHUB} {FLATHUB_URL}"
    );
    ["pkexec", "sh", "-c", script.as_str(), "flathub-add"]
        .map(str::to_owned)
        .to_vec()
}

/// The command that installs Flatpak with `family`'s manager, as root through
/// `pkexec`. It first checks whether Flatpak is already installed. If it is, the
/// command prints [`ALREADY_IN_PLACE`] and changes nothing, so the setup never
/// records an install it did not make.
fn flatpak_install_argv(family: Family) -> Vec<String> {
    let (present, install) = match family {
        Family::Apt => (
            // The status field, which is `installed` whatever the requested
            // selection says; `config-files` is not installed. Exit 1 means the
            // package is unknown; any other failure stops the install.
            "st=$(dpkg-query -W -f='${db:Status-Status}' flatpak 2>/dev/null); rc=$?; [ $rc -gt 1 ] && exit 1; [ \"$st\" = installed ]",
            "env DEBIAN_FRONTEND=noninteractive apt-get install -y flatpak",
        ),
        Family::Dnf => (
            "rpm -q flatpak >/dev/null 2>&1; rc=$?; [ $rc -gt 1 ] && exit 1; [ $rc -eq 0 ]",
            "dnf install -y flatpak",
        ),
        Family::Pacman => (
            "pacman -Q flatpak >/dev/null 2>&1; rc=$?; [ $rc -gt 1 ] && exit 1; [ $rc -eq 0 ]",
            "pacman -S --needed --noconfirm flatpak",
        ),
    };
    let script = format!("{present} && {{ echo '{ALREADY_IN_PLACE}'; exit 0; }}; exec {install}");
    ["pkexec", "sh", "-c", script.as_str(), "flatpak-install"]
        .map(str::to_owned)
        .to_vec()
}

/// The command that removes the Flatpak `family`'s manager installed, through
/// `pkexec` like the install.
pub fn remove_flatpak_argv(family: Family) -> Vec<String> {
    // An install that failed before it wrote anything has nothing to remove, so the
    // removal succeeds when the package is absent. --noautoremove keeps dependencies
    // that were already installed.
    let script = match family {
        // dpkg exits 1 only when the package is not installed. Any other status (a
        // locked database, say) stops the undo, and its diagnostic stays on stderr.
        // Exit 1 from the query means the package is absent. Any other failure
        // stops the undo rather than being read as "already removed".
        Family::Apt => {
            r#"st=$(dpkg-query -W -f='${db:Status-Status}' flatpak 2>/dev/null); rc=$?; [ $rc -gt 1 ] && exit $rc; case "$st" in installed|half-configured|half-installed|unpacked|triggers-awaited|triggers-pending) ;; *) exit 0;; esac; exec env DEBIAN_FRONTEND=noninteractive apt-get remove -y flatpak"#
        }
        Family::Dnf => {
            "rpm -q flatpak >/dev/null 2>&1; rc=$?; [ $rc -eq 1 ] && exit 0; [ $rc -eq 0 ] || exit $rc; exec dnf remove -y --noautoremove flatpak"
        }
        Family::Pacman => {
            "pacman -Q flatpak >/dev/null 2>&1; rc=$?; [ $rc -eq 1 ] && exit 0; [ $rc -eq 0 ] || exit $rc; exec pacman -R --noconfirm flatpak"
        }
    };
    ["pkexec", "sh", "-c", script, "flatpak-undo"]
        .map(str::to_owned)
        .to_vec()
}

/// How the undo of a failed or cancelled attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rollback {
    /// Nothing had changed, so nothing was undone.
    NotNeeded,
    /// Every change was undone, named in the order they were undone.
    Undone(Vec<&'static str>),
    /// An undo step failed and no later one ran. `undone` names the changes
    /// undone before it; `unverified` names the failed step's change, whose
    /// state is not known (the tool refused, so it may or may not have made
    /// the change); `remains` names the changes after it, which were never
    /// attempted and are still in place; `error` is the tool's last line.
    Failed {
        undone: Vec<&'static str>,
        unverified: &'static str,
        remains: Vec<&'static str>,
        error: String,
    },
}

impl Rollback {
    pub fn failed(&self) -> bool {
        matches!(self, Rollback::Failed { .. })
    }
}

/// Undo the changes in `completed` with `run`, which runs one command and
/// returns its error. The undo stops at the first step that fails, so the
/// changes after it are not touched and are reported as remaining.
pub fn roll_back(
    completed: &[Change],
    run: &mut dyn FnMut(&[String]) -> Result<(), String>,
) -> Rollback {
    let steps = rollback_steps(completed);
    if steps.is_empty() {
        return Rollback::NotNeeded;
    }
    let mut undone = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        if let Err(error) = run(&step.argv) {
            let remains = steps[index + 1..]
                .iter()
                .map(|step| step.change.done())
                .collect();
            return Rollback::Failed {
                undone,
                unverified: step.change.done(),
                remains,
                error,
            };
        }
        undone.push(step.change.undone());
    }
    Rollback::Undone(undone)
}

/// The question the Flatpak prompt asks: exactly the steps
/// [`flatpak_setup_steps`] would run, in plain words.
pub fn flatpak_prompt(family: Option<Family>, status: &Status) -> String {
    let install = !status.flatpak_installed;
    let remote = !status.flathub;
    // Setup runs through pkexec, which needs an authentication agent. The session
    // starts one, so the prompt says what
    // happens without one.
    let ask = "Setup runs through pkexec, which needs the session's authentication agent. If none is running, it fails and changes nothing. Choose No to change nothing.";
    match (install, remote, family) {
        (true, _, None) => {
            "Flatpak is not installed, and no apt, dnf or pacman was found to install it with. Nothing will change."
                .to_owned()
        }
        (true, true, Some(family)) => format!(
            "Install Flatpak with {} and add the Flathub remote? {ask}",
            family.label()
        ),
        (true, false, Some(family)) => format!(
            "Install Flatpak with {}? {ask}",
            family.label()
        ),
        (false, true, _) => format!("Add the Flathub remote to Flatpak? {ask}"),
        (false, false, _) => "Turn on Flatpak support? Nothing else will change.".to_owned(),
    }
}

/// Run an install command, passing each non-empty output line to `on_line`.
///
/// A failure carries the program, its exit status and the last line it wrote
/// to stderr (or to stdout when stderr was silent), as the tool printed it.
pub fn run_install(
    argv: &[String],
    cancel: &Cancel,
    on_line: &mut dyn FnMut(&str),
) -> Result<(), String> {
    run_install_with(argv, &paru_configs(), cancel, on_line)
}

/// [`run_install`] with paru's config files given. They are read here, on the
/// worker thread and just before paru reads them itself.
fn run_install_with(
    argv: &[String],
    paru_configs: &[PathBuf],
    cancel: &Cancel,
    on_line: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let argv = keep_configured_sudo(argv.to_vec(), paru_configs);
    let mut last_error = String::new();
    let mut last_line = String::new();
    let status = run::run(&argv, &[], cancel, &mut |stream: Stream, line: &str| {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        if stream == Stream::Err {
            last_error = line.to_owned();
        }
        last_line = line.to_owned();
        on_line(line);
    })?;
    // The exit status is the last line the install shows, success or not.
    let program = &argv[0];
    let outcome = match status.code() {
        Some(code) => format!("{program} exited with status {code}"),
        None => format!("{program} was stopped by a signal"),
    };
    on_line(&outcome);
    if status.success() {
        return Ok(());
    }
    let reason = if last_error.is_empty() {
        last_line
    } else {
        last_error
    };
    Err(if reason.is_empty() {
        outcome
    } else {
        format!("{outcome}: {reason}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(source: Source, family: Option<Family>, program: &str, name: &str) -> Vec<String> {
        install_argv(source, family, program, name).unwrap()
    }

    fn words(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_owned()).collect()
    }

    #[test]
    fn apt_installs_through_pkexec_without_prompts() {
        assert_eq!(
            argv(Source::Native, Some(Family::Apt), "apt-cache", "zstd"),
            words(&[
                "pkexec",
                "env",
                "DEBIAN_FRONTEND=noninteractive",
                "apt-get",
                "install",
                "-y",
                "zstd",
            ])
        );
    }

    #[test]
    fn dnf_installs_through_pkexec() {
        assert_eq!(
            argv(Source::Native, Some(Family::Dnf), "dnf", "firefox"),
            words(&["pkexec", "dnf", "install", "-y", "firefox"])
        );
    }

    #[test]
    fn pacman_installs_through_pkexec_and_skips_what_is_there() {
        assert_eq!(
            argv(Source::Native, Some(Family::Pacman), "pacman", "firefox"),
            words(&[
                "pkexec",
                "pacman",
                "-S",
                "--needed",
                "--noconfirm",
                "firefox"
            ])
        );
    }

    #[test]
    fn flatpak_installs_as_the_user_without_pkexec() {
        assert_eq!(
            argv(Source::Flatpak, None, "flatpak", "org.mozilla.firefox"),
            words(&[
                "flatpak",
                "install",
                "--noninteractive",
                "-y",
                "org.mozilla.firefox"
            ])
        );
    }

    #[test]
    fn snap_installs_through_pkexec() {
        assert_eq!(
            argv(Source::Snap, None, "snap", "vlc"),
            words(&["pkexec", "snap", "install", "vlc"])
        );
    }

    #[test]
    fn paru_keeps_its_own_sudo_when_its_config_sets_sudo_flags() {
        let dir = tempfile::tempdir().unwrap();
        let system = dir.path().join("paru.conf");
        let user = dir.path().join("user.conf");
        let included = dir.path().join("included.conf");
        let pkexec = argv(Source::Aur, None, "paru", "x");
        let own = words(&["paru", "-S", "--needed", "--noconfirm", "x"]);
        let kept =
            |argv: &[String]| keep_configured_sudo(argv.to_vec(), &[system.clone(), user.clone()]);

        // No config, and configs that set no flags: pkexec asks.
        assert_eq!(kept(&pkexec), pkexec);
        std::fs::write(&system, "[bin]\n# SudoFlags = -n\nSudo = sudo\n").unwrap();
        assert_eq!(kept(&pkexec), pkexec);

        // paru can only add to these from the command line, never clear them.
        std::fs::write(&system, "[bin]\nSudoFlags = -n\n").unwrap();
        assert_eq!(kept(&pkexec), own);
        // An empty assignment in a later file clears them, as paru reads it.
        std::fs::write(&user, "[bin]\nSudoFlags =\n").unwrap();
        assert_eq!(kept(&pkexec), pkexec);

        std::fs::write(&user, format!("Include = {}\n", included.display())).unwrap();
        std::fs::write(&system, "").unwrap();
        std::fs::write(&included, "[bin]\nSudoFlags=-n\n").unwrap();
        assert_eq!(kept(&pkexec), own);
        // However deeply the flags are included, paru reads them.
        let chain: Vec<_> = (0..9)
            .map(|n| dir.path().join(format!("chain{n}.conf")))
            .collect();
        for pair in chain.windows(2) {
            std::fs::write(&pair[0], format!("Include = {}\n", pair[1].display())).unwrap();
        }
        std::fs::write(&chain[8], "[bin]\nSudoFlags = -n\n").unwrap();
        std::fs::write(&user, format!("Include = {}\n", chain[0].display())).unwrap();
        assert_eq!(kept(&pkexec), own);
        // A file that includes itself ends.
        std::fs::write(&user, format!("Include = {}\n", user.display())).unwrap();
        assert_eq!(kept(&pkexec), pkexec);

        // yay clears them on the command line, so it is left as built.
        std::fs::write(&system, "[bin]\nSudoFlags = -n\n").unwrap();
        // A package that is itself called pkexec is still the one installed.
        assert_eq!(
            kept(&argv(Source::Aur, None, "paru", "pkexec")),
            words(&["paru", "-S", "--needed", "--noconfirm", "pkexec"])
        );
        let yay = argv(Source::Aur, None, "yay", "x");
        assert_eq!(kept(&yay), yay);
    }

    #[test]
    fn paru_configs_are_read_when_the_install_runs() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("paru.conf");
        let paru = dir.path().join("paru");
        std::fs::write(&paru, "#!/bin/sh\necho \"$*\"\n").unwrap();
        std::fs::set_permissions(&paru, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut built = argv(Source::Aur, None, "paru", "x");
        built[0] = paru.to_str().unwrap().to_owned();
        // Written after the command was built, as an edit would be.
        std::fs::write(&config, "[bin]\nSudoFlags = -n\n").unwrap();

        let mut lines = Vec::new();
        run_install_with(
            &built,
            std::slice::from_ref(&config),
            &Cancel::default(),
            &mut |line| lines.push(line.to_owned()),
        )
        .unwrap();
        assert_eq!(lines[0], "-S --needed --noconfirm x");
    }

    #[test]
    fn aur_helpers_run_as_the_user_and_elevate_with_pkexec() {
        assert_eq!(
            argv(Source::Aur, None, "yay", "zen-browser-bin"),
            words(&[
                "yay",
                "-S",
                "--needed",
                "--noconfirm",
                "--sudo",
                "pkexec",
                "--sudoflags=",
                "--sudoloop=false",
                "zen-browser-bin"
            ])
        );
        assert_eq!(
            argv(Source::Aur, None, "paru", "librewolf-bin"),
            words(&[
                "paru",
                "-S",
                "--needed",
                "--noconfirm",
                "--sudo",
                "pkexec",
                "--nosudoloop",
                "librewolf-bin"
            ])
        );
        assert_eq!(
            install_argv(Source::Aur, None, "sudo", "x").unwrap_err(),
            "unavailable: sudo is not an AUR helper"
        );
    }

    #[test]
    fn the_catalogue_never_installs_through_a_package_manager() {
        assert!(install_argv(Source::Slopos, None, "", "zstd").is_err());
        assert!(install_argv(Source::Native, None, "", "zstd").is_err());
    }

    #[test]
    fn names_that_could_be_options_or_shell_text_are_refused() {
        for bad in [
            "",
            "-rf",
            "--help",
            "a;rm -rf /",
            "$(id)",
            "a b",
            "é",
            "x/../y",
        ] {
            assert!(
                install_argv(Source::Flatpak, None, "flatpak", bad).is_err(),
                "{bad:?}"
            );
        }
        assert!(install_argv(Source::Snap, None, "snap", &"a".repeat(256)).is_err());
        assert_eq!(
            validate_name("g++-14_x.y+z").unwrap(),
            "g++-14_x.y+z",
            "the characters real package names use are allowed"
        );
        // apt reads a trailing dash as "remove this package".
        assert!(validate_name("zstd-").is_err());
        assert!(install_argv(Source::Native, Some(Family::Apt), "apt-get", "zstd-").is_err());
        assert!(validate_name("libstdc++").is_ok());
    }

    #[test]
    fn native_snap_and_aur_need_pkexec() {
        assert_eq!(extra_tools(Source::Native), &["pkexec"]);
        assert_eq!(extra_tools(Source::Snap), &["pkexec"]);
        assert!(extra_tools(Source::Flatpak).is_empty());
        // The AUR helper elevates through pkexec, so without it an install
        // could only fail at the password.
        assert_eq!(extra_tools(Source::Aur), &["pkexec"]);
    }

    #[test]
    fn a_failing_install_reports_the_tools_own_last_error_line() {
        let cancel = Cancel::default();
        let mut lines = Vec::new();
        let failed = run_install(
            &words(&[
                "sh",
                "-c",
                "echo fetching; echo 'E: Unable to locate zstd' >&2; exit 100",
            ]),
            &cancel,
            &mut |line| lines.push(line.to_owned()),
        );
        assert_eq!(
            failed.unwrap_err(),
            "sh exited with status 100: E: Unable to locate zstd"
        );
        // The two pipes are read separately, so their lines may interleave;
        // the exit status comes last and is always shown.
        assert_eq!(
            lines.last().map(String::as_str),
            Some("sh exited with status 100")
        );
        lines.sort();
        assert_eq!(
            lines,
            [
                "E: Unable to locate zstd",
                "fetching",
                "sh exited with status 100"
            ]
        );
        assert_eq!(
            run_install(&words(&["sh", "-c", "exit 1"]), &cancel, &mut |_| {}).unwrap_err(),
            "sh exited with status 1"
        );
    }

    #[test]
    fn a_successful_install_is_ok_and_a_cancelled_one_says_so() {
        let cancel = Cancel::default();
        let mut lines = Vec::new();
        assert!(run_install(&words(&["true"]), &cancel, &mut |line| lines
            .push(line.to_owned()))
        .is_ok());
        assert_eq!(
            lines,
            ["true exited with status 0"],
            "success shows the status too"
        );
        cancel.cancel().unwrap();
        assert_eq!(
            run_install(&words(&["true"]), &cancel, &mut |_| {}),
            Err(run::CANCELLED.to_owned())
        );
    }
}

#[cfg(test)]
mod flatpak_setup_tests {
    use super::*;

    fn present(names: &'static [&'static str]) -> impl Fn(&str) -> bool {
        move |name: &str| names.contains(&name)
    }

    fn status(flatpak_installed: bool, flathub: bool) -> Status {
        Status {
            flatpak_installed,
            flathub,
            ..Status::default()
        }
    }

    fn words(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_owned()).collect()
    }

    /// The commands of a plan, without their labels.
    fn commands(steps: &[SetupStep]) -> Vec<Vec<String>> {
        steps.iter().map(|step| step.argv.clone()).collect()
    }

    /// The script a step runs, which is the last argument before its name.
    fn script(argv: &[String]) -> &str {
        &argv[3]
    }

    #[test]
    fn a_missing_flatpak_is_installed_then_flathub_is_added() {
        let steps = flatpak_setup_steps(
            Some(Family::Apt),
            &status(false, false),
            &present(&["pkexec", "apt-get"]),
        )
        .unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].change, Change::FlatpakInstalled(Family::Apt));
        assert_eq!(steps[1].change, Change::FlathubAdded);
        assert_eq!(&steps[0].argv[..3], &words(&["pkexec", "sh", "-c"])[..]);
        assert!(script(&steps[0].argv).contains("apt-get install -y flatpak"));
        assert_eq!(steps[1].argv, flathub_add_argv());
    }

    #[test]
    fn the_install_step_changes_nothing_when_flatpak_is_already_there() {
        for family in [Family::Apt, Family::Dnf, Family::Pacman] {
            let script = script(&flatpak_install_argv(family)).to_owned();
            let check = script.split(" && ").next().expect("the check comes first");
            assert!(check.contains("flatpak"), "{script}");
            assert!(
                script.contains(&format!("echo '{ALREADY_IN_PLACE}'; exit 0;")),
                "{script}"
            );
            assert!(
                script.ends_with(match family {
                    Family::Apt => "apt-get install -y flatpak",
                    Family::Dnf => "dnf install -y flatpak",
                    Family::Pacman => "pacman -S --needed --noconfirm flatpak",
                }),
                "{script}"
            );
        }
    }

    #[test]
    fn a_removed_flatpak_with_config_files_is_not_treated_as_installed() {
        let script = script(&flatpak_install_argv(Family::Apt)).to_owned();
        assert!(
            !script.contains("dpkg -s"),
            "dpkg -s succeeds for config-files state: {script}"
        );
        assert!(
            script.contains("db:Status-Status") && script.contains("= installed"),
            "only the installed status counts: {script}"
        );
        assert!(script.ends_with("apt-get install -y flatpak"), "{script}");
    }

    #[test]
    fn a_held_flatpak_is_already_in_place() {
        let script = script(&flatpak_install_argv(Family::Apt)).to_owned();
        assert!(
            script.contains("db:Status-Status") && script.contains("= installed"),
            "a held install counts as installed (selection ignored): {script}"
        );
        let check = script.split(" && ").next().expect("the check comes first");
        assert!(check.contains("dpkg-query"), "{script}");
        assert!(
            script.contains(&format!("echo '{ALREADY_IN_PLACE}'; exit 0;")),
            "a held install prints ALREADY_IN_PLACE and skips apt-get: {script}"
        );
        assert!(script.ends_with("apt-get install -y flatpak"), "{script}");
    }

    #[test]
    fn the_flathub_step_leaves_an_existing_remote_alone() {
        let script = script(&flathub_add_argv()).to_owned();
        let listing = script.find("remote-list --system").expect("a listing");
        let add = script.find("remote-add").expect("an add");
        assert!(listing < add, "the remote is looked up before it is added");
        assert!(script.contains(&format!("echo '{ALREADY_IN_PLACE}'; exit 0;")));
        assert!(
            script.contains("|| exit 1"),
            "a failed listing adds nothing"
        );
        assert!(script.ends_with(
            "exec flatpak remote-add --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo"
        ));
    }

    #[test]
    fn only_the_missing_steps_run() {
        let steps = flatpak_setup_steps(
            Some(Family::Dnf),
            &status(true, false),
            &present(&["pkexec"]),
        )
        .unwrap();
        assert_eq!(commands(&steps), vec![flathub_add_argv()]);
        let steps = flatpak_setup_steps(
            Some(Family::Dnf),
            &status(false, true),
            &present(&["pkexec", "dnf"]),
        )
        .unwrap();
        assert_eq!(commands(&steps), vec![flatpak_install_argv(Family::Dnf)]);
        assert!(script(&steps[0].argv).contains("dnf install -y flatpak"));
        let steps =
            flatpak_setup_steps(Some(Family::Dnf), &status(true, true), &present(&[])).unwrap();
        assert!(steps.is_empty(), "nothing to do, so no authority is needed");
    }

    #[test]
    fn no_manager_or_no_pkexec_is_named_and_runs_nothing() {
        assert_eq!(
            flatpak_setup_steps(None, &status(false, false), &present(&["pkexec"])).unwrap_err(),
            "unavailable: no apt, dnf or pacman found to install Flatpak with"
        );
        assert_eq!(
            flatpak_setup_steps(Some(Family::Pacman), &status(true, false), &present(&[]))
                .unwrap_err(),
            "unavailable: pkexec not found"
        );
    }

    #[test]
    fn the_install_program_must_exist_before_the_install_step_is_planned() {
        // apt-cache alone can search, but installing needs apt-get.
        assert_eq!(
            flatpak_setup_steps(
                Some(Family::Apt),
                &status(false, false),
                &present(&["pkexec", "apt-cache"]),
            )
            .unwrap_err(),
            "unavailable: apt-get not found"
        );
        // Once Flatpak is there, no install is planned and apt-get is not needed.
        let steps = flatpak_setup_steps(
            Some(Family::Apt),
            &status(true, false),
            &present(&["pkexec"]),
        )
        .unwrap();
        assert_eq!(commands(&steps), vec![flathub_add_argv()]);
    }

    #[test]
    fn the_prompt_describes_the_steps() {
        assert_eq!(
            flatpak_prompt(Some(Family::Apt), &status(false, false)),
            "Install Flatpak with apt and add the Flathub remote? Setup runs through pkexec, which needs the session's authentication agent. If none is running, it fails and changes nothing. Choose No to change nothing."
        );
        assert!(flatpak_prompt(Some(Family::Dnf), &status(true, false))
            .starts_with("Add the Flathub remote to Flatpak?"));
        assert!(flatpak_prompt(Some(Family::Dnf), &status(false, true))
            .starts_with("Install Flatpak with dnf?"));
        assert_eq!(
            flatpak_prompt(Some(Family::Dnf), &status(true, true)),
            "Turn on Flatpak support? Nothing else will change."
        );
        assert!(flatpak_prompt(None, &status(false, false)).contains("Nothing will change"));
    }
}

#[cfg(test)]
mod rollback_tests {
    use super::*;

    fn remote_undo() -> Vec<String> {
        flathub_undo_argv()
    }

    #[test]
    fn the_last_change_is_undone_first() {
        let steps = rollback_steps(&[Change::FlatpakInstalled(Family::Dnf), Change::FlathubAdded]);
        assert_eq!(
            steps,
            vec![
                UndoStep {
                    change: Change::FlathubAdded,
                    argv: remote_undo(),
                },
                UndoStep {
                    change: Change::FlatpakInstalled(Family::Dnf),
                    argv: remove_flatpak_argv(Family::Dnf),
                },
            ]
        );
    }

    #[test]
    fn an_apt_undo_also_removes_a_partially_installed_flatpak() {
        let apt = remove_flatpak_argv(Family::Apt);
        let script = &apt[3];
        // An install that failed while configuring leaves dpkg in a partial state;
        // those states are removed, and only absence skips the removal.
        for state in ["installed", "half-configured", "half-installed", "unpacked"] {
            assert!(script.contains(state), "{state} is removed: {script}");
        }
        assert!(
            script.contains("*) exit 0;;"),
            "other states are absence: {script}"
        );
        assert!(
            !script.contains("config-files|"),
            "config-files is not a removal state"
        );
    }

    #[test]
    fn flatpak_is_removed_with_the_manager_that_installed_it() {
        let apt = remove_flatpak_argv(Family::Apt);
        assert!(apt.last().map(String::as_str) == Some("flatpak-undo"));
        assert!(apt[3].contains("apt-get remove -y flatpak"), "{}", apt[3]);
        assert!(
            apt[3].contains("db:Status-Status") && apt[3].contains("exit 0"),
            "only the installed status is removed; other statuses are left alone: {}",
            apt[3]
        );
        let pacman = remove_flatpak_argv(Family::Pacman);
        assert!(
            pacman[3].contains("pacman -R --noconfirm flatpak"),
            "{}",
            pacman[3]
        );
    }

    #[test]
    fn nothing_recorded_means_nothing_to_undo() {
        assert!(rollback_steps(&[]).is_empty());
        let mut calls = 0;
        let outcome = roll_back(&[], &mut |_: &[String]| {
            calls += 1;
            Ok(())
        });
        assert_eq!(outcome, Rollback::NotNeeded);
        assert_eq!(calls, 0);
    }

    #[test]
    fn a_full_undo_names_every_change_in_the_order_it_ran() {
        let mut ran = Vec::new();
        let outcome = roll_back(
            &[Change::FlatpakInstalled(Family::Apt), Change::FlathubAdded],
            &mut |argv: &[String]| {
                ran.push(argv.to_vec());
                Ok(())
            },
        );
        assert_eq!(
            outcome,
            Rollback::Undone(vec![
                "Flathub removed",
                "Flatpak removed (packages installed with it may remain)",
            ])
        );
        assert_eq!(ran.len(), 2);
        assert!(ran[0][3].contains("remote-delete"));
        assert_eq!(ran[1].last().map(String::as_str), Some("flatpak-undo"));
        assert!(!outcome.failed());
    }

    #[test]
    fn the_undo_stops_at_a_failed_step_and_names_what_remains() {
        let mut ran = Vec::new();
        let outcome = roll_back(
            &[Change::FlatpakInstalled(Family::Apt), Change::FlathubAdded],
            &mut |argv: &[String]| {
                ran.push(argv.to_vec());
                Err("pkexec exited with status 1: E: refused".to_owned())
            },
        );
        assert_eq!(
            outcome,
            Rollback::Failed {
                undone: Vec::new(),
                unverified: "Flathub added",
                remains: vec!["Flatpak installed"],
                error: "pkexec exited with status 1: E: refused".to_owned(),
            }
        );
        assert_eq!(ran.len(), 1, "the Flatpak removal is not attempted");
        assert!(outcome.failed());
    }

    #[test]
    fn a_failed_flatpak_removal_after_the_remote_is_gone_names_only_flatpak() {
        let mut calls = 0;
        let outcome = roll_back(
            &[Change::FlatpakInstalled(Family::Dnf), Change::FlathubAdded],
            &mut |_: &[String]| {
                calls += 1;
                if calls == 1 {
                    Ok(())
                } else {
                    Err("dnf exited with status 1: no match".to_owned())
                }
            },
        );
        assert_eq!(
            outcome,
            Rollback::Failed {
                undone: vec!["Flathub removed"],
                unverified: "Flatpak installed",
                remains: Vec::new(),
                error: "dnf exited with status 1: no match".to_owned(),
            }
        );
    }
}
