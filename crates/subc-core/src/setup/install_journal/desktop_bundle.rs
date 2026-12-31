//! Only Contents leaves the app folder on an ordinary replacement. Keeping the
//! outer folder preserves the identity that Launch Services and the Dock know.

use super::{bundle, files, sync_parent, Action, FileStep, Journal, Outcome, Step};
use crate::setup::{app_bundle::AppBundle, runtime::CommandRunner};
use std::fs::{self, File, FileTimes};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub(in crate::setup) fn place(
    journal: &mut Journal,
    folder: &Path,
    moved_from: Option<&Path>,
    candidate: &Path,
    runner: &mut impl CommandRunner,
) -> Result<(), String> {
    AppBundle::Desktop.verify(candidate, runner)?;
    let target = folder.join("Contents");
    let new_folder = check_folder(folder)?.is_none() && moved_from.is_none();
    let (before, volume) = if let Some(old) = moved_from {
        if check_folder(folder)?.is_some() {
            return Err(at(folder, "the destination is already there"));
        }
        let info = check_folder(old)?.ok_or_else(|| at(old, "the app is missing"))?;
        let parent = folder.parent().expect("Applications folder");
        if info.dev()
            != fs::metadata(parent)
                .map_err(|error| at(parent, error))?
                .dev()
        {
            return Err(at(folder, "the earlier app is on another volume"));
        }
        (bundle::tree_digest(&old.join("Contents"))?, info)
    } else {
        let parent = folder.parent().expect("Applications folder");
        let info = check_folder(folder)?
            .map(Ok)
            .unwrap_or_else(|| fs::metadata(parent).map_err(|error| at(parent, error)))?;
        (bundle::tree_digest(&target)?, info)
    };
    let candidate = candidate.join("Contents");
    let after =
        Some(bundle::tree_digest(&candidate)?.ok_or_else(|| at(&candidate, "missing Contents"))?);
    let index = prepare(
        journal,
        target,
        before,
        after,
        moved_from,
        new_folder,
        volume.dev(),
    )?;
    #[cfg(feature = "test-support")]
    super::crash_hook("bundle-write-ahead");
    let step = journal.step(index);
    let next = parts(step).0.staged.as_ref().unwrap();
    let copied = runner.run(
        "ditto",
        &[
            candidate.to_string_lossy().into_owned(),
            next.to_string_lossy().into_owned(),
        ],
    )?;
    if !copied.success {
        return Err(at(next, copied.explanation()));
    }
    bundle::sync_tree(next)?;
    act(journal, index, runner)
}

pub(in crate::setup) fn remove(
    journal: &mut Journal,
    folder: &Path,
    runner: &mut impl CommandRunner,
) -> Result<(), String> {
    AppBundle::Desktop.verify(folder, runner)?;
    let info = check_folder(folder)?.ok_or_else(|| at(folder, "the app is missing"))?;
    let target = folder.join("Contents");
    let before =
        Some(bundle::tree_digest(&target)?.ok_or_else(|| at(&target, "missing Contents"))?);
    let index = prepare(journal, target, before, None, None, false, info.dev())?;
    act(journal, index, runner)
}

fn prepare(
    journal: &mut Journal,
    target: PathBuf,
    before: Option<String>,
    after: Option<String>,
    moved_from: Option<&Path>,
    new_folder: bool,
    volume: u64,
) -> Result<usize, String> {
    let root = journal
        .path
        .parent()
        .expect("the journal is in the data folder");
    if fs::metadata(root).map_err(|error| at(root, error))?.dev() != volume {
        return Err(at(
            &target,
            "the CortexKit data folder and Applications are on different volumes",
        ));
    }
    let stage = root.join(format!(
        ".ck-install-{}-{}",
        journal.id(),
        journal.next_index()
    ));
    let index = journal.prepare(Step {
        target,
        action: Action::DesktopBundle {
            file: FileStep {
                before,
                previous: Some(stage.join("previous")),
                staged: after.as_ref().map(|_| stage.join("next")),
                after,
                staging_directory: stage.clone(),
            },
            moved_from: moved_from.map(Path::to_owned),
            new_folder,
        },
    })?;
    files::create_stage(journal.id(), &stage)?;
    Ok(index)
}

fn act(journal: &mut Journal, index: usize, runner: &mut impl CommandRunner) -> Result<(), String> {
    replay(journal.id(), journal.step(index), runner)?;
    #[cfg(feature = "test-support")]
    super::crash_hook("bundle-act");
    journal.done(index)
}

fn parts(step: &Step) -> (&FileStep, Option<&Path>, bool) {
    let Action::DesktopBundle {
        file,
        moved_from,
        new_folder,
    } = &step.action
    else {
        unreachable!("desktop bundle step")
    };
    (file, moved_from.as_deref(), *new_folder)
}

fn app(step: &Step) -> &Path {
    step.target.parent().expect("Contents is inside the app")
}

pub(super) fn is_applied(step: &Step, runner: &mut impl CommandRunner) -> Result<bool, String> {
    let (file, moved_from, _) = parts(step);
    check_folder(app(step))?;
    if bundle::tree_digest(&step.target)? != file.after
        || moved_from
            .map(check_folder)
            .transpose()?
            .flatten()
            .is_some()
    {
        return Ok(false);
    }
    if file.after.is_some() {
        // A crash after the exchange may have happened before codesign or the
        // directory timestamp update. An invalid bundle must not be committed.
        if AppBundle::Desktop.verify(app(step), runner).is_err() {
            return Ok(false);
        }
        touch(app(step))?;
    }
    Ok(true)
}

pub(super) fn can_replay(id: &str, step: &Step) -> Result<bool, String> {
    let (file, moved_from, _) = parts(step);
    if !files::owned_stage(id, &file.staging_directory)? {
        return Ok(false);
    }
    let at_target = check_folder(app(step))?;
    let before_path = if let Some(old) = moved_from {
        if check_folder(old)?.is_some() {
            if at_target.is_some() {
                return Ok(false);
            }
            old.join("Contents")
        } else {
            step.target.clone()
        }
    } else {
        step.target.clone()
    };
    Ok(bundle::tree_digest(&before_path)? == file.before
        && match &file.staged {
            Some(next) => bundle::tree_digest(next)? == file.after,
            None => file.after.is_none(),
        })
}

pub(super) fn replay(id: &str, step: &Step, runner: &mut impl CommandRunner) -> Result<(), String> {
    if !can_replay(id, step)? {
        return Err(at(
            &step.target,
            "the bundle no longer matches the recorded placement",
        ));
    }
    let (file, moved_from, new_folder) = parts(step);
    if let Some(old) = moved_from {
        if check_folder(old)?.is_some() {
            move_new(old, app(step))?;
            #[cfg(feature = "test-support")]
            super::crash_hook("desktop-folder-moved");
        }
    } else if new_folder && check_folder(app(step))?.is_none() {
        fs::DirBuilder::new()
            .mode(0o755)
            .create(app(step))
            .map_err(|error| at(app(step), error))?;
        sync_parent(app(step))?;
    }
    let previous = file.previous.as_ref().unwrap();
    if let Some(next) = &file.staged {
        if file.before.is_some() {
            bundle::exchange(next, &step.target)?;
            #[cfg(feature = "test-support")]
            super::crash_hook("desktop-contents-exchanged");
            move_new(next, previous)?;
        } else {
            move_new(next, &step.target)?;
        }
        AppBundle::Desktop.verify(app(step), runner)?;
        touch(app(step))?;
    } else {
        AppBundle::Desktop.verify(app(step), runner)?;
        move_new(&step.target, previous)?;
        #[cfg(feature = "test-support")]
        super::crash_hook("bundle-removed");
    }
    Ok(())
}

pub(super) fn undo(id: &str, step: &Step) -> Result<(), String> {
    let (file, moved_from, _) = parts(step);
    let here = check_folder(app(step))?;
    let actual = bundle::tree_digest(&step.target)?;
    if let Some(old) = moved_from {
        if check_folder(old)?.is_some() {
            if here.is_none() && bundle::tree_digest(&old.join("Contents"))? == file.before {
                return Ok(());
            }
            return Err(at(old, "the former app folder changed during placement"));
        }
    }
    if actual != file.before {
        if actual != file.after || !files::owned_stage(id, &file.staging_directory)? {
            return Err(at(&step.target, "the bundle no longer matches the journal"));
        }
        if file.before.is_none() {
            move_new(&step.target, &file.staging_directory.join("undone"))?;
        } else {
            let previous = file.previous.as_ref().unwrap();
            // Until the exchange has been written to both parent directories,
            // the old Contents still has the incoming tree's staging name.
            let retained = if bundle::tree_digest(previous)?.is_some() {
                previous
            } else {
                file.staged
                    .as_ref()
                    .ok_or_else(|| at(previous, "the previous Contents is missing"))?
            };
            if bundle::tree_digest(retained)? != file.before {
                return Err(at(retained, "the previous Contents changed"));
            }
            if actual.is_some() {
                bundle::exchange(retained, &step.target)?;
            } else {
                move_new(retained, &step.target)?;
            }
        }
    }
    if let Some(old) = moved_from {
        move_new(app(step), old)?;
        touch(old)?;
    } else if file.before.is_some() {
        touch(app(step))?;
    }
    Ok(())
}

pub(super) fn cleanup_folder(step: &Step, outcome: Outcome) {
    if let Action::DesktopBundle {
        file, new_folder, ..
    } = &step.action
    {
        if (outcome == Outcome::Committed && file.after.is_none())
            || (outcome == Outcome::Undone && *new_folder)
        {
            if let Some(notice) = remove_empty_folder(app(step)) {
                crate::setup::messages::notice(notice);
            }
        }
    }
}

pub(crate) fn remove_empty_folder(folder: &Path) -> Option<String> {
    // Never remove a nonempty folder, even if somebody put something in it
    // after CortexKit removed Contents.
    if !check_folder(folder).is_ok_and(|info| info.is_some())
        || !fs::read_dir(folder).is_ok_and(|mut entries| entries.next().is_none())
    {
        return None;
    }
    match fs::remove_dir(folder) {
        Ok(()) => {
            let _ = sync_parent(folder);
        }
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return Some(format!(
                "You can delete the empty folder at {}.",
                folder.display()
            ));
        }
        Err(_) => {}
    }
    None
}

pub(crate) fn touch(folder: &Path) -> Result<(), String> {
    let dir = File::open(folder).map_err(|error| at(folder, error))?;
    dir.set_times(FileTimes::new().set_modified(SystemTime::now()))
        .and_then(|()| dir.sync_all())
        .map_err(|error| at(folder, error))
}

fn check_folder(path: &Path) -> Result<Option<fs::Metadata>, String> {
    let info = match fs::symlink_metadata(path) {
        Ok(info) if info.is_dir() && info.uid() == subc_os::effective_uid() => info,
        Ok(_) => return Err(at(path, "not an app folder owned by this account")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(at(path, error)),
    };
    for entry in fs::read_dir(path).map_err(|error| at(path, error))? {
        if entry.map_err(|error| at(path, error))?.file_name() != "Contents" {
            return Err(at(path, "the app folder has files outside Contents"));
        }
    }
    Ok(Some(info))
}

fn move_new(from: &Path, to: &Path) -> Result<(), String> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(|error| at(to, error))?;
    sync_parent(to)?;
    sync_parent(from)
}

fn at(path: &Path, detail: impl std::fmt::Display) -> String {
    format!("{}: {detail}", path.display())
}

#[cfg(test)]
mod tests;
