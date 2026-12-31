//! A new version of the app that waits until the app is closed.
//!
//! The app's files can't change while it runs. An upgrade therefore only keeps
//! the verified archive of a new version, and `ck app place-waiting` puts it in
//! place once no process of the app is left.

use std::{fs, path::Path};

use subc_control::{
    AppPlaceReason, AppPlaceReport, AppPlaceState, AppPlacement, AppPlacementError,
    AppPlacementState,
};
use subc_daemon::waiting_app::{self as records, Waiting};

use crate::causes::{self, setup as words};

use super::{
    app_glibc::{self, Unmet},
    file_modes,
    install_lock::InstallHold,
    inventory::Inventory,
    kept_app::{self, Record},
    model::AlphaTarget,
    release_index::SignedIndex,
    upgrade_backup::now_ms,
};

mod helper;
mod place;
mod remove;
mod running;
#[cfg(test)]
mod tests;

pub use helper::{start_helper, wait_and_place};
pub use place::{
    place_after_upgrade, place_after_upgrade_for_run, place_after_upgrade_with_prompt, place_now,
    place_now_with_prompt, tell_service_after,
};
pub(super) use place::{place_first, place_first_for_upgrade};
pub(crate) use remove::{kept_after, remove_alone, undo_update, waiting_version, Removal, UndoApp};
pub use running::app_is_running;
pub(super) use running::{in_the_way, take_app};

/// The version that waits in the install at `root`. A record that can't be read
/// counts as none: the next upgrade keeps the version again.
pub(super) fn find(root: &Path) -> Option<Waiting> {
    records::find(root).ok().flatten()
}

/// The release lists that a waiting version still needs.
pub(super) fn needed_lists(root: &Path) -> Vec<String> {
    find(root)
        .map(|waiting| waiting.record.index_pair_sha256)
        .into_iter()
        .collect()
}

/// A verified download of a new version.
pub(super) struct Download<'a> {
    pub(super) version: &'a str,
    pub(super) archive_sha256: &'a str,
    /// The release list it came from, which must be the current one by now.
    pub(super) index: &'a SignedIndex,
    pub(super) target: AlphaTarget,
}

/// Keep `archive` as the waiting version, in the inventory's open install
/// transaction. After the commit, [`kept`] finishes the job.
pub(super) fn keep(
    inventory: &mut Inventory,
    archive: &Path,
    download: Download<'_>,
) -> Result<(), String> {
    let root = inventory
        .manifest()
        .parent()
        .ok_or("the install manifest has no folder")?;
    let folder = records::folder(root).join(download.archive_sha256);
    // Only an incomplete folder can be here: a complete one needs no download.
    kept_app::remove_tree(&folder).map_err(|error| error.to_string())?;
    let record = Record {
        version: download.version.into(),
        target: download.target.label().into(),
        archive_sha256: download.archive_sha256.into(),
        index_pair_sha256: kept_app::pair_sha256(&download.index.bytes, &download.index.signature),
        app_path: None,
        verified_at_ms: Some(now_ms()),
        opened: false,
    };
    kept_app::keep(inventory, archive, &record, &folder)
}

/// Note the version that was just kept and forget the one it replaces.
pub(super) fn kept(root: &Path) {
    let Some(waiting) = find(root) else {
        return;
    };
    for entry in fs::read_dir(records::folder(root)).into_iter().flatten() {
        let Ok(path) = entry.map(|entry| entry.path()) else {
            continue;
        };
        if path != waiting.folder {
            if let Err(error) = kept_app::remove_tree(&path) {
                super::presentation::log(format!("could not remove {}: {error}", path.display()));
            }
        }
    }
    let outcome = Outcome::Waiting(waiting.record.version, StillWaiting::AppRunning);
    note(root, &outcome, &waiting.record.archive_sha256);
}

/// Forget the waiting version, if there is one.
pub(crate) fn discard(root: &Path) {
    kept_app::discard(root, &records::folder(root), "waiting-app-moved-aside");
}

/// Forget everything about new versions, for an app that is removed.
pub(super) fn forget(root: &Path) {
    discard(root);
    forget_result(root);
    // It has to be empty. On Windows setup's logs are in it.
    let _ = fs::remove_dir(root.join("setup"));
}

/// Forget a version that still waits after setup itself put the listed one in
/// place. It must not replace that one later.
pub(super) fn forget_overtaken(root: &Path) {
    if find(root).is_some() {
        forget(root);
    }
}

fn forget_result(root: &Path) {
    match fs::remove_file(records::result_file(root)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            super::presentation::log(format!("could not forget the last app placement: {error}"));
        }
        _ => {}
    }
}

/// Write down what the check report says from now on. Only the display depends
/// on it, so a failure goes to the log.
fn note(root: &Path, outcome: &Outcome, sha256: &str) {
    let Some(result) = outcome.result(sha256, now_ms()) else {
        return;
    };
    if let Err(error) = write_result(root, &result) {
        super::presentation::log(format!("could not note the last app placement: {error}"));
    }
}

/// The code of [`Failure::NeedsNewerSystem`] where only strings are written.
pub const APP_NEEDS_NEWER_SYSTEM: &str = "app_needs_newer_system";
/// The member of a refused version's error that names the glibc it needs.
const NEEDS_GLIBC: &str = "needs_glibc";

/// Note that `version` can't run on this computer. Returns what the person
/// reads.
pub(super) fn refuse(root: &Path, version: &str, archive_sha256: &str, unmet: Unmet) -> String {
    let sentence = unmet.stays(version);
    // The sentence has the exact versions, so it is the technical cause too.
    let outcome = Outcome::Failed(
        version.into(),
        Failure::NeedsNewerSystem(unmet),
        sentence.clone(),
    );
    note(root, &outcome, archive_sha256);
    sentence
}

/// A version of the app that was refused because this computer's system is too
/// old for it.
pub(super) struct Refused {
    pub(super) archive_sha256: String,
    pub(super) sentence: String,
}

/// The version that was refused last, if it still can't run here. After the
/// person has updated the system there is none, and the version is tried again.
pub(super) fn refused(root: &Path) -> Option<Refused> {
    let result: AppPlacement = serde_json::from_value(last_result(root)?).ok()?;
    let error = result.error?;
    if error.code != AppPlaceReason::AppNeedsNewerSystem {
        return None;
    }
    let needs = app_glibc::Version::parse(error.extra.get(NEEDS_GLIBC)?.as_str()?)?;
    Some(Refused {
        sentence: app_glibc::unmet(needs)?.stays(&result.version),
        archive_sha256: result.sha256,
    })
}

/// What became of the app's new version by now, for the end of an update that
/// had one.
pub(super) fn state() -> Option<super::update_run::AppState> {
    let root = super::data_directory().ok()?;
    if let Some(waiting) = find(&root) {
        return Some(super::update_run::AppState {
            version: waiting.record.version,
            state: "waiting",
        });
    }
    let result: AppPlacement = serde_json::from_value(last_result(&root)?).ok()?;
    (result.state == AppPlacementState::Placed).then_some(super::update_run::AppState {
        version: result.version,
        state: "placed",
    })
}

/// The last result as the check report shows it: a version that still waits has
/// the reason of this moment and not of the last attempt.
pub fn current_result(root: &Path) -> Option<serde_json::Value> {
    let recorded = last_result(root)?;
    let Ok(mut result) = serde_json::from_value::<AppPlacement>(recorded.clone()) else {
        return Some(recorded);
    };
    if result.state != AppPlacementState::Waiting {
        return Some(recorded);
    }
    let why = match InstallHold::held_by_another(&root.join("installer-manifest.json")) {
        Some(true) => Some(StillWaiting::Placing),
        Some(false) => Some(StillWaiting::Busy),
        None => super::desktop::Place::installed_at(&root.join("installer-manifest.json"))
            .ok()
            .and_then(|place| running::in_the_way(&place)),
    };
    result.reason = why.map(|why| why.reason());
    // The recorded value has its members sorted, and stays that way.
    let mut shown = recorded;
    shown["reason"] = serde_json::to_value(&result.reason).unwrap_or_default();
    Some(shown)
}

/// The last result of keeping or placing a version, if there is one.
pub(super) fn last_result(root: &Path) -> Option<serde_json::Value> {
    records::last_result(root).ok().flatten()
}

/// Replace the last result in one step.
pub(super) fn write_result(root: &Path, result: &AppPlacement) -> Result<(), String> {
    let path = records::result_file(root);
    file_modes::ensure_private_parents(path.parent().ok_or("the last result has no folder")?)?;
    let bytes = serde_json::to_vec(result).map_err(|error| error.to_string())?;
    file_modes::write_atomic(&path, &bytes, 0o600, 0o600)
}

/// Why a version still waits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StillWaiting {
    AppRunning,
    /// Nobody can tell whether the app runs. The text is the technical cause.
    AppStateUnknown(String),
    Busy,
    Placing,
}

impl StillWaiting {
    fn cause(&self) -> cortexkit_causes::Cause {
        causes::new(match self {
            Self::AppRunning => words::APP_IS_OPEN,
            Self::AppStateUnknown(_) => words::APP_STATE_UNKNOWN,
            Self::Busy => words::OTHER_INSTALLER_RUNNING,
            Self::Placing => words::APP_BEING_PLACED,
        })
    }

    fn reason(&self) -> AppPlaceReason {
        match self {
            Self::AppRunning => AppPlaceReason::AppRunning,
            Self::AppStateUnknown(_) => AppPlaceReason::AppStateUnknown,
            Self::Busy => AppPlaceReason::Busy,
            Self::Placing => AppPlaceReason::Placing,
        }
    }
}

/// Why a version was not put in place, although nothing was in the way.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Failure {
    DownloadChanged,
    Withdrawn,
    NotManaged,
    PlaceFailed,
    /// The version can't run on this computer.
    NeedsNewerSystem(Unmet),
}

impl Failure {
    fn cause(&self) -> cortexkit_causes::Cause {
        causes::new(match self {
            Self::DownloadChanged => words::DOWNLOAD_DAMAGED,
            Self::Withdrawn => words::RELEASE_WITHDRAWN,
            Self::NotManaged => words::OTHER_APP_IN_THE_WAY,
            Self::PlaceFailed => words::APP_NOT_PLACED,
            Self::NeedsNewerSystem(unmet) => return unmet.cause(),
        })
    }

    pub(super) fn reason(&self) -> AppPlaceReason {
        match self {
            Self::DownloadChanged => AppPlaceReason::DownloadChanged,
            Self::Withdrawn => AppPlaceReason::Withdrawn,
            Self::NotManaged => AppPlaceReason::NotManaged,
            Self::PlaceFailed => AppPlaceReason::PlaceFailed,
            Self::NeedsNewerSystem(_) => AppPlaceReason::AppNeedsNewerSystem,
        }
    }
}

/// What one attempt to place the waiting version did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Outcome {
    Nothing,
    Started(String),
    Placed(String),
    Waiting(String, StillWaiting),
    /// The last part is the technical cause, for the log and the last result.
    Failed(String, Failure, String),
}

impl Outcome {
    fn sentence(&self) -> String {
        match self {
            Self::Nothing => "No new version of Alfonso is waiting.".into(),
            Self::Started(version) => {
                format!("Alfonso {version} is installed as soon as Alfonso is closed.")
            }
            Self::Placed(version) => format!("Alfonso {version} is installed."),
            Self::Waiting(version, StillWaiting::AppRunning) => ready(version),
            Self::Waiting(version, StillWaiting::AppStateUnknown(_)) => format!(
                "Alfonso {version} is ready. CortexKit couldn't tell whether Alfonso is open, so it didn't install the new version. The next update tries again."
            ),
            Self::Waiting(version, StillWaiting::Busy) => format!(
                "Alfonso {version} is ready. CortexKit is being installed or updated right now, so try again when that is done."
            ),
            Self::Waiting(version, StillWaiting::Placing) => {
                format!("Alfonso {version} is being installed right now.")
            }
            Self::Failed(version, Failure::DownloadChanged, _) => format!(
                "The download of Alfonso {version} was changed or damaged, so it was deleted. The next update downloads it again."
            ),
            Self::Failed(version, Failure::Withdrawn, _) => format!(
                "Alfonso {version} is no longer offered, so its download was deleted. The next update brings the current version."
            ),
            Self::Failed(version, Failure::NotManaged, _) => format!(
                "This Alfonso wasn't installed by CortexKit, so it was left as it is. Alfonso {version} was not installed."
            ),
            Self::Failed(version, Failure::PlaceFailed, _) => format!(
                "Alfonso {version} could not be installed. The Alfonso you have was not changed."
            ),
            Self::Failed(version, Failure::NeedsNewerSystem(unmet), _) => unmet.stays(version),
        }
    }

    /// The one line of `ck app place-waiting --json`.
    pub fn report(&self, reopened: bool) -> AppPlaceReport {
        let (state, version, reason, cause) = match self {
            Self::Nothing => (AppPlaceState::Nothing, None, None, None),
            Self::Started(version) => (AppPlaceState::Started, Some(version), None, None),
            Self::Placed(version) => (AppPlaceState::Placed, Some(version), None, None),
            Self::Waiting(version, why) => (
                AppPlaceState::Waiting,
                Some(version),
                Some(why.reason()),
                Some(why.cause()),
            ),
            Self::Failed(version, why, _) => (
                AppPlaceState::Failed,
                Some(version),
                Some(why.reason()),
                Some(why.cause()),
            ),
        };
        let mut report =
            AppPlaceReport::new(state, version.cloned(), reopened, reason, self.sentence());
        if let Some(cause) = cause {
            report
                .extra
                .insert("causes".into(), causes::wire(&causes::one(cause)));
        }
        report
    }

    /// Whether the command failed, for its exit code.
    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Failed(..))
    }

    /// What the check report says about this from now on. Nothing is noted
    /// when nothing waited, and a started helper notes its own result.
    pub(super) fn result(&self, sha256: &str, at_ms: u64) -> Option<AppPlacement> {
        let reason = match self {
            Self::Waiting(_, why) => Some(why.reason()),
            _ => None,
        };
        let (version, state, error) = match self {
            Self::Nothing | Self::Started(_) => return None,
            Self::Placed(version) => (version, AppPlacementState::Placed, None),
            Self::Waiting(version, _) => (version, AppPlacementState::Waiting, None),
            Self::Failed(version, why, cause) => (
                version,
                AppPlacementState::Failed,
                Some({
                    let mut error = AppPlacementError::new(why.reason(), cause);
                    if let Failure::NeedsNewerSystem(unmet) = why {
                        let needs = unmet.needs().to_string();
                        error.extra.insert(NEEDS_GLIBC.into(), needs.into());
                    }
                    error
                }),
            ),
        };
        Some(AppPlacement::new(
            version, sha256, state, reason, at_ms, error,
        ))
    }
}

/// What a person reads when setup left an app alone that may be open. `kept`
/// says whether the new `version` waits now.
pub(super) fn left_alone(version: &str, why: StillWaiting, kept: bool) -> String {
    match why {
        _ if !kept => {
            "Alfonso may be open, so setup didn't change it. The next update installs the new version."
                .into()
        }
        StillWaiting::AppRunning => {
            format!("Alfonso is open, so setup didn't change it. {}", ready(version))
        }
        why => Outcome::Waiting(version.into(), why).sentence(),
    }
}

/// What a person reads after an upgrade that kept `version`.
pub fn ready(version: &str) -> String {
    format!("Alfonso {version} is ready. It is installed as soon as you close Alfonso.")
}

/// What a read-only upgrade check says about a version already kept here.
#[doc(hidden)]
pub fn ready_notice() -> Option<String> {
    let root = super::data_directory().ok()?;
    find(&root).map(|waiting| ready(&waiting.record.version))
}
