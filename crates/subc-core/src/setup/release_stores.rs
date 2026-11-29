use std::{
    collections::{btree_map::Entry, BTreeMap},
    fmt, fs, io,
    path::{Path, PathBuf},
};

use serde::{de, Deserialize, Deserializer};
use serde_json::{value::RawValue, Value};

use super::install_journal::is_reparse_point;
use crate::window::journal::paths::canonical;

/// Each declared store's format, keyed by its path from the module data folder.
pub type StoreFormats = BTreeMap<String, u32>;

pub(super) fn inventory_field(stores: &StoreFormats) -> Option<Value> {
    (!stores.is_empty()).then(|| serde_json::json!(stores))
}

pub(super) fn decode(raw: &RawValue) -> Result<StoreFormats, serde_json::Error> {
    serde_json::from_str::<StoreMap>(raw.get()).map(|stores| stores.0)
}

fn valid_relative_path(path: &str) -> bool {
    !path.contains(['\\', ':'])
        && path
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | ".."))
}

struct StoreMap(StoreFormats);

impl<'de> Deserialize<'de> for StoreMap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StoreVisitor;

        impl<'de> de::Visitor<'de> for StoreVisitor {
            type Value = StoreMap;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a map of store paths to format integers")
            }

            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<StoreMap, A::Error> {
                let mut stores = BTreeMap::new();
                // A serde_json::Value map would already have lost repeated keys.
                while let Some((path, format)) = map.next_entry::<String, &RawValue>()? {
                    if !valid_relative_path(&path) {
                        return Err(de::Error::custom("invalid relative store path"));
                    }
                    // Read the number as a double, like the worker's JSON parser.
                    let format = format
                        .get()
                        .parse::<f64>()
                        .ok()
                        .filter(|n| (1.0..=f64::from(i32::MAX)).contains(n) && n.fract() == 0.0)
                        .ok_or_else(|| de::Error::custom("invalid store format"))?;
                    match stores.entry(path) {
                        Entry::Vacant(entry) => entry.insert(format as u32),
                        Entry::Occupied(_) => {
                            return Err(de::Error::custom("duplicate store path"));
                        }
                    };
                }
                Ok(StoreMap(stores))
            }
        }

        deserializer.deserialize_map(StoreVisitor)
    }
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
