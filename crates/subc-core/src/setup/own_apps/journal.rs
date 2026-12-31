//! Durable position of a connect operation. Recovery data is kept separately
//! so reading the position never reads settings, reports or credentials.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use subc_os::{open_regular_nofollow, OpenRegularError};

use super::{entries::App, service::Restart, settings::Approved};
use crate::setup::{file_modes, install_lock};

const SCHEMA: &str = "ck.own-apps.journal/v1";
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Step {
    Look,
    Ask,
    Close,
    Record,
    Move,
    Settings,
    LookAgain,
    Switch,
    Prove,
    Finish,
}

const STEPS: [Step; 10] = [
    Step::Look,
    Step::Ask,
    Step::Close,
    Step::Record,
    Step::Move,
    Step::Settings,
    Step::LookAgain,
    Step::Switch,
    Step::Prove,
    Step::Finish,
];

impl Step {
    pub(super) const fn number(self) -> u8 {
        self as u8 + 1
    }

    pub(super) fn next(self) -> Option<Self> {
        STEPS.get(usize::from(self.number())).copied()
    }

    pub(super) fn undo(self) -> Option<Self> {
        // Preparing a profile and placing the loader is idempotent. They
        // remain available for the next connect but do nothing without an
        // entry in an app's settings. Undo restores those entries, not the
        // shared loader or an unused profile.
        [Self::Switch, Self::Settings, Self::Move, Self::Record]
            .into_iter()
            .find(|step| step.number() <= self.number())
    }

    pub(super) fn next_undo(self) -> Option<Self> {
        STEPS
            .get(usize::from(self.number()).checked_sub(2)?)?
            .undo()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Position {
    Before(Step),
    After(Step),
    Undo(Step),
    Undone(Step),
}

impl Position {
    pub(super) const fn step(self) -> Step {
        match self {
            Self::Before(step) | Self::After(step) | Self::Undo(step) | Self::Undone(step) => step,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Active {
    pub(super) id: String,
    pub(super) requested: Vec<App>,
    pub(super) position: Position,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Completed {
    pub(super) id: String,
    pub(super) apps: Vec<App>,
    pub(super) moved_data: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum BackStep {
    Entries,
    Settings,
    Notify,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Back {
    pub(super) id: String,
    pub(super) apps: Vec<App>,
    pub(super) step: BackStep,
    pub(super) after: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WentBack {
    pub(super) apps: Vec<App>,
    pub(super) move_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SettingsBack {
    pub(super) move_id: String,
    pub(super) apps: Vec<App>,
    pub(super) aft: bool,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Journal {
    schema: String,
    pub(super) active: Option<Active>,
    pub(super) completed: Vec<Completed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) approved_settings: Option<Approved>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) back: Option<Back>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) went_back: Vec<WentBack>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) settings_back: Vec<SettingsBack>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) restart_services: Vec<Restart>,
}

impl Default for Journal {
    fn default() -> Self {
        Self {
            schema: SCHEMA.into(),
            active: None,
            completed: Vec::new(),
            approved_settings: None,
            back: None,
            went_back: Vec::new(),
            settings_back: Vec::new(),
            restart_services: Vec::new(),
        }
    }
}

impl Journal {
    fn well_formed(&self) -> bool {
        let valid_id = |id: &str| {
            let Some(suffix) = id.strip_prefix("mv_") else {
                return false;
            };
            suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
        };
        let valid_apps = |apps: &[App]| match apps {
            [_] => true,
            [left, right] => left != right,
            _ => false,
        };
        self.schema == SCHEMA
            && !(self.active.is_some() && self.back.is_some())
            && self
                .back
                .as_ref()
                .is_none_or(|back| valid_id(&back.id) && valid_apps(&back.apps))
            && self
                .went_back
                .iter()
                .all(|back| valid_apps(&back.apps) && back.move_id.as_deref().is_none_or(valid_id))
            && self
                .settings_back
                .iter()
                .all(|back| valid_id(&back.move_id) && valid_apps(&back.apps))
            && self.active.as_ref().is_none_or(|active| {
                valid_id(&active.id)
                    && (active.requested.is_empty() || valid_apps(&active.requested))
                    && match active.position {
                        Position::Undo(step) | Position::Undone(step) => step.undo() == Some(step),
                        _ => true,
                    }
            })
            && self
                .completed
                .iter()
                .all(|done| valid_id(&done.id) && valid_apps(&done.apps))
    }

    pub(super) fn read(root: &Path) -> Result<Self, ()> {
        let file = match open_regular_nofollow(&directory(root).join("journal.json")) {
            Ok(file) => file,
            Err(OpenRegularError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(_) => return Err(()),
        };
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| ())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(());
        }
        let journal: Self = serde_json::from_slice(&bytes).map_err(|_| ())?;
        journal.well_formed().then_some(journal).ok_or(())
    }
}

pub(super) fn directory(root: &Path) -> PathBuf {
    root.join("setup").join("own-apps")
}

pub(super) fn new_id() -> Result<String, ()> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(|_| ())?;
    Ok(format!("mv_{:032x}", u128::from_ne_bytes(nonce)))
}

pub(super) enum LockError {
    Busy(Option<Step>),
    Unreadable,
    Io,
}

pub(super) struct Locked {
    lock: File,
    path: PathBuf,
    journal: Journal,
    #[cfg(test)]
    pub(super) write_hook: Option<fn(Option<Position>, bool)>,
    #[cfg(test)]
    pub(super) back_write_hook: Option<fn(Option<&Back>, bool)>,
}

impl Drop for Locked {
    fn drop(&mut self) {
        // Closing the file isn't enough: a program that another thread is just
        // starting may still hold a copy of it, and the lock with it.
        let _ = self.lock.unlock();
    }
}

impl Locked {
    pub(super) fn acquire(root: &Path) -> Result<Self, LockError> {
        // An unreadable journal must stop the command before it changes anything.
        Journal::read(root).map_err(|()| LockError::Unreadable)?;
        let dir = directory(root);
        file_modes::make_owned_directory_private(&dir).map_err(|_| LockError::Io)?;
        let lock =
            install_lock::open_lock_file(&dir.join("connect.lock")).map_err(|_| LockError::Io)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(LockError::Busy(
                    Journal::read(root)
                        .ok()
                        .and_then(|journal| journal.active)
                        .map(|active| active.position.step()),
                ));
            }
            Err(std::fs::TryLockError::Error(_)) => return Err(LockError::Io),
        }
        let journal = Journal::read(root).map_err(|()| LockError::Unreadable)?;
        Ok(Self {
            lock,
            path: dir.join("journal.json"),
            journal,
            #[cfg(test)]
            write_hook: None,
            #[cfg(test)]
            back_write_hook: None,
        })
    }

    pub(super) fn current(&self) -> &Journal {
        &self.journal
    }

    pub(super) fn remove_finished(&self) -> Result<(), ()> {
        if self.journal.active.is_some()
            || self.journal.back.is_some()
            || !self.journal.completed.is_empty()
        {
            return Err(());
        }
        if !self.journal.restart_services.is_empty() {
            // A failed OpenCode restart must not make removal fail, but keep the repair record.
            return Ok(());
        }
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(()),
        }
        // Nothing uses the folder any more. Windows keeps an open lock file, so there it stays.
        if let Some(folder) = self.path.parent() {
            let _ = std::fs::remove_file(folder.join("connect.lock"));
            let _ = std::fs::remove_dir(folder);
        }
        Ok(())
    }

    pub(super) fn update(&mut self, edit: impl FnOnce(&mut Journal)) -> Result<(), ()> {
        let mut journal = self.journal.clone();
        edit(&mut journal);
        if !journal.well_formed() {
            return Err(());
        }
        let mut bytes = serde_json::to_vec(&journal).map_err(|_| ())?;
        bytes.push(b'\n');
        if bytes.len() as u64 > MAX_BYTES {
            return Err(());
        }
        #[cfg(test)]
        if let Some(hook) = self.write_hook {
            hook(journal.active.as_ref().map(|active| active.position), false);
        }
        #[cfg(test)]
        if let Some(hook) = self.back_write_hook {
            hook(journal.back.as_ref(), false);
        }
        file_modes::SyncedTemporary::write_private(&self.path, &bytes)
            .map_err(|_| ())?
            .replace(&self.path)
            .map_err(|_| ())?;
        #[cfg(test)]
        if let Some(hook) = self.write_hook {
            hook(journal.active.as_ref().map(|active| active.position), true);
        }
        #[cfg(test)]
        if let Some(hook) = self.back_write_hook {
            hook(journal.back.as_ref(), true);
        }
        self.journal = journal;
        Ok(())
    }
}
