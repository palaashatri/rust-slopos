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
        stderr(&output).contains("missing built binary"),
        "{}",
        stderr(&output)
    );
    assert!(!machine.calls().contains("systemctl enable"));
    assert!(!machine.path("etc/greetd/config.toml").exists());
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
fn the_greeter_runs_as_the_distributions_account_and_the_old_config_is_kept() {
    // Carrying values over would mean reading TOML in shell. The old file is
    // kept whole instead, and the user is told where.
    let custom = "[terminal]\nvt = 1_2\n\n[\"default_ session\"]\nuser = \"x\"\n\n\
                  [default_session]\nuser = \"alice\"\n";
    let machine = Machine::new();
    fs::write(machine.path("etc/greetd/config.toml"), custom).unwrap();

    let output = machine.greeter(&["configure", "ubuntu", "/usr/local"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let config = machine.config();
    assert!(config.contains("[terminal]\nvt = 7\n"), "{config}");
    assert!(config.contains("user = \"_greetd\""), "{config}");
    assert_eq!(
        fs::read_to_string(machine.path("etc/greetd/config.toml.before-slopos")).unwrap(),
        custom
    );
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(said.contains("config.toml.before-slopos"), "{said}");
}

#[test]
fn a_backup_name_taken_meanwhile_is_not_overwritten() {
    let machine = Machine::new();
    fs::write(machine.path("etc/greetd/config.toml"), PACKAGED).unwrap();
    // Another run takes the free name just before this one claims it.
    let competitor = machine.path("etc/greetd/config.toml.before-slopos");
    let ln = machine.path("bin/ln");
    fs::write(
        &ln,
        format!(
            "#!/bin/sh\n[ -e '{taken}' ] || echo theirs >'{taken}'\nexec /bin/ln \"$@\"\n",
            taken = competitor.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&ln, fs::Permissions::from_mode(0o755)).unwrap();

    let output = machine.greeter(&["configure", "ubuntu", "/usr/local"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fs::read_to_string(&competitor).unwrap(), "theirs\n");
    assert_eq!(
        fs::read_to_string(machine.path("etc/greetd/config.toml.before-slopos.1")).unwrap(),
        PACKAGED
    );
}

#[test]
fn the_backup_is_the_old_file_itself_so_a_late_write_to_it_is_kept() {
    let machine = Machine::new();
    let config = machine.path("etc/greetd/config.toml");
    fs::write(&config, PACKAGED).unwrap();
    let held_open = fs::OpenOptions::new().append(true).open(&config).unwrap();

    let output = machine.greeter(&["configure", "ubuntu", "/usr/local"]);
    assert!(output.status.success(), "{}", stderr(&output));
    std::io::Write::write_all(&mut &held_open, b"# late edit\n").unwrap();
    assert!(
        fs::read_to_string(machine.path("etc/greetd/config.toml.before-slopos"))
            .unwrap()
            .ends_with("# late edit\n")
    );
}

#[test]
fn a_symlinked_config_is_left_to_whatever_manages_it() {
    let machine = Machine::new();
    let target = machine.path("managed.toml");
    fs::write(&target, PACKAGED).unwrap();
    symlink(&target, machine.path("etc/greetd/config.toml")).unwrap();

    let output = machine.greeter(&["configure", "ubuntu", "/usr/local"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("symbolic link"),
        "{}",
        stderr(&output)
    );
    assert!(fs::symlink_metadata(machine.path("etc/greetd/config.toml"))
        .unwrap()
        .is_symlink());
    assert_eq!(fs::read_to_string(target).unwrap(), PACKAGED);
    assert_eq!(machine.calls(), "");

    // install.sh asks this before it installs any package.
    let early = machine.greeter(&["check", "/usr/local"]);
    assert!(!early.status.success());
    assert!(
        stderr(&early).contains("symbolic link"),
        "{}",
        stderr(&early)
    );
}

#[test]
fn a_rerun_leaves_the_config_it_wrote_in_place_and_an_old_equal_backup_is_not_reused() {
    let machine = Machine::new();
    let config = machine.path("etc/greetd/config.toml");
    let first = machine.greeter(&["configure", "ubuntu", "/usr/local"]);
    assert!(first.status.success(), "{}", stderr(&first));
    let held_open = fs::OpenOptions::new().append(true).open(&config).unwrap();
    let again = machine.greeter(&["configure", "ubuntu", "/usr/local"]);
    assert!(again.status.success(), "{}", stderr(&again));
    std::io::Write::write_all(&mut &held_open, b"# edit\n").unwrap();
    assert!(
        machine.config().ends_with("# edit\n"),
        "{}",
        machine.config()
    );

    // The same bytes under a backup name are another file.
    fs::write(&config, PACKAGED).unwrap();
    let backup = machine.path("etc/greetd/config.toml.before-slopos");
    fs::write(&backup, PACKAGED).unwrap();
    let held_open = fs::OpenOptions::new().append(true).open(&config).unwrap();
    let output = machine.greeter(&["configure", "ubuntu", "/usr/local"]);
    assert!(output.status.success(), "{}", stderr(&output));
    std::io::Write::write_all(&mut &held_open, b"# late\n").unwrap();
    let second = machine.path("etc/greetd/config.toml.before-slopos.1");
    assert!(fs::read_to_string(&second).unwrap().ends_with("# late\n"));
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(said.contains("config.toml.before-slopos.1"), "{said}");
}

/// A child that does not outlive a failed assertion.
struct Reaped(std::process::Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_second_run_waits_for_the_first() {
    let machine = Machine::new();
    // Stands in for a run that is between reading and replacing the config.
    let dir = fs::File::open(machine.path("etc/greetd")).unwrap();
    dir.lock().unwrap();
    // Says when the script has got as far as asking for the lock.
    let asked = machine.path("asked-for-lock");
    let flock = machine.path("bin/flock");
    fs::write(
        &flock,
        format!(
            "#!/bin/sh\n: >'{}'\nexec /usr/bin/flock \"$@\"\n",
            asked.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&flock, fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = Command::new("bash");
    command
        .arg(root().join("scripts/setup-greeter.sh"))
        .args(["configure", "ubuntu", "/usr/local"])
        .env_clear()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", machine.path("bin").display()),
        )
        .env("SYSCONFDIR", machine.path("etc"))
        .env("SYSTEMD_ETC", machine.path("systemd"));
    let mut child = Reaped(command.spawn().unwrap());
    for _ in 0..1000 {
        if asked.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(asked.exists(), "it never asked for the lock");
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(child.0.try_wait().unwrap().is_none(), "it did not wait");
    assert!(!machine.path("etc/greetd/config.toml").exists());
    drop(dir);
    assert!(child.0.wait().unwrap().success());
    assert!(machine.config().contains("startx"));
}

#[test]
fn a_backup_name_that_links_back_to_the_config_is_not_a_backup() {
    let machine = Machine::new();
    let config = machine.path("etc/greetd/config.toml");
    fs::write(&config, PACKAGED).unwrap();
    symlink(
        &config,
        machine.path("etc/greetd/config.toml.before-slopos"),
    )
    .unwrap();

    let output = machine.greeter(&["configure", "ubuntu", "/usr/local"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        fs::read_to_string(machine.path("etc/greetd/config.toml.before-slopos.1")).unwrap(),
        PACKAGED
    );
}

#[test]
fn the_advice_to_switch_display_managers_says_what_to_check_and_how_to_go_back() {
    let machine = Machine::new();
    machine.enable_display_manager("sddm.service");
    let said = stderr(&machine.greeter(&["check", "/usr/local"]));
    assert!(said.contains("tuigreet"), "{said}");
    assert!(
        said.contains("'systemctl status display-manager'"),
        "{said}"
    );
}

#[test]
fn a_failed_package_install_says_how_to_get_the_old_login_back() {
    for (distro, installer) in [("arch", "pacman"), ("ubuntu", "apt-get")] {
        let machine = Machine::new();
        machine.stub(installer, 1);
        let out = machine.greeter(&["packages", distro]);
        assert!(!out.status.success(), "{distro}");
        let said = stderr(&out);
        assert!(said.contains("'ln -sfn' command"), "{distro}: {said}");
        assert!(
            said.contains("'systemctl status display-manager'"),
            "{said}"
        );
    }
}

#[test]
fn the_printed_way_back_restores_the_old_display_manager() {
    // Debian's gdm3 and lightdm declare no alias, so 'systemctl enable' cannot
    // bring them back: the link itself has to be restored.
    for unit in ["sddm.service", "lightdm.service", "gdm.service"] {
        let machine = Machine::new();
        machine.enable_display_manager(unit);
        let said = stderr(&machine.greeter(&["check", "/usr/local"]));
        let command = said
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("ln -sfn "))
            .unwrap_or_else(|| panic!("no command in: {said}"));
        let link = machine.path("systemd/display-manager.service");
        // What 'systemctl disable' and then greetd's own enable leave behind.
        fs::remove_file(&link).unwrap();
        symlink("/usr/lib/systemd/system/greetd.service", &link).unwrap();
        let (command, _) = command.split_once(" && ").unwrap();
        assert!(Command::new("sh")
            .args(["-c", command])
            .status()
            .unwrap()
            .success());
        assert_eq!(
            fs::read_link(&link).unwrap(),
            PathBuf::from(format!("/usr/lib/systemd/system/{unit}"))
        );
    }
}
