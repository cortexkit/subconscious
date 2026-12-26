//! Placement of a module's program that ships inside an app on macOS.
//!
//! `bin/<program>` is one name for two forms: a plain file, or a link to the
//! program in the module's app. One rename replaces either form with the other,
//! so that the name never disappears. The order of the steps does the rest: a
//! new app is complete before the link leads to it, and an old app goes only
//! after nothing leads to it any more. Undoing them in reverse keeps both rules.

use super::{bundle, files, sync_parent, Action, FileStep, Journal, Step};
#[cfg(target_os = "macos")]
use crate::setup::app_bundle::make_known;
use crate::setup::{
    app_bundle::{linked_app, AppBundle},
    runtime::CommandRunner,
};
use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

/// The steps of one placement, written ahead and staged.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(in crate::setup) struct Placement(Vec<usize>);

impl Placement {
    pub(in crate::setup) fn steps(&self) -> Vec<usize> {
        self.0.clone()
    }

    pub(in crate::setup) fn apply(
        &self,
        journal: &mut Journal,
        runner: &mut impl CommandRunner,
    ) -> Result<(), String> {
        self.apply_for(
            journal,
            subc_os::real_user_home_dir().ok().as_deref(),
            runner,
        )
    }

    /// `account_home` decides whether macOS hears of the new app.
    fn apply_for(
        &self,
        journal: &mut Journal,
        #[cfg_attr(not(target_os = "macos"), allow(unused_variables))] account_home: Option<&Path>,
        runner: &mut impl CommandRunner,
    ) -> Result<(), String> {
        for &index in &self.0 {
            if matches!(journal.step(index).action, Action::Program(_)) {
                act(journal, index)?;
            } else {
                bundle::act(journal, index, runner)?;
                // Does nothing for an app that this placement takes away.
                #[cfg(target_os = "macos")]
                make_known(&journal.step(index).target, account_home, runner);
            }
        }
        Ok(())
    }
}

/// Write the replacement of the program at `target` ahead, with a copy of
/// everything that it replaces. `None` if both the old and the new program are
/// plain files: those need none of this.
pub(in crate::setup) fn prepare(
    journal: &mut Journal,
    target: &Path,
    candidate: &Path,
    runner: &mut impl CommandRunner,
) -> Result<Option<Placement>, String> {
    let binary = target.file_name().and_then(|name| name.to_str());
    let new = match binary.and_then(|binary| AppBundle::around(candidate, binary)) {
        Some(kind @ AppBundle::Module(_)) => Some(kind),
        _ => None,
    };
    let old = linked_app(target);
    if new.is_none() && old.is_none() {
        return Ok(None);
    }
    let mut steps = Vec::new();
    let mut place = None;
    let next = match &new {
        Some(kind @ AppBundle::Module(app)) => {
            let source = kind
                .containing_bundle(candidate)
                .ok_or_else(|| message(candidate, "the program isn't inside its app"))?;
            let bundle = app
                .place(target)
                .ok_or_else(|| message(target, "the program has no app folder"))?;
            steps.push(bundle::prepare(journal, &bundle, source, runner)?);
            place = Some(bundle);
            Form::Link(app.link_text())
        }
        _ => Form::File(candidate),
    };
    steps.extend(prepare_program(journal, target, &next)?);
    if let Some(old) = old.filter(|old| Some(&old.bundle) != place.as_ref()) {
        if metadata(&old.bundle)?.is_some() {
            steps.push(bundle::prepare_removal(journal, &old.bundle, runner)?);
        }
    }
    Ok(Some(Placement(steps)))
}

/// Remove the program at `target` together with its app. `false` if the program
/// is a plain file.
pub(in crate::setup) fn remove(
    journal: &mut Journal,
    target: &Path,
    runner: &mut impl CommandRunner,
) -> Result<bool, String> {
    let Some(old) = linked_app(target) else {
        return Ok(false);
    };
    let mut steps = Vec::from_iter(prepare_program(journal, target, &Form::Absent)?);
    if metadata(&old.bundle)?.is_some() {
        steps.push(bundle::prepare_removal(journal, &old.bundle, runner)?);
    }
    Placement(steps).apply(journal, runner)?;
    Ok(true)
}

enum Form<'a> {
    File(&'a Path),
    Link(PathBuf),
    Absent,
}

fn prepare_program(
    journal: &mut Journal,
    target: &Path,
    next: &Form<'_>,
) -> Result<Option<usize>, String> {
    let before = state(target)?;
    let link = match metadata(target)? {
        Some(info) if info.is_symlink() => {
            if linked_app(target).is_none() {
                return Err(message(target, "is a link that setup didn't place"));
            }
            Some(fs::read_link(target).map_err(|error| message(target, error))?)
        }
        _ => None,
    };
    let after = match next {
        Form::File(candidate) => Some(
            files::digest(candidate)?.ok_or_else(|| message(candidate, "candidate is missing"))?,
        ),
        Form::Link(text) => Some(link_state(text)),
        Form::Absent => None,
    };
    if before == after {
        return Ok(None);
    }
    let parent = target
        .parent()
        .ok_or_else(|| message(target, "program needs a parent"))?;
    let staging_directory = parent.join(format!(
        ".ck-install-{}-{}",
        journal.id(),
        journal.next_index()
    ));
    crate::window::upgrade_recording::record(|recording| {
        recording.prepare_program(
            journal.id(),
            target,
            (link.clone(), before.as_deref()),
            match next {
                Form::Link(text) => (Some(text.clone()), None),
                _ => (None, after.as_deref()),
            },
        )
    })?;
    let index = journal.prepare_local(Step {
        target: target.to_owned(),
        action: Action::Program(FileStep {
            previous: before.as_ref().map(|_| staging_directory.join("previous")),
            staged: after.as_ref().map(|_| staging_directory.join("next")),
            staging_directory,
            before,
            after,
        }),
    })?;
    #[cfg(feature = "test-support")]
    super::crash_hook("program-write-ahead");
    let step = journal.step(index);
    let record = step.action.file().unwrap();
    super::super::file_modes::ensure_private_parents(parent)?;
    files::create_stage(journal.id(), &record.staging_directory)?;
    if let Some(previous) = &record.previous {
        match link {
            Some(text) => symlink(text, previous).map_err(|error| message(previous, error))?,
            // A hard link keeps the file itself, with everything about it.
            None => {
                if fs::hard_link(target, previous).is_err() {
                    files::copy(target, previous)?;
                }
            }
        }
        expect(previous, &record.before)?;
        sync_parent(previous)?;
    }
    if let Some(staged) = &record.staged {
        match next {
            Form::Link(text) => symlink(text, staged).map_err(|error| message(staged, error))?,
            Form::File(candidate) => files::copy(candidate, staged)?,
            Form::Absent => unreachable!("nothing is staged for a removal"),
        }
        expect(staged, &record.after)?;
        sync_parent(staged)?;
    }
    Ok(Some(index))
}

fn act(journal: &mut Journal, index: usize) -> Result<(), String> {
    replay(journal.id(), journal.step(index))?;
    #[cfg(feature = "test-support")]
    super::crash_hook("program-act");
    journal.done(index)
}

pub(super) fn is_applied(step: &Step) -> Result<bool, String> {
    Ok(state(&step.target)? == step.action.file().unwrap().after)
}

pub(super) fn can_replay(id: &str, step: &Step) -> Result<bool, String> {
    let record = step.action.file().unwrap();
    if state(&step.target)? != record.before || !files::owned_stage(id, &record.staging_directory)?
    {
        return Ok(false);
    }
    match &record.staged {
        Some(staged) => Ok(state(staged)? == record.after),
        None => Ok(true),
    }
}

pub(super) fn replay(id: &str, step: &Step) -> Result<(), String> {
    if !can_replay(id, step)? {
        return Err(message(
            &step.target,
            "program or staged copy doesn't match the journal",
        ));
    }
    let record = step.action.file().unwrap();
    match &record.staged {
        Some(staged) => rename(staged, &step.target),
        // `previous` has the same content already. Its removal is the rename of
        // the public name, so that a crash leaves either the one or the other.
        None => rename(&step.target, &record.staging_directory.join("undone")),
    }
}

pub(super) fn restore(id: &str, step: &Step) -> Result<(), String> {
    let record = step.action.file().unwrap();
    let actual = state(&step.target)?;
    if actual == record.before {
        return Ok(());
    }
    if actual != record.after || !files::owned_stage(id, &record.staging_directory)? {
        return Err(message(
            &step.target,
            "program no longer matches the recorded replacement",
        ));
    }
    match &record.previous {
        Some(previous) => {
            expect(previous, &record.before)?;
            rename(previous, &step.target)?;
        }
        None => rename(&step.target, &record.staging_directory.join("undone"))?,
    }
    #[cfg(feature = "test-support")]
    super::crash_hook("program-undo");
    Ok(())
}

fn rename(from: &Path, to: &Path) -> Result<(), String> {
    subc_os::durable_replace(from, to).map_err(|error| message(to, error))?;
    sync_parent(from)?;
    #[cfg(test)]
    super::may_be_cut_off();
    Ok(())
}

fn expect(path: &Path, expected: &Option<String>) -> Result<(), String> {
    if state(path)? != *expected {
        return Err(message(path, "copy doesn't match the journal"));
    }
    Ok(())
}

/// What is at `path`: the digest of a plain file, or what a link says.
fn state(path: &Path) -> Result<Option<String>, String> {
    match metadata(path)? {
        Some(info) if info.is_symlink() => fs::read_link(path)
            .map(|text| Some(link_state(&text)))
            .map_err(|error| message(path, error)),
        _ => files::digest(path),
    }
}

fn link_state(text: &Path) -> String {
    format!("link:{:x}", Sha256::digest(text.as_os_str().as_bytes()))
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(message(path, error)),
    }
}

fn message(path: &Path, detail: impl std::fmt::Display) -> String {
    format!("refusal: module program {}: {detail}", path.display())
}

#[cfg(test)]
mod tests;
