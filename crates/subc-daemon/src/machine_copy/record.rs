use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write as _},
    path::Path,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use subc_control::machine::{MachineDecision, MachinePending, MachineReplacement, MachineStep};

pub(crate) const FILE_NAME: &str = "machine-id.system";

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Record {
    v: u64,
    pub(super) system: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) counts_since_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) counts_again_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<Pending>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replaced: Option<Replaced>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Pending {
    system: String,
    decision: MachineDecision,
    at_ms: u64,
    step: MachineStep,
    /// Remember the question's starting state across a restart. The top-level
    /// facts still describe the last completed decision until finish commits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asked_while_replaced: Option<bool>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Replaced {
    at_ms: u64,
    same_key: bool,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

impl Record {
    pub(super) fn new(system: String) -> Self {
        Self {
            v: 1,
            system,
            counts_since_ms: None,
            counts_again_ms: None,
            pending: None,
            replaced: None,
            extra: BTreeMap::new(),
        }
    }

    pub(super) fn pending(&self) -> Option<MachinePending> {
        self.pending.as_ref().map(|pending| MachinePending {
            decision: pending.decision,
            at_ms: pending.at_ms,
            step: pending.step,
        })
    }

    pub(super) fn vault_step(&self) -> Option<MachinePending> {
        self.pending()
            .filter(|pending| pending.step == MachineStep::Vault)
    }

    pub(super) fn needs_sign_in(&self) -> bool {
        self.replaced.as_ref().is_some_and(|replaced| {
            // An older service could leave an account step from before the
            // replacement. Only a newer decision lets the sign-in parts run.
            replaced.same_key
                && self
                    .counts_since_ms
                    .is_some_and(|since| since > replaced.at_ms)
        }) && self.pending.as_ref().is_some_and(|pending| {
            pending.system == self.system
                && pending.decision == MachineDecision::ReplacesOld
                && pending.step == MachineStep::Account
        })
    }

    pub(super) fn pending_on_another_system(&self, current: Option<&str>) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| Some(pending.system.as_str()) != current)
    }

    pub(super) fn replaced(&self) -> Option<MachineReplacement> {
        self.replaced.as_ref().map(|replaced| MachineReplacement {
            at_ms: replaced.at_ms,
            same_key: replaced.same_key,
        })
    }

    pub(super) fn set_pending(
        &mut self,
        system: &str,
        pending: MachinePending,
        asked_while_replaced: bool,
    ) {
        self.pending = Some(Pending {
            system: system.to_owned(),
            decision: pending.decision,
            at_ms: pending.at_ms,
            step: pending.step,
            asked_while_replaced: Some(asked_while_replaced),
            extra: self
                .pending
                .take()
                .map(|previous| previous.extra)
                .unwrap_or_default(),
        });
    }

    pub(super) fn clear_pending(&mut self) {
        self.pending = None;
    }

    pub(super) fn finish(&mut self, system: &str, counts_since_ms: u64, was_replaced: bool) {
        self.system = system.to_owned();
        self.counts_since_ms = Some(counts_since_ms);
        let asked_while_replaced = self
            .pending
            .as_ref()
            .and_then(|pending| pending.asked_while_replaced)
            .unwrap_or(was_replaced);
        if asked_while_replaced {
            self.counts_again_ms = Some(counts_since_ms);
        }
        if let Some(pending) = &mut self.pending {
            pending.step = MachineStep::Account;
        }
        if !asked_while_replaced || !self.needs_sign_in() {
            self.clear_replaced();
        }
    }

    pub(super) fn clear_replaced(&mut self) {
        self.replaced = None;
    }

    pub(super) fn set_replaced(&mut self, replaced: MachineReplacement) {
        self.replaced = Some(Replaced {
            at_ms: replaced.at_ms,
            same_key: replaced.same_key,
            extra: self
                .replaced
                .take()
                .map(|previous| previous.extra)
                .unwrap_or_default(),
        });
    }
}

pub(super) fn read(path: &Path) -> io::Result<Option<Record>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a regular record",
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let bytes = fs::read(path)?;
    let mut record: Record = serde_json::from_slice(&bytes)?;
    if record.v != 1
        || record.counts_again_ms > record.counts_since_ms
        || record.system.len() != 64
        || !record.system.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid computer fingerprint record",
        ));
    }
    record.system.make_ascii_lowercase();
    Ok(Some(record))
}

pub(super) fn write(path: &Path, record: &Record) -> io::Result<()> {
    let mut suffix = [0; 8];
    getrandom::getrandom(&mut suffix).map_err(|error| io::Error::other(error.to_string()))?;
    let temporary = path.with_file_name(format!(
        ".{FILE_NAME}.tmp-{}-{:016x}",
        std::process::id(),
        u64::from_be_bytes(suffix)
    ));
    let mut file = private_file(&temporary)?;
    let result = (|| {
        serde_json::to_writer(&mut file, record)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        subc_os::durable_replace(&temporary, path).map_err(io::Error::from)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

#[cfg(windows)]
fn private_file(path: &Path) -> io::Result<fs::File> {
    subc_os::windows_acl::create_private_file(path)
}

#[cfg(not(windows))]
fn private_file(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.write(true).create_new(true).open(path)
}
