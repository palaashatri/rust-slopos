//! Freedesktop `.desktop` application entries: discovery, parsing and a
//! shell-free `Exec` tokenizer.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};

/// An application launchable from a `.desktop` entry.
#[derive(Debug, Clone)]
pub struct DesktopApp {
    /// Desktop-file id without the `.desktop` suffix, e.g. `firefox`.
    pub id: String,
    pub name: String,
    pub argv: Vec<String>,
    pub icon: String,
    pub comment: String,
    pub terminal: bool,
    /// `StartupWMClass`, used to match windows to their application.
    pub startup_wm_class: String,
    /// `MimeType` entries: the content types the application opens.
    pub mime_types: Vec<String>,
    /// The raw `Exec` value, for expanding file field codes.
    pub exec: String,
}

impl DesktopApp {
    /// The command line that opens `files` with this application, following
    /// the `Exec` field codes: `%f`/`%u` take the first file, `%F`/`%U` all of
    /// them. Without a file field code the files are appended. No shell is
    /// involved, so names with spaces or quotes stay single arguments. File
    /// names are passed as the bytes they have on disk, so a name that is not
    /// valid UTF-8 reaches the program unchanged.
    pub fn command_for(&self, files: &[&Path]) -> Option<Vec<OsString>> {
        let names: Vec<OsString> = files
            .iter()
            .map(|path| path.as_os_str().to_owned())
            .collect();
        let mut used = false;
        let mut argv = Vec::new();
        for token in tokenize_exec(&self.exec)? {
            match token.as_str() {
                "%f" | "%u" => {
                    used = true;
                    argv.extend(names.first().cloned());
                }
                "%F" | "%U" => {
                    used = true;
                    argv.extend(names.iter().cloned());
                }
                _ => {
                    let expanded = expand_field_codes(&token)?;
                    if !expanded.is_empty() {
                        argv.push(OsString::from(expanded));
                    }
                }
            }
        }
        if !used {
            argv.extend(names);
        }
        (!argv.is_empty()).then_some(argv)
    }

    /// Whether an X11 window with this `WM_CLASS` (instance, class) belongs
    /// to the application.
    pub fn matches_wm_class(&self, instance: &str, class: &str) -> bool {
        let candidates = [instance, class];
        if !self.startup_wm_class.is_empty() {
            return candidates
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&self.startup_wm_class));
        }
        let program = self
            .argv
            .first()
            .and_then(|program| Path::new(program).file_name())
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        candidates.iter().any(|name| {
            !name.is_empty()
                && (name.eq_ignore_ascii_case(&self.id)
                    || name.eq_ignore_ascii_case(program)
                    // Reverse-DNS ids: org.gnome.Calculator ↔ gnome-calculator.
                    || self
                        .id
                        .rsplit('.')
                        .next()
                        .is_some_and(|last| name.eq_ignore_ascii_case(last)))
        })
    }
}

/// Every visible application, later data directories overriding earlier
/// ones so a user's entry wins over the system copy with the same id.
pub fn scan_desktop_apps() -> Vec<DesktopApp> {
    let mut apps_by_id = HashMap::new();
    for dir in application_dirs() {
        for path in desktop_files(&dir, 2) {
            if let Some(app) = parse_desktop_file(&path) {
                apps_by_id.insert(app.id.clone(), app);
            }
        }
    }
    let mut apps: Vec<_> = apps_by_id.into_values().collect();
    apps.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.id.cmp(&right.id))
    });
    apps
}

/// Look one application up by desktop-file id.
pub fn find_desktop_app(id: &str) -> Option<DesktopApp> {
    let id = id.strip_suffix(".desktop").unwrap_or(id);
    application_dirs()
        .into_iter()
        .rev()
        .find_map(|dir| parse_desktop_file(&dir.join(format!("{id}.desktop"))))
}

fn desktop_files(dir: &Path, depth: usize) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if depth > 1 {
                files.extend(desktop_files(&path, depth - 1));
            }
        } else if path.extension().and_then(|value| value.to_str()) == Some("desktop") {
            files.push(path);
        }
    }
    files
}

/// `applications/` directories in increasing priority.
pub fn application_dirs() -> Vec<PathBuf> {
    application_dirs_from_data_dirs(std::env::var_os("XDG_DATA_DIRS").as_deref())
}

fn application_dirs_from_data_dirs(data_dirs: Option<&OsStr>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    push_unique_dir(&mut dirs, PathBuf::from("/usr/share/applications"));
    push_unique_dir(&mut dirs, PathBuf::from("/usr/local/share/applications"));

    // SLOPOS custom-prefix sessions export XDG_DATA_DIRS so Search sees the
    // installed wrapper desktop entry without hard-coding that prefix.
    if let Some(data_dirs) = data_dirs {
        for data_dir in std::env::split_paths(data_dirs) {
            push_unique_dir(&mut dirs, data_dir.join("applications"));
        }
    }

    push_unique_dir(&mut dirs, dirs_home_applications());
    dirs
}

fn push_unique_dir(dirs: &mut Vec<PathBuf>, directory: PathBuf) {
    if !dirs.iter().any(|existing| existing == &directory) {
        dirs.push(directory);
    }
}

fn parse_desktop_file(path: &Path) -> Option<DesktopApp> {
    let content = fs::read_to_string(path).ok()?;
    let id = path.file_stem()?.to_string_lossy();
    parse_desktop_entry(&content, id.as_ref())
}

pub fn parse_desktop_entry(content: &str, id: &str) -> Option<DesktopApp> {
    let mut in_desktop_entry = false;
    let mut app_type = String::new();
    let mut name = String::new();
    let mut exec = String::new();
    let mut icon = String::new();
    let mut comment = String::new();
    let mut try_exec = String::new();
    let mut only_show_in = String::new();
    let mut not_show_in = String::new();
    let mut no_display = false;
    let mut hidden = false;
    let mut terminal = false;
    let mut startup_wm_class = String::new();
    let mut mime_types = Vec::new();

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line == "[Desktop Entry]" {
            in_desktop_entry = true;
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_desktop_entry = false;
            continue;
        }
        if !in_desktop_entry || line.is_empty() || line.starts_with('#') {
            continue;
        }

        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "Type" if app_type.is_empty() => app_type = value.to_string(),
            "Name" if name.is_empty() => name = value.to_string(),
            "Exec" if exec.is_empty() => exec = value.to_string(),
            "Icon" if icon.is_empty() => icon = value.to_string(),
            "Comment" if comment.is_empty() => comment = value.to_string(),
            "TryExec" if try_exec.is_empty() => try_exec = value.to_string(),
            "OnlyShowIn" if only_show_in.is_empty() => only_show_in = value.to_string(),
            "NotShowIn" if not_show_in.is_empty() => not_show_in = value.to_string(),
            "NoDisplay" => no_display = value.eq_ignore_ascii_case("true"),
            "Hidden" => hidden = value.eq_ignore_ascii_case("true"),
            "Terminal" => terminal = value.eq_ignore_ascii_case("true"),
            "StartupWMClass" if startup_wm_class.is_empty() => startup_wm_class = value.to_string(),
            "MimeType" if mime_types.is_empty() => {
                mime_types = value
                    .split(';')
                    .map(str::trim)
                    .filter(|mime| !mime.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            _ => {}
        }
    }

    if hidden || no_display || app_type != "Application" || name.is_empty() || exec.is_empty() {
        return None;
    }
    if !desktop_visibility_allows(&only_show_in, &not_show_in) {
        return None;
    }
    if !try_exec.is_empty() && !command_exists(&try_exec) {
        return None;
    }

    let argv = parse_exec_argv(&exec)?;
    if argv.is_empty() || !command_exists(&argv[0]) {
        return None;
    }

    Some(DesktopApp {
        id: id.to_string(),
        name,
        argv,
        icon,
        comment,
        terminal,
        startup_wm_class,
        mime_types,
        exec,
    })
}

fn desktop_visibility_allows(only_show_in: &str, not_show_in: &str) -> bool {
    const DESKTOP: &str = "SLOPOS";
    let contains = |value: &str| {
        value
            .split(';')
            .any(|desktop| desktop.eq_ignore_ascii_case(DESKTOP))
    };

    (only_show_in.is_empty() || contains(only_show_in)) && !contains(not_show_in)
}

/// Parse the freedesktop Exec token grammar without invoking a shell.
/// Field codes requiring a selected file/URL are omitted because Search starts
/// applications without an associated document.
fn parse_exec_argv(exec: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    for token in tokenize_exec(exec)? {
        let expanded = expand_field_codes(&token)?;
        if !expanded.is_empty() {
            args.push(expanded);
        }
    }
    Some(args)
}

/// Split `Exec` into unexpanded tokens (quotes and escapes resolved).
fn tokenize_exec(exec: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut chars = exec.chars().peekable();
    let mut quoted = false;

    while let Some(ch) = chars.next() {
        match ch {
            '"' => quoted = !quoted,
            '\\' => current.push(chars.next()?),
            ' ' | '\t' if !quoted => {
                push_exec_token(&mut args, &mut current)?;
            }
            _ => current.push(ch),
        }
    }

    if quoted {
        return None;
    }
    push_exec_token(&mut args, &mut current)?;
    Some(args)
}

fn push_exec_token(args: &mut Vec<String>, current: &mut String) -> Option<()> {
    if !current.is_empty() {
        args.push(std::mem::take(current));
    }
    Some(())
}

fn expand_field_codes(token: &str) -> Option<String> {
    let mut output = String::new();
    let mut chars = token.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            output.push(ch);
            continue;
        }

        match chars.next()? {
            '%' => output.push('%'),
            // No file/URL, icon, display name, or desktop-entry path is
            // supplied by the application palette, so these expand to empty.
            'f' | 'F' | 'u' | 'U' | 'i' | 'c' | 'k' => {}
            _ => return None,
        }
    }
    Some(output)
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn command_exists(command: &str) -> bool {
    let path = Path::new(command);
    if path.components().count() > 1 {
        return is_executable_file(path);
    }

    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| is_executable_file(&dir.join(command)))
        })
        .unwrap_or(false)
}

fn dirs_home_applications() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join(".local/share/applications")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_must_be_an_executable_file() {
        let dir = std::env::temp_dir().join(format!("slopos-exec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("plain");
        std::fs::write(&plain, "x").unwrap();
        assert!(!command_exists(plain.to_str().unwrap()));
        assert!(command_exists("/bin/sh"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exec_parser_preserves_quoted_arguments_and_drops_file_codes() {
        assert_eq!(
            parse_exec_argv(r#"/bin/echo --title "Hello world" %U %%"#),
            Some(vec![
                "/bin/echo".to_string(),
                "--title".to_string(),
                "Hello world".to_string(),
                "%".to_string(),
            ])
        );
    }

    #[test]
    fn exec_parser_rejects_unterminated_quotes() {
        assert_eq!(parse_exec_argv(r#"/bin/echo "broken"#), None);
    }

    #[test]
    fn hidden_non_application_and_foreign_desktop_entries_are_rejected() {
        let hidden =
            "[Desktop Entry]\nType=Application\nName=Hidden\nExec=/bin/true\nHidden=true\n";
        assert!(parse_desktop_entry(hidden, "hidden").is_none());

        let link = "[Desktop Entry]\nType=Link\nName=Docs\nExec=/bin/true\n";
        assert!(parse_desktop_entry(link, "link").is_none());

        let gnome_only = "[Desktop Entry]\nType=Application\nName=GNOME only\nExec=/bin/true\nOnlyShowIn=GNOME;\n";
        assert!(parse_desktop_entry(gnome_only, "gnome-only").is_none());
    }

    #[test]
    fn valid_entry_is_parsed_without_shell_expansion() {
        let entry = r#"[Desktop Entry]
Type=Application
Name=Echo
Comment=Test
Exec=/bin/echo "hello world" %F
Icon=utilities-terminal
Terminal=false
"#;
        let app = parse_desktop_entry(entry, "echo").expect("valid entry");
        assert_eq!(app.name, "Echo");
        assert_eq!(app.argv, vec!["/bin/echo", "hello world"]);
        assert!(!app.terminal);
    }

    #[test]
    fn application_search_includes_custom_xdg_data_directories() {
        let dirs =
            application_dirs_from_data_dirs(Some(OsStr::new("/opt/slopos/share:/usr/share")));
        assert!(dirs.contains(&PathBuf::from("/opt/slopos/share/applications")));
        assert_eq!(
            dirs.iter()
                .filter(|directory| directory.as_path() == Path::new("/usr/share/applications"))
                .count(),
            1
        );
    }

    #[test]
    fn windows_match_their_application_by_wm_class() {
        let entry = "[Desktop Entry]\nType=Application\nName=Calc\nExec=/bin/true\n";
        let mut app = parse_desktop_entry(entry, "org.slopos.Calculator").unwrap();
        assert!(app.matches_wm_class("calculator", "Calculator"));
        assert!(app.matches_wm_class("true", "True"));
        assert!(!app.matches_wm_class("xterm", "XTerm"));
        app.startup_wm_class = "slopos-calculator".into();
        assert!(app.matches_wm_class("x", "slopos-calculator"));
        assert!(!app.matches_wm_class("calculator", "Calculator"));
    }
}
