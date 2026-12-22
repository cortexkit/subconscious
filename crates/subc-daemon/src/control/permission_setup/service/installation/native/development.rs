use std::{
    fs::File,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use subc_control::PermissionSetupProgram::{self, Cerebellum, CerebellumFda, CerebellumPim};
use subc_os::open_regular_nofollow;

use crate::{
    program_origin::dev_placement::{lower_hex, DevelopmentRecord},
    supervise::FileStamp,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompanionRecord {
    schema: u32,
    program_sha256: String,
    published_commit: String,
    #[serde(deserialize_with = "companion_hash_object")]
    companions: CompanionHashes,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompanionHashes {
    #[serde(rename = "ck-cerebellum-pim")]
    pim: String,
    #[serde(rename = "ck-cerebellum-fda")]
    fda: String,
}

fn companion_hash_object<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<CompanionHashes, D::Error> {
    let raw = <&RawValue>::deserialize(deserializer)?;
    json_object(raw.get()).ok_or_else(|| serde::de::Error::custom("invalid companion digests"))
}

fn json_object<'a, T: Deserialize<'a>>(json: &'a str) -> Option<T> {
    // Struct deserialization also accepts positional arrays; placement records are objects.
    if !json.trim_start().starts_with('{') {
        return None;
    }
    serde_json::from_str(json).ok()
}

pub(super) struct Placement {
    main: Record,
    record: DevelopmentRecord,
    companions: Option<(Record, CompanionRecord)>,
}

impl Placement {
    pub(super) fn read(home: &Path, main_sha256: &str, needs_companions: bool) -> Option<Self> {
        let dir = home.join("run/dev-origin");
        let owner = rustix::process::geteuid().as_raw();
        let (main, record) = Record::read::<DevelopmentRecord>(dir.join("cerebellum.json"), owner)?;
        if record.schema != 1
            || record.module_id != "cerebellum"
            || record.program_sha256 != main_sha256
            || !lower_hex(&record.published_commit, 40)
        {
            return None;
        }
        let companions = needs_companions
            .then(|| Record::read::<CompanionRecord>(dir.join("cerebellum.companions.json"), owner))
            .flatten()
            .filter(|(_, companion)| {
                companion.schema == 1
                    && companion.program_sha256 == record.program_sha256
                    && companion.published_commit == record.published_commit
                    && lower_hex(&companion.companions.pim, 64)
                    && lower_hex(&companion.companions.fda, 64)
            });
        Some(Self {
            main,
            record,
            companions,
        })
    }

    pub(super) fn proof(&self, program: PermissionSetupProgram, digest: &str) -> Option<[u8; 32]> {
        if !self.main.unchanged() {
            return None;
        }
        let mut proof = Sha256::new();
        proof.update(b"permission-setup-dev-placement/v1\0");
        proof.update(self.record.program_sha256.as_bytes());
        proof.update(self.record.published_commit.as_bytes());
        match program {
            Cerebellum if digest != self.record.program_sha256 => return None,
            Cerebellum => {}
            CerebellumPim | CerebellumFda => {
                let (opened, companion) = self.companions.as_ref()?;
                let expected = if program == CerebellumPim {
                    &companion.companions.pim
                } else {
                    &companion.companions.fda
                };
                // Placement withdraws proof by unlinking the record. Check the current name,
                // not just the retained descriptor, after the installed image has been checked.
                if expected != digest || !opened.unchanged() {
                    return None;
                }
                proof.update(companion.companions.pim.as_bytes());
                proof.update(companion.companions.fda.as_bytes());
            }
        }
        Some(proof.finalize().into())
    }
}

struct Record {
    file: File,
    path: PathBuf,
    stamp: FileStamp,
}

impl Record {
    fn read<T: serde::de::DeserializeOwned>(path: PathBuf, owner: u32) -> Option<(Self, T)> {
        const LIMIT: u64 = 4096;
        let file = open_regular_nofollow(&path).ok()?;
        let stamp = FileStamp::read(&file)?;
        let metadata = file.metadata().ok()?;
        if metadata.uid() != owner || metadata.mode() & 0o7777 != 0o600 {
            return None;
        }
        let mut bytes = Vec::new();
        (&file).take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
        let opened = Self { file, path, stamp };
        if bytes.len() as u64 > LIMIT || !opened.unchanged() {
            return None;
        }
        Some((opened, json_object(std::str::from_utf8(&bytes).ok()?)?))
    }

    fn unchanged(&self) -> bool {
        FileStamp::read(&self.file) == Some(self.stamp)
            && open_regular_nofollow(&self.path)
                .ok()
                .and_then(|file| FileStamp::read(&file))
                == Some(self.stamp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt};

    struct Fixture {
        root: cortexkit_test_support::ScratchDir,
        companion_path: PathBuf,
        companion: serde_json::Value,
    }

    impl Fixture {
        fn new() -> Self {
            let root = cortexkit_test_support::ScratchDir::new("setup-dev-placement");
            let dir = root.join("run/dev-origin");
            fs::create_dir_all(&dir).unwrap();
            let main = "a".repeat(64);
            let commit = "1".repeat(40);
            let companion_path = dir.join("cerebellum.companions.json");
            let companion = json!({"schema":1,"program_sha256":main,"published_commit":commit,
                "companions":{"ck-cerebellum-fda":"b".repeat(64),"ck-cerebellum-pim":"c".repeat(64)}});
            write(&dir.join("cerebellum.json"), &json!({"schema":1,"module_id":"cerebellum", "program_sha256":main,"published_commit":commit}).to_string());
            write(&companion_path, &companion.to_string());
            Self {
                root,
                companion_path,
                companion,
            }
        }

        fn read(&self) -> Placement {
            Placement::read(self.root.path(), &"a".repeat(64), true).unwrap()
        }
    }

    fn write(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn companion_reader_rejects_positional_json() {
        let fixture = Fixture::new();
        assert!(fixture
            .read()
            .proof(CerebellumFda, &"b".repeat(64))
            .is_some());
        let hashes_as_array = json!(["c".repeat(64), "b".repeat(64)]);
        let record_as_array = json!([
            1,
            "a".repeat(64),
            "1".repeat(40),
            fixture.companion["companions"]
        ]);
        let mut nested_array = fixture.companion.clone();
        nested_array["companions"] = hashes_as_array;
        for invalid in [nested_array, record_as_array] {
            write(&fixture.companion_path, &invalid.to_string());
            assert!(fixture
                .read()
                .proof(CerebellumFda, &"b".repeat(64))
                .is_none());
        }
    }

    #[test]
    fn companion_reader_rejects_bad_schema_and_ownership_without_changing_main_proof() {
        let fixture = Fixture::new();
        let main_digest = "a".repeat(64);
        let main_proof = fixture.read().proof(Cerebellum, &main_digest).unwrap();
        let assert_main_only = || {
            let placement = fixture.read();
            assert_eq!(placement.proof(Cerebellum, &main_digest), Some(main_proof));
            assert!(placement.proof(CerebellumFda, &"b".repeat(64)).is_none());
            assert!(placement.proof(CerebellumPim, &"c".repeat(64)).is_none());
        };
        // Supply a different expected uid to exercise the descriptor owner check without chown.
        let foreign = rustix::process::geteuid().as_raw() ^ 1;
        assert!(Record::read::<CompanionRecord>(fixture.companion_path.clone(), foreign).is_none());
        fs::set_permissions(&fixture.companion_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_main_only();
        let valid = fixture.companion.to_string();
        for invalid in [
            valid.replacen("\"schema\":1", "\"schema\":1,\"schema\":1", 1),
            valid.replacen("\"schema\":1", "\"schema\":2", 1),
            valid.replace(&main_digest, &"d".repeat(64)),
            valid.replace(&"1".repeat(40), &"0".repeat(40)),
            valid.replacen("ck-cerebellum-pim", "unlisted", 1),
            valid.replace(&"c".repeat(64), &"C".repeat(64)),
        ] {
            assert_ne!(valid, invalid);
            write(&fixture.companion_path, &invalid);
            assert_main_only();
        }
        let mut incomplete = fixture.companion.clone();
        incomplete["companions"]
            .as_object_mut()
            .unwrap()
            .remove("ck-cerebellum-pim");
        write(&fixture.companion_path, &incomplete.to_string());
        assert_main_only();
    }

    #[test]
    fn companion_reader_rechecks_current_record_name_before_proving_helper() {
        let fixture = Fixture::new();
        let placement = fixture.read();
        let fda_digest = "b".repeat(64);
        let proof = placement.proof(CerebellumFda, &fda_digest).unwrap();
        assert_eq!(
            fixture.read().proof(CerebellumFda, &fda_digest),
            Some(proof)
        );

        let replacement = fixture.root.join("replacement");
        write(&replacement, &fixture.companion.to_string());
        fs::rename(&replacement, &fixture.companion_path).unwrap();
        assert!(placement.proof(CerebellumFda, &fda_digest).is_none());
        let current = fixture.read();
        assert_eq!(current.proof(CerebellumFda, &fda_digest), Some(proof));
        fs::remove_file(&fixture.companion_path).unwrap();
        assert!(current.proof(CerebellumFda, &fda_digest).is_none());
        assert!(current.proof(Cerebellum, &"a".repeat(64)).is_some());
    }
}
