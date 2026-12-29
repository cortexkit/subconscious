//! First-install inspection, deliberately stricter than terminal bootstrap.

use super::{recover_open, FileRecovery};
use crate::setup::{
    bootstrap_error::{BootstrapError, BootstrapErrorClass},
    install_journal::{
        files, is_reparse_point, journal_error, read_state, verify_journal_owner, Action, End,
        Journal, JournalKind, Outcome, State, Step, Undo,
    },
    install_lock::{self, InstallHold},
    messages,
};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// A checked first-install root, exclusively held until this guard is dropped.
#[derive(Debug)]
pub struct FreshInstall {
    manifest: PathBuf,
    _hold: InstallHold,
}

#[derive(Debug)]
pub enum FreshInstallError {
    Refused(BootstrapError),
    /// Recovery was attempted. Keep the lock for inspection of what remains.
    Recovery {
        error: BootstrapError,
        hold: InstallHold,
    },
}

/// Inspect without creating the root, taking the lock, or opening a journal for writing.
pub fn preflight(root: &Path) -> Result<(), BootstrapError> {
    inspect(root, true).map(|_| ())
}

impl FreshInstall {
    pub fn acquire(root: &Path) -> Result<Self, FreshInstallError> {
        preflight(root).map_err(FreshInstallError::Refused)?;
        Self::acquire_after_preflight(root)
    }

    fn acquire_after_preflight(root: &Path) -> Result<Self, FreshInstallError> {
        use FreshInstallError::{Recovery, Refused};

        let manifest = root.join("installer-manifest.json");
        let hold = InstallHold::take_first_install(&manifest)
            .map_err(|error| Refused(BootstrapError::install(error)))?;
        if inspect(root, false).map_err(Refused)? == Inspection::Rollbackable {
            let result = messages::keep(|| -> Result<(), BootstrapError> {
                let journal = Journal::open(&manifest)
                    .map_err(BootstrapError::local)?
                    .ok_or_else(|| {
                        refusal(
                            &Journal::path(&manifest),
                            "journal disappeared before recovery",
                        )
                    })?;
                recover_open(&manifest, journal, &mut FileRecovery, true)
                    .map_err(BootstrapError::local)?;
                if inspect(root, false)? != Inspection::Clean {
                    return Err(refusal(
                        &Journal::path(&manifest),
                        "journal remains after recovery",
                    ));
                }
                Ok(())
            });
            if let (Err(error), _) = result {
                return Err(Recovery { error, hold });
            }
        }
        Ok(Self {
            manifest,
            _hold: hold,
        })
    }

    pub fn manifest(&self) -> &Path {
        &self.manifest
    }
}

#[derive(PartialEq, Eq)]
pub(super) enum Inspection {
    Clean,
    Rollbackable,
}

pub(super) fn inspect(root: &Path, allow_missing: bool) -> Result<Inspection, BootstrapError> {
    if !root.is_absolute() {
        return Err(refusal(root, "expected an absolute install root"));
    }
    if allow_missing && metadata(root)?.is_none() {
        return Ok(Inspection::Clean);
    }
    if allow_missing {
        // Nothing is changed before the content is known to be fine. Taking
        // the lock then closes a folder that other accounts can read.
        install_lock::check_owned_root(root).map_err(BootstrapError::local)?;
    } else {
        install_lock::check_existing_root(root).map_err(BootstrapError::local)?;
    }
    install_lock::check_holder(&root.join(install_lock::HOLDER_NAME))
        .map_err(BootstrapError::local)?;

    let target = super::destination(root);
    let cmd = target.parent().expect("bootstrap destination has a parent");
    let journal = Journal::path(&root.join("installer-manifest.json"));
    let mut has_cmd = false;
    let mut has_journal = false;
    for entry in entries(root)? {
        let path = entry.map_err(|error| io_refusal(root, error))?.path();
        if path == cmd {
            has_cmd = true;
        } else if path == journal {
            has_journal = true;
        } else if path == root.join(install_lock::LOCK_NAME)
            || path == root.join(install_lock::HOLDER_NAME)
        {
            // A concurrent installer can remove its holder after enumeration.
            if metadata(&path)?.is_some_and(|info| !plain_file(&info)) {
                return Err(refusal(&path, "expected a regular installer control file"));
            }
        } else if is_entry_of_setup(&path) {
            return Err(refusal(&path, "unexpected entry in first-install root"));
        }
    }
    if has_cmd {
        install_lock::check_existing_root(cmd).map_err(BootstrapError::local)?;
    }

    let state = has_journal.then(|| inspect_journal(&journal)).transpose()?;
    let handover = state
        .as_ref()
        .map(|state| first_install_handover(&journal, state, &target))
        .transpose()?
        .flatten();
    let mut present = false;
    if has_cmd {
        for entry in entries(cmd)? {
            let path = entry.map_err(|error| io_refusal(cmd, error))?.path();
            match handover {
                Some((state, step)) if path == target && rollback_can_remove_target(state) => {
                    let file = step.action.file().expect("bootstrap file step");
                    if files::digest(&path).map_err(BootstrapError::local)? != file.after {
                        return Err(BootstrapError::new(
                            BootstrapErrorClass::OtherCk,
                            refusal(&path, "executable does not match the rollback journal")
                                .to_string(),
                        ));
                    }
                    present = true;
                }
                Some((_, step)) if path == step.action.file().unwrap().staging_directory => {}
                _ if path == target => {
                    return Err(BootstrapError::new(
                        BootstrapErrorClass::OtherCk,
                        refusal(&path, "unexpected entry in first-install command directory")
                            .to_string(),
                    ))
                }
                _ => {
                    return Err(refusal(
                        &path,
                        "unexpected entry in first-install command directory",
                    ))
                }
            }
        }
    }
    if let Some((state, step)) = handover {
        files::inspect_first_install_stage(
            state.id.as_deref().expect("handover has a transaction id"),
            step,
            state.cleanup.get(&0).map(|(_, identity)| identity.as_str()),
            present,
            matches!(state.undo, Some(Undo::Restore | Undo::Reactivate)),
        )
        .map_err(BootstrapError::local)?;
    }
    Ok(if has_journal {
        Inspection::Rollbackable
    } else {
        Inspection::Clean
    })
}

/// Folders that an installation fills with programs and records. One of them without an
/// installation record means a damaged or foreign installation.
const FOLDERS_OF_SETUP: [&str; 5] = ["apps", "bin", "release-index", "setup", "trust"];

/// Whether an entry of the root belongs to an installation. Everything else is
/// left alone, unopened: the person may already use CortexKit's plugins for
/// other apps, which keep their data in this root (`magic-context`, `aft`), and
/// Finder drops a `.DS_Store` into any folder it shows.
fn is_entry_of_setup(path: &Path) -> bool {
    path.file_name().is_none_or(|name| {
        let name = name.to_string_lossy().to_ascii_lowercase();
        ["installer", "config-store"]
            .iter()
            .any(|start| name.starts_with(start))
            || FOLDERS_OF_SETUP.contains(&name.as_str())
    })
}

fn inspect_journal(path: &Path) -> Result<State, BootstrapError> {
    // Journal::open trims a torn final record. In a refused root every byte
    // must survive, so inspect with the read-only parser before calling it.
    let (state, torn) = journal_prefix(path)?;
    if torn.is_some() {
        return Err(refusal(path, "incomplete final journal record"));
    }
    Ok(state)
}

pub(super) fn journal_prefix(path: &Path) -> Result<(State, Option<usize>), BootstrapError> {
    let mut file = subc_os::open_regular_nofollow(path)
        .map_err(|error| BootstrapError::from_cause(journal_error(path, &error), &error))?;
    verify_journal_owner(&file)
        .map_err(|error| BootstrapError::from_cause(journal_error(path, &error), &error))?;
    read_state(&mut file, path).map_err(BootstrapError::local)
}

fn first_install_handover<'a>(
    journal: &Path,
    state: &'a State,
    target: &Path,
) -> Result<Option<(&'a State, &'a Step)>, BootstrapError> {
    let unexpected = || refusal(journal, "not a rollbackable first-install transaction");
    let Some(id) = &state.id else { return Ok(None) };
    if state.kind != JournalKind::Install
        || state.untrusted_seal
        || state.outcome == Some(Outcome::Committed)
    {
        return Err(unexpected());
    }
    if state.steps.is_empty() && state.end == End::Open {
        return Ok(None);
    }
    let [step] = state.steps.as_slice() else {
        return Err(unexpected());
    };
    if state.end != End::Handover || !fresh_handover_step(id, target, step) {
        return Err(unexpected());
    }
    Ok(Some((state, step)))
}

pub(super) fn fresh_handover_step(id: &str, target: &Path, step: &Step) -> bool {
    let Action::Bootstrap {
        file,
        archive_sha256,
        version,
    } = &step.action
    else {
        return false;
    };
    step.target == target
        && file
            .after
            .as_deref()
            .is_some_and(crate::setup::bootstrap_archive::is_sha256)
        && crate::setup::bootstrap_archive::is_sha256(archive_sha256)
        && semver::Version::parse(version).is_ok()
        && fresh_file_step(id, 0, target, file)
}

pub(super) fn fresh_file_step(
    id: &str,
    index: usize,
    target: &Path,
    file: &super::super::FileStep,
) -> bool {
    let stage = target.with_file_name(format!(".ck-install-{id}-{index}"));
    file.before.is_none()
        && file.previous.is_none()
        && file.staging_directory == stage
        && file.staged.as_deref() == Some(&stage.join("next"))
}

fn rollback_can_remove_target(state: &State) -> bool {
    // Once Restore completed, recovery won't visit this file again.
    match state.undo {
        Some(Undo::Quiesce) => true,
        Some(Undo::Restore) => state.undo_done == [false],
        None | Some(Undo::Reactivate) => false,
    }
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>, BootstrapError> {
    match fs::symlink_metadata(path) {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_refusal(path, error)),
    }
}

fn plain_file(info: &fs::Metadata) -> bool {
    info.is_file() && !is_reparse_point(info)
}

fn entries(path: &Path) -> Result<fs::ReadDir, BootstrapError> {
    fs::read_dir(path).map_err(|error| io_refusal(path, error))
}

fn refusal(path: &Path, detail: impl std::fmt::Display) -> BootstrapError {
    BootstrapError::new(
        BootstrapErrorClass::UnknownFiles,
        format!("refusal: first install at {}: {detail}", path.display()),
    )
}

fn io_refusal<E: std::error::Error + 'static>(path: &Path, error: E) -> BootstrapError {
    BootstrapError::from_cause(refusal(path, &error).to_string(), &error)
}

#[cfg(test)]
mod tests;
