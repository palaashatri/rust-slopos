//! The chooser request and reply, shared by the portal service and the
//! dialog program. Everything here is pure: no D-Bus, no window.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// JSON carries an optional folder as its raw bytes (`null` when absent).
mod folder_bytes {
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::PathBuf;

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        folder: &Option<PathBuf>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match folder {
            Some(path) => serializer.serialize_some(path.as_os_str().as_bytes()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<PathBuf>, D::Error> {
        Ok(Option::<Vec<u8>>::deserialize(deserializer)?
            .map(|bytes| PathBuf::from(OsString::from_vec(bytes))))
    }
}

/// What the dialog is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// `OpenFile` (or `SaveFiles`' destination when used through `OpenFolder`).
    Open,
    /// `OpenFile` with `directory = true`.
    OpenFolder,
    /// `SaveFile`.
    Save,
}

/// One rule of a filter, as the portal describes it: a shell-style glob on
/// the file name, or a MIME type (`image/png`, or `image/*` for a family).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Pattern {
    Glob(String),
    Mime(String),
}

impl Pattern {
    /// True when a file called `file_name` matches this rule.
    ///
    /// Globs are case-sensitive shell patterns: `*`, `?` and bracket
    /// expressions such as `[iI][cC][oO]` (with `!` or `^` to negate and
    /// `a-z` ranges). A leading `*` never matches a hidden file's dot alone.
    /// MIME rules use the desktop's name-based type guess.
    pub fn matches(&self, file_name: &str) -> bool {
        match self {
            Self::Glob(glob) => glob_matches(glob, file_name),
            Self::Mime(mime) => mime_matches(mime, &slopos_core::mime::guess_for_name(file_name)),
        }
    }
}

fn glob_matches(glob: &str, name: &str) -> bool {
    let pattern: Vec<char> = glob.chars().collect();
    let text: Vec<char> = name.chars().collect();
    if !fnmatch(&pattern, &text) {
        return false;
    }
    // A leading `*` must not consume the whole of a dot file's name:
    // `*.png` does not match `.png`.
    match (pattern.first(), text.first()) {
        (Some('*'), Some('.')) => {
            (1..=text.len()).any(|skip| fnmatch(&pattern[1..], &text[skip..]))
        }
        _ => true,
    }
}

/// Shell pattern matching over characters: `*` any run, `?` one character,
/// `[...]` one character from a set (`!` or `^` first negates; `a-z` is a
/// range). A `[` without a closing `]` matches a literal `[`.
fn fnmatch(pattern: &[char], text: &[char]) -> bool {
    match pattern.first() {
        None => text.is_empty(),
        Some('*') => (0..=text.len()).any(|skip| fnmatch(&pattern[1..], &text[skip..])),
        Some('?') => !text.is_empty() && fnmatch(&pattern[1..], &text[1..]),
        Some('[') => match class_end(pattern) {
            Some(end) => {
                !text.is_empty()
                    && class_matches(&pattern[1..end], text[0])
                    && fnmatch(&pattern[end + 1..], &text[1..])
            }
            None => text.first() == Some(&'[') && fnmatch(&pattern[1..], &text[1..]),
        },
        Some(literal) => text.first() == Some(literal) && fnmatch(&pattern[1..], &text[1..]),
    }
}

/// The index of the `]` that closes the class starting at `pattern[0]`, if any.
/// A `]` right after `[` or `[!` is a literal member.
fn class_end(pattern: &[char]) -> Option<usize> {
    let mut index = 1;
    if matches!(pattern.get(index), Some('!' | '^')) {
        index += 1;
    }
    if pattern.get(index) == Some(&']') {
        index += 1;
    }
    (index..pattern.len()).find(|&i| pattern[i] == ']')
}

/// True when `c` is in the class body `body` (the text between `[` and `]`).
fn class_matches(body: &[char], c: char) -> bool {
    let (negated, body) = match body.first() {
        Some('!' | '^') => (true, &body[1..]),
        _ => (false, body),
    };
    let mut found = false;
    let mut i = 0;
    while i < body.len() {
        if i + 2 < body.len() && body[i + 1] == '-' {
            found |= (body[i]..=body[i + 2]).contains(&c);
            i += 3;
        } else {
            found |= body[i] == c;
            i += 1;
        }
    }
    found != negated
}

fn mime_matches(rule: &str, mime: &str) -> bool {
    match rule.strip_suffix("/*") {
        Some(family) => mime.split_once('/').is_some_and(|(kind, _)| kind == family),
        None => rule == mime,
    }
}

/// A named filter: a file is shown when any of its patterns matches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterSpec {
    pub name: String,
    pub patterns: Vec<Pattern>,
}

impl FilterSpec {
    pub fn accepts(&self, file_name: &str) -> bool {
        self.patterns
            .iter()
            .any(|pattern| pattern.matches(file_name))
    }
}

/// Everything the dialog needs to show one chooser.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChooserSpec {
    pub kind: Kind,
    pub title: String,
    /// The folder to show first. `None` lets the dialog choose (home). The
    /// path's bytes are carried as they are, so a name that is not UTF-8
    /// survives the JSON boundary.
    #[serde(with = "folder_bytes", default)]
    pub folder: Option<PathBuf>,
    /// The suggested name for a save.
    pub name: Option<String>,
    pub multiple: bool,
    pub filters: Vec<FilterSpec>,
    /// Index into `filters` of the active filter.
    pub current_filter: Option<usize>,
    pub accept_label: Option<String>,
    /// The application's choices (encodings and the like). The dialog does not
    /// offer them yet, so each one is answered with its initial selection.
    #[serde(default)]
    pub choices: Vec<ChoiceSpec>,
}

/// One choice the application offers: a labelled pick from `options`, which
/// starts on `selected`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChoiceSpec {
    pub id: String,
    pub label: String,
    pub options: Vec<(String, String)>,
    pub selected: String,
}

impl ChooserSpec {
    pub fn new(kind: Kind, title: &str) -> Self {
        Self {
            kind,
            title: title.to_owned(),
            folder: None,
            name: None,
            multiple: false,
            filters: Vec::new(),
            current_filter: None,
            accept_label: None,
            choices: Vec::new(),
        }
    }

    /// True when a file called `file_name` is shown under the active filter.
    /// With no filters every file is shown.
    pub fn accepts(&self, file_name: &str) -> bool {
        match self.active_filter() {
            Some(filter) => filter.accepts(file_name),
            None => true,
        }
    }

    pub fn active_filter(&self) -> Option<&FilterSpec> {
        self.filters.get(self.current_filter.unwrap_or(0))
    }
}

/// The dialog program's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ChooserReply {
    /// The chosen paths, and the filter that was active when the choice was made.
    Chosen {
        paths: Vec<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filter: Option<FilterSpec>,
    },
    Cancelled,
    Failed {
        message: String,
    },
}

/// The folder a request should start in: the requested folder if it is an
/// existing directory, otherwise `fallback`.
pub fn resolve_folder(requested: Option<&Path>, fallback: &Path) -> PathBuf {
    match requested {
        Some(path) if path.is_absolute() && path.is_dir() => path.to_path_buf(),
        _ => fallback.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_rules_are_case_sensitive_shell_patterns() {
        assert!(Pattern::Glob("*.png".into()).matches("photo.png"));
        assert!(
            !Pattern::Glob("*.png".into()).matches("photo.PNG"),
            "globs are case-sensitive"
        );
        assert!(!Pattern::Glob("*.png".into()).matches("photo.jpg"));
        assert!(
            !Pattern::Glob("*.png".into()).matches(".png"),
            "a bare dot name is not an extension"
        );
        assert!(Pattern::Glob("Makefile".into()).matches("Makefile"));
        assert!(!Pattern::Glob("Makefile".into()).matches("makefile"));
        assert!(Pattern::Glob("*".into()).matches("anything"));
        assert!(Pattern::Glob("*.tar.gz".into()).matches("backup.tar.gz"));
        assert!(Pattern::Glob("a?c".into()).matches("abc"));
        assert!(!Pattern::Glob("a?c".into()).matches("ac"));
    }

    #[test]
    fn glob_bracket_classes_match_each_case_the_portal_documents() {
        let icons = Pattern::Glob("*.[iI][cC][oO]".into());
        assert!(icons.matches("icon.ICO"));
        assert!(icons.matches("icon.ico"));
        assert!(!icons.matches("icon.icon"));
        let case_sensitive = Pattern::Glob("*.ico".into());
        assert!(
            !case_sensitive.matches("icon.ICO"),
            "*.ico does not match an upper-case extension"
        );
        assert!(Pattern::Glob("file[0-9].txt".into()).matches("file7.txt"));
        assert!(!Pattern::Glob("file[0-9].txt".into()).matches("fileX.txt"));
        assert!(Pattern::Glob("file[!0-9].txt".into()).matches("fileX.txt"));
        assert!(
            Pattern::Glob("[abc".into()).matches("[abc"),
            "an unclosed class is a literal '['"
        );
    }

    #[test]
    fn mime_rules_match_exact_types_and_families() {
        assert!(Pattern::Mime("image/png".into()).matches("x.png"));
        assert!(!Pattern::Mime("image/png".into()).matches("x.jpg"));
        assert!(Pattern::Mime("image/*".into()).matches("x.jpg"));
        assert!(!Pattern::Mime("text/*".into()).matches("x.png"));
        assert!(!Pattern::Mime("image/*".into()).matches("no-extension"));
    }

    #[test]
    fn specs_pick_the_active_filter_or_accept_everything() {
        let mut spec = ChooserSpec::new(Kind::Open, "Open");
        assert!(spec.accepts("anything.bin"), "no filters shows every file");
        spec.filters = vec![
            FilterSpec {
                name: "Images".into(),
                patterns: vec![Pattern::Mime("image/*".into())],
            },
            FilterSpec {
                name: "Text".into(),
                patterns: vec![Pattern::Glob("*.txt".into())],
            },
        ];
        assert!(spec.accepts("a.png"));
        assert!(!spec.accepts("a.txt"));
        spec.current_filter = Some(1);
        assert!(spec.accepts("a.txt"));
        assert!(!spec.accepts("a.png"));
    }

    #[test]
    fn requested_folders_must_be_absolute_directories() {
        let home = Path::new("/home/someone");
        assert_eq!(resolve_folder(Some(Path::new("relative")), home), home);
        assert_eq!(
            resolve_folder(Some(Path::new("/no/such/dir/here")), home),
            home
        );
        assert_eq!(resolve_folder(None, home), home);
        assert_eq!(resolve_folder(Some(Path::new("/")), home), Path::new("/"));
    }

    #[test]
    fn a_folder_that_is_not_utf8_survives_the_json_boundary() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let mut spec = ChooserSpec::new(Kind::Open, "Open");
        spec.folder = Some(PathBuf::from(OsString::from_vec(b"/tmp/\xff".to_vec())));
        let json = serde_json::to_string(&spec).unwrap();
        let back: ChooserSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(back.folder, spec.folder);
        spec.folder = None;
        let json = serde_json::to_string(&spec).unwrap();
        assert_eq!(
            serde_json::from_str::<ChooserSpec>(&json).unwrap().folder,
            None
        );
    }

    #[test]
    fn a_reply_carries_the_filter_that_was_active() {
        let filter = FilterSpec {
            name: "Images".into(),
            patterns: vec![Pattern::Mime("image/*".into())],
        };
        let reply = ChooserReply::Chosen {
            paths: vec![PathBuf::from("/a.png")],
            filter: Some(filter.clone()),
        };
        let json = serde_json::to_string(&reply).unwrap();
        assert_eq!(serde_json::from_str::<ChooserReply>(&json).unwrap(), reply);
        // A reply from a dialog with no filter still parses, as before.
        let bare: ChooserReply =
            serde_json::from_str(r#"{"status":"chosen","paths":["/a"]}"#).unwrap();
        assert!(matches!(bare, ChooserReply::Chosen { filter: None, .. }));
    }

    #[test]
    fn specs_and_replies_round_trip_as_json() {
        let mut spec = ChooserSpec::new(Kind::Save, "Save As");
        spec.name = Some("draft.txt".into());
        spec.filters.push(FilterSpec {
            name: "Text".into(),
            patterns: vec![
                Pattern::Glob("*.txt".into()),
                Pattern::Mime("text/*".into()),
            ],
        });
        let json = serde_json::to_string(&spec).unwrap();
        assert_eq!(serde_json::from_str::<ChooserSpec>(&json).unwrap(), spec);
        for reply in [
            ChooserReply::Chosen {
                paths: vec![PathBuf::from("/a b/c")],
                filter: None,
            },
            ChooserReply::Cancelled,
            ChooserReply::Failed {
                message: "no file".into(),
            },
        ] {
            let json = serde_json::to_string(&reply).unwrap();
            assert_eq!(serde_json::from_str::<ChooserReply>(&json).unwrap(), reply);
        }
    }
}
