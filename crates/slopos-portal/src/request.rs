//! Maps the portal's `a{sv}` options onto a [`ChooserSpec`].
//!
//! The option names and types follow the xdg-desktop-portal FileChooser
//! specification: `multiple` (b), `directory` (b), `filters` (a(sa(us))),
//! `current_filter` ((sa(us))), `current_folder` (ay, NUL-terminated),
//! `current_name` (s) and `accept_label` (s). `handle_token` is not read: the
//! frontend uses it to build the handle, and the backend is given the handle
//! itself. Unknown options are ignored, as the specification allows.

use std::collections::HashMap;
use std::path::PathBuf;

use zbus::zvariant::Value;

use crate::spec::{ChoiceSpec, ChooserSpec, FilterSpec, Kind, Pattern};
use slopos_ui::controls::file_chooser::validate_file_name;

pub type OptionMap<'a> = HashMap<&'a str, Value<'a>>;

/// Bounds on what one request may carry. A request over a bound is refused
/// before any dialog starts, so a caller cannot make the dialog process take
/// an unbounded list. A folder over [`MAX_PATH_LEN`] is a hint and is dropped.
pub const MAX_TITLE_LEN: usize = 512;
pub const MAX_FILTERS: usize = 32;
pub const MAX_PATTERNS: usize = 32;
pub const MAX_PATTERN_LEN: usize = 256;
pub const MAX_PATH_LEN: usize = 4096;
pub const MAX_CHOICES: usize = 16;
pub const MAX_CHOICE_OPTIONS: usize = 32;

/// Build the chooser for `kind` from the portal options. Invalid values are
/// errors; invalid hints (a folder that does not exist, an unusable name)
/// are dropped so the dialog falls back to its defaults.
pub fn parse_options(
    kind: Kind,
    title: &str,
    options: &OptionMap<'_>,
) -> Result<ChooserSpec, String> {
    if title.len() > MAX_TITLE_LEN {
        return Err(format!("title is longer than {MAX_TITLE_LEN} bytes"));
    }
    let mut spec = ChooserSpec::new(kind, title);
    spec.multiple = flag(options, "multiple")?;
    if kind == Kind::Open && flag(options, "directory")? {
        spec.kind = Kind::OpenFolder;
    }
    spec.filters = filters(options)?;
    spec.current_filter = current_filter(options)?;
    if spec.filters.is_empty() {
        // The specification lets `current_filter` act as the only filter.
        if let Some(only) = current_filter_spec(options)? {
            spec.filters.push(only);
            spec.current_filter = Some(0);
        }
    }
    if let Some(folder) = folder(options)? {
        spec.folder = Some(folder);
    }
    if let Some(name) = text(options, "current_name")? {
        match validate_file_name(&name) {
            Ok(()) => spec.name = Some(name),
            Err(error) => log::info!("ignoring current_name: {}", error.message()),
        }
    }
    spec.choices = choices(options)?;
    if let Some(label) = text(options, "accept_label")? {
        spec.accept_label = (!label.is_empty()).then_some(label);
    }
    Ok(spec)
}

type ChoiceWire = Vec<(String, String, Vec<(String, String)>, String)>;

/// The `choices` option, `a(ssa(ss)s)`: each choice's id, label, options and
/// initial selection. A selection that is not one of the options starts on
/// the first option. Over the bounds is an error before any dialog starts.
fn choices(options: &OptionMap<'_>) -> Result<Vec<ChoiceSpec>, String> {
    let Some(value) = options.get("choices") else {
        return Ok(Vec::new());
    };
    let wire = ChoiceWire::try_from(value.try_clone().map_err(|e| format!("choices: {e}"))?)
        .map_err(|_| "choices must be a(ssa(ss)s)".to_owned())?;
    if wire.len() > MAX_CHOICES {
        return Err(format!("more than {MAX_CHOICES} choices"));
    }
    wire.into_iter()
        .map(|(id, label, offered, selected)| {
            if offered.is_empty() || offered.len() > MAX_CHOICE_OPTIONS {
                return Err(format!("a choice needs 1 to {MAX_CHOICE_OPTIONS} options"));
            }
            let selected = if offered.iter().any(|(option, _)| *option == selected) {
                selected
            } else {
                offered[0].0.clone()
            };
            Ok(ChoiceSpec {
                id,
                label,
                options: offered,
                selected,
            })
        })
        .collect()
}

/// The `choices` result for the reply: each choice's id with its selection,
/// as `a(ss)`. Until the dialog offers choices, the selection is the initial one.
pub fn choices_result(choices: &[ChoiceSpec]) -> Value<'static> {
    let pairs: Vec<(String, String)> = choices
        .iter()
        .map(|choice| (choice.id.clone(), choice.selected.clone()))
        .collect();
    Value::from(pairs)
}

fn flag(options: &OptionMap<'_>, key: &str) -> Result<bool, String> {
    match options.get(key) {
        None => Ok(false),
        Some(value) => bool::try_from(value.try_clone().map_err(|e| format!("{key}: {e}"))?)
            .map_err(|_| format!("{key} must be a boolean")),
    }
}

fn text(options: &OptionMap<'_>, key: &str) -> Result<Option<String>, String> {
    match options.get(key) {
        None => Ok(None),
        Some(value) => String::try_from(value.try_clone().map_err(|e| format!("{key}: {e}"))?)
            .map(Some)
            .map_err(|_| format!("{key} must be a string")),
    }
}

type FilterWire = Vec<(String, Vec<(u32, String)>)>;

fn filter_from_wire((name, patterns): (String, Vec<(u32, String)>)) -> Result<FilterSpec, String> {
    if patterns.len() > MAX_PATTERNS {
        return Err(format!("a filter has more than {MAX_PATTERNS} patterns"));
    }
    if patterns
        .iter()
        .any(|(_, pattern)| pattern.len() > MAX_PATTERN_LEN)
    {
        return Err(format!(
            "a filter pattern is longer than {MAX_PATTERN_LEN} bytes"
        ));
    }
    let patterns = patterns
        .into_iter()
        .map(|(kind, pattern)| match kind {
            0 => Ok(Pattern::Glob(pattern)),
            1 => Ok(Pattern::Mime(pattern)),
            other => Err(format!("unknown filter pattern type {other}")),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(FilterSpec { name, patterns })
}

fn filters(options: &OptionMap<'_>) -> Result<Vec<FilterSpec>, String> {
    let Some(value) = options.get("filters") else {
        return Ok(Vec::new());
    };
    let wire = FilterWire::try_from(value.try_clone().map_err(|e| format!("filters: {e}"))?)
        .map_err(|_| "filters must be a(sa(us))".to_owned())?;
    if wire.len() > MAX_FILTERS {
        return Err(format!("more than {MAX_FILTERS} filters"));
    }
    wire.into_iter().map(filter_from_wire).collect()
}

/// The filter named by `current_filter`, if the request has one.
fn current_filter_spec(options: &OptionMap<'_>) -> Result<Option<FilterSpec>, String> {
    let Some(value) = options.get("current_filter") else {
        return Ok(None);
    };
    let wire = <(String, Vec<(u32, String)>)>::try_from(
        value
            .try_clone()
            .map_err(|e| format!("current_filter: {e}"))?,
    )
    .map_err(|_| "current_filter must be (sa(us))".to_owned())?;
    filter_from_wire(wire).map(Some)
}

/// The index of `current_filter` within `filters`, when it names one of them.
fn current_filter(options: &OptionMap<'_>) -> Result<Option<usize>, String> {
    let Some(wanted) = current_filter_spec(options)? else {
        return Ok(None);
    };
    let all = filters(options)?;
    Ok(all.iter().position(|filter| *filter == wanted))
}

/// The requested folder, as an absolute path. Bytes that are not UTF-8 are
/// kept as the path's raw bytes.
fn folder(options: &OptionMap<'_>) -> Result<Option<PathBuf>, String> {
    use std::os::unix::ffi::OsStringExt;
    let Some(value) = options.get("current_folder") else {
        return Ok(None);
    };
    let mut bytes = Vec::<u8>::try_from(
        value
            .try_clone()
            .map_err(|e| format!("current_folder: {e}"))?,
    )
    .map_err(|_| "current_folder must be ay".to_owned())?;
    while bytes.last() == Some(&0) {
        bytes.pop();
    }
    if bytes.is_empty() || bytes.contains(&0) || bytes.len() > MAX_PATH_LEN {
        return Ok(None);
    }
    Ok(Some(PathBuf::from(std::ffi::OsString::from_vec(bytes))))
}

/// The file names of a `SaveFiles` request (`files`, `aay`): each one a
/// single file name in filesystem bytes. A name with a separator, a NUL or
/// a dot component is refused, so each result stays inside the chosen folder.
pub fn save_file_names(options: &OptionMap<'_>) -> Result<Vec<PathBuf>, String> {
    use std::os::unix::ffi::OsStringExt;
    let Some(value) = options.get("files") else {
        return Err("files is required for SaveFiles".to_owned());
    };
    let names = Vec::<Vec<u8>>::try_from(value.try_clone().map_err(|e| format!("files: {e}"))?)
        .map_err(|_| "files must be aay".to_owned())?;
    if names.is_empty() {
        return Err("files must name at least one file".to_owned());
    }
    names
        .into_iter()
        .map(|mut bytes| {
            // The wire form is NUL-terminated; a name without the terminator is accepted too.
            if bytes.last() == Some(&0) {
                bytes.pop();
            }
            let valid = !bytes.is_empty()
                && bytes.len() <= 255
                && !bytes.contains(&0)
                && !bytes.contains(&b'/')
                && bytes != b"."
                && bytes != b"..";
            if valid {
                Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
            } else {
                Err("files must be single file names".to_owned())
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::Value;

    fn options(entries: Vec<(&'static str, Value<'static>)>) -> OptionMap<'static> {
        entries.into_iter().collect()
    }

    #[test]
    fn open_options_map_onto_the_spec() {
        let spec = parse_options(
            Kind::Open,
            "Open File",
            &options(vec![
                ("multiple", Value::from(true)),
                (
                    "filters",
                    Value::from(vec![(
                        "Images".to_owned(),
                        vec![(1u32, "image/*".to_owned()), (0u32, "*.PNG".to_owned())],
                    )]),
                ),
                ("accept_label", Value::from("Pick")),
            ]),
        )
        .unwrap();
        assert_eq!(spec.kind, Kind::Open);
        assert!(spec.multiple);
        assert_eq!(spec.filters[0].name, "Images");
        assert_eq!(spec.accept_label.as_deref(), Some("Pick"));
    }

    #[test]
    fn the_frontend_handle_token_is_not_read_and_unknown_options_are_ignored() {
        let spec = parse_options(
            Kind::Open,
            "Open",
            &options(vec![
                ("handle_token", Value::from("a/b")),
                ("something_new", Value::from(1u32)),
            ]),
        )
        .expect("the backend is given the handle, so the token is not checked");
        assert_eq!(spec.kind, Kind::Open);
    }

    #[test]
    fn directory_turns_an_open_into_a_folder_choice() {
        let spec = parse_options(
            Kind::Open,
            "Folder",
            &options(vec![("directory", Value::from(true))]),
        )
        .unwrap();
        assert_eq!(spec.kind, Kind::OpenFolder);
    }

    #[test]
    fn folders_and_names_are_hints_that_fall_back_quietly() {
        let mut folder_bytes = b"/tmp".to_vec();
        folder_bytes.push(0);
        let spec = parse_options(
            Kind::Save,
            "Save",
            &options(vec![
                ("current_folder", Value::from(folder_bytes)),
                ("current_name", Value::from("../escape")),
            ]),
        )
        .unwrap();
        assert_eq!(spec.folder, Some(PathBuf::from("/tmp")));
        assert_eq!(spec.name, None, "a name with a slash is dropped");
        let spec = parse_options(
            Kind::Save,
            "Save",
            &options(vec![("current_name", Value::from("notes.txt"))]),
        )
        .unwrap();
        assert_eq!(spec.name.as_deref(), Some("notes.txt"));
    }

    #[test]
    fn current_filter_selects_a_listed_filter() {
        let filter = ("Text".to_owned(), vec![(0u32, "*.txt".to_owned())]);
        let spec = parse_options(
            Kind::Open,
            "Open",
            &options(vec![
                (
                    "filters",
                    Value::from(vec![
                        ("Images".to_owned(), vec![(1u32, "image/*".to_owned())]),
                        filter.clone(),
                    ]),
                ),
                ("current_filter", Value::from(filter)),
            ]),
        )
        .unwrap();
        assert_eq!(spec.current_filter, Some(1));
    }

    #[test]
    fn current_filter_alone_is_the_only_filter() {
        let filter = ("Text".to_owned(), vec![(0u32, "*.txt".to_owned())]);
        let spec = parse_options(
            Kind::Open,
            "Open",
            &options(vec![("current_filter", Value::from(filter))]),
        )
        .unwrap();
        assert_eq!(spec.filters.len(), 1);
        assert_eq!(spec.current_filter, Some(0));
        assert!(spec.accepts("notes.txt"));
        assert!(!spec.accepts("image.png"), "the text filter is applied");
    }

    #[test]
    fn save_files_names_may_be_nul_terminated() {
        let mut options = OptionMap::new();
        options.insert("files", Value::from(vec![b"c.txt\0".to_vec()]));
        assert_eq!(
            save_file_names(&options).unwrap(),
            vec![PathBuf::from("c.txt")]
        );
        let mut options = OptionMap::new();
        options.insert("files", Value::from(vec![b"d\0e\0".to_vec()]));
        assert!(
            save_file_names(&options).is_err(),
            "an embedded NUL is refused"
        );
    }

    #[test]
    fn save_files_names_are_single_file_names() {
        let names = |list: Vec<Vec<u8>>| {
            let mut options = OptionMap::new();
            options.insert("files", Value::from(list));
            save_file_names(&options)
        };
        assert_eq!(
            names(vec![b"a.txt".to_vec(), b"b.txt".to_vec()]).unwrap(),
            vec![PathBuf::from("a.txt"), PathBuf::from("b.txt")]
        );
        for bad in [
            b"../escape".to_vec(),
            b"sub/name".to_vec(),
            b".".to_vec(),
            b"..".to_vec(),
            Vec::new(),
            b"nul\0byte".to_vec(),
        ] {
            assert!(names(vec![bad.clone()]).is_err(), "{bad:?} must be refused");
        }
        assert!(names(Vec::new()).is_err(), "no names is an error");
        assert!(
            save_file_names(&OptionMap::new()).is_err(),
            "files is required"
        );
    }

    #[test]
    fn choices_are_answered_with_their_initial_selection() {
        let choice = (
            "encoding".to_owned(),
            "Encoding".to_owned(),
            vec![
                ("utf8".to_owned(), "UTF-8".to_owned()),
                ("utf16".to_owned(), "UTF-16".to_owned()),
            ],
            "utf16".to_owned(),
        );
        let spec = parse_options(
            Kind::Save,
            "Save",
            &options(vec![("choices", Value::from(vec![choice]))]),
        )
        .unwrap();
        assert_eq!(spec.choices.len(), 1);
        assert_eq!(spec.choices[0].selected, "utf16");
        assert_eq!(
            choices_result(&spec.choices),
            Value::from(vec![("encoding".to_owned(), "utf16".to_owned())])
        );
        // An unknown initial selection starts on the first option.
        let unknown = (
            "encoding".to_owned(),
            "Encoding".to_owned(),
            vec![("utf8".to_owned(), "UTF-8".to_owned())],
            "latin1".to_owned(),
        );
        let spec = parse_options(
            Kind::Save,
            "Save",
            &options(vec![("choices", Value::from(vec![unknown]))]),
        )
        .unwrap();
        assert_eq!(spec.choices[0].selected, "utf8");
    }

    #[test]
    fn malformed_options_are_errors() {
        assert!(parse_options(
            Kind::Open,
            "x",
            &options(vec![("multiple", Value::from("yes"))])
        )
        .is_err());
        assert!(parse_options(
            Kind::Open,
            "x",
            &options(vec![(
                "filters",
                Value::from(vec![("Bad".to_owned(), vec![(9u32, "*".to_owned())])])
            )])
        )
        .is_err());
    }

    #[test]
    fn requests_over_the_bounds_are_refused_before_a_dialog_starts() {
        let long_title = "t".repeat(MAX_TITLE_LEN + 1);
        assert!(parse_options(Kind::Open, &long_title, &options(vec![])).is_err());
        let title_at_bound = "t".repeat(MAX_TITLE_LEN);
        assert!(parse_options(Kind::Open, &title_at_bound, &options(vec![])).is_ok());

        let many: Vec<(String, Vec<(u32, String)>)> = (0..=MAX_FILTERS)
            .map(|i| (format!("F{i}"), vec![(0u32, "*".to_owned())]))
            .collect();
        assert!(parse_options(
            Kind::Open,
            "x",
            &options(vec![("filters", Value::from(many))])
        )
        .is_err());

        let patterns: Vec<(u32, String)> =
            (0..=MAX_PATTERNS).map(|_| (0u32, "*".to_owned())).collect();
        assert!(parse_options(
            Kind::Open,
            "x",
            &options(vec![(
                "filters",
                Value::from(vec![("Many".to_owned(), patterns)])
            )])
        )
        .is_err());

        let long_pattern = "*".repeat(MAX_PATTERN_LEN + 1);
        assert!(parse_options(
            Kind::Open,
            "x",
            &options(vec![(
                "filters",
                Value::from(vec![("Long".to_owned(), vec![(0u32, long_pattern)])])
            )])
        )
        .is_err());
    }

    #[test]
    fn an_over_long_folder_is_a_hint_that_is_dropped() {
        let mut bytes = vec![b'/'; MAX_PATH_LEN + 1];
        bytes.push(0);
        let spec = parse_options(
            Kind::Save,
            "Save",
            &options(vec![("current_folder", Value::from(bytes))]),
        )
        .expect("a folder is a hint, not an error");
        assert_eq!(spec.folder, None);
    }
}
