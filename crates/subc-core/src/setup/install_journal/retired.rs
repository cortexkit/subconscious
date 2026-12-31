//! Retry deleting backups still in use after an installation committed or
//! rolled back. Retired journals never replay or undo installation steps.
//!
//! A retired journal can outlive the `ck` that wrote it: after `ck upgrade
//! --undo` the older `ck` finds it, and refuses every update and setup if it
//! can't read it. So it is kept in the form of [`readable_by_older`].

use super::{
    bootstrap::FileRecovery, files, is_reparse_point, journal_error, make_seal, next_undo,
    open_journal, sync_parent, valid_id, Action, Journal, Outcome, Record, State, NAME, VERSION,
};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

pub(in crate::setup) fn path(manifest: &Path) -> PathBuf {
    manifest.with_file_name("installer.retired")
}

pub(super) fn leave(journal: Journal, busy: &[PathBuf]) -> Result<(), String> {
    let contents =
        readable_by_older(&journal.state).map_err(|error| journal_error(&journal.path, error))?;
    let open = journal.path.file_name().is_some_and(|name| name == NAME);
    let destination = if open {
        let dir = path(&journal.path);
        if !check_directory(&dir)? {
            subc_os::create_private_directory_exclusive(&dir)
                .map_err(|error| retired_refusal(&dir, error))?;
            sync_parent(&dir).map_err(|error| inspection_hint(&dir, &error))?;
        }
        dir.join(format!("{}.journal", journal.id()))
    } else {
        journal.path.clone()
    };
    let source = journal.path;
    drop(journal.file);
    // A copy that is there already is of the same transaction, from a command
    // that was cut off before it removed the open journal.
    publish(&contents, &destination).map_err(|error| inspection_hint(&destination, &error))?;
    if open {
        fs::remove_file(&source).map_err(|error| journal_error(&source, error))?;
        sync_parent(&source)?;
    }
    for file in busy {
        report_busy(file);
    }
    Ok(())
}

/// The records of a closed transaction that say which backups are left, and
/// nothing else, so that a `ck` from before this one can sweep them.
///
/// What isn't written here: `KeepNew`, `UpdateStop` and `UndoPlan`, the plan of
/// an update, and builds that a module reported. They only matter to a
/// transaction that is still open. A step that was taken back and then done after
/// all appears as done only.
fn readable_by_older(state: &State) -> Result<Vec<u8>, String> {
    let outcome = state
        .outcome
        .ok_or("only a closed journal can be retired")?;
    let mut records = vec![Record::Begin {
        version: VERSION,
        id: state.id.clone().ok_or("missing transaction id")?,
        kind: state.kind,
        plan_digest: None,
    }];
    for (index, step) in state.steps.iter().enumerate() {
        let seal = || make_seal(&state.steps[..=index], None);
        records.push(match step.action {
            Action::Bootstrap { .. } => Record::Handover {
                seal: seal()?,
                step: step.clone(),
            },
            Action::Inventory { .. } => Record::Seal {
                seal: seal()?,
                step: step.clone(),
            },
            _ => Record::Step { step: step.clone() },
        });
    }
    records.extend(
        (0..state.steps.len())
            .filter(|&index| state.done[index])
            .map(|index| Record::Done {
                index,
                reported_build: None,
            }),
    );
    if outcome == Outcome::Undone {
        let mut current = next_undo(None);
        while let Some(phase) = current {
            records.push(Record::Undo { phase });
            records.extend((0..state.steps.len()).map(|index| Record::Undone { phase, index }));
            current = next_undo(current);
        }
    }
    records.push(Record::Close { outcome });
    records.extend(
        state
            .cleanup
            .iter()
            .map(|(&index, (path, identity))| Record::Cleanup {
                index,
                path: path.clone(),
                identity: identity.clone(),
            }),
    );
    let mut bytes = Vec::new();
    for record in &records {
        serde_json::to_writer(&mut bytes, record).map_err(|error| error.to_string())?;
        bytes.push(b'\n');
    }
    Ok(bytes)
}

/// Write `contents` to `target` in one step. The caller holds the install lock.
fn publish(contents: &[u8], target: &Path) -> Result<(), String> {
    if fs::read(target).is_ok_and(|there| there == contents) {
        return Ok(());
    }
    // Only names that end in `.journal` count as retired journals.
    let next = target.with_file_name("next");
    let failed = |error: io::Error| journal_error(&next, error);
    match fs::remove_file(&next) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(failed(error)),
        _ => {}
    }
    let mut file = open_journal(&next, true).map_err(failed)?;
    file.write_all(contents)
        .and_then(|()| file.sync_all())
        .map_err(failed)?;
    drop(file);
    files::file_op(target, "durable replace", || {
        subc_os::durable_replace(&next, target)
    })
    .map_err(String::from)
}

pub(in crate::setup) fn report_busy(file: &Path) {
    crate::setup::messages::log_only(format!("{} is still in use and will be removed automatically once the program exits on the next applying installer run", file.display()));
}

pub(in crate::setup) fn notice(manifest: &Path) -> String {
    format!(
        "Completed install transactions still have leftovers listed in {}.",
        path(manifest).display()
    )
}

/// Delete what earlier transactions had to leave behind. The caller holds the
/// install lock.
pub(crate) fn sweep(manifest: &Path) -> Result<(), String> {
    for file in entries(manifest)? {
        let (journal, outcome) = open(file.clone())?;
        journal
            .discard(&mut FileRecovery, outcome)
            .map_err(|error| inspection_hint(&file, &String::from(error)))?;
    }
    Ok(())
}

pub(super) fn entries(manifest: &Path) -> Result<Vec<PathBuf>, String> {
    let dir = path(manifest);
    if !check_directory(&dir)? {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(&dir).map_err(|error| retired_refusal(&dir, error))? {
        let entry = entry.map_err(|error| retired_refusal(&dir, error))?;
        if entry.path().extension().is_some_and(|ext| ext == "journal") {
            files.push(entry.path());
        }
    }
    files.sort();
    Ok(files)
}

pub(super) fn open(file: PathBuf) -> Result<(Journal, Outcome), String> {
    let id = file
        .file_stem()
        .and_then(|name| name.to_str())
        .filter(|name| valid_id(name))
        .ok_or_else(|| retired_refusal(&file, "invalid retired journal name"))?
        .to_owned();
    let journal =
        Journal::open_path(file.clone()).map_err(|error| inspection_hint(&file, &error))?;
    if journal.state.id.as_deref() != Some(id.as_str()) {
        return Err(retired_refusal(
            &journal.path,
            "retired journal id does not match its name",
        ));
    }
    let outcome = journal.state.outcome.ok_or_else(|| {
        retired_refusal(
            &journal.path,
            "retired journal is not closed; cannot sweep it",
        )
    })?;
    Ok((journal, outcome))
}

fn check_directory(dir: &Path) -> Result<bool, String> {
    let metadata = match fs::symlink_metadata(dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(retired_refusal(dir, error)),
    };
    if !metadata.is_dir() || is_reparse_point(&metadata) {
        return Err(retired_refusal(
            dir,
            "retired journal directory must be a plain directory",
        ));
    }
    #[cfg(windows)]
    subc_os::windows_acl::verify_private_dir(dir).map_err(|error| retired_refusal(dir, error))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o077 != 0 {
            return Err(retired_refusal(
                dir,
                "retired journal directory must be owner-only",
            ));
        }
    }
    Ok(true)
}

fn retired_refusal(path: &Path, error: impl std::fmt::Display) -> String {
    inspection_hint(path, &journal_error(path, error))
}

fn inspection_hint(path: &Path, error: &str) -> String {
    let where_to_move = if path
        .file_name()
        .is_some_and(|name| name == "installer.retired")
    {
        "aside"
    } else {
        "out of installer.retired"
    };
    format!(
        "{error}; inspect {} and move it {where_to_move}, then rerun",
        path.display()
    )
}

#[cfg(test)]
pub(crate) mod tests;
