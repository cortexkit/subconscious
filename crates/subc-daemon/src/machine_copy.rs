//! The system fingerprint and the person's unfinished decision. This record
//! is independent of approved settings: their key may be on the old computer.

mod record;
pub(crate) use record::FILE_NAME;
#[cfg(test)]
mod tests;

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::Mutex,
};

use sha2::{Digest, Sha256};
use subc_control::machine::{
    MachineDecision, MachineFacts, MachinePending, MachineReplacement, MachineState,
    MachineStatusReply, MachineStep,
};

use self::record::Record;
use crate::machine_id::MachineId;

/// Judge a CortexKit data folder as at service startup without updating its files.
/// An unreadable identity record is an error, not evidence that the folder is safe.
pub fn machine_copy_state(data_dir: &Path) -> io::Result<MachineState> {
    let system = subc_os::system_id::current().ok().flatten();
    state_on_disk(
        data_dir,
        system.as_ref().map(subc_os::system_id::SystemId::as_str),
    )
}

pub(crate) fn state_on_disk(data_dir: &Path, system: Option<&str>) -> io::Result<MachineState> {
    let stored = record::read(&data_dir.join(FILE_NAME))?;
    let (Some(stored), Some(system)) = (&stored, system) else {
        return Ok(state(system, stored.as_ref()));
    };
    let id = crate::machine_id::read(&data_dir.join(crate::machine_id::MACHINE_ID_FILE_NAME))
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the machine id is missing"))?;
    Ok(state(Some(&fingerprint(&id, system)), Some(stored)))
}

pub(crate) fn remember_system(path: &Path, id: &MachineId, system: &str) -> io::Result<()> {
    record::write(path, &Record::new(fingerprint(id, system)))
}

pub(crate) struct MachineCopy {
    id: MachineId,
    path: PathBuf,
    current: Option<String>,
    record: Mutex<Option<Record>>,
    use_again: bool,
    /// Keep a confirmation and its commit, or a commit and its child stops or
    /// starts, from being interleaved with another decision.
    pub(crate) operation: tokio::sync::Mutex<()>,
    /// What was enabled before the drain, and what its configuration said.
    /// Like a manual enable or disable, this intent lasts until a restart.
    pub(crate) enabled_before_replacement: Mutex<Option<BTreeMap<String, bool>>>,
}

impl std::fmt::Debug for MachineCopy {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("MachineCopy")
            .field("state", &self.state(self.record().as_ref()))
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub(crate) enum Refusal {
    NotCopied,
    Changed,
    Unavailable,
    InvalidReplacementTime,
    UseAgainNotYet,
}

impl MachineCopy {
    pub(crate) fn load(path: PathBuf, id: MachineId, current: io::Result<Option<&str>>) -> Self {
        Self::load_offering(path, id, current, crate::USE_AGAIN_OFFERED)
    }

    fn load_offering(
        path: PathBuf,
        id: MachineId,
        current: io::Result<Option<&str>>,
        use_again: bool,
    ) -> Self {
        let current = match current {
            Ok(Some(value)) => Some(fingerprint(&id, value)),
            Ok(None) => {
                tracing::info!("no system identity; computer copy detection is unavailable");
                None
            }
            Err(error) => {
                tracing::info!(kind = ?error.kind(), "could not read the system identity; computer copy detection is unavailable");
                None
            }
        };
        let mut stored = match record::read(&path) {
            Ok(record) => match (&record, &current) {
                (Some(_), _) | (None, None) => record,
                (None, Some(system)) => {
                    let record = Record::new(system.clone());
                    if let Err(error) = record::write(&path, &record) {
                        tracing::warn!(%error, "could not remember this computer's system fingerprint");
                        None
                    } else {
                        Some(record)
                    }
                }
            },
            Err(error) => {
                // Parse errors may quote a value from the record. Only log
                // the kind; the file itself is left for the person to inspect.
                tracing::warn!(kind = ?error.kind(), path = %path.display(), "could not read the computer fingerprint record; leaving it untouched");
                None
            }
        };
        if let Some(record) = stored.as_mut() {
            let elsewhere = record.pending_on_another_system(current.as_deref());
            // An older service took this choice. The sign-in alone would carry it out.
            let not_offered =
                !use_again && record.pending().is_some() && record.replaced().is_some();
            if elsewhere || not_offered {
                // Never offer to resume a decision without confirming it was made here.
                record.clear_pending();
                tracing::info!(
                    not_offered,
                    "discarding a pending computer decision that can't be finished here"
                );
                if let Err(error) = record::write(&path, record) {
                    tracing::warn!(%error, "could not remove the discarded computer decision from disk");
                }
            }
        }
        Self {
            id,
            path,
            current,
            record: Mutex::new(stored),
            use_again,
            operation: Default::default(),
            enabled_before_replacement: Default::default(),
        }
    }

    fn record(&self) -> std::sync::MutexGuard<'_, Option<Record>> {
        self.record
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn state(&self, record: Option<&Record>) -> MachineState {
        state(self.current.as_deref(), record)
    }

    pub(crate) fn hold(&self) -> Option<crate::supervise::HoldReason> {
        self.computer_hold(self.record().as_ref())
    }

    fn computer_hold(&self, record: Option<&Record>) -> Option<crate::supervise::HoldReason> {
        use crate::supervise::HoldReason;
        match self.state(record) {
            MachineState::Copied => Some(HoldReason::CopiedComputer),
            MachineState::Replaced => Some(HoldReason::ReplacedComputer),
            state if state.needs_sign_in() => Some(HoldReason::ComputerNeedsSignIn),
            _ => None,
        }
    }

    pub(crate) fn module_hold(&self, module: &str) -> Option<crate::supervise::HoldReason> {
        self.launch_hold(module).1
    }

    /// Keep a replacement from being published between the final check and
    /// process creation. Anything already spawned is handled by the drain.
    pub(crate) fn launch_hold(
        &self,
        module: &str,
    ) -> (impl Sized + '_, Option<crate::supervise::HoldReason>) {
        let stored = self.record();
        let hold = self
            .computer_hold(stored.as_ref())
            .filter(|hold| hold.holds(module));
        (stored, hold)
    }

    fn facts_of(&self, record: Option<&Record>) -> MachineFacts {
        MachineFacts {
            system: record
                .filter(|_| self.current.is_some())
                .map(|record| record.system.clone()),
            counts_since_ms: record.and_then(|record| record.counts_since_ms),
            counts_again_ms: record.and_then(|record| record.counts_again_ms),
        }
    }

    pub(crate) fn facts(&self) -> MachineFacts {
        self.facts_of(self.record().as_ref())
    }

    pub(crate) fn status(&self) -> MachineStatusReply {
        let stored = self.record();
        let record = stored.as_ref();
        MachineStatusReply::new(
            self.state(record),
            self.id.as_str().into(),
            self.facts_of(record),
            record.and_then(Record::pending),
            record.and_then(Record::replaced),
        )
    }

    pub(crate) fn before_begin(
        &self,
        decision: MachineDecision,
    ) -> Result<Option<MachinePending>, Refusal> {
        let stored = self.record();
        if !matches!(
            self.state(stored.as_ref()),
            MachineState::Copied | MachineState::Replaced
        ) {
            return Err(Refusal::NotCopied);
        }
        if decision == MachineDecision::ReplacesOld {
            self.may_use_again(stored.as_ref())?;
        }
        let pending = stored.as_ref().and_then(Record::vault_step);
        if pending.is_some_and(|pending| pending.decision != decision) {
            return Err(Refusal::Changed);
        }
        Ok(pending)
    }

    /// Asks for the replacement and not for the state: a copy of a replaced computer
    /// is `Copied`, and its modules hold the same data.
    fn may_use_again(&self, record: Option<&Record>) -> Result<(), Refusal> {
        if !self.use_again && record.and_then(Record::replaced).is_some() {
            return Err(Refusal::UseAgainNotYet);
        }
        Ok(())
    }

    pub(crate) fn begin(
        &self,
        decision: MachineDecision,
        now_ms: u64,
    ) -> Result<Option<MachinePending>, Refusal> {
        let pending = self.before_begin(decision)?;
        if pending.is_some() || decision == MachineDecision::KeepBoth {
            return Ok(pending);
        }
        let current = self.current.as_deref().ok_or(Refusal::Unavailable)?;
        let pending = MachinePending {
            decision,
            at_ms: now_ms,
            step: MachineStep::Vault,
        };
        self.change(|record| {
            let was_replaced = self.state(Some(record)) == MachineState::Replaced;
            record.set_pending(current, pending, was_replaced);
            Ok(true)
        })?;
        Ok(Some(pending))
    }

    pub(crate) fn finish(&self, now_ms: u64) -> Result<(), Refusal> {
        let current = self.current.as_deref().ok_or(Refusal::Changed)?;
        self.change(|record| {
            if record.vault_step().is_none() {
                return Err(Refusal::Changed);
            }
            self.may_use_again(Some(record))?;
            let state = self.state(Some(record));
            if !matches!(state, MachineState::Copied | MachineState::Replaced) {
                return Err(Refusal::Changed);
            }
            let mut since_ms = now_ms;
            for previous in [
                record.counts_since_ms,
                record.replaced().map(|replacement| replacement.at_ms),
            ]
            .into_iter()
            .flatten()
            {
                since_ms = since_ms.max(previous.checked_add(1).ok_or(Refusal::Changed)?);
            }
            record.finish(current, since_ms, state == MachineState::Replaced);
            Ok(true)
        })
        .map(drop)
    }

    /// Returns whether dropping the decision put the entire computer back on hold.
    pub(crate) fn drop_decision(&self) -> Result<bool, Refusal> {
        let stored = self.record();
        let held = self.state(stored.as_ref()).needs_sign_in();
        if !held && stored.as_ref().and_then(Record::vault_step).is_none() {
            return Ok(false);
        }
        drop(stored);
        self.change(|record| {
            record.clear_pending();
            Ok(true)
        })?;
        Ok(held)
    }

    /// Returns whether the account acknowledgement released the computer hold.
    pub(crate) fn account_told(&self, counts_since_ms: u64) -> Result<bool, Refusal> {
        {
            let stored = self.record();
            let Some(record) = stored.as_ref() else {
                return match record::read(&self.path) {
                    Ok(None) => Err(Refusal::Changed),
                    _ => Err(Refusal::Unavailable),
                };
            };
            if record.counts_since_ms != Some(counts_since_ms) {
                return Err(Refusal::Changed);
            }
            if !record
                .pending()
                .is_some_and(|pending| pending.step == MachineStep::Account)
            {
                return Ok(false);
            }
        }
        let mut released = false;
        self.change(|record| {
            released = self.state(Some(record)).needs_sign_in();
            record.clear_pending();
            if released {
                record.clear_replaced();
            }
            Ok(true)
        })
        .map(|_| released)
    }

    pub(crate) fn replaced(&self, at_ms: u64, same_key: bool) -> Result<bool, Refusal> {
        at_ms
            .checked_add(1)
            .ok_or(Refusal::InvalidReplacementTime)?;
        self.change(|record| {
            if self.state(Some(record)).needs_sign_in()
                && record
                    .counts_since_ms
                    .is_some_and(|current| at_ms <= current)
            {
                return Err(Refusal::Changed);
            }
            if record
                .replaced()
                .is_some_and(|previous| previous.at_ms >= at_ms)
            {
                return Ok(false);
            }
            if record
                .counts_since_ms
                .is_some_and(|current| current > at_ms)
            {
                return Err(Refusal::Changed);
            }
            if record
                .pending()
                .is_some_and(|pending| pending.step == MachineStep::Account)
            {
                record.clear_pending();
            }
            record.set_replaced(MachineReplacement { at_ms, same_key });
            Ok(true)
        })
    }

    fn change(
        &self,
        change: impl FnOnce(&mut Record) -> Result<bool, Refusal>,
    ) -> Result<bool, Refusal> {
        if self.current.is_none() {
            return Err(Refusal::Unavailable);
        }
        let mut stored = self.record();
        let mut next = stored.as_ref().ok_or(Refusal::Unavailable)?.clone();
        let changed = change(&mut next)?;
        if changed {
            record::write(&self.path, &next).map_err(|error| {
                tracing::warn!(%error, "could not publish the computer fingerprint record");
                Refusal::Unavailable
            })?;
            *stored = Some(next);
        }
        Ok(changed)
    }
}

fn state(current: Option<&str>, record: Option<&Record>) -> MachineState {
    match (current, record) {
        (Some(current), Some(record)) if record.system != current => MachineState::Copied,
        (Some(_), Some(record)) if record.needs_sign_in() => {
            MachineState::Unknown(subc_control::machine::NEEDS_SIGN_IN.into())
        }
        (_, Some(record)) if record.replaced().is_some() => MachineState::Replaced,
        (None, _) => MachineState::NoSystemId,
        _ => MachineState::Ok,
    }
}

fn fingerprint(id: &MachineId, system: &str) -> String {
    format!(
        "{:x}",
        Sha256::digest(format!(
            "cortexkit-system/v1\n{id}\n{}",
            system.to_ascii_lowercase()
        ))
    )
}
