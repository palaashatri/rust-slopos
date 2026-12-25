//! `install.sh --with-greeter` changes how the machine logs in, so these run the
//! real scripts against a throwaway `/etc`, with stubs for the package manager
//! and systemctl that record what they were asked to do.

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

struct Machine {
    dir: tempfile::TempDir,
}

impl Machine {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["bin", "etc/greetd", "systemd", "home"] {
            fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        let machine = Machine { dir };
        for name in ["apt-get", "apt-cache", "pacman", "systemctl"] {
            machine.stub(name, 0);
        }
        machine
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    /// A program that records its arguments and exits with `status`.
    fn stub(&self, name: &str, status: i32) {
        let log = self.path("calls");
        let path = self.path("bin").join(name);
        fs::write(
            &path,
            format!(
                "#!/bin/sh\necho \"{name} $*\" >>'{}'\nexit {status}\n",
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.path("calls")).unwrap_or_default()
    }

    fn enable_display_manager(&self, unit: &str) {
        symlink(
            format!("/usr/lib/systemd/system/{unit}"),
            self.path("systemd/display-manager.service"),
        )
        .unwrap();
    }

    fn run(&self, script: &str, args: &[&str]) -> Output {
        Command::new("bash")
            .arg(root().join(script))
            .args(args)
            .current_dir(root())
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("bin").display()),
            )
            .env("HOME", self.path("home"))
            .env("SYSCONFDIR", self.path("etc"))
            .env("SYSTEMD_ETC", self.path("systemd"))
            .env("SLOPOS_GREETER_TEST", "1")
            .env("PREFIX", self.path("prefix"))
            .env("XSESSION_DIR", self.path("xsessions"))
            .env("CARGO_TARGET_DIR", self.path("target"))
            .output()
            .unwrap()
    }

    fn greeter(&self, args: &[&str]) -> Output {
        self.run("scripts/setup-greeter.sh", args)
    }

    fn config(&self) -> String {
        fs::read_to_string(self.path("etc/greetd/config.toml")).unwrap()
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// What Debian's greetd package installs, shortened.
const PACKAGED: &str = "[terminal]\nvt = 7\n\n[default_session]\n\
command = \"/usr/sbin/agreety --cmd /bin/sh\"\nuser = \"_greetd\"\n";

#[test]
fn another_enabled_display_manager_stops_the_installer_before_it_changes_anything() {
    let machine = Machine::new();
    machine.enable_display_manager("gdm.service");

    let output = machine.run(
        "install.sh",
        &["--with-greeter", "--no-build", "--distro", "ubuntu"],
    );

    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("gdm.service"),
        "{}",
        stderr(&output)
    );
    assert_eq!(machine.calls(), "", "nothing may be installed or enabled");
}

#[test]
fn no_display_manager_or_greetd_itself_is_fine() {
    let machine = Machine::new();
    assert!(machine.greeter(&["check"]).status.success());
    machine.enable_display_manager("greetd.service");
    assert!(machine.greeter(&["check"]).status.success());
}

#[test]
fn every_program_the_greeter_command_needs_is_installed() {
    for (distro, expected) in [
        (
            "ubuntu",
            "apt-get install -y greetd tuigreet xinit xserver-xorg\n",
        ),
        (
            "arch",
            "pacman -S --needed --noconfirm greetd greetd-tuigreet xorg-server xorg-xinit\n",
        ),
    ] {
        let machine = Machine::new();
        let output = machine.greeter(&["packages", distro]);
        assert!(output.status.success(), "{}", stderr(&output));
        assert_eq!(machine.calls(), expected);
    }
}

#[test]
fn a_release_without_the_greeter_package_is_reported() {
    let machine = Machine::new();
    machine.stub("apt-get", 100);
    let output = machine.greeter(&["packages", "ubuntu"]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("tuigreet"), "{}", stderr(&output));
}

#[test]
fn the_old_config_is_kept_and_the_new_one_starts_an_x_server() {
    let machine = Machine::new();
    fs::write(machine.path("etc/greetd/config.toml"), PACKAGED).unwrap();

    let output = machine.greeter(&["configure", "ubuntu", "/opt/slopos"]);
    assert!(output.status.success(), "{}", stderr(&output));

    let config = machine.config();
    // greetd refuses a file without a terminal, and the session needs X.
    assert!(config.contains("[terminal]\nvt = 7\n"), "{config}");
    assert!(
        config.contains(
            "command = \"tuigreet --time --cmd 'startx /opt/slopos/bin/start-slopos-i'\""
        ),
        "{config}"
    );
    assert!(config.contains("user = \"_greetd\""), "{config}");
    assert_eq!(
        fs::read_to_string(machine.path("etc/greetd/config.toml.before-slopos")).unwrap(),
        PACKAGED
    );
    assert_eq!(machine.calls(), "systemctl enable greetd\n");

    // Running it again must not replace the user's original with our own file.
    assert!(machine
        .greeter(&["configure", "ubuntu", "/opt/slopos"])
        .status
        .success());
    assert_eq!(
        fs::read_to_string(machine.path("etc/greetd/config.toml.before-slopos")).unwrap(),
        PACKAGED
    );
}

#[test]
fn the_config_is_replaced_whole_not_rewritten_in_place() {
    let machine = Machine::new();
    machine.stub("systemctl", 0);
    fs::create_dir_all(machine.path("etc/greetd")).unwrap();
    let config = machine.path("etc/greetd/config.toml");
    fs::write(&config, "[terminal]\nvt = 3\n").unwrap();
    let before = machine.path("before");
    fs::hard_link(&config, &before).unwrap();

    let output = machine.greeter(&["configure", "arch", "/usr/local"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fs::read_to_string(before).unwrap(), "[terminal]\nvt = 3\n");
    assert!(machine
        .config()
        .contains("startx /usr/local/bin/start-slopos-i"));
}

#[test]
fn a_missing_config_gets_the_distribution_defaults() {
    for (distro, vt, user) in [("arch", "1", "greeter"), ("ubuntu", "7", "_greetd")] {
        let machine = Machine::new();
        let output = machine.greeter(&["configure", distro, "/usr/local"]);
        assert!(output.status.success(), "{}", stderr(&output));
        let config = machine.config();
        assert!(config.contains(&format!("vt = {vt}\n")), "{config}");
        assert!(config.contains(&format!("user = \"{user}\"")), "{config}");
    }
}

#[test]
fn configure_leaves_another_display_managers_machine_alone() {
    let machine = Machine::new();
    machine.enable_display_manager("sddm.service");
    fs::write(machine.path("etc/greetd/config.toml"), PACKAGED).unwrap();

    assert!(!machine
        .greeter(&["configure", "ubuntu", "/usr/local"])
        .status
        .success());
    assert_eq!(machine.config(), PACKAGED);
    assert_eq!(machine.calls(), "");
}

#[test]
fn a_prefix_that_would_split_the_command_is_refused() {
    let machine = Machine::new();
    let output = machine.greeter(&["configure", "ubuntu", "/opt/my slopos"]);
    assert!(!output.status.success());
    assert!(!machine.path("etc/greetd/config.toml").exists());
}

#[test]
fn an_install_that_fails_leaves_the_greeter_uninstalled() {
    // Debian's greetd package enables itself as the display manager, so it
    // must not be installed while a later step can still fail.
    let machine = Machine::new();
    let output = machine.run(
        "install.sh",
        &["--with-greeter", "--no-build", "--distro", "ubuntu"],
    );
    assert!(!output.status.success(), "there are no built binaries");
    assert!(
        !machine.calls().contains("greetd tuigreet xinit"),
        "{}",
        machine.calls()
    );
}

#[test]
fn a_release_without_tuigreet_fails_before_anything_is_built() {
    let machine = Machine::new();
    machine.stub("apt-cache", 100);
    let output = machine.run(
        "install.sh",
        &["--with-greeter", "--no-build", "--distro", "ubuntu"],
    );
    assert!(!output.status.success());
    assert!(stderr(&output).contains("tuigreet"), "{}", stderr(&output));
    assert!(!machine.path("prefix/bin").exists());
}

#[test]
fn the_user_and_terminal_come_from_their_own_sections_as_written() {
    for vt in ["\"next\"", "\"current\"", "7"] {
        let machine = Machine::new();
        fs::write(
            machine.path("etc/greetd/config.toml"),
            format!(
                "[initial_session]\ncommand = \"sway\"\nuser = \"alice\"\nvt = 2\n\n\
                 [terminal]\nvt = {vt} # comment\n\n\
                 [default_session]\nuser = \"svc.greeter\"\n"
            ),
        )
        .unwrap();

        let output = machine.greeter(&["configure", "ubuntu", "/usr/local"]);
        assert!(output.status.success(), "{}", stderr(&output));
        let config = machine.config();
        assert!(
            config.contains(&format!("[terminal]\nvt = {vt}\n")),
            "{config}"
        );
        assert!(config.contains("user = \"svc.greeter\""), "{config}");
        assert!(!config.contains("alice"), "{config}");
    }
}

#[test]
fn a_config_that_no_backup_holds_is_kept_too() {
    // A first backup cut short, or an older one: the file about to be
    // replaced still has to survive.
    let machine = Machine::new();
    fs::write(machine.path("etc/greetd/config.toml"), PACKAGED).unwrap();
    fs::write(machine.path("etc/greetd/config.toml.before-slopos"), "").unwrap();

    let output = machine.greeter(&["configure", "ubuntu", "/usr/local"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        fs::read_to_string(machine.path("etc/greetd/config.toml.before-slopos.1")).unwrap(),
        PACKAGED
    );
}

#[test]
fn another_runs_staging_file_is_left_alone() {
    let machine = Machine::new();
    fs::write(machine.path("etc/greetd/config.toml.new"), "theirs").unwrap();

    let output = machine.greeter(&["configure", "ubuntu", "/usr/local"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        fs::read_to_string(machine.path("etc/greetd/config.toml.new")).unwrap(),
        "theirs"
    );
    assert!(machine.config().contains("startx"));
    let mode = fs::metadata(machine.path("etc/greetd/config.toml"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o644, "greetd's user must be able to read it");
}

#[test]
fn a_quoted_value_with_an_escaped_quote_is_kept_whole() {
    let machine = Machine::new();
    fs::write(
        machine.path("etc/greetd/config.toml"),
        "[default_session]\nuser = \"svc\\\"greeter\\\\\" # comment\n",
    )
    .unwrap();

    let output = machine.greeter(&["configure", "ubuntu", "/usr/local"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let config = machine.config();
    assert!(
        config.contains("user = \"svc\\\"greeter\\\\\"\n"),
        "{config}"
    );
}

#[test]
fn a_value_that_cannot_be_written_back_leaves_the_config_alone() {
    for config in [
        "[default_session]\nuser = \"\"\"_greetd\"\"\"\n",
        "[default_session]\nuser = '''_greetd'''\n",
        "[default_session]\nuser = \"\"\"\n_greetd\"\"\"\n",
        "default_session.user = \"alice\"\n",
        "default_session = { user = \"alice\" }\n",
    ] {
        let machine = Machine::new();
        fs::write(machine.path("etc/greetd/config.toml"), config).unwrap();
        let output = machine.greeter(&["configure", "ubuntu", "/usr/local"]);
        assert!(!output.status.success(), "{config}");
        assert_eq!(machine.config(), config);
        assert_eq!(machine.calls(), "");
    }
}

#[test]
fn a_backup_name_taken_meanwhile_is_not_overwritten() {
    let machine = Machine::new();
    fs::write(machine.path("etc/greetd/config.toml"), PACKAGED).unwrap();
    // Another run takes the free name while this one is copying: the second
    // copy configure makes is the backup.
    let competitor = machine.path("etc/greetd/config.toml.before-slopos");
    let cp = machine.path("bin/cp");
    fs::write(
        &cp,
        format!(
            "#!/bin/sh\n/bin/cp \"$@\" || exit\necho x >>'{log}'\n\
             [ \"$(wc -l <'{log}')\" -eq 2 ] && echo theirs >'{taken}'\nexit 0\n",
            log = machine.path("copies").display(),
            taken = competitor.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&cp, fs::Permissions::from_mode(0o755)).unwrap();

    let output = machine.greeter(&["configure", "ubuntu", "/usr/local"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fs::read_to_string(&competitor).unwrap(), "theirs\n");
    assert_eq!(
        fs::read_to_string(machine.path("etc/greetd/config.toml.before-slopos.1")).unwrap(),
        PACKAGED
    );
}

#[test]
fn a_greeter_config_that_greetd_would_not_read_is_refused() {
    // Without the tests' own switch, neither the option nor the environment may
    // move the greeter's config away from /etc.
    for by_option in [true, false] {
        let machine = Machine::new();
        let elsewhere = machine.path("etc").display().to_string();
        let mut command = Command::new("bash");
        command
            .arg(root().join("install.sh"))
            .args(["--with-greeter", "--no-build", "--distro", "ubuntu"])
            .current_dir(root())
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", machine.path("bin").display()),
            )
            .env("HOME", machine.path("home"))
            .env("PREFIX", machine.path("prefix"))
            .env("XSESSION_DIR", machine.path("xsessions"))
            .env("CARGO_TARGET_DIR", machine.path("target"));
        if by_option {
            command.args(["--sysconfdir", &elsewhere]);
        } else {
            command.env("SYSCONFDIR", &elsewhere);
        }
        let output = command.output().unwrap();
        assert!(!output.status.success());
        assert!(
            stderr(&output).contains("/etc/greetd"),
            "{}",
            stderr(&output)
        );
        assert_eq!(machine.calls(), "");
    }
}

#[test]
fn quoted_keys_and_section_names_are_the_same_keys() {
    let machine = Machine::new();
    fs::write(
        machine.path("etc/greetd/config.toml"),
        "[\"terminal\"]\n'vt' = 3\n\n['default_session']\n\"user\" = \"alice\"\n",
    )
    .unwrap();

    let output = machine.greeter(&["configure", "ubuntu", "/usr/local"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let config = machine.config();
    assert!(config.contains("[terminal]\nvt = 3\n"), "{config}");
    assert!(config.contains("user = \"alice\"\n"), "{config}");
}
