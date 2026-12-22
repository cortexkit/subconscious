//! Disk placement evidence for launches admitted while the settings store is unstamped.

use std::{
    io::{self, Read},
    path::{Path, PathBuf},
};

use subc_os::{open_regular_nofollow, OpenRegularError};

use super::unstamped::{before_evidence_read, next_origin_read_sequence};

const RECORD_LIMIT: u64 = 4 * 1024;

#[derive(Clone, Debug)]
pub(crate) struct DevelopmentEvidence {
    pub(crate) path: PathBuf,
    pub(crate) record: DevelopmentRecord,
    pub(crate) read_sequence: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(deny_unknown_fields)]
pub(crate) struct DevelopmentRecord {
    pub(crate) schema: u32,
    pub(crate) module_id: String,
    pub(crate) program_sha256: String,
    pub(crate) published_commit: String,
}

pub(crate) fn derive_development(module: &str, hash: [u8; 32]) -> Option<DevelopmentEvidence> {
    crate::registry::module_id_path_hazard(module).ok()?;
    if cfg!(windows) && module.contains(':') {
        // On Windows a colon can select a stream inside another file, not a record file of its own.
        return None;
    }
    let path = crate::daemon_config::default_data_home()
        .join("cortexkit/run/dev-origin")
        .join(format!("{module}.json"));
    let (read_sequence, record) = read_development_record(&path);
    let record = record.ok()??;
    let sha256 = format!("{:x}", sha2::digest::Output::<sha2::Sha256>::from(hash));
    (record.module_id == module && record.program_sha256 == sha256).then_some(DevelopmentEvidence {
        path,
        record,
        read_sequence,
    })
}

pub(crate) fn read_development_record(path: &Path) -> (u64, io::Result<Option<DevelopmentRecord>>) {
    before_evidence_read(path, "a development placement record read");
    (next_origin_read_sequence(), read_record(path))
}

fn read_record(path: &Path) -> io::Result<Option<DevelopmentRecord>> {
    let file = match open_regular_nofollow(path) {
        Ok(file) => file,
        Err(OpenRegularError::Symlink | OpenRegularError::NotRegularFile) => return Ok(None),
        Err(OpenRegularError::Io(error))
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(OpenRegularError::Io(error)) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(RECORD_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > RECORD_LIMIT {
        return Ok(None);
    }
    Ok(serde_json::from_slice::<DevelopmentRecord>(&bytes)
        .ok()
        .filter(|record| {
            record.schema == 1
                && lower_hex(&record.program_sha256, 64)
                && lower_hex(&record.published_commit, 40)
        }))
}

pub(crate) fn lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn record_json() -> serde_json::Value {
        serde_json::json!({
            "schema": 1,
            "module_id": "widget",
            "program_sha256": "a".repeat(64),
            "published_commit": "b".repeat(40),
        })
    }

    #[test]
    fn dev_placement_reader_requires_valid_schema_and_fields() {
        let scratch = cortexkit_test_support::ScratchDir::new("dev-placement-schema");
        let path = scratch.join("widget.json");
        assert!(read_record(&path).unwrap().is_none());

        fs::write(&path, b"not JSON").unwrap();
        assert!(read_record(&path).unwrap().is_none());
        for (field, invalid) in [
            ("schema", serde_json::json!(2)),
            ("module_id", serde_json::json!(null)),
            ("program_sha256", serde_json::json!("A".repeat(64))),
            ("published_commit", serde_json::json!("b".repeat(39))),
            ("published_commit", serde_json::json!("g".repeat(40))),
            ("published_commit", serde_json::json!("B".repeat(40))),
            ("unexpected", serde_json::json!(true)),
        ] {
            let mut record = record_json();
            record[field] = invalid;
            fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
            assert!(read_record(&path).unwrap().is_none(), "{record}");
        }
        let mut missing = record_json().as_object().unwrap().clone();
        missing.remove("published_commit");
        fs::write(&path, serde_json::to_vec(&missing).unwrap()).unwrap();
        assert!(read_record(&path).unwrap().is_none());
    }

    #[test]
    fn dev_placement_reader_rejects_valid_json_over_limit() {
        let scratch = cortexkit_test_support::ScratchDir::new("dev-placement-size");
        let path = scratch.join("widget.json");
        let mut bytes = serde_json::to_vec(&record_json()).unwrap();
        bytes.resize(4096, b' ');
        fs::write(&path, &bytes).unwrap();
        assert_eq!(read_record(&path).unwrap().unwrap().module_id, "widget");
        bytes.push(b' ');
        fs::write(&path, bytes).unwrap();
        assert!(read_record(&path).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn dev_placement_reader_does_not_follow_the_record_symlink() {
        let scratch = cortexkit_test_support::ScratchDir::new("dev-placement-symlink");
        let path = scratch.join("widget.json");
        let real = scratch.join("real.json");
        fs::write(&real, serde_json::to_vec(&record_json()).unwrap()).unwrap();
        assert!(read_record(&real).unwrap().is_some());
        std::os::unix::fs::symlink(&real, &path).unwrap();
        assert!(read_record(&path).unwrap().is_none());
    }
}
