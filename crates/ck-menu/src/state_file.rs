//! The update cache occupies one field in the shared menu state file.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{json, Map, Value};

use crate::login_entry::write_atomic;

const UPDATE_CHECK: &str = "update_check";

#[derive(Clone, Debug, Default)]
pub(crate) struct Cache {
    pub last_attempt_ms: Option<u64>,
    pub result: Option<Value>,
    pub failed: bool,
    pub stale: bool,
    pub binaries: Option<Binaries>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Binaries {
    ck: Option<Stamp>,
    menu: Option<Stamp>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    size: u64,
    mtime_ns: i128,
}

impl Binaries {
    pub fn read(ck: &Path, menu: &Path) -> Self {
        Self {
            ck: Stamp::read(ck),
            menu: Stamp::read(menu),
        }
    }

    pub fn known(&self) -> bool {
        self.ck.is_some() && self.menu.is_some()
    }

    fn from_json(value: &Value) -> Self {
        Self {
            ck: value.get("ck").and_then(Stamp::from_json),
            menu: value.get("ck_menu").and_then(Stamp::from_json),
        }
    }

    fn json(&self) -> Value {
        json!({
            "ck": self.ck.as_ref().map(Stamp::json),
            "ck_menu": self.menu.as_ref().map(Stamp::json),
        })
    }
}

impl Stamp {
    fn read(path: &Path) -> Option<Self> {
        let metadata = fs::metadata(path).ok()?;
        let modified = metadata.modified().ok()?;
        let mtime_ns = match modified.duration_since(UNIX_EPOCH) {
            Ok(since) => since.as_nanos() as i128,
            Err(before) => -(before.duration().as_nanos() as i128),
        };
        Some(Self {
            size: metadata.len(),
            mtime_ns,
        })
    }

    fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            size: value.get("size")?.as_u64()?,
            mtime_ns: value.get("mtime_ns")?.as_str()?.parse().ok()?,
        })
    }

    fn json(&self) -> Value {
        // A decimal string keeps exact sub-second timestamps even in JSON readers using f64.
        json!({"size": self.size, "mtime_ns": self.mtime_ns.to_string()})
    }
}

pub(crate) fn unix_ms(now: SystemTime) -> u64 {
    now.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

pub(crate) struct StateFile(pub PathBuf);

impl StateFile {
    fn read(&self) -> io::Result<Map<String, Value>> {
        match fs::File::open(&self.0) {
            Ok(file) => serde_json::from_reader(file).map_err(io::Error::from),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Map::new()),
            Err(error) => Err(error),
        }
    }

    pub fn load(&self) -> io::Result<Cache> {
        let state = self.read()?;
        let Some(value) = state.get(UPDATE_CHECK) else {
            return Ok(Cache::default());
        };
        Ok(Cache {
            last_attempt_ms: value.get("last_attempt_unix_ms").and_then(Value::as_u64),
            result: value.get("last_result").filter(|v| !v.is_null()).cloned(),
            failed: value.get("last_attempt_failed").and_then(Value::as_bool) == Some(true),
            stale: value.get("stale").and_then(Value::as_bool) == Some(true),
            binaries: value
                .get("binaries")
                .filter(|v| v.is_object())
                .map(Binaries::from_json),
        })
    }

    pub fn save(&self, cache: &Cache) -> io::Result<()> {
        // Read at each write, so a change to login fields since load is not overwritten.
        let mut state = self.read()?;
        state.insert(
            UPDATE_CHECK.into(),
            json!({
                "last_attempt_unix_ms": cache.last_attempt_ms,
                "last_result": cache.result,
                "last_attempt_failed": cache.failed,
                "stale": cache.stale,
                "binaries": cache.binaries.as_ref().map(Binaries::json),
            }),
        );
        write_atomic(&self.0, |file| {
            serde_json::to_writer(file, &state).map_err(io::Error::from)
        })
    }
}
