//! Verifying delivered setting records with the fleet record format crate.
//!
//! The daemon checks every signature itself. The only keys it trusts are the
//! device keys listed in the delivery, which come from the fleet's key
//! registry module; settings are never verified against a computer key.

use std::collections::BTreeMap;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use cortexkit_fleet_records::{
    fingerprint, verify, Context, DeviceKey, KeyBook, Kind, Record, Refusal, Setting, Signer,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{digest::Output, Digest as _, Sha256};
use subc_protocol::fleet_settings::{FleetDeliverDevice, FleetDeviceKeyForm};

use super::super::GateError;
use crate::config_store::FleetSettingRow;

/// Hash the canonical record itself, independently of its signing container.
pub(super) fn record_digest(setting: &Setting) -> Result<Output<Sha256>, Refusal> {
    let bytes = Record::Setting(setting.clone()).canonical_bytes()?;
    Ok(Sha256::digest(bytes))
}

/// The lookup digest for a held record, if its stored container can be read.
pub(crate) fn held_record_digest(row: &FleetSettingRow) -> Option<String> {
    let decoded = Delivered::decode(&row.container_b64url, &row.payload_b64url).ok()?;
    Some(format!("{:x}", record_digest(&decoded.record).ok()?))
}

/// The fingerprint of the device key that signed a held record. The signature
/// was checked when the record arrived.
pub(super) fn held_signer(row: &FleetSettingRow) -> Option<String> {
    let bytes = URL_SAFE_NO_PAD.decode(&row.container_b64url).ok()?;
    let container: Container<'_> = serde_json::from_slice(&bytes).ok()?;
    match serde_json::from_str(container.signer.get()).ok()? {
        Signer::Device { fingerprint } => Some(fingerprint),
        _ => None,
    }
}

/// Device keys from one delivery, indexed by fingerprint.
pub(crate) struct DeviceBook(BTreeMap<String, DeviceKey>);

impl DeviceBook {
    /// Every row must be well formed: its fingerprint is the SHA-256 of its key
    /// bytes, the bytes match the declared form, and no fingerprint repeats. A
    /// malformed row refuses the whole delivery rather than silently dropping a key.
    pub(crate) fn new(devices: &[FleetDeliverDevice]) -> Result<Self, GateError> {
        let invalid =
            |detail: &str| GateError::new("invalid_control_body", format!("devices: {detail}"));
        let mut keys = BTreeMap::new();
        for device in devices {
            let key = URL_SAFE_NO_PAD
                .decode(&device.key_b64url)
                .map_err(|_| invalid("key_b64url is not unpadded base64url"))?;
            let form_matches = match device.form {
                FleetDeviceKeyForm::P256 => key.len() == 65 && key[0] == 4,
                FleetDeviceKeyForm::Rsa => key.len() == 294,
                _ => false,
            };
            if !form_matches {
                return Err(invalid("key bytes do not match the key form"));
            }
            if fingerprint(&key) != device.fingerprint {
                return Err(invalid("fingerprint does not match the key"));
            }
            let entry = DeviceKey {
                public_key: key,
                registered_at_ms: device.registered_at_ms,
                removed_after: device.removed_after_ms,
            };
            if keys.insert(device.fingerprint.clone(), entry).is_some() {
                return Err(invalid("a fingerprint is listed twice"));
            }
        }
        Ok(Self(keys))
    }
}

impl KeyBook for DeviceBook {
    fn device(&self, fingerprint: &str) -> Option<DeviceKey> {
        self.0.get(fingerprint).cloned()
    }

    fn computer(&self, _box_id: &str) -> Vec<[u8; 32]> {
        Vec::new()
    }
}

/// A delivered record before verification. `record` is decoded only to name
/// the record in its answer; nothing in it is trusted yet.
pub(crate) struct Delivered {
    pub record: Setting,
    /// The container with the detached value attached, as the crate verifies it.
    container: Vec<u8>,
}

/// Whether a held record that doesn't apply may be promoted, as checked
/// against the newest device keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Standing {
    /// It verifies: it may be promoted.
    Good,
    /// The record format answers `signer_removed`: it must be dropped.
    Removed,
    /// It doesn't verify for another reason (its device isn't listed, or was
    /// removed before the record was issued), or a check without a delivery
    /// can't tell: it is kept but not promoted.
    Unknown,
}

/// Why a delivered record can't be answered or can't be verified.
pub(crate) enum Undelivered {
    /// The record id can't be read, so no answer can name it.
    Unnamed,
    /// The record is named but refused before signature checks.
    Refused { record_id: String, reason: Refusal },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Container<'a> {
    #[serde(borrow)]
    record: &'a RawValue,
    #[serde(borrow)]
    signer: &'a RawValue,
    signature: String,
    /// The digests that one signature covers together, this record's among them.
    #[serde(
        borrow,
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    digests: Option<&'a RawValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    payload: Option<String>,
}

/// Keeps a `null`, which the record format refuses, instead of reading it as absent.
fn present<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(deserializer).map(Some)
}

impl Delivered {
    /// Decode the container and attach the detached value. A container that
    /// already carries a value must carry exactly the delivered one.
    pub(crate) fn decode(
        container_b64url: &str,
        payload_b64url: &str,
    ) -> Result<Self, Undelivered> {
        let bytes = URL_SAFE_NO_PAD
            .decode(container_b64url)
            .map_err(|_| Undelivered::Unnamed)?;
        let wire: Container<'_> =
            serde_json::from_slice(&bytes).map_err(|_| Undelivered::Unnamed)?;
        let refused = |record_id: &str, reason| Undelivered::Refused {
            record_id: record_id.to_owned(),
            reason,
        };
        let record = match Record::decode(wire.record.get().as_bytes()) {
            Ok(Record::Setting(setting)) => setting,
            Ok(Record::Grant(grant)) => return Err(refused(&grant.id, Refusal::KindUnexpected)),
            Ok(Record::Revoke(revoke)) => return Err(refused(&revoke.id, Refusal::KindUnexpected)),
            _ => return Err(Undelivered::Unnamed),
        };
        if wire
            .payload
            .as_deref()
            .is_some_and(|carried| carried != payload_b64url)
        {
            return Err(refused(&record.id, Refusal::RecordInvalid));
        }
        let container = serde_json::to_vec(&Container {
            payload: Some(payload_b64url.to_owned()),
            ..wire
        })
        .map_err(|_| refused(&record.id, Refusal::RecordInvalid))?;
        Ok(Self { record, container })
    }

    /// Run every check of the record format against the delivered keys.
    pub(crate) fn verify(
        &self,
        fleet_id: &str,
        machine_id: &str,
        now_ms: u64,
        keys: &DeviceBook,
    ) -> Result<Vec<u8>, Refusal> {
        let verified = verify(
            &self.container,
            &Context {
                expected_kinds: &[Kind::Setting],
                fleet_id,
                machine_id,
                now_ms,
                keys,
                first_apply: true,
            },
        )?;
        match (verified.record, verified.payload) {
            (Record::Setting(setting), Some(payload)) if setting == self.record => Ok(payload),
            _ => Err(Refusal::RecordInvalid),
        }
    }
}
