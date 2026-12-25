//! Signed fleet setting records for tests, made with fixed P-256 device keys.
//! ECDSA signatures here are deterministic (RFC 6979), so the same inputs
//! always produce the same records.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use cortexkit_fleet_records::{
    encode_container, encode_list_container, fingerprint, list_signing_input, signing_input,
    Record, Setting, SettingSubject, Signer,
};
use p256::ecdsa::{signature::Signer as _, Signature, SigningKey};
use sha2::{Digest as _, Sha256};
use subc_control::config::ConfigFleetPlan;
use subc_protocol::fleet_settings::{
    FleetDeliverDevice, FleetDeliverRecord, FleetDeliverRequest, FleetDeviceKeyForm,
};

use super::{plan::SETTING_GUARD_ID, subject::FleetValue};

pub(crate) const FLEET: &str = "fleet-test";
pub(crate) const MACHINE: &str = "0123456789abcdef0123456789abcdef";
/// A fixed "now" for records, well inside the five-minute clock skew.
pub(crate) const NOW_MS: u64 = 1_700_000_000_000;

pub(crate) struct TestDevice {
    key: SigningKey,
    pub public: Vec<u8>,
    pub fingerprint: String,
}

impl TestDevice {
    pub(crate) fn new(seed: u8) -> Self {
        let mut bytes = [0u8; 32];
        bytes[0] = 1;
        bytes[31] = seed;
        let key = SigningKey::from_bytes(&bytes.into()).expect("valid test scalar");
        let public = key
            .verifying_key()
            .to_encoded_point(false)
            .as_bytes()
            .to_vec();
        Self {
            fingerprint: fingerprint(&public),
            key,
            public,
        }
    }

    pub(crate) fn row(
        &self,
        registered_at_ms: u64,
        removed_after_ms: Option<u64>,
    ) -> FleetDeliverDevice {
        FleetDeliverDevice {
            fingerprint: self.fingerprint.clone(),
            form: FleetDeviceKeyForm::P256,
            key_b64url: URL_SAFE_NO_PAD.encode(&self.public),
            registered_at_ms,
            removed_after_ms,
        }
    }

    /// The detached-value container for `setting`, signed by this device.
    pub(crate) fn sign(&self, setting: &Setting, payload: &[u8]) -> FleetDeliverRecord {
        let record = Record::Setting(setting.clone());
        let signer = Signer::Device {
            fingerprint: self.fingerprint.clone(),
        };
        let signature: Signature = self.key.sign(&signing_input(&record, &signer));
        let container = encode_container(&record, &signer, signature.to_der().as_bytes(), None)
            .expect("valid test record");
        FleetDeliverRecord {
            container_b64url: URL_SAFE_NO_PAD.encode(container),
            payload_b64url: URL_SAFE_NO_PAD.encode(payload),
        }
    }

    /// The containers of several settings that this device signed with one signature.
    pub(crate) fn sign_together(&self, settings: &[(Setting, Vec<u8>)]) -> Vec<FleetDeliverRecord> {
        let records: Vec<Record> = settings
            .iter()
            .map(|(setting, _)| Record::Setting(setting.clone()))
            .collect();
        let mut digests: Vec<String> = records
            .iter()
            .map(|record| format!("{:x}", Sha256::digest(record.canonical_bytes().unwrap())))
            .collect();
        digests.sort();
        let signer = Signer::Device {
            fingerprint: self.fingerprint.clone(),
        };
        let signature: Signature = self
            .key
            .sign(&list_signing_input(&digests, &signer).expect("valid test list"));
        records
            .iter()
            .zip(settings)
            .map(|(record, (_, payload))| FleetDeliverRecord {
                container_b64url: URL_SAFE_NO_PAD.encode(
                    encode_list_container(
                        record,
                        &signer,
                        &digests,
                        signature.to_der().as_bytes(),
                        None,
                    )
                    .expect("valid test list"),
                ),
                payload_b64url: URL_SAFE_NO_PAD.encode(payload),
            })
            .collect()
    }

    /// Sign the record a `config.plan` reply returned, as the app does.
    pub(crate) fn sign_plan(&self, plan: &ConfigFleetPlan) -> FleetDeliverRecord {
        let bytes = URL_SAFE_NO_PAD.decode(&plan.record_b64url).unwrap();
        let Record::Setting(setting) = Record::decode(&bytes).unwrap() else {
            panic!("plan returned another record kind");
        };
        let payload = URL_SAFE_NO_PAD.decode(&plan.payload_b64url).unwrap();
        self.sign(&setting, &payload)
    }
}

/// A planned record with this id and a fixed time in place of the random id
/// and the clock, so that samples and digests are the same in every run.
pub(crate) fn with_fixed_id(mut plan: ConfigFleetPlan, id: &str) -> ConfigFleetPlan {
    let bytes = URL_SAFE_NO_PAD.decode(&plan.record_b64url).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
        plan.record
    );
    let Record::Setting(mut record) = Record::decode(&bytes).unwrap() else {
        panic!("expected a setting record: {}", plan.record);
    };
    record.id = id.to_owned();
    record.issued_at_ms = NOW_MS;
    let bytes = Record::Setting(record).canonical_bytes().unwrap();
    plan.record = serde_json::from_slice(&bytes).unwrap();
    plan.record_b64url = URL_SAFE_NO_PAD.encode(bytes);
    plan
}

/// A setting record and its payload bytes.
pub(crate) fn setting(
    module: &str,
    pointer: &str,
    value: &FleetValue,
    generation: u64,
    supersedes: Option<&str>,
    id: &str,
) -> (Setting, Vec<u8>) {
    let payload = serde_jcs::to_vec(&value.payload()).unwrap();
    let setting = Setting {
        id: id.to_owned(),
        fleet_id: FLEET.to_owned(),
        issuer: SETTING_GUARD_ID.to_owned(),
        subject: SettingSubject {
            guard: module.to_owned(),
            key: pointer.to_owned(),
        },
        value_digest: format!("{:x}", Sha256::digest(&payload)),
        supersedes: supersedes.map(str::to_owned),
        generation,
        issued_at_ms: NOW_MS - 1_000,
    };
    (setting, payload)
}

/// A 32-hex-digit record id built from one repeated digit.
pub(crate) fn id(digit: char) -> String {
    std::iter::repeat_n(digit, 32).collect()
}

pub(crate) fn request(
    devices: Vec<FleetDeliverDevice>,
    records: Vec<FleetDeliverRecord>,
) -> FleetDeliverRequest {
    FleetDeliverRequest {
        fleet_id: FLEET.to_owned(),
        devices,
        records,
    }
}

/// Compare a fleet sample with `vectors/config-settings-v1/<name>`. With
/// `UPDATE_GOLDEN` set, write it instead, under `CONFIG_SETTINGS_VECTOR_OUTPUT`
/// when that names a directory.
pub(crate) fn vector(name: &str, sample: &serde_json::Value) {
    let update = std::env::var_os("UPDATE_GOLDEN").is_some();
    let directory = update
        .then(|| std::env::var_os("CONFIG_SETTINGS_VECTOR_OUTPUT"))
        .flatten()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../vectors/config-settings-v1")
        });
    let mut bytes = serde_json::to_vec_pretty(sample).unwrap();
    bytes.push(b'\n');
    let path = directory.join(name);
    if update && std::fs::read(&path).ok().as_deref() != Some(bytes.as_slice()) {
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(&path, &bytes).unwrap();
    }
    assert_eq!(
        std::fs::read(&path).unwrap_or_default(),
        bytes,
        "{name}; regenerate with UPDATE_GOLDEN=1"
    );
}
