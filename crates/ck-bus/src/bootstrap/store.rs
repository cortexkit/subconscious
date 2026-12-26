//! The local store for account, user and federation state.
//!
//! Every write replaces the file through a new sibling and flushes both the new file and its directory
//! before returning, so a completed save survives a sudden power loss. Bootstrap does not
//! rewrite damaged account or user records: `account.json` fails closed, and a damaged
//! `own_users.json` is left untouched and named.
//!
//! These records do not hold key material. `account.json` keeps only the PUBLIC half of the
//! box account's identity key; its seed existed only in the memory of the process that
//! created the account.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use serde_json::{json, Value};
use subc_protocol::MachineId;

use crate::{
    bootstrap::replace_file::{remove_leftovers, replace_file},
    credentials::latest_issue::LatestIssue,
};

pub const ACCOUNT_FILE: &str = "account.json";
pub const OWN_USERS_FILE: &str = "own_users.json";
/// The federation account's record, in the same shape as `account.json` with
/// `acct` = `fed_<machine id>`.
pub const FED_ACCOUNT_FILE: &str = "fed_account.json";
const LAST_LINKED_HUB_FILE: &str = "last_linked_hub.json";
const LEAF_CONNECTION_FILE: &str = "leaf_connection.json";
const LATEST_ISSUE_FILE: &str = "latest_issue.json";

/// What `account.json` names: the machine id and `{acct}` this store last served, and
/// the box account's identity public key (`A...`), which is the account's id on the
/// server and never changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRecord {
    pub machine_id: String,
    pub acct: String,
    pub account_public: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountFile {
    /// No file. Absence is neutral: the server may still hold the account.
    Absent,
    Present(AccountRecord),
    /// Unreadable, unparsable or inconsistent; the reason names what is wrong.
    Damaged {
        path: PathBuf,
        reason: String,
    },
}

/// ck-bus's own users, as public keys only. `pending_revocation` carries an earlier
/// incarnation's box users until a claims update revoking them is read back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnUsers {
    pub box_users: Vec<String>,
    pub system_users: Vec<String>,
    pub pending_revocation: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnUsersFile {
    Absent,
    Present(OwnUsers),
    Damaged { path: PathBuf, reason: String },
}

/// The store root for durable local state.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn account_path(&self) -> PathBuf {
        self.root.join(ACCOUNT_FILE)
    }

    pub fn own_users_path(&self) -> PathBuf {
        self.root.join(OWN_USERS_FILE)
    }

    /// Removes a stale `*.tmp` left by a write that died before its rename. It was
    /// never the file of record, so removing it loses nothing.
    pub fn remove_stale_tmp(&self) {
        for name in [
            ACCOUNT_FILE,
            OWN_USERS_FILE,
            FED_ACCOUNT_FILE,
            LAST_LINKED_HUB_FILE,
            LEAF_CONNECTION_FILE,
            LATEST_ISSUE_FILE,
        ] {
            remove_leftovers(&self.root.join(name));
        }
    }

    pub fn read_account(&self) -> AccountFile {
        self.read_account_with(|path| fs::read(path))
    }

    pub(crate) fn read_account_with(
        &self,
        read: impl FnOnce(&Path) -> io::Result<Vec<u8>>,
    ) -> AccountFile {
        let path = self.account_path();
        let value = match read_json_with(&path, read) {
            Ok(None) => return AccountFile::Absent,
            Ok(Some(value)) => value,
            Err(reason) => return AccountFile::Damaged { path, reason },
        };
        match parse_account(&value) {
            Ok(record) => AccountFile::Present(record),
            Err(reason) => AccountFile::Damaged { path, reason },
        }
    }

    pub fn write_account(&self, record: &AccountRecord) -> io::Result<()> {
        write_atomic(
            &self.account_path(),
            &json!({
                "machine_id": record.machine_id,
                "acct": record.acct,
                "account_public": record.account_public,
            }),
        )
    }

    pub fn federation_account_path(&self) -> PathBuf {
        self.root.join(FED_ACCOUNT_FILE)
    }

    /// The federation account's record. Damage is handled as for `account.json`: named,
    /// never repaired by a rewrite.
    pub fn read_federation_account(&self) -> AccountFile {
        self.read_federation_account_with(|path| fs::read(path))
    }

    pub(crate) fn read_federation_account_with(
        &self,
        read: impl FnOnce(&Path) -> io::Result<Vec<u8>>,
    ) -> AccountFile {
        let path = self.federation_account_path();
        let value = match read_json_with(&path, read) {
            Ok(None) => return AccountFile::Absent,
            Ok(Some(value)) => value,
            Err(reason) => return AccountFile::Damaged { path, reason },
        };
        match parse_record(&value, "fed_") {
            Ok(record) => AccountFile::Present(record),
            Err(reason) => AccountFile::Damaged { path, reason },
        }
    }

    pub fn write_federation_account(&self, record: &AccountRecord) -> io::Result<()> {
        write_atomic(
            &self.federation_account_path(),
            &json!({
                "machine_id": record.machine_id,
                "acct": record.acct,
                "account_public": record.account_public,
            }),
        )
    }

    pub(crate) fn read_last_linked_hub(&self) -> Result<Option<String>, String> {
        let path = self.root.join(LAST_LINKED_HUB_FILE);
        read_json(&path)
            .and_then(|value| {
                value
                    .map(|value| {
                        value["fingerprint"]
                            .as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| "missing hub fingerprint".to_string())
                    })
                    .transpose()
            })
            .map_err(|error| format!("{}: {error}", path.display()))
    }

    pub(crate) fn write_last_linked_hub(&self, fingerprint: &str) -> io::Result<()> {
        write_atomic(
            &self.root.join(LAST_LINKED_HUB_FILE),
            &json!({"fingerprint": fingerprint}),
        )
    }

    /// What the leaf connection to the hub was signed with, as the leaf area wrote it.
    pub(crate) fn read_leaf_connection(&self) -> Result<Option<Value>, String> {
        let path = self.root.join(LEAF_CONNECTION_FILE);
        read_json(&path).map_err(|error| format!("{}: {error}", path.display()))
    }

    pub(crate) fn write_leaf_connection(&self, connection: &Value) -> io::Result<()> {
        write_atomic(&self.root.join(LEAF_CONNECTION_FILE), connection)
    }

    /// Has `latest` go on from the time an earlier process recorded, and records later
    /// ones here. A file that can't be read is named and then replaced: refusing to sign
    /// would do more harm than a revocation that misses a JWT from a clock that was ahead.
    pub fn keep_latest_issue(&self, latest: &LatestIssue) {
        let path = self.root.join(LATEST_ISSUE_FILE);
        let recorded = read_json(&path).and_then(|value| {
            value.map_or(Ok(0), |value| {
                value["issued_at"]
                    .as_i64()
                    .ok_or_else(|| "issued_at is not a time".to_string())
            })
        });
        let recorded = recorded.unwrap_or_else(|reason| {
            super::log_event(
                "ckbus.bootstrap.latest_issue_damaged",
                json!({
                    "level": "WARN",
                    "path": path.display().to_string(),
                    "reason": reason,
                }),
            );
            0
        });
        latest.keep(
            recorded,
            Box::new(move |issued_at| write_atomic(&path, &json!({ "issued_at": issued_at }))),
        );
    }

    pub fn read_own_users(&self) -> OwnUsersFile {
        self.read_own_users_with(|path| fs::read(path))
    }

    pub(crate) fn read_own_users_with(
        &self,
        read: impl FnOnce(&Path) -> io::Result<Vec<u8>>,
    ) -> OwnUsersFile {
        let path = self.own_users_path();
        let value = match read_json_with(&path, read) {
            Ok(None) => return OwnUsersFile::Absent,
            Ok(Some(value)) => value,
            Err(reason) => return OwnUsersFile::Damaged { path, reason },
        };
        let list = |name: &str| -> Result<Vec<String>, String> {
            value
                .get(name)
                .and_then(Value::as_array)
                .ok_or_else(|| format!("{name} is not a list"))?
                .iter()
                .map(|entry| {
                    entry
                        .as_str()
                        .filter(|key| key.starts_with('U'))
                        .map(str::to_string)
                        .ok_or_else(|| format!("{name} holds a value that is not a user key"))
                })
                .collect()
        };
        let parsed = (|| {
            Ok::<_, String>(OwnUsers {
                box_users: list("box")?,
                system_users: list("system")?,
                pending_revocation: list("pending_revocation")?,
            })
        })();
        match parsed {
            Ok(users) => OwnUsersFile::Present(users),
            Err(reason) => OwnUsersFile::Damaged { path, reason },
        }
    }

    pub fn write_own_users(&self, users: &OwnUsers) -> io::Result<()> {
        write_atomic(
            &self.own_users_path(),
            &json!({
                "box": users.box_users,
                "system": users.system_users,
                "pending_revocation": users.pending_revocation,
            }),
        )
    }
}

fn parse_account(value: &Value) -> Result<AccountRecord, String> {
    parse_record(value, "box_")
}

/// An account record whose `acct` is `prefix` plus its machine id.
fn parse_record(value: &Value, prefix: &str) -> Result<AccountRecord, String> {
    let field = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| format!("{name} is missing or not a string"))
    };
    let record = AccountRecord {
        machine_id: field("machine_id")?,
        acct: field("acct")?,
        account_public: field("account_public")?,
    };
    MachineId::parse(&record.machine_id)
        .map_err(|error| format!("machine_id does not parse: {error}"))?;
    if record.acct != format!("{prefix}{}", record.machine_id) {
        return Err(format!(
            "acct {} is not {prefix} plus machine_id {}",
            record.acct, record.machine_id
        ));
    }
    if !record.account_public.starts_with('A')
        || nkeys::KeyPair::from_public_key(&record.account_public).is_err()
    {
        return Err("account_public is not an account public key".to_string());
    }
    Ok(record)
}

/// `Ok(None)` for a missing file; `Err` names why a present file is damaged.
pub(crate) fn read_json(path: &Path) -> Result<Option<Value>, String> {
    read_json_with(path, |path| fs::read(path))
}

pub(crate) fn read_json_with(
    path: &Path,
    read: impl FnOnce(&Path) -> io::Result<Vec<u8>>,
) -> Result<Option<Value>, String> {
    let bytes = match read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("unreadable: {error}")),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| format!("not JSON: {error}"))
}

pub(crate) fn write_atomic(path: &Path, value: &Value) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("store file has no parent directory"))?;
    fs::create_dir_all(dir)?;
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    replace_file(path, &bytes, None)
}
