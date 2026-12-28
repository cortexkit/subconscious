//! Why a module isn't running, in a code for programs and a sentence for people.

use serde::{Deserialize, Serialize};

/// Why a module isn't running. `code` is an open set: a reader that doesn't
/// know one shows `message`, which is a finished sentence.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct StoppedReason {
    pub code: String,
    pub message: String,
}

impl StoppedReason {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    /// The service can't read its approved settings, so no module starts. `ck`
    /// says the same sentence about the service as a whole.
    pub fn store_unreadable() -> Self {
        Self::new(
            codes::STORE_UNREADABLE,
            "CortexKit can't read its approved settings, so it starts no modules. Approve the settings again in Alfonso, or turn settings protection off with ck config protect off.",
        )
    }

    /// Whether the module can start only after something about its program or
    /// its settings changes, not by starting it again.
    pub fn is_refusal(&self) -> bool {
        !matches!(
            self.code.as_str(),
            codes::SWITCHED_OFF
                | codes::ENDED
                | codes::KEEPS_FAILING
                | codes::UPDATING
                | codes::START_WAITS
        )
    }
}

/// The codes [`StoppedReason`] uses today.
pub mod codes {
    /// The module is switched off.
    pub const SWITCHED_OFF: &str = "switched_off";
    /// The module's process ended without an error.
    pub const ENDED: &str = "ended";
    /// The module's process ended too often, or couldn't be started.
    pub const KEEPS_FAILING: &str = "keeps_failing";
    /// `ck upgrade` stopped the module and starts it again.
    pub const UPDATING: &str = "updating";
    /// The service has put the module's start off for a while and keeps trying.
    pub const START_WAITS: &str = "start_waits";
    /// The program file isn't the approved one, and none of CortexKit's signed
    /// release lists names it.
    pub const NEEDS_APPROVAL: &str = "needs_approval";
    /// The program is a release, but older than one this computer had before.
    pub const OLDER_VERSION: &str = "older_version";
    /// CortexKit withdrew the program's version.
    pub const WITHDRAWN_VERSION: &str = "withdrawn_version";
    /// The computer has no release list, or only one older than the service
    /// has already seen.
    pub const RELEASE_LIST_MISSING: &str = "release_list_missing";
    /// The program file changed between the service's check and the start.
    pub const PROGRAM_CHANGED: &str = "program_changed";
    /// The program file can't be started while settings approval is on.
    pub const PROGRAM_NOT_USABLE: &str = "program_not_usable";
    /// No approved settings exist for the module.
    pub const SETTINGS_NOT_APPROVED: &str = "settings_not_approved";
    /// The module's entry doesn't declare that it supports settings approval.
    pub const REGISTRATION_CHANNEL_UNSUPPORTED: &str = crate::REGISTRATION_CHANNEL_UNSUPPORTED;
    /// The service can't read its approved settings, so no module starts.
    pub const STORE_UNREADABLE: &str = "store_unreadable";
    /// The service lost the settings record for an unfinished restore.
    pub const RESTORE_RECORD_LOST: &str = "restore_record_lost";
}
