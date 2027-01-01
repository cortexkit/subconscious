use std::collections::{BTreeSet, VecDeque};

use serde_json::json;
use subc_control::restore::{
    plan::{LostComputer, Plan, PlanBackup},
    Cause, RestoreSeenBackup, RestoreSeenComputer, RestoreSourceReply,
};

use super::{plan::display_name, Refusal, Result};

pub(crate) const INVALID_REQUEST: Refusal =
    Refusal::new("invalid_request", "The restore report is not valid.");
const NOT_CONFIRMED: Refusal = Refusal::new(
    "plan_not_confirmed",
    "CortexKit couldn't confirm the backup or the computers in your account. Make a new restore plan.",
);
const BACKUPS: usize = 64;
const COMPUTERS: usize = 1_000;
pub(crate) const CONNECTED_DEVICES: &str = "callosum";

#[derive(Default)]
pub(crate) struct Seen {
    backups: VecDeque<(PlanBackup, RestoreSeenBackup)>,
    computers: Option<Computers>,
}

/// No list and signed out have different meanings until a module has reported.
#[derive(Default)]
struct Computers {
    account_id: Option<String>,
    entries: Vec<RestoreSeenComputer>,
}

pub(crate) struct Facts {
    pub(crate) backup: PlanBackup,
    pub(crate) source: RestoreSourceReply,
}

impl Seen {
    pub(crate) fn backup(&mut self, backup: RestoreSeenBackup) -> Result<()> {
        if backup.account_id.is_empty()
            || backup.device.is_empty()
            || backup.manifest_id.is_empty()
            || !hex(&backup.commit_hash, 64)
            || backup.fingerprint.as_ref().is_some_and(|fp| !hex(fp, 32))
            || backup.machine_id.as_ref().is_some_and(String::is_empty)
        {
            return Err(INVALID_REQUEST);
        }
        let mut key = PlanBackup::default();
        key.account_id.clone_from(&backup.account_id);
        key.device.clone_from(&backup.device);
        key.manifest_id.clone_from(&backup.manifest_id);
        key.commit_hash.clone_from(&backup.commit_hash);
        key.made_at_ms = backup.made_at_ms;
        self.backups.retain(|(old, _)| old != &key);
        self.backups.push_back((key, backup));
        if self.backups.len() > BACKUPS {
            self.backups.pop_front();
        }
        Ok(())
    }

    pub(crate) fn computers(
        &mut self,
        account_id: Option<String>,
        mut entries: Vec<RestoreSeenComputer>,
    ) -> Result<()> {
        if entries.len() > COMPUTERS
            || (account_id.is_none() && !entries.is_empty())
            || account_id.as_ref().is_some_and(String::is_empty)
        {
            return Err(INVALID_REQUEST);
        }
        let mut keys = BTreeSet::new();
        let mut own = false;
        for row in &entries {
            if !hex(&row.account_device, 64)
                || !hex(&row.fingerprint, 32)
                || !keys.insert(&row.account_device)
                || (row.this_computer && std::mem::replace(&mut own, true))
            {
                return Err(INVALID_REQUEST);
            }
        }
        for row in &mut entries {
            if row
                .name
                .as_ref()
                .is_some_and(|name| display_name(name) != *name)
            {
                row.name = None;
            }
        }
        self.computers = Some(Computers {
            account_id,
            entries,
        });
        Ok(())
    }

    pub(crate) fn facts(
        &self,
        key: &PlanBackup,
        machine_id: Option<&str>,
        connected_devices: bool,
    ) -> Result<Facts> {
        let (key, backup) = self
            .backups
            .iter()
            .find(|(seen, _)| {
                seen.account_id == key.account_id
                    && seen.device == key.device
                    && seen.manifest_id == key.manifest_id
                    && seen.commit_hash == key.commit_hash
                    && seen.made_at_ms == key.made_at_ms
            })
            .ok_or(NOT_CONFIRMED)?;
        let signed_out = Computers::default();
        let computers = if connected_devices {
            self.computers.as_ref().ok_or_else(|| Refusal::new(
                "plan_not_confirmed", "Connected Devices hasn't sent your account's list of computers yet.",
            ).with_detail(json!({
                "module": CONNECTED_DEVICES,
                "causes": [Cause::new("plan_not_confirmed", "connection").with_module(CONNECTED_DEVICES)],
            })))?
        } else {
            &signed_out
        };
        Ok(Facts {
            backup: key.clone(),
            source: decide(backup, computers, machine_id)?,
        })
    }

    pub(crate) fn confirm(
        &self,
        plan: &Plan,
        machine_id: Option<&str>,
        connected_devices: bool,
    ) -> Result<Facts> {
        let facts = self.facts(&plan.backup, machine_id, connected_devices)?;
        let display_hint = matches!((&facts.source.lost, &plan.lost),
            (Some(confirmed), Some(lost)) if confirmed.account_device.is_none()
                && lost.account_device.is_none() && confirmed.machine_id == lost.machine_id
                && display_name(&lost.name) == lost.name);
        if facts.source.this_computer != plan.this_computer
            || (!display_hint && facts.source.lost != plan.lost)
            || facts.source.joined != plan.joined
        {
            return Err(NOT_CONFIRMED);
        }
        // The name comes from the caller's backup list and proves nothing. Keep it in the
        // plan for later display, but only confirmed facts go into the approval question.
        Ok(facts)
    }
}

fn decide(
    backup: &RestoreSeenBackup,
    computers: &Computers,
    machine_id: Option<&str>,
) -> Result<RestoreSourceReply> {
    if computers
        .account_id
        .as_ref()
        .is_some_and(|id| id != &backup.account_id)
    {
        return Err(NOT_CONFIRMED);
    }
    let this_computer = backup
        .machine_id
        .as_deref()
        .is_some_and(|id| Some(id) == machine_id);
    let matched = backup.fingerprint.as_ref().and_then(|fp| {
        let mut matches = computers
            .entries
            .iter()
            .filter(|row| row.fingerprint == *fp);
        matches.next().filter(|_| matches.next().is_none())
    });
    // Without a machine id the plan cannot name a source or remove a computer.
    let leaves = matched.filter(|row| !row.this_computer && backup.machine_id.is_some());
    let lost = backup
        .machine_id
        .as_ref()
        .filter(|_| !this_computer || leaves.is_some())
        .map(|id| {
            let mut lost = LostComputer::default();
            lost.machine_id.clone_from(id);
            lost.account_device = leaves.map(|row| row.account_device.clone());
            lost.name = leaves.and_then(|row| row.name.clone()).unwrap_or_default();
            lost
        });
    let joined = computers.entries.iter().any(|row| {
        !row.this_computer
            && leaves.is_none_or(|leaves| row.account_device != leaves.account_device)
    });
    Ok(RestoreSourceReply::new(this_computer, lost, joined))
}

fn hex(value: &str, width: usize) -> bool {
    value.len() == width
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests;
