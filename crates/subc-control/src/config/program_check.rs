//! `config.program_check`: whether new program files could start, asked before
//! anything stops for them.

use serde::{Deserialize, Serialize};

use crate::StoppedReason;

/// The new program files of one module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigProgramCheck {
    pub module_id: String,
    /// Files that aren't programs of this module are ignored. A program that
    /// isn't named here is checked as it is installed now.
    pub programs: Vec<ConfigNewProgram>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigNewProgram {
    /// Where the module's program is installed.
    pub path: String,
    /// Where the file that will replace it lies now.
    pub file: String,
}

impl ConfigNewProgram {
    pub fn new(path: impl Into<String>, file: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            file: file.into(),
        }
    }
}

/// Whether a start of one module with its new program files would be admitted.
/// The start itself checks the files once more.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfigProgramVerdict {
    pub module_id: String,
    pub admitted: bool,
    /// Why not: what `supervisor.list` would say about the refused module.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<StoppedReason>,
}

impl ConfigProgramVerdict {
    pub fn new(module_id: impl Into<String>, refused: Option<StoppedReason>) -> Self {
        Self {
            module_id: module_id.into(),
            admitted: refused.is_none(),
            stopped: refused,
        }
    }
}
