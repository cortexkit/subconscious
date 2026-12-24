//! What a page shows about program files, and since when settings approval is
//! on or off. None of it is part of what a person approves: a plan's digest
//! covers the path, size and checksum of its programs by itself.

use serde::{Deserialize, Serialize};
use subc_config::ApprovalChannel;

/// One program file of one module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigProgram {
    pub module_id: String,
    /// The module's name for a person.
    pub name: String,
    /// Where the file is, with links followed. A program inside the module's own
    /// app on macOS has the path in `bin/` that links to it.
    pub path: String,
    pub bytes: u64,
    /// In hexadecimal.
    pub sha256: String,
    /// The version from the signed release list. Only a release has one, and
    /// not every release: the service never starts a program to ask it.
    #[serde(default)]
    pub version: Option<String>,
    pub origin: ConfigProgramOrigin,
    pub signer: ConfigProgramSigner,
}

impl ConfigProgram {
    pub fn new(
        module_id: impl Into<String>,
        name: impl Into<String>,
        path: impl Into<String>,
        bytes: u64,
        sha256: impl Into<String>,
    ) -> Self {
        Self {
            module_id: module_id.into(),
            name: name.into(),
            path: path.into(),
            bytes,
            sha256: sha256.into(),
            version: None,
            origin: ConfigProgramOrigin::Other,
            signer: ConfigProgramSigner::new(ConfigSignerState::NotChecked),
        }
    }
}

/// Where a program file comes from, as far as the service can tell. A word
/// from a newer service reads as [`Self::Other`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ConfigProgramOrigin {
    /// A signed release list on the computer names exactly this file.
    Release,
    /// A development record on the computer names exactly this file. Only
    /// CortexKit's own test builds of the service know such records.
    Development,
    /// Anything else, also when the service can't tell.
    #[serde(other)]
    Other,
}

/// Who signed a program file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigProgramSigner {
    pub state: ConfigSignerState,
    /// The name in the signer's certificate. Only for a signed file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The signer's team at Apple. Only for a signed file, and absent when the
    /// certificate names no team.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
}

impl ConfigProgramSigner {
    pub fn new(state: ConfigSignerState) -> Self {
        Self {
            state,
            name: None,
            team: None,
        }
    }
}

/// A word from a newer service reads as [`Self::NotChecked`], about which a
/// page says nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ConfigSignerState {
    Signed,
    /// Also a signature that names nobody: the tools on a Mac give one to
    /// every program they build.
    Unsigned,
    /// The file has a signature that doesn't fit it.
    Invalid,
    #[serde(other)]
    NotChecked,
}

/// A program file that a plan replaces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigProgramChange {
    /// The path the module starts it by. In the rows, links are followed.
    pub path: String,
    /// The approved file. `None` when the module had no such file.
    #[serde(default)]
    pub old: Option<ConfigProgram>,
    /// The file that the plan approves. `None` when it's gone.
    #[serde(default)]
    pub new: Option<ConfigProgram>,
}

impl ConfigProgramChange {
    pub fn new(
        path: impl Into<String>,
        old: Option<ConfigProgram>,
        new: Option<ConfigProgram>,
    ) -> Self {
        Self {
            path: path.into(),
            old,
            new,
        }
    }
}

/// One thing on this computer that differs from what `ck setup` installs, so
/// that Settings protection can't go on without a person's look at it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigDifference {
    /// A word that a page can switch on. More may follow. See `not_standard` in
    /// `docs/control-plane.md`.
    pub code: String,
    /// One sentence for a person.
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_id: Option<String>,
    /// The module's name for a person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The settings file, if it's about one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// The setting's place in that file, as a JSON pointer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setting: Option<String>,
    /// The program file, if it's about one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
}

impl ConfigDifference {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            module_id: None,
            name: None,
            file: None,
            setting: None,
            program: None,
        }
    }
}

/// The modules that a plan adds, repairs or removes when it does nothing else.
/// The ids are sorted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigModuleSet {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<String>,
    /// Modules whose entry becomes the standard one again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repaired: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<String>,
}

/// Whether Settings protection is on, and who switched it when.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigApproval {
    pub on: bool,
    /// When it was last switched, in milliseconds since 1970. `None` when the
    /// service doesn't know: an older one switched it, or rewrote the store.
    #[serde(default)]
    pub since_ms: Option<u64>,
    /// How a person confirmed that. `None` together with `since_ms`.
    #[serde(default)]
    pub channel: Option<ApprovalChannel>,
}

impl ConfigApproval {
    pub fn new(on: bool, switched: Option<(u64, ApprovalChannel)>) -> Self {
        Self {
            on,
            since_ms: switched.map(|(since_ms, _)| since_ms),
            channel: switched.map(|(_, channel)| channel),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rows_keep_their_nulls_and_read_unknown_words_as_the_harmless_ones() {
        let row = json!({
            "module_id": "demo", "name": "Demo", "path": "/bin/demo", "bytes": 3,
            "sha256": "ab", "version": null, "origin": "other",
            "signer": {"state": "not_checked"},
        });
        let read: ConfigProgram = serde_json::from_value(row.clone()).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap(), row);
        let change = ConfigProgramChange::new("/bin/demo", None, Some(read.clone()));
        assert_eq!(
            serde_json::to_value(change).unwrap(),
            json!({"path": "/bin/demo", "old": null, "new": row})
        );

        let mut newer = row;
        newer["origin"] = json!("partner");
        newer["signer"] = json!({"state": "expired", "since": 3});
        newer["more"] = json!(true);
        assert_eq!(
            serde_json::from_value::<ConfigProgram>(newer).unwrap(),
            read
        );
    }

    #[test]
    fn approval_says_that_it_does_not_know_since_when() {
        let unknown = ConfigApproval::new(true, None);
        assert_eq!(
            serde_json::to_value(&unknown).unwrap(),
            json!({"on": true, "since_ms": null, "channel": null})
        );
        let known = ConfigApproval::new(false, Some((7, ApprovalChannel::OsPrompt)));
        assert_eq!(
            serde_json::to_value(&known).unwrap(),
            json!({"on": false, "since_ms": 7, "channel": "os_prompt"})
        );
    }
}
