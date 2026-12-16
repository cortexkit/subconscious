use std::{
    collections::{btree_map::Entry, BTreeMap},
    fmt, fs, io,
    path::{Path, PathBuf},
};

use serde::{de, Deserializer};
use serde_json::{value::RawValue, Value};

use super::install_journal::is_reparse_point;
use crate::window::journal::paths::canonical;

/// Each declared store's format, keyed by its path from the module data folder.
pub type StoreFormats = BTreeMap<String, u32>;
/// Each non-path format name and the format number the release can read.
pub type NamedFormats = BTreeMap<String, u32>;

#[derive(Default)]
pub(super) struct ReleaseFormats {
    pub stores: Option<StoreFormats>,
    pub named: NamedFormats,
}

pub(super) fn inventory_field(stores: &StoreFormats) -> Option<Value> {
    (!stores.is_empty()).then(|| serde_json::json!(stores))
}

pub(super) fn decode(raw: &RawValue) -> Result<StoreFormats, serde_json::Error> {
    decode_map(raw, "store path", valid_relative_path)
}

pub(super) fn decode_named(raw: &RawValue) -> Result<NamedFormats, serde_json::Error> {
    decode_map(raw, "format name", |name| {
        name.len() <= 64
            && name
                .as_bytes()
                .first()
                .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
            && name.bytes().all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'.' | b'_' | b'-')
            })
    })
}

pub(super) fn installed_named_formats(row: &Value) -> NamedFormats {
    row.get("formats")
        .and_then(|value| serde_json::value::to_raw_value(value).ok())
        .and_then(|raw| decode_named(&raw).ok())
        .unwrap_or_default()
}

fn valid_relative_path(path: &str) -> bool {
    !path.contains(['\\', ':'])
        && path
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | ".."))
}

fn decode_map(
    raw: &RawValue,
    key_kind: &'static str,
    valid_key: fn(&str) -> bool,
) -> Result<BTreeMap<String, u32>, serde_json::Error> {
    struct FormatVisitor {
        key_kind: &'static str,
        valid_key: fn(&str) -> bool,
    }

    impl<'de> de::Visitor<'de> for FormatVisitor {
        type Value = BTreeMap<String, u32>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a map of format integers")
        }

        fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut formats = BTreeMap::new();
            // A serde_json::Value map would already have lost repeated keys.
            while let Some((key, format)) = map.next_entry::<String, &RawValue>()? {
                if !(self.valid_key)(&key) {
                    return Err(de::Error::custom(format_args!("invalid {}", self.key_kind)));
                }
                // Read the number as a double, like the worker's JSON parser.
                let format = format
                    .get()
                    .parse::<f64>()
                    .ok()
                    .filter(|n| (1.0..=f64::from(i32::MAX)).contains(n) && n.fract() == 0.0)
                    .ok_or_else(|| de::Error::custom("invalid format number"))?;
                match formats.entry(key) {
                    Entry::Vacant(entry) => entry.insert(format as u32),
                    Entry::Occupied(_) => {
                        return Err(de::Error::custom(format_args!(
                            "duplicate {}",
                            self.key_kind
                        )));
                    }
                };
            }
            Ok(formats)
        }
    }

    let mut deserializer = serde_json::Deserializer::from_str(raw.get());
    deserializer.deserialize_map(FormatVisitor {
        key_kind,
        valid_key,
    })
}

/// Check a declared store just before filesystem use. A missing store or parent
/// is allowed, but the module folder and each existing path below it must not
/// redirect through a symlink or Windows reparse point.
pub fn resolve_store_path(data_folder: &Path, relative: &str) -> Result<PathBuf, String> {
    if !valid_relative_path(relative) {
        return Err(format!("invalid relative store path {relative:?}"));
    }
    let data_folder = std::path::absolute(data_folder)
        .map_err(|err| format!("{}: {err}", data_folder.display()))?;
    check_store_path(&data_folder, true)?;
    let mut path = canonical(&data_folder)?;
    let mut segments = relative.split('/').peekable();
    while let Some(segment) = segments.next() {
        path.push(segment);
        check_store_path(&path, segments.peek().is_some())?;
    }
    Ok(path)
}

fn check_store_path(path: &Path, directory: bool) -> Result<(), String> {
    let reason = match fs::symlink_metadata(path) {
        Ok(meta) if is_reparse_point(&meta) => "symlink or reparse point".to_string(),
        Ok(meta) if directory && !meta.is_dir() => "not a directory".to_string(),
        Ok(_) => return Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => err.to_string(),
    };
    Err(format!("{}: {reason}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    #[test]
    fn stores_can_be_absent_at_use() {
        let root = ScratchDir::new("absent-release-store");
        let data = root.join("module");
        let path = resolve_store_path(&data, "subdir/db.sqlite").unwrap();
        assert_eq!(
            path,
            root.path()
                .canonicalize()
                .unwrap()
                .join("module")
                .join("subdir")
                .join("db.sqlite")
        );
        assert!(!data.exists());
    }

    #[cfg(unix)]
    #[test]
    fn stores_refuse_symlinked_ancestors_at_use_even_if_the_store_is_absent() {
        let root = ScratchDir::new("symlinked-release-store");
        let data = root.join("module");
        let outside = root.join("outside");
        fs::create_dir(&data).unwrap();
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, data.join("link")).unwrap();
        let refusal = resolve_store_path(&data, "link/db.sqlite").unwrap_err();
        assert!(
            refusal.ends_with("link: symlink or reparse point"),
            "{refusal}"
        );
    }
}
