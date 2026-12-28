//! What a command that was cut off left behind, as a command that only looks
//! sees it. Only the next `ck upgrade` or `ck setup` finishes or undoes it.

use std::path::Path;

use serde_json::{json, Value};
use subc_daemon::update_runs;

use super::{
    install_journal::{Journal, Status},
    install_lock::InstallHold,
};
use crate::window::Windows;

/// Why nothing can be planned as long as an install journal is there.
#[derive(Debug, Eq, PartialEq)]
pub enum Unfinished {
    /// The command that writes it still works.
    Busy,
    /// That command is gone.
    CutOff(CutOff),
}

/// What a command that is gone was doing.
#[derive(Debug, Eq, PartialEq)]
pub enum CutOff {
    /// An update by a `ck` that noted its plan. A new run with this digest
    /// finishes it.
    Update {
        plan_digest: String,
        /// How many parts were done, and how many there were.
        progress: Option<(usize, usize)>,
        /// What the update said when it ended by itself with parts left.
        end: Option<String>,
    },
    /// An update whose plan isn't known.
    UnknownUpdate,
    Setup,
}

impl Unfinished {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::CutOff(_) => "recovery_needed",
        }
    }

    pub fn sentence(&self) -> &str {
        match self {
            Self::Busy => {
                "CortexKit is being installed or changed right now. Try again when that is done."
            }
            Self::CutOff(CutOff::Update { end: Some(end), .. }) => end,
            Self::CutOff(CutOff::Update { end: None, .. }) => {
                "The last update was cut off before it was finished. Start it again to finish it."
            }
            Self::CutOff(CutOff::UnknownUpdate) => {
                "The last update was cut off before it was finished. Run ck upgrade in a terminal to finish it."
            }
            Self::CutOff(CutOff::Setup) => {
                "Setup was cut off before it was finished. Open setup and try again to finish it."
            }
        }
    }

    pub fn plan_digest(&self) -> Option<&str> {
        match self {
            Self::CutOff(CutOff::Update { plan_digest, .. }) => Some(plan_digest),
            _ => None,
        }
    }

    /// The `error` member of a review.
    pub fn error(&self) -> Value {
        let mut error = json!({"code": self.code(), "sentence": self.sentence()});
        if matches!(self, Self::CutOff(_)) {
            error["plan_digest"] = json!(self.plan_digest());
        }
        if let Self::CutOff(CutOff::Update {
            progress: Some((installed, of)),
            ..
        }) = self
        {
            error["installed"] = json!(installed);
            error["of"] = json!(of);
        }
        error
    }
}

/// Whether the installer has placed `ck` and nothing else happened since. Its
/// journal stays open for the Setup that it starts, so to that Setup nothing
/// was cut off.
pub fn waits_for_setup(root: &Path) -> Result<bool, String> {
    let manifest = root.join("installer-manifest.json");
    Ok(Journal::active(&manifest)?.is_some_and(|active| active.handed_over))
}

/// Look at the journal in the install at `root`, and change nothing.
pub fn unfinished(root: &Path) -> Result<Option<Unfinished>, String> {
    let manifest = root.join("installer-manifest.json");
    loop {
        if !matches!(
            Journal::status(&manifest)?,
            Some(Status::Open | Status::NeedsCleanup)
        ) {
            return Ok(None);
        }
        let Some(before) = Journal::active(&manifest)? else {
            continue;
        };
        // This only reads, so an update that starts at this moment is not
        // disturbed for longer than its next try.
        let busy = InstallHold::held_by_another(&manifest).is_some();
        // Without a writer, the same journal is still there. A command that has
        // finished or begun in between leaves another one or none.
        if Journal::active(&manifest)?.as_ref() != Some(&before) {
            continue;
        }
        if busy {
            return Ok(Some(Unfinished::Busy));
        }
        let digest = before.plan_digest.filter(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        });
        let what = match digest {
            Some(plan_digest) => CutOff::Update {
                progress: update_runs::progress(root, &plan_digest),
                end: update_runs::end_sentence(root, &plan_digest),
                plan_digest,
            },
            None if records_an_update(root, before.id.as_deref())? => CutOff::UnknownUpdate,
            None => CutOff::Setup,
        };
        return Ok(Some(Unfinished::CutOff(what)));
    }
}

/// Whether the journal `transaction` belongs to an update. An update has a
/// record of what it changes; setup has none.
fn records_an_update(root: &Path, transaction: Option<&str>) -> Result<bool, String> {
    if !root.join("windows").exists() {
        return Ok(false);
    }
    let updates = Windows::at(root, None)
        .map_err(|error| error.message)?
        .open_upgrade_updates()?;
    Ok(updates.iter().any(|(_, metadata)| {
        metadata.as_ref().is_some_and(|metadata| {
            metadata.finished_ms.is_none()
                && (transaction.is_none() || metadata.install_transaction.as_deref() == transaction)
        })
    }))
}

#[cfg(test)]
mod tests;
