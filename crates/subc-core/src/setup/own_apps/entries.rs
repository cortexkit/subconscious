//! Plans the own-apps switch and rollback without reserializing settings.

use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use subc_jsonc::{array_layout, ArrayChange, ArrayFragment, ArrayLayout, TextEdit};

pub(crate) mod file;
mod source;
#[cfg(test)]
mod tests;

pub(crate) fn apply(
    path: &Path,
    expected_bytes: Option<&[u8]>,
    new_text: &str,
) -> Result<(), Refusal> {
    file::apply(path, expected_bytes, new_text)
}

pub(crate) fn apply_delete(path: &Path, expected_bytes: &[u8]) -> Result<(), Refusal> {
    file::apply_delete(path, expected_bytes)
}

pub(super) fn read(path: &Path) -> Result<Option<Vec<u8>>, Refusal> {
    file::read(path)
}

const MAX_FILE: usize = 1024 * 1024;
pub(super) type Fingerprint = [u8; 32];

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum App {
    #[serde(rename = "opencode2")]
    OpenCode,
    Pi,
}

impl App {
    pub(super) const fn wire(self) -> &'static str {
        match self {
            Self::OpenCode => "opencode2",
            Self::Pi => "pi",
        }
    }

    fn member(self) -> &'static str {
        match self {
            Self::OpenCode => "plugins",
            Self::Pi => "packages",
        }
    }
}

pub(super) fn inspect(
    bytes: Option<&[u8]>,
    app: App,
    new_entry: &str,
) -> Result<(Parts, bool), Refusal> {
    let settings = Settings::read(bytes, app)?;
    let mut parts = Parts::default();
    let mut installed = false;
    let identity = source::identity(new_entry);
    for entry in settings.entries {
        match source::old_name(app, &entry) {
            Some("@cortexkit/aft-opencode" | "@cortexkit/aft-pi") => parts.aft = true,
            Some("@cortexkit/opencode-magic-context" | "@cortexkit/pi-magic-context") => {
                parts.magic_context = true;
            }
            _ => installed |= source::is(app, &entry, &identity),
        }
    }
    Ok((parts, installed))
}

pub(super) fn copied_plugin(bytes: &[u8], app: App, expected: &str) -> Result<bool, Refusal> {
    let expected = source::identity(expected);
    Ok(Settings::read(Some(bytes), app)?
        .entries
        .iter()
        .any(|value| source::copied_plugin(app, value, &expected)))
}

pub(super) fn old_plugin_lines(app: App, bytes: &[u8], member: &str) -> Vec<usize> {
    let result = || {
        let text = std::str::from_utf8(bytes).ok()?;
        let strict = subc_jsonc::jsonc_to_json(text).ok()?;
        let document: Value = serde_json::from_str(&strict).ok()?;
        let values = document[member].as_array()?;
        let layout = array_layout(text, &[member]).ok()??;
        Some(
            values
                .iter()
                .zip(layout.elements)
                .filter_map(|(value, element)| {
                    let old =
                        source::old_name(app, value).is_some_and(|name| name.starts_with('@'));
                    old.then(|| {
                        1 + text[..element.value.start]
                            .bytes()
                            .filter(|b| *b == b'\n')
                            .count()
                    })
                })
                .collect(),
        )
    };
    result().unwrap_or_default()
}

pub(super) fn old_plugin_or_unreadable(app: App, bytes: &[u8], member: &str) -> bool {
    let check =
        || {
            let text = std::str::from_utf8(bytes).ok()?;
            let json = subc_jsonc::jsonc_to_json(text).ok()?;
            let document = serde_json::from_str::<Value>(&json).ok()?;
            let Some(list) = document.as_object()?.get(member) else {
                return Some(false);
            };
            Some(list.as_array()?.iter().any(|entry| {
                source::old_name(app, entry).is_some_and(|name| name.starts_with('@'))
            }))
        };
    check().unwrap_or(true)
}

pub(super) fn saved_entry_lines(
    bytes: &[u8],
    app: App,
) -> Result<Vec<(&'static str, usize)>, Refusal> {
    let settings = Settings::read(Some(bytes), app)?;
    let Some(array) = settings.array else {
        return Ok(Vec::new());
    };
    Ok(settings
        .entries
        .iter()
        .zip(array.elements)
        .filter_map(|(value, element)| {
            Some((
                source::old_name(app, value)?,
                line_at(settings.text, element.value.start),
            ))
        })
        .collect())
}

/// Old plugins chosen for removal, and the tools the person disabled in Agent
/// Foundational Toolkit (AFT).
#[derive(Clone, Copy, Default, Deserialize, Serialize)]
pub(crate) struct Parts {
    pub aft: bool,
    pub magic_context: bool,
    pub bash_off: bool,
    pub apply_patch_off: bool,
}

/// A stable refusal code. No variant includes the settings or parser output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    InvalidJsonc,
    NotObject,
    NotArray,
    DuplicateMember,
    TooLarge,
    NotUtf8,
    InvalidNewEntry,
    Symlink,
    NotRegular,
    DifferentOwner,
    Changed,
    Io,
    PublishedNotSynced,
    RecoveryKept,
}

pub(crate) fn settings_file(
    app: App,
    home: &Path,
    mut env: impl FnMut(&str) -> Option<OsString>,
) -> Result<PathBuf, Refusal> {
    let mut directory = |name| env(name).filter(|path| !path.is_empty()).map(PathBuf::from);
    match app {
        App::Pi => Ok(directory("PI_CODING_AGENT_DIR")
            .unwrap_or_else(|| home.join(".pi").join("agent"))
            .join("settings.json")),
        App::OpenCode => {
            let dir = directory("OPENCODE_CONFIG_DIR").unwrap_or_else(|| {
                directory("XDG_CONFIG_HOME")
                    .unwrap_or_else(|| home.join(".config"))
                    .join("opencode")
            });
            let jsonc = dir.join("opencode.jsonc");
            let json = dir.join("opencode.json");
            if !entry_exists(&jsonc)? && entry_exists(&json)? {
                Ok(json)
            } else {
                Ok(jsonc)
            }
        }
    }
}

fn entry_exists(path: &Path) -> Result<bool, Refusal> {
    // A dangling link is present, so the write guard can refuse it instead of
    // quietly switching the settings file with lower precedence.
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(Refusal::Io),
    }
}

pub(crate) struct Switch {
    pub text: String,
    pub record: Record,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Record {
    app: App,
    installed: source::Identity,
    installed_form: Fingerprint,
    pub new_entry_was_present: bool,
    file_was_absent: bool,
    switched: Fingerprint,
    // Keep an inverse of the changed spans, not a copy of the user's file.
    #[serde(with = "inverse_wire")]
    inverse: Vec<TextEdit>,
    removed: Vec<Saved>,
}

impl Record {
    pub(super) const fn installed_file(&self) -> Fingerprint {
        self.switched
    }
}

#[derive(Deserialize, Serialize)]
struct Saved {
    name: OldName,
    index: usize,
    before: Option<Fingerprint>,
    after: Option<Fingerprint>,
    raw: SavedFragment,
}

#[derive(Deserialize, Serialize)]
struct SavedFragment {
    value: String,
    before_separator: String,
    after_separator: String,
}

#[derive(Serialize)]
#[serde(transparent)]
struct OldName(&'static str);

impl<'de> Deserialize<'de> for OldName {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let name = String::deserialize(d)?;
        [
            "@cortexkit/aft-opencode",
            "@cortexkit/aft-pi",
            "@cortexkit/opencode-magic-context",
            "@cortexkit/pi-magic-context",
            "-opencode.tool.shell",
            "-opencode.tool.patch",
        ]
        .into_iter()
        .find(|&old| old == name)
        .map(Self)
        .ok_or_else(|| serde::de::Error::custom("unrecognized app entry"))
    }
}

mod inverse_wire {
    use super::*;

    pub(super) fn serialize<S: serde::Serializer>(
        edits: &[TextEdit],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        edits
            .iter()
            .map(|edit| (edit.range.start, edit.range.end, edit.text.as_str()))
            .collect::<Vec<_>>()
            .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<TextEdit>, D::Error> {
        let rows = Vec::<(usize, usize, String)>::deserialize(deserializer)?;
        Ok(rows
            .into_iter()
            .map(|(start, end, text)| TextEdit {
                range: start..end,
                text,
            })
            .collect())
    }
}

impl SavedFragment {
    fn copy(fragment: ArrayFragment<'_>) -> Self {
        Self {
            value: fragment.value.to_owned(),
            before_separator: fragment.before_separator.to_owned(),
            after_separator: fragment.after_separator.to_owned(),
        }
    }

    fn fragment(&self) -> ArrayFragment<'_> {
        ArrayFragment {
            value: &self.value,
            before_separator: &self.before_separator,
            after_separator: &self.after_separator,
        }
    }
}

pub(crate) enum BackAction {
    Write(String),
    Delete,
    Unchanged,
}

pub(crate) struct Back {
    pub action: BackAction,
    pub left_alone: Vec<LeftAlone>,
    pub changed_new_entries: Vec<ChangedNewEntry>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LeftAlone {
    pub name: &'static str,
    pub reason: LeftAloneReason,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LeftAloneReason {
    AlreadyPresent,
    AlreadyRestored,
}

pub(crate) struct ChangedNewEntry {
    pub name: String,
    pub text: String,
    pub line: usize,
}

fn line_at(text: &str, start: usize) -> usize {
    text[..start].bytes().filter(|byte| *byte == b'\n').count() + 1
}

pub(super) fn plan_remove_loader(
    bytes: Option<&[u8]>,
    app: App,
    loader: &str,
) -> Result<BackAction, Refusal> {
    let settings = Settings::read(bytes, app)?;
    let Some(array) = settings.array else {
        return Ok(BackAction::Unchanged);
    };
    let value = Value::String(loader.to_owned());
    let identity = source::identity(source::entry(app, &value).ok_or(Refusal::InvalidNewEntry)?);
    let changes: Vec<_> = settings
        .entries
        .iter()
        .map(|value| {
            if source::is(app, value, &identity) {
                ArrayChange::Remove
            } else {
                ArrayChange::Keep
            }
        })
        .collect();
    let text = splice(
        settings.text,
        checked_edit(array.edit(settings.text, &changes))?,
    )
    .0;
    Ok(if text == settings.text {
        BackAction::Unchanged
    } else {
        BackAction::Write(text)
    })
}

/// `None` means no file exists; `Some(&[])` means an existing empty file.
pub(crate) fn plan_switch(
    bytes: Option<&[u8]>,
    app: App,
    new_entry: &str,
    parts: &Parts,
) -> Result<Switch, Refusal> {
    let settings = Settings::read(bytes, app)?;
    let Settings {
        text,
        entries,
        array,
    } = settings;
    let new_value = if new_entry.len() <= MAX_FILE {
        parse_value(new_entry).ok()
    } else {
        None
    }
    .ok_or(Refusal::InvalidNewEntry)?;
    let new_source = source::entry(app, &new_value).ok_or(Refusal::InvalidNewEntry)?;
    let installed = source::identity(new_source);
    if source::old_name(app, &new_value).is_some() {
        return Err(Refusal::InvalidNewEntry);
    }
    let existing = entries
        .iter()
        .position(|value| source::is(app, value, &installed));
    let encoded = new_value.to_string();
    let installed_form = if let (Some(array), Some(index)) = (&array, existing) {
        fingerprint(text[array.elements[index].annotated_span()].as_bytes())
    } else {
        fingerprint(encoded.as_bytes())
    };
    let mut removed = Vec::new();
    let edits = if let Some(array) = array {
        let removing_aft = parts.aft
            && entries
                .iter()
                .any(|value| source::old_name(app, value) == Some(source::aft(app)));
        let names: Vec<_> = entries
            .iter()
            .map(|value| source::selected(app, value, parts, removing_aft))
            .collect();
        let mut next_kept = None;
        let fingerprints: Vec<_> = entries.iter().map(value_fingerprint).collect();
        for (index, name) in names.iter().enumerate().rev() {
            if let Some(name) = name {
                removed.push(Saved {
                    name: OldName(name),
                    index,
                    before: index.checked_sub(1).map(|before| fingerprints[before]),
                    after: next_kept,
                    raw: SavedFragment::copy(array.elements[index].fragment(text)),
                });
            } else {
                next_kept = Some(fingerprints[index]);
            }
        }
        removed.reverse();
        let mut changes: Vec<_> = names
            .iter()
            .map(|name| {
                if name.is_some() {
                    ArrayChange::Remove
                } else {
                    ArrayChange::Keep
                }
            })
            .collect();
        let mut copied = entries.iter().enumerate().filter_map(|(index, value)| {
            source::copied_plugin(app, value, &installed).then_some(index)
        });
        let copied_entry = copied.next();
        if copied.next().is_some() {
            return Err(Refusal::InvalidNewEntry);
        }
        if let Some(index) = copied_entry {
            changes[index] = if existing.is_some() {
                ArrayChange::Remove
            } else {
                ArrayChange::Replace(&encoded)
            };
            checked_edit(array.edit(text, &changes))?
        } else if existing.is_some() {
            checked_edit(array.edit(text, &changes))?
        } else if let Some(first) = removed.first() {
            changes[first.index] = ArrayChange::Replace(&encoded);
            checked_edit(array.edit(text, &changes))?
        } else {
            checked_edit(array.insert(text, entries.len(), ArrayFragment::bare(&encoded)))?
        }
    } else {
        create_member(text, app, &encoded)?
    };
    let (text, inverse) = splice(text, edits);
    check_size(text.len())?;
    Ok(Switch {
        record: Record {
            app,
            installed,
            installed_form,
            new_entry_was_present: existing.is_some(),
            file_was_absent: bytes.is_none(),
            switched: fingerprint(text.as_bytes()),
            inverse,
            removed,
        },
        text,
    })
}

/// Reverse the original edits exactly when the switched file is untouched.
/// Otherwise remove the new source and merge the saved entries into the text
/// that is there now, without replacing an old package the person added back.
pub(crate) fn plan_back(bytes: Option<&[u8]>, record: &Record) -> Result<Back, Refusal> {
    let settings = Settings::read(bytes, record.app)?;
    let mut back = Back {
        action: BackAction::Unchanged,
        left_alone: Vec::new(),
        changed_new_entries: Vec::new(),
    };
    if bytes.is_some() && fingerprint(settings.text.as_bytes()) == record.switched {
        back.action = if record.file_was_absent {
            BackAction::Delete
        } else if record.inverse.is_empty() {
            BackAction::Unchanged
        } else {
            let mut end = 0;
            for edit in &record.inverse {
                if edit.range.start < end
                    || edit.range.start > edit.range.end
                    || !settings.text.is_char_boundary(edit.range.start)
                    || !settings.text.is_char_boundary(edit.range.end)
                {
                    return Err(Refusal::InvalidJsonc);
                }
                end = edit.range.end;
            }
            BackAction::Write(splice_with(settings.text, record.inverse.iter()).0)
        };
        return Ok(back);
    }

    let Settings {
        text: original,
        entries,
        array,
    } = settings;
    let mut text = if let Some(array) = array {
        let changes: Vec<_> = entries
            .iter()
            .zip(&array.elements)
            .map(|(value, element)| {
                if !source::is(record.app, value, &record.installed) {
                    return ArrayChange::Keep;
                }
                let raw = &original[element.annotated_span()];
                if fingerprint(raw.as_bytes()) != record.installed_form {
                    back.changed_new_entries.push(ChangedNewEntry {
                        name: record.installed.name().to_owned(),
                        text: raw.to_owned(),
                        line: line_at(original, element.annotated_span().start),
                    });
                }
                ArrayChange::Remove
            })
            .collect();
        splice(original, checked_edit(array.edit(original, &changes))?).0
    } else {
        original.to_owned()
    };

    let mut restored = Vec::new();
    for saved in &record.removed {
        if back.left_alone.iter().any(|left| left.name == saved.name.0) {
            continue;
        }
        if restored.contains(&saved.name.0) {
            back.left_alone.push(LeftAlone {
                name: saved.name.0,
                reason: LeftAloneReason::AlreadyRestored,
            });
            continue;
        }
        let current = Settings::read(Some(text.as_bytes()), record.app)?;
        if current
            .entries
            .iter()
            .any(|value| source::old_name(record.app, value) == Some(saved.name.0))
        {
            back.left_alone.push(LeftAlone {
                name: saved.name.0,
                reason: LeftAloneReason::AlreadyPresent,
            });
            continue;
        }
        let edits = if let Some(array) = current.array {
            checked_edit(array.insert(&text, saved.place(&current.entries), saved.raw.fragment()))?
        } else {
            // Recreate the member rather than trying to insert a comment into
            // the object itself. The usual array insertion places it safely.
            let (with_array, _) = splice(&text, create_member(&text, record.app, "")?);
            let array = checked_edit(array_layout(&with_array, &[record.app.member()]))?
                .ok_or(Refusal::InvalidJsonc)?;
            text = with_array;
            checked_edit(array.insert(&text, 0, saved.raw.fragment()))?
        };
        text = splice(&text, edits).0;
        restored.push(saved.name.0);
    }
    check_size(text.len())?;
    if text != original {
        back.action = BackAction::Write(text);
    }
    Ok(back)
}

impl Saved {
    fn place(&self, entries: &[Value]) -> usize {
        let find = |expected| {
            let expected = expected?;
            entries
                .iter()
                .enumerate()
                .filter(|(_, value)| value_fingerprint(value) == expected)
                .min_by_key(|(index, _)| self.index.abs_diff(*index))
                .map(|(index, _)| index)
        };
        match (find(self.before), find(self.after)) {
            (Some(before), Some(after)) if before >= after => after,
            (Some(before), _) => before + 1,
            (None, Some(after)) => after,
            (None, None) => self.index.min(entries.len()),
        }
    }
}

struct Settings<'a> {
    text: &'a str,
    entries: Vec<Value>,
    array: Option<ArrayLayout>,
}

impl<'a> Settings<'a> {
    fn read(bytes: Option<&'a [u8]>, app: App) -> Result<Self, Refusal> {
        let bytes = bytes.unwrap_or_default();
        check_size(bytes.len())?;
        let text = std::str::from_utf8(bytes).map_err(|_| Refusal::NotUtf8)?;
        let strict = checked_edit(subc_jsonc::jsonc_to_json(text))?;
        if strict.trim_matches([' ', '\t', '\r', '\n']).is_empty() {
            return Ok(Self {
                text,
                entries: Vec::new(),
                array: None,
            });
        }
        // Validate with serde_json first: the span and duplicate walkers
        // recurse and must not see documents beyond the parser's depth limit.
        let value: Value = serde_json::from_str(&strict).map_err(|_| Refusal::InvalidJsonc)?;
        let Value::Object(mut object) = value else {
            return Err(Refusal::NotObject);
        };
        if !checked_edit(subc_jsonc::jsonc_duplicate_keys(text))?.is_empty() {
            return Err(Refusal::DuplicateMember);
        }
        let (entries, array) = match object.remove(app.member()) {
            None => (Vec::new(), None),
            Some(Value::Array(entries)) => {
                let array = checked_edit(array_layout(text, &[app.member()]))?;
                (entries, array)
            }
            Some(_) => return Err(Refusal::NotArray),
        };
        Ok(Self {
            text,
            entries,
            array,
        })
    }
}

fn check_size(size: usize) -> Result<(), Refusal> {
    if size > MAX_FILE {
        Err(Refusal::TooLarge)
    } else {
        Ok(())
    }
}

fn parse_value(text: &str) -> Result<Value, Refusal> {
    let strict = checked_edit(subc_jsonc::jsonc_to_json(text))?;
    let value = serde_json::from_str(&strict).map_err(|_| Refusal::InvalidJsonc)?;
    if !checked_edit(subc_jsonc::jsonc_duplicate_keys(text))?.is_empty() {
        return Err(Refusal::DuplicateMember);
    }
    Ok(value)
}

fn checked_edit<T>(result: Result<T, String>) -> Result<T, Refusal> {
    result.map_err(|_| Refusal::InvalidJsonc)
}

pub(super) fn fingerprint(bytes: &[u8]) -> Fingerprint {
    Sha256::digest(bytes).into()
}

fn value_fingerprint(value: &Value) -> Fingerprint {
    fingerprint(value.to_string().as_bytes())
}

fn create_member(text: &str, app: App, value: &str) -> Result<Vec<TextEdit>, Refusal> {
    let member = format!("\"{}\": [{value}]", app.member());
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let insert = |at, text| TextEdit {
        range: at..at,
        text,
    };
    let strict = checked_edit(subc_jsonc::jsonc_to_json(text))?;
    if strict.trim_matches([' ', '\t', '\r', '\n']).is_empty() {
        let prefix = if text.contains(['/', '*']) && !text.ends_with('\n') {
            newline
        } else {
            ""
        };
        return Ok(vec![insert(text.len(), format!("{prefix}{{{member}}}"))]);
    }
    let root = checked_edit(subc_jsonc::jsonc_object_span(text, &[]))?.ok_or(Refusal::NotObject)?;
    let line = text[..root.closing_brace]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let closing_indent = &text[line..root.closing_brace];
    let mut edits = Vec::new();
    if let Some(last) = root.last_member_end.filter(|_| !root.has_trailing_comma) {
        edits.push(insert(last, ",".to_owned()));
    }
    let trailing = if root.has_trailing_comma { "," } else { "" };
    if closing_indent
        .bytes()
        .all(|byte| matches!(byte, b' ' | b'\t'))
    {
        let indent = text[..line]
            .lines()
            .find_map(|line| {
                let trimmed = line.trim_start_matches([' ', '\t']);
                let indent = &line[..line.len() - trimmed.len()];
                (!trimmed.is_empty()
                    && indent.len() > closing_indent.len()
                    && indent.starts_with(closing_indent))
                .then_some(indent)
            })
            .map_or_else(|| format!("{closing_indent}  "), str::to_owned);
        edits.push(insert(line, format!("{indent}{member}{trailing}{newline}")));
    } else {
        let space = if root.is_empty || text[..root.closing_brace].ends_with([' ', '\t']) {
            ""
        } else {
            " "
        };
        edits.push(insert(
            root.closing_brace,
            format!("{space}{member}{trailing}"),
        ));
    }
    Ok(edits)
}

fn splice(text: &str, edits: Vec<TextEdit>) -> (String, Vec<TextEdit>) {
    splice_with(text, &edits)
}

fn splice_with<'a>(
    text: &str,
    edits: impl IntoIterator<Item = &'a TextEdit>,
) -> (String, Vec<TextEdit>) {
    let mut output = String::with_capacity(text.len());
    let mut inverse = Vec::new();
    let mut cursor = 0;
    for edit in edits {
        output.push_str(&text[cursor..edit.range.start]);
        let start = output.len();
        output.push_str(&edit.text);
        inverse.push(TextEdit {
            range: start..output.len(),
            text: text[edit.range.clone()].to_owned(),
        });
        cursor = edit.range.end;
    }
    output.push_str(&text[cursor..]);
    (output, inverse)
}
