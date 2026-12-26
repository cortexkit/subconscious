//! The lines that an update writes into the settings file. With settings
//! protection on, they count only once they're approved. The service approves
//! CortexKit's own lines without asking anybody, but only if nothing else waits
//! in the files, because a plan always holds everything that does.

use super::*;
use crate::setup::owner_control::protection::{Approval, Protection};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum OwnLines {
    #[default]
    None,
    Written,
    /// Other changes had been waiting for the person before.
    BesideOthers,
}

impl SystemUpgradeBackend {
    /// Look what waits for the person before this update replaces the first
    /// program. A new program counts as waiting, too, until its module starts.
    pub(super) fn look_what_waits(&mut self) {
        self.approval.others_waited = Some(self.others_wait());
    }

    fn others_wait(&self) -> bool {
        self.module_control.as_ref().is_some_and(|control| {
            control.protection() == Some(Protection::On) && control.files_wait()
        })
    }

    /// Call right before this update writes its first line.
    pub(super) fn before_settings_line(&mut self) {
        if self.approval.own_lines != OwnLines::None {
            return;
        }
        let others = match self.approval.others_waited {
            Some(waited) => waited,
            None => self.others_wait(),
        };
        self.approval.own_lines = if others {
            OwnLines::BesideOthers
        } else {
            OwnLines::Written
        };
    }

    /// Bring this update's lines into force. The modules work without them, so
    /// a failure is only a line for the person.
    #[doc(hidden)]
    pub fn approve_settings_lines(&self) -> Option<String> {
        // Asking the service takes ten seconds while it's stopped.
        if self.approval.own_lines == OwnLines::None {
            return None;
        }
        let control = self
            .module_control
            .as_ref()
            .filter(|control| control.protection() == Some(Protection::On))?;
        match self.approval.own_lines {
            OwnLines::None => return None,
            OwnLines::BesideOthers => {
                return Some("Some settings of this update wait for your approval, together with the changes that waited before. Look at them with ck config plan, or in Alfonso: Settings, Settings protection.".into())
            }
            OwnLines::Written => {}
        }
        match control.approve_files(None, &[]) {
            Approval::Nothing | Approval::Approved { .. } => None,
            Approval::Waits | Approval::Refused(_) => Some(
                "Some settings of this update wait for your approval. Look at them with ck config plan, or in Alfonso: Settings, Settings protection."
                    .into(),
            ),
        }
    }
}
