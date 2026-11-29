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

/// One element of a parsed glob pattern.
#[derive(Debug, Clone, PartialEq)]
enum Token {
    /// `*`: any run of characters, including none.
    Star,
    /// `?`: exactly one character.
    Any,
    /// A character that matches only itself.
    Literal(char),
    /// `[...]`: one character from `ranges` (inclusive), or from outside them
    /// when `negated` (the pattern starts with `!` or `^`).
    Class {
        ranges: Vec<(char, char)>,
        negated: bool,
    },
}

impl Token {
    /// Whether this token matches the single character `c`. A star matches
    /// runs, which the matcher handles itself.
    fn matches(&self, c: char) -> bool {
        match self {
            Token::Star => false,
            Token::Any => true,
            Token::Literal(literal) => *literal == c,
            Token::Class { ranges, negated } => {
                ranges.iter().any(|(lo, hi)| (*lo..=*hi).contains(&c)) != *negated
            }
        }
    }
}

/// Parse a glob into tokens once, so matching never re-reads the pattern.
fn tokenize(glob: &str) -> Vec<Token> {
    let chars: Vec<char> = glob.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '*' => {
                tokens.push(Token::Star);
                index += 1;
            }
            '?' => {
                tokens.push(Token::Any);
                index += 1;
            }
            '[' => match class_end(&chars[index..]) {
                Some(end) => {
                    tokens.push(parse_class(&chars[index + 1..index + end]));
                    index += end + 1;
                }
                None => {
                    tokens.push(Token::Literal('['));
                    index += 1;
                }
            },
            literal => {
                tokens.push(Token::Literal(literal));
                index += 1;
            }
        }
    }
    tokens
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

/// Parse a class body (the text between `[` and `]`).
fn parse_class(body: &[char]) -> Token {
    let (negated, body) = match body.first() {
        Some('!' | '^') => (true, &body[1..]),
        _ => (false, body),
    };
    let mut ranges = Vec::new();
    let mut index = 0;
    while index < body.len() {
        if index + 2 < body.len() && body[index + 1] == '-' {
            ranges.push((body[index], body[index + 2]));
            index += 3;
        } else {
            ranges.push((body[index], body[index]));
            index += 1;
        }
    }
    Token::Class { ranges, negated }
}

/// Match `tokens` against `text` in one pass. On a mismatch the matcher
/// retries from the most recent star, consuming one more character: the work
/// is O(tokens × text), not exponential in the number of stars.
fn wildcard_match(tokens: &[Token], text: &[char]) -> bool {
    let (mut token_index, mut text_index) = (0, 0);
    // The most recent star, and the text position where it began matching.
    let mut star: Option<usize> = None;
    let mut star_start = 0;
    while text_index < text.len() {
        match tokens.get(token_index) {
            Some(Token::Star) => {
                star = Some(token_index);
                star_start = text_index;
                token_index += 1;
            }
            Some(token) if token.matches(text[text_index]) => {
                token_index += 1;
                text_index += 1;
            }
            _ => match star {
                Some(star_index) => {
                    star_start += 1;
                    text_index = star_start;
                    token_index = star_index + 1;
                }
                None => return false,
            },
        }
    }
    tokens[token_index..]
        .iter()
        .all(|token| *token == Token::Star)
}

fn glob_matches(glob: &str, name: &str) -> bool {
    let mut tokens = tokenize(glob);
    let text: Vec<char> = name.chars().collect();
    // A leading `*` must not match all of a dot file's name: `*.png` does not
    // match `.png`. Requiring one character before that star says so directly.
    if text.first() == Some(&'.') && tokens.first() == Some(&Token::Star) {
        tokens.insert(0, Token::Any);
    }
    wildcard_match(&tokens, &text)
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
    fn star_matching_is_bounded_on_long_names() {
        // Recursive backtracking takes exponential time on this; the matcher does not.
        let pattern = format!("{}b", "*a".repeat(40));
        let name = "a".repeat(255);
        let started = std::time::Instant::now();
        assert!(!Pattern::Glob(pattern).matches(&name));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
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
