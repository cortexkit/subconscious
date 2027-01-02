//! The hub record, `hub.json` in ck-bus's store: what hub setup produced and what the hub
//! has issued and revoked since. It holds public keys, key ids, the listener
//! certificate and issue records only, never key material.
//!
//! The certificate's DER is kept here so every restart serves the same bytes; it is
//! rebuilt only when the TLS key rotates. Issue records are keyed on the computer's
//! fingerprint, because a machine id is a name the computer reports, never an authority.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use cortexkit_bus_naming::federation::HubName;
use serde_json::{json, Map, Value};

use super::conf::{HubPorts, HUB_ADMIN_PORT, HUB_LEAF_PORT};
use crate::bootstrap::store::{read_json_with, write_atomic};

pub const HUB_RECORD_FILE: &str = "hub.json";

/// One computer's leaf credential as last issued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issued {
    /// The computer's machine id, the `{box}` its grant names.
    pub box_id: String,
    pub leaf_nkey: String,
    pub issued_at: i64,
    /// The last issue time of each earlier key whose JWT may still be live.
    pub previous_keys: BTreeMap<String, i64>,
    /// The previous hub names whose inbox still held messages at the last issue. The
    /// grant of that issue includes them, so they are kept to derive the same grant.
    pub draining: Vec<HubName>,
}

/// A computer the hub stopped serving.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    pub box_id: String,
    pub leaf_nkey: String,
    pub removed_at: i64,
}

/// Durable progress for the JetStream store belonging to this record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryChange {
    Changing,
    Changed { changed_at_ms: u64 },
    Deleting { changed_at_ms: u64 },
    OldDeleted { changed_at_ms: u64 },
}

impl MemoryChange {
    fn to_json(self) -> Value {
        let (state, changed_at_ms) = match self {
            Self::Changing => return json!({"state": "changing"}),
            Self::Changed { changed_at_ms } => ("changed", changed_at_ms),
            Self::Deleting { changed_at_ms } => ("deleting", changed_at_ms),
            Self::OldDeleted { changed_at_ms } => ("old_deleted", changed_at_ms),
        };
        json!({"state": state, "changed_at_ms": changed_at_ms})
    }

    fn parse(value: &Value) -> Result<Self, String> {
        if value["state"] == "changing" {
            return Ok(Self::Changing);
        }
        let changed_at_ms = value["changed_at_ms"]
            .as_u64()
            .ok_or("memory_change.changed_at_ms is missing or not a timestamp")?;
        match value["state"].as_str() {
            Some("changed") => Ok(Self::Changed { changed_at_ms }),
            Some("deleting") => Ok(Self::Deleting { changed_at_ms }),
            Some("old_deleted") => Ok(Self::OldDeleted { changed_at_ms }),
            _ => Err("unrecognized memory_change.state".into()),
        }
    }
}

/// What hub setup produced, and the issue and revocation state since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubRecord {
    /// The hub operator (`O...`): the vault's `signing:bus-hub-operator:1`.
    pub operator_public: String,
    /// The vault `key_id` of each hub key when setup last ran; a different current
    /// one means the operator rotated that key and setup runs again.
    pub operator_key_id: String,
    pub account_key_id: String,
    pub tls_key_id: String,
    /// The hub system account and the user's hub account (`A...`).
    pub system_account: String,
    pub hub_account: String,
    /// The listener certificate, DER.
    pub cert_der: Vec<u8>,
    pub spki_sha256: String,
    pub issued: BTreeMap<String, Issued>,
    pub removed: BTreeMap<String, Removed>,
    /// Leaf keys revoked in the hub account JWT, each with its cutoff.
    pub revocations: BTreeMap<String, i64>,
    /// False while a revocation has been recorded here but not yet read back from the
    /// hub server.
    pub revocations_pushed: bool,
    /// The ports hub setup chose, or the ones the hub moved to since. A record from before
    /// they were chosen has none, and its hub uses the usual ones.
    pub leaf_port: Option<u16>,
    pub admin_port: Option<u16>,
    /// The generation of the hub row that this identity last served as the hub under. A hub
    /// that was made new because this computer took the role back has the row's generation
    /// here, which keeps a restart before the first link from making it new once more. A
    /// record from an earlier ck-bus has none.
    pub role_generation: Option<String>,
    pub memory_change: Option<MemoryChange>,
    pub last_renewal: Option<FinishedRenewal>,
}

/// The last requested renewal and whether its planned restart has been attempted.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct FinishedRenewal {
    pub request_key: String,
    pub hub_id: String,
    pub restart_attempted: bool,
}

impl HubRecord {
    pub fn ports(&self) -> HubPorts {
        HubPorts {
            leaf: self.leaf_port.unwrap_or(HUB_LEAF_PORT),
            admin: self.admin_port.unwrap_or(HUB_ADMIN_PORT),
        }
    }
}

pub enum RecordFile {
    Absent,
    Present(Box<HubRecord>),
    Damaged { path: PathBuf, reason: String },
}

pub fn record_path(store_root: &Path) -> PathBuf {
    store_root.join(HUB_RECORD_FILE)
}

pub fn read(store_root: &Path) -> RecordFile {
    read_with(store_root, |path| std::fs::read(path))
}

pub(crate) fn read_with(
    store_root: &Path,
    read: impl FnOnce(&Path) -> std::io::Result<Vec<u8>>,
) -> RecordFile {
    let path = record_path(store_root);
    match read_json_with(&path, read) {
        Ok(None) => RecordFile::Absent,
        Ok(Some(value)) => match parse(&value) {
            Ok(record) => RecordFile::Present(Box::new(record)),
            Err(reason) => RecordFile::Damaged { path, reason },
        },
        Err(reason) => RecordFile::Damaged { path, reason },
    }
}

pub fn write(store_root: &Path, record: &HubRecord) -> Result<(), String> {
    let path = record_path(store_root);
    write_atomic(&path, &to_json(record)).map_err(|error| format!("{}: {error}", path.display()))
}

pub fn to_json(record: &HubRecord) -> Value {
    let issued: Map<String, Value> = record
        .issued
        .iter()
        .map(|(fingerprint, issued)| {
            (
                fingerprint.clone(),
                json!({
                    "box": issued.box_id,
                    "leaf_nkey": issued.leaf_nkey,
                    "issued_at": issued.issued_at,
                    "previous_keys": issued.previous_keys,
                    "draining": issued.draining.iter().map(HubName::as_str).collect::<Vec<_>>(),
                }),
            )
        })
        .collect();
    let removed: Map<String, Value> = record
        .removed
        .iter()
        .map(|(fingerprint, removed)| {
            (
                fingerprint.clone(),
                json!({
                    "box": removed.box_id,
                    "leaf_nkey": removed.leaf_nkey,
                    "removed_at": removed.removed_at,
                }),
            )
        })
        .collect();
    let mut value = json!({
        "operator_public": record.operator_public,
        "operator_key_id": record.operator_key_id,
        "account_key_id": record.account_key_id,
        "tls_key_id": record.tls_key_id,
        "system_account": record.system_account,
        "hub_account": record.hub_account,
        "cert_der_b64": URL_SAFE_NO_PAD.encode(&record.cert_der),
        "spki_sha256": record.spki_sha256,
        "issued": issued,
        "removed": removed,
        "revocations": record.revocations,
        "revocations_pushed": record.revocations_pushed,
    });
    for (name, port) in [
        ("leaf_port", record.leaf_port),
        ("admin_port", record.admin_port),
    ] {
        if let Some(port) = port {
            value[name] = json!(port);
        }
    }
    if let Some(generation) = &record.role_generation {
        value["role_generation"] = json!(generation);
    }
    if let Some(change) = record.memory_change {
        value["memory_change"] = change.to_json();
    }
    if let Some(finished) = &record.last_renewal {
        value["last_renewal"] = json!(finished);
    }
    value
}

pub fn parse(value: &Value) -> Result<HubRecord, String> {
    let text = |name: &str| {
        value[name]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| format!("{name} is missing or not a string"))
    };
    let entries = |name: &str| -> Result<Map<String, Value>, String> {
        value[name]
            .as_object()
            .cloned()
            .ok_or_else(|| format!("{name} is not an object"))
    };
    let field = |entry: &Value, name: &str, what: &str| {
        entry[name]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| format!("{what}: {name} is missing"))
    };
    let port = |name: &str| {
        value
            .get(name)
            .map(|port| {
                port.as_u64()
                    .and_then(|port| u16::try_from(port).ok())
                    .filter(|port| *port != 0)
                    .ok_or_else(|| format!("{name} is not a port"))
            })
            .transpose()
    };
    let mut issued = BTreeMap::new();
    for (fingerprint, entry) in entries("issued")? {
        issued.insert(
            fingerprint.clone(),
            Issued {
                box_id: field(&entry, "box", &fingerprint)?,
                leaf_nkey: field(&entry, "leaf_nkey", &fingerprint)?,
                issued_at: entry["issued_at"].as_i64().unwrap_or_default(),
                previous_keys: entry
                    .get("previous_keys")
                    .map(|keys| {
                        serde_json::from_value(keys.clone())
                            .map_err(|error| format!("{fingerprint}: previous_keys: {error}"))
                    })
                    .transpose()?
                    .unwrap_or_default(),
                draining: entry["draining"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|name| {
                        HubName::parse(name.as_str().unwrap_or_default())
                            .map_err(|error| format!("{fingerprint}: draining: {error}"))
                    })
                    .collect::<Result<_, _>>()?,
            },
        );
    }
    let mut removed = BTreeMap::new();
    for (fingerprint, entry) in entries("removed")? {
        removed.insert(
            fingerprint.clone(),
            Removed {
                box_id: field(&entry, "box", &fingerprint)?,
                leaf_nkey: field(&entry, "leaf_nkey", &fingerprint)?,
                removed_at: entry["removed_at"].as_i64().unwrap_or_default(),
            },
        );
    }
    let revocations = entries("revocations")?
        .into_iter()
        .map(|(key, at)| {
            at.as_i64()
                .map(|at| (key.clone(), at))
                .ok_or_else(|| format!("revocation of {key} has no time"))
        })
        .collect::<Result<_, _>>()?;
    Ok(HubRecord {
        operator_public: text("operator_public")?,
        operator_key_id: text("operator_key_id")?,
        account_key_id: text("account_key_id")?,
        tls_key_id: text("tls_key_id")?,
        system_account: text("system_account")?,
        hub_account: text("hub_account")?,
        cert_der: URL_SAFE_NO_PAD
            .decode(text("cert_der_b64")?)
            .map_err(|_| "cert_der_b64 is not base64url".to_string())?,
        spki_sha256: text("spki_sha256")?,
        issued,
        removed,
        revocations,
        revocations_pushed: value["revocations_pushed"].as_bool().unwrap_or(false),
        leaf_port: port("leaf_port")?,
        admin_port: port("admin_port")?,
        role_generation: value["role_generation"].as_str().map(str::to_string),
        // A word of a newer version, or damage here, must not cost the whole record: the
        // mailbox itself says that the change was asked for.
        memory_change: value
            .get("memory_change")
            .and_then(|change| MemoryChange::parse(change).ok()),
        last_renewal: value
            .get("last_renewal")
            .map(|finished| serde_json::from_value(finished.clone()))
            .transpose()
            .map_err(|error| format!("last_renewal: {error}"))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_round_trips_through_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut record = HubRecord {
            operator_public: "OOP".into(),
            operator_key_id: "k1".into(),
            account_key_id: "k2".into(),
            tls_key_id: "k3".into(),
            system_account: "ASYS".into(),
            hub_account: "AHUB".into(),
            cert_der: vec![0x30, 0x00, 0xff],
            spki_sha256: "ab".repeat(32),
            issued: BTreeMap::new(),
            removed: BTreeMap::new(),
            revocations: BTreeMap::from([("UOLD".to_string(), 7)]),
            revocations_pushed: false,
            leaf_port: Some(7432),
            admin_port: Some(17432),
            role_generation: Some("5".into()),
            memory_change: Some(MemoryChange::Changed { changed_at_ms: 42 }),
            last_renewal: None,
        };
        record.issued.insert(
            "f".repeat(32),
            Issued {
                box_id: "0".repeat(32),
                leaf_nkey: "UKEY".into(),
                issued_at: 5,
                previous_keys: BTreeMap::from([("UOLDER".to_string(), 3)]),
                draining: vec![HubName::from_key_pin(&"cd".repeat(32)).unwrap()],
            },
        );
        assert!(matches!(read(dir.path()), RecordFile::Absent));
        write(dir.path(), &record).unwrap();
        match read(dir.path()) {
            RecordFile::Present(read) => assert_eq!(*read, record),
            _ => panic!("the record did not read back"),
        }

        // A record from before the ports were chosen reads as the usual ones and is
        // written back without them.
        let mut old = to_json(&record);
        let members = old.as_object_mut().unwrap();
        members.remove("leaf_port");
        members.remove("admin_port");
        // Nor did it say which hub row it served under.
        members.remove("role_generation");
        let read_old = parse(&old).unwrap();
        assert_eq!(
            read_old.ports(),
            HubPorts {
                leaf: HUB_LEAF_PORT,
                admin: HUB_ADMIN_PORT
            }
        );
        assert_eq!(read_old.role_generation, None);
        assert_eq!(to_json(&read_old), old);
        old["admin_port"] = json!(70000);
        assert_eq!(parse(&old).unwrap_err(), "admin_port is not a port");

        std::fs::write(record_path(dir.path()), b"{").unwrap();
        assert!(matches!(read(dir.path()), RecordFile::Damaged { .. }));
    }
}
