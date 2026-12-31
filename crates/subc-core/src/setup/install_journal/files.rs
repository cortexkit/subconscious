//! Journaled plain-file placement. Build or validate the candidate before
//! entering this code; the public path changes only after write-ahead and a
//! synced copy of the previous file.

use super::{is_reparse_point, sync_parent, Action, CleanupRefusal, FileStep, Journal, Step};
use crate::setup::{bootstrap_error::BootstrapError, known_digests};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MARKER: &str = "transaction";
const CREATE_ONLY_SUFFIX: &str = "-create-only";

#[derive(Clone, Copy)]
pub(in crate::setup) enum Kind {
    File,
    Inventory,
}

/// How a step looks at a file: with [`digest`] or [`remembered_digest`].
type Look = fn(&Path) -> Result<Option<String>, String>;

pub(in crate::setup) enum Content<'a> {
    Bytes(&'a [u8], u32),
    #[cfg(target_os = "linux")]
    ThemeIcon(&'a [u8]),
    File(&'a Path),
    Absent,
}

/// Prepare the write, then publish it atomically. Removing a file moves it to
/// the recovery directory so rollback needs no lossy copy.
pub(in crate::setup) fn place(
    journal: &mut Journal,
    target: &Path,
    kind: Kind,
    content: Content<'_>,
) -> Result<(), String> {
    let index = prepare(journal, target, kind, &content)?;
    finish_place(journal, index, content)
}

/// Best-effort replacement of known bytes. A refusal that did not publish
/// them leaves no active undo step; failure to settle the journal is fatal.
pub(in crate::setup) fn replace_optional(
    journal: &mut Journal,
    target: &Path,
    before: &str,
    after: &str,
) -> Result<bool, String> {
    let unchanged = |detail: &str| {
        crate::setup::messages::notice(format!(
            "The new launch policy was not written to {}: {detail}.",
            target.display()
        ));
        Ok(false)
    };
    let content = Content::Bytes(after.as_bytes(), 0o644);
    let file = match describe(journal, target, &content, digest) {
        Ok(file) => file,
        Err(error) => return unchanged(&error.to_string()),
    };
    let before_digest = format!("{:x}", Sha256::digest(before.as_bytes()));
    if file.before.as_deref() != Some(&before_digest) {
        return unchanged("the file changed before it could be written");
    }
    let offset = match journal.file.seek(io::SeekFrom::End(0)) {
        Ok(offset) => offset,
        Err(error) => return unchanged(&format!("could not read the install journal ({error})")),
    };
    let after_digest = file.after.clone();
    let before_digest = file.before.clone();
    let step = Step {
        target: target.to_owned(),
        action: Action::File(file),
    };
    let index = match journal.prepare_local(step) {
        Ok(index) => index,
        Err(error) => {
            if journal.poisoned {
                journal.truncate_optional_tail(offset)?;
            }
            return unchanged(&error);
        }
    };
    let captured = crate::window::upgrade_recording::record(|recording| {
        recording.prepare_optional_file(
            journal.id(),
            target,
            before_digest.as_deref(),
            after_digest.as_deref(),
        )
    });
    if let Err(error) = captured {
        journal.drop_optional_step(index, offset)?;
        return unchanged(&error);
    }
    #[cfg(feature = "test-support")]
    super::crash_hook("launch-policy-write-ahead");
    if let Err(error) = act(journal, index, content) {
        let current = digest(target);
        if current.as_ref().is_ok_and(|digest| *digest == after_digest) {
            journal.done(index)?;
            return Ok(true);
        }
        let step = journal.step(index);
        if let Ok(Some(identity)) = prepare_discard(journal.id(), step) {
            let stage = &step.action.file().expect("file step").staging_directory;
            if let Err(error) = discard(journal.id(), step, stage, &identity) {
                tracing::debug!(detail = %error.detail, "could not discard launch policy staging files");
            }
        }
        crate::window::upgrade_recording::record(|recording| {
            recording.forget_step(journal.id(), target)
        })?;
        journal.drop_optional_step(index, offset)?;
        if current.is_ok_and(|digest| digest == before_digest) {
            return unchanged(&error);
        }
        return unchanged("the file no longer matches either installed template");
    }
    #[cfg(feature = "test-support")]
    super::crash_hook("launch-policy-file-act");
    journal.done(index)?;
    Ok(true)
}

#[cfg(not(target_os = "macos"))]
pub(in crate::setup) fn place_local(
    journal: &mut Journal,
    target: &Path,
    content: Content<'_>,
) -> Result<(), String> {
    let file = describe(journal, target, &content, remembered_digest)?;
    let index = journal.prepare_local(Step {
        target: target.to_owned(),
        action: Action::File(file),
    })?;
    finish_place(journal, index, content)
}

/// A theme icon is optional. Refuse publication failures only after making
/// sure the journal no longer expects a file that was not written.
#[cfg(target_os = "linux")]
pub(in crate::setup) fn place_local_icon(
    journal: &mut Journal,
    target: &Path,
    expected: Option<&str>,
    bytes: &[u8],
) -> Result<Result<Option<String>, String>, String> {
    let Some(expected) = expected else {
        return create_only_local_with_mode(journal, target, bytes, 0o644, true).map(|result| {
            result.map(|created| created.then(|| format!("{:x}", Sha256::digest(bytes))))
        });
    };
    let content = Content::ThemeIcon(bytes);
    let file = match describe(journal, target, &content, digest) {
        Ok(file) => file,
        Err(error) => return Ok(Err(error.to_string())),
    };
    if file.before.as_deref() != Some(expected) || file.before == file.after {
        return Ok(Ok(None));
    }
    let offset = journal
        .file
        .seek(io::SeekFrom::End(0))
        .map_err(|error| error.to_string())?;
    let after = file.after.clone();
    let index = journal.prepare_local(Step {
        target: target.to_owned(),
        action: Action::File(file),
    })?;
    if let Err(error) = finish_place(journal, index, content) {
        if journal.poisoned {
            return Err(error);
        }
        if digest(target).is_ok_and(|current| current == after) {
            return Err(error);
        }
        let step = journal.step(index);
        if let Some(identity) = prepare_discard(journal.id(), step)? {
            let stage = &step.action.file().expect("file step").staging_directory;
            discard(journal.id(), step, stage, &identity).map_err(|error| error.detail)?;
        }
        journal.drop_optional_step(index, offset)?;
        return Ok(Err(error));
    }
    Ok(Ok(after))
}

fn finish_place(journal: &mut Journal, index: usize, content: Content<'_>) -> Result<(), String> {
    #[cfg(feature = "test-support")]
    super::crash_hook("file-write-ahead");
    act(journal, index, content)?;
    #[cfg(feature = "test-support")]
    super::crash_hook("file-act");
    journal.done(index)
}

fn act_bootstrap(
    journal: &Journal,
    index: usize,
    content: Content<'_>,
) -> Result<(), BootstrapError> {
    let step = journal.step(index);
    let file = step.action.file().expect("placement prepared a file step");
    perform(journal.id(), &step.target, file, content, digest)
}

pub(super) fn create_only(
    journal: &mut Journal,
    target: &Path,
    bytes: &[u8],
    mode: u32,
) -> Result<bool, String> {
    create_only_with(journal, target, bytes, mode, || ())
}

fn create_only_with(
    journal: &mut Journal,
    target: &Path,
    bytes: &[u8],
    mode: u32,
    before_link: impl FnOnce(),
) -> Result<bool, String> {
    if metadata(target)?.is_some() {
        return Ok(false);
    }
    let step = describe_create_only(journal, target, bytes)?;
    let index = journal.prepare(step)?;
    let parent = target.parent().expect("described a target with a parent");
    super::super::file_modes::ensure_private_parents(parent)?;
    let created = publish_create_only(journal, index, bytes, mode, false, before_link)?;
    journal.done(index)?;
    Ok(created)
}

/// A menu icon is optional and, like the menu entry, is outside upgrade undo.
/// Keep publication errors separate from journal errors: the former must not
/// prevent the app from installing, but the latter can prevent safe recovery.
#[cfg(not(target_os = "macos"))]
pub(in crate::setup) fn create_only_local(
    journal: &mut Journal,
    target: &Path,
    bytes: &[u8],
    mode: u32,
) -> Result<Result<bool, String>, String> {
    create_only_local_with_mode(journal, target, bytes, mode, false)
}

#[cfg(not(target_os = "macos"))]
fn create_only_local_with_mode(
    journal: &mut Journal,
    target: &Path,
    bytes: &[u8],
    mode: u32,
    exact_mode: bool,
) -> Result<Result<bool, String>, String> {
    match metadata(target) {
        Ok(Some(_)) => return Ok(Ok(false)),
        Ok(None) => {}
        Err(error) => return Ok(Err(error)),
    }
    let step = describe_create_only(journal, target, bytes)?;
    let parent = target.parent().expect("described a target with a parent");
    if let Err(error) = super::super::file_modes::ensure_private_parents(parent) {
        return Ok(Err(error));
    }
    let index = journal.prepare_local(step)?;
    let published = publish_create_only(journal, index, bytes, mode, exact_mode, || ());
    // Recovery can keep going even if nothing was written: a create-only
    // step never replays over a destination and undoes only its own link.
    journal.done(index)?;
    Ok(published)
}

fn describe_create_only(journal: &Journal, target: &Path, bytes: &[u8]) -> Result<Step, String> {
    let parent = target
        .parent()
        .ok_or_else(|| refusal(target, "file has no parent directory"))?;
    let stage = parent.join(format!(
        ".ck-install-{}-{}{}",
        journal.id(),
        journal.next_index(),
        CREATE_ONLY_SUFFIX
    ));
    Ok(Step {
        target: target.to_owned(),
        action: Action::File(FileStep {
            before: None,
            after: Some(format!("{:x}", Sha256::digest(bytes))),
            previous: None,
            staged: Some(stage.join("next")),
            staging_directory: stage,
        }),
    })
}

fn publish_create_only(
    journal: &Journal,
    index: usize,
    bytes: &[u8],
    mode: u32,
    exact_mode: bool,
    before_link: impl FnOnce(),
) -> Result<bool, String> {
    let step = journal.step(index);
    let target = &step.target;
    let file = step.action.file().expect("prepared a create-only step");
    let stage = &file.staging_directory;
    let witness = file.staged.as_ref().expect("prepared a staged witness");
    create_stage(journal.id(), stage)?;
    create_bytes(witness, bytes, mode, true, exact_mode)?;
    sync_parent(witness)?;
    before_link();
    match fs::hard_link(witness, target) {
        Ok(()) => {
            sync_parent(target)?;
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(refusal(target, error).to_string()),
    }
}

// The staging name distinguishes this create-only use of the File action.
// The staged copy (`<stage>/next`, a hard link to the published file) stays
// after publication so undo can compare file identities and tell our link
// from a file the operator created independently, even when the bytes match.
fn is_create_only(step: &Step, file: &FileStep) -> bool {
    matches!(step.action, Action::File(_))
        && file.before.is_none()
        && file
            .staging_directory
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(CREATE_ONLY_SUFFIX))
}

fn restore_create_only(id: &str, step: &Step, file: &FileStep) -> Result<(), String> {
    let target = &step.target;
    if !metadata(target)?.is_some_and(|info| info.is_file() && !is_reparse_point(&info))
        || !owned_stage(id, &file.staging_directory)?
    {
        return Ok(());
    }
    let Some(witness) = &file.staged else {
        return Ok(());
    };
    if digest(witness)? != file.after {
        return Ok(());
    }
    let identity = |path: &Path| {
        let fd = file_op(path, "open for identity", || {
            subc_os::open_regular_nofollow(path)
        })?;
        subc_os::retained_file_identity(&fd).map_err(|error| refusal(path, error))
    };
    let owns_target = || -> Result<bool, String> { Ok(identity(witness)? == identity(target)?) };
    if owns_target()? {
        guarded_file_op(
            target,
            "delete",
            || fs::remove_file(target),
            || {
                if owns_target()? {
                    Ok(())
                } else {
                    Err(refusal(target, "file identity changed before undo").to_string())
                }
            },
        )?;
        sync_parent(target)?;
    }
    Ok(())
}

pub(super) fn prepare(
    journal: &mut Journal,
    target: &Path,
    kind: Kind,
    content: &Content<'_>,
) -> Result<usize, String> {
    let file = describe(journal, target, content, remembered_digest)?;
    journal.prepare(Step {
        target: target.to_owned(),
        action: match kind {
            Kind::File => Action::File(file),
            Kind::Inventory => {
                let Content::Bytes(bytes, mode) = content else {
                    return Err(
                        refusal(target, "final inventory step requires replayable bytes")
                            .to_string(),
                    );
                };
                let contents = std::str::from_utf8(bytes)
                    .map_err(|error| refusal(target, error))?
                    .to_owned();
                Action::Inventory {
                    file,
                    contents,
                    mode: *mode,
                }
            }
        },
    })
}

fn describe(
    journal: &Journal,
    target: &Path,
    content: &Content<'_>,
    look: Look,
) -> Result<FileStep, BootstrapError> {
    let before = look(target).map_err(BootstrapError::local)?;
    let after = match content {
        Content::Bytes(bytes, _) => Some(format!("{:x}", Sha256::digest(bytes))),
        #[cfg(target_os = "linux")]
        Content::ThemeIcon(bytes) => Some(format!("{:x}", Sha256::digest(bytes))),
        Content::File(path) => Some(
            look(path)
                .map_err(BootstrapError::local)?
                .ok_or_else(|| refusal(path, "candidate is missing"))?,
        ),
        Content::Absent => None,
    };
    let parent = target
        .parent()
        .ok_or_else(|| refusal(target, "file has no parent directory"))?;
    let staging_directory = parent.join(format!(
        ".ck-install-{}-{}",
        journal.id(),
        journal.next_index()
    ));
    Ok(FileStep {
        previous: before.as_ref().map(|_| staging_directory.join("previous")),
        staged: after.as_ref().map(|_| staging_directory.join("next")),
        staging_directory,
        before,
        after,
    })
}

pub(super) fn act(journal: &Journal, index: usize, content: Content<'_>) -> Result<(), String> {
    let step = journal.step(index);
    let file = step.action.file().expect("placement prepared a file step");
    let look = remembered_digest;
    perform(journal.id(), &step.target, file, content, look).map_err(String::from)
}

pub(super) fn retain_previous(journal: &Journal, index: usize) -> Result<(), String> {
    let step = journal.step(index);
    let file = step.action.file().expect("placement prepared a file step");
    verify_with(&step.target, &file.before, remembered_digest)?;
    if !owned_stage(journal.id(), &file.staging_directory)? {
        create_stage(journal.id(), &file.staging_directory)?;
    }
    retain_previous_file(&step.target, file).map_err(String::from)
}

/// Lay the new file of a step ready beside its target, so that recovery can
/// place it without the download.
pub(super) fn stage_next(journal: &Journal, index: usize, candidate: &Path) -> Result<(), String> {
    let step = journal.step(index);
    let file = step.action.file().expect("placement prepared a file step");
    let staged = file
        .staged
        .as_ref()
        .ok_or_else(|| refusal(&step.target, "no new file to lay ready").to_string())?;
    remove_partial(staged)?;
    copy(candidate, staged)?;
    verify_digest(staged, &file.after)?;
    sync_parent(staged)
}

pub(in crate::setup) fn bootstrap(
    journal: &mut Journal,
    target: &Path,
    source: &Path,
    archive_sha256: String,
    version: String,
    first_install_sha256: Option<&str>,
) -> Result<(), BootstrapError> {
    let content = Content::File(source);
    let file = describe(journal, target, &content, digest)?;
    if let Some(expected) = first_install_sha256 {
        if file.before.is_some() {
            return Err(BootstrapError::new(
                crate::setup::BootstrapErrorClass::OtherCk,
                refusal(target, "first install cannot replace an executable").to_string(),
            ));
        }
        if file.after.as_deref() != Some(expected) {
            return Err(BootstrapError::new(
                crate::setup::BootstrapErrorClass::DownloadDamaged,
                refusal(
                    source,
                    "candidate no longer matches the verified executable",
                )
                .to_string(),
            ));
        }
    }
    let index = journal.prepare_bootstrap(Step {
        target: target.to_owned(),
        action: Action::Bootstrap {
            file,
            archive_sha256,
            version,
        },
    })?;
    #[cfg(feature = "test-support")]
    super::crash_hook("bootstrap-write-ahead");
    act_bootstrap(journal, index, content)?;
    #[cfg(feature = "test-support")]
    super::crash_hook("bootstrap-act");
    journal.done_bootstrap(index)
}

fn perform(
    id: &str,
    target: &Path,
    file: &FileStep,
    content: Content<'_>,
    look: Look,
) -> Result<(), BootstrapError> {
    let actual = look(target).map_err(BootstrapError::local)?;
    let gap = replacement_gap(id, target, file, &actual).map_err(BootstrapError::local)?;
    if actual != file.before && !gap {
        return Err(refusal(target, "file changed after write-ahead"));
    }
    super::super::file_modes::ensure_private_parents(target.parent().expect("file parent"))
        .map_err(BootstrapError::local)?;
    if !owned_stage(id, &file.staging_directory).map_err(BootstrapError::local)? {
        create_stage(id, &file.staging_directory).map_err(BootstrapError::local)?;
    }
    retain_previous_file(target, file)?;
    if let Some(staged) = &file.staged {
        if digest(staged).map_err(BootstrapError::local)? != file.after {
            remove_partial(staged)?;
            match content {
                Content::Bytes(bytes, mode) => create_bytes(staged, bytes, mode, true, false)?,
                #[cfg(target_os = "linux")]
                Content::ThemeIcon(bytes) => create_bytes(staged, bytes, 0o644, true, true)?,
                Content::File(source) => copy(source, staged)?,
                Content::Absent => return Err(refusal(target, "missing journal candidate")),
            }
        }
        verify_digest(staged, &file.after)?;
        #[cfg(test)]
        remembered_tests::before_replacing(target);
        if moves_mapped_image(target) && file.before.is_some() {
            let previous = file
                .previous
                .as_deref()
                .ok_or_else(|| refusal(target, "missing previous image location"))?;
            if !gap {
                verify_with(target, &file.before, look)?;
                move_out(target, previous, Some(&file.before))?;
            }
            #[cfg(feature = "test-support")]
            super::crash_hook("windows-replacement-gap");
            if let Err(error) = move_out(staged, target, None) {
                if digest(target).map_err(BootstrapError::local)?.is_none() {
                    move_out(previous, target, None).map_err(|restore| {
                        BootstrapError::local(format!(
                            "{error}; could not restore the previous image: {restore}"
                        ))
                    })?;
                }
                return Err(error);
            }
            return Ok(());
        }
        verify_with(target, &file.before, look)?;
        #[cfg(test)]
        super::bootstrap::desktop::tests::fail_publication(target)?;
        replace(staged, target, Some(&file.before))?;
    } else if let Some(previous) = &file.previous {
        verify_with(target, &file.before, look)?;
        move_out(target, previous, Some(&file.before))?;
    }
    Ok(())
}

fn retain_previous_file(target: &Path, file: &FileStep) -> Result<(), BootstrapError> {
    if let Some(previous) = &file.previous {
        if file.after.is_some() && !moves_mapped_image(target) {
            // A hard link retains the exact previous inode and its metadata.
            if digest(previous).map_err(BootstrapError::local)? != file.before {
                remove_partial(previous)?;
                if fs::hard_link(target, previous).is_err() {
                    copy(target, previous)?;
                }
            }
            verify_digest(previous, &file.before)?;
            sync_parent(previous).map_err(BootstrapError::local)?;
        }
    }
    Ok(())
}

pub(crate) fn moves_mapped_image(target: &Path) -> bool {
    cfg!(windows)
        && target
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
}

fn replacement_gap(
    id: &str,
    target: &Path,
    file: &FileStep,
    actual: &Option<String>,
) -> Result<bool, String> {
    if !moves_mapped_image(target)
        || actual.is_some()
        || file.before.is_none()
        || file.after.is_none()
    {
        return Ok(false);
    }
    let Some(previous) = &file.previous else {
        return Ok(false);
    };
    Ok(owned_stage(id, &file.staging_directory)? && digest(previous)? == file.before)
}

pub(super) fn is_replacement_gap(id: &str, step: &Step) -> Result<bool, String> {
    let file = step.action.file().expect("checked a file step");
    replacement_gap(id, &step.target, file, &digest(&step.target)?)
}

fn move_out(
    source: &Path,
    target: &Path,
    public_source: Option<&Option<String>>,
) -> Result<(), BootstrapError> {
    #[cfg(windows)]
    return guarded_file_op(
        source,
        "MoveFileExW",
        || subc_os::durable_move_to_new_name(source, target),
        || recheck_digest(source, public_source),
    );
    #[cfg(not(windows))]
    {
        let _ = public_source;
        replace(source, target, None)
    }
}

pub(crate) fn move_install_image(
    source: &Path,
    target: &Path,
    digest: &Option<String>,
) -> Result<(), String> {
    move_out(source, target, Some(digest)).map_err(String::from)
}

fn remove_partial(path: &Path) -> Result<(), BootstrapError> {
    if metadata(path).map_err(BootstrapError::local)?.is_some() {
        file_op(path, "delete partial file", || fs::remove_file(path))?;
    }
    Ok(())
}

pub(in crate::setup) fn verify(step: &Step) -> Result<bool, String> {
    let file = step.action.file().expect("verified a file step");
    if is_create_only(step, file) {
        // A concurrent writer winning publication is successful too. Never
        // inspect or try to replay that writer's destination at commit.
        return Ok(true);
    }
    if remembered_digest(&step.target)? != file.after {
        return Ok(false);
    }
    if moves_mapped_image(&step.target) && file.after.is_some() {
        if let Some(previous) = &file.previous {
            return Ok(digest(previous)? == file.before);
        }
    }
    Ok(true)
}

pub(in crate::setup) fn can_replay(id: &str, step: &Step) -> Result<bool, String> {
    let file = step.action.file().expect("checked replay of a file step");
    let actual = digest(&step.target)?;
    if actual != file.before && !replacement_gap(id, &step.target, file, &actual)? {
        return Ok(false);
    }
    if let Action::Inventory { contents, .. } = &step.action {
        return Ok(file.after.as_deref() == Some(&format!("{:x}", Sha256::digest(contents))));
    }
    if let Some(staged) = &file.staged {
        return Ok(owned_stage(id, &file.staging_directory)? && digest(staged)? == file.after);
    }
    Ok(true)
}

pub(in crate::setup) fn replay(id: &str, step: &Step) -> Result<(), String> {
    let file = step.action.file().expect("replayed a file step");
    let content = match &step.action {
        Action::Inventory { contents, mode, .. } => Content::Bytes(contents.as_bytes(), *mode),
        _ => Content::Absent,
    };
    perform(id, &step.target, file, content, digest).map_err(String::from)
}

pub(in crate::setup) fn restore(id: &str, step: &Step) -> Result<(), String> {
    let file = step.action.file().expect("restored a file step");
    if is_create_only(step, file) {
        return restore_create_only(id, step, file);
    }
    let target = &step.target;
    let actual = digest(target)?;
    if actual == file.before {
        return Ok(());
    }
    if actual != file.after && !replacement_gap(id, target, file, &actual)? {
        let before = file.before.as_deref().unwrap_or("absent");
        let after = file.after.as_deref().unwrap_or("absent");
        let current = actual.as_deref().unwrap_or("absent");
        let backup = file.previous.as_ref().map_or_else(String::new, |path| {
            format!("; the previous bytes may be retained at {}", path.display())
        });
        return Err(refusal(
            target,
            format!("unexpected file state (SHA-256 or absent): current {current}, recorded before {before}, recorded after {after}{backup}. Save your edited file elsewhere, restore either recorded state, then rerun the installer command"),
        )
        .to_string());
    }
    if !owned_stage(id, &file.staging_directory)? {
        return Err(
            refusal(&file.staging_directory, "journal recovery data are missing").to_string(),
        );
    }
    if let Some(previous) = &file.previous {
        verify_digest(previous, &file.before)?;
        if actual.is_some() && moves_mapped_image(target) {
            let removed = file.staging_directory.join("undone");
            move_out(target, &removed, Some(&file.after))?;
            if let Err(error) = move_out(previous, target, None) {
                if digest(target)?.is_none() {
                    move_out(&removed, target, None).map_err(|restore| {
                        format!("{error}; could not restore the replacement image: {restore}")
                    })?;
                }
                return Err(error.to_string());
            }
        } else if actual.is_none() {
            move_out(previous, target, None)?;
        } else {
            replace(previous, target, Some(&file.after))?;
        }
    } else {
        // Take the published bytes off the public path with a durable rename.
        // The staging directory already proves where they may go.
        let removed = file.staging_directory.join("undone");
        if metadata(&removed)?.is_some() {
            return Err(refusal(&removed, "undo destination already exists").to_string());
        }
        move_out(target, &removed, Some(&file.after))?;
    }
    #[cfg(feature = "test-support")]
    super::crash_hook("file-undo");
    Ok(())
}

pub(in crate::setup) fn prepare_discard(id: &str, step: &Step) -> Result<Option<String>, String> {
    let Some(file) = step.action.file() else {
        return Ok(None);
    };
    let dir = &file.staging_directory;
    match owned_stage(id, dir) {
        Ok(false) => Ok(None),
        Ok(true) => directory_identity(dir).map(Some),
        Err(error) => {
            if interrupted_empty_stage(id, dir)? {
                directory_identity(dir).map(Some)
            } else {
                Err(error)
            }
        }
    }
}

pub(in crate::setup) fn discard(
    id: &str,
    step: &Step,
    dir: &Path,
    identity: &str,
) -> Result<Vec<PathBuf>, CleanupRefusal> {
    discard_with(id, step, dir, identity, || ())
}

pub(super) fn discard_with(
    id: &str,
    step: &Step,
    dir: &Path,
    identity: &str,
    after_marker: impl FnOnce(),
) -> Result<Vec<PathBuf>, CleanupRefusal> {
    if metadata(dir)
        .map_err(|error| CleanupRefusal::at(dir, error))?
        .is_none()
    {
        return Ok(Vec::new());
    }
    if directory_identity(dir).map_err(|error| CleanupRefusal::at(dir, error))? != identity {
        return Err(CleanupRefusal::at(
            dir,
            "staging directory changed identity after cleanup was authorized",
        ));
    }
    let marker = dir.join(MARKER);
    if metadata(&marker)
        .map_err(|error| CleanupRefusal::at(&marker, error))?
        .is_some()
    {
        if let Err(error) = owned_stage(id, dir) {
            if !interrupted_empty_stage(id, dir).map_err(|error| CleanupRefusal::at(dir, error))? {
                return Err(CleanupRefusal::at(&marker, error));
            }
        }
        let mut busy = Vec::new();
        for entry in fs::read_dir(dir).map_err(|error| CleanupRefusal::at(dir, error))? {
            let entry = entry.map_err(|error| CleanupRefusal::at(dir, error))?;
            if entry.file_name() == MARKER {
                continue;
            }
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|error| CleanupRefusal::at(&path, error))?;
            match entry.file_name().to_str() {
                Some("previous" | "next" | "undone")
                    if matches!(step.action, Action::Symlink(_) | Action::Program(_))
                        && kind.is_symlink() =>
                {
                    fs::remove_file(&path).map_err(|error| CleanupRefusal::at(&path, error))?;
                }
                Some("previous" | "next" | "undone")
                    if kind.is_file()
                        && metadata(&path)
                            .map_err(|error| CleanupRefusal::at(&path, error))?
                            .is_some_and(|info| !is_reparse_point(&info)) =>
                {
                    if let Err(error) = fs::remove_file(&path) {
                        if cleanup_is_busy(&path, &error) {
                            busy.push(path);
                        } else {
                            return Err(CleanupRefusal::at(&path, error));
                        }
                    }
                }
                Some("previous" | "next" | "undone")
                    if matches!(step.action, Action::Bundle(_) | Action::Directory(_))
                        && kind.is_dir()
                        && metadata(&path)
                            .map_err(|error| CleanupRefusal::at(&path, error))?
                            .is_some_and(|info| !is_reparse_point(&info)) =>
                {
                    fs::remove_dir_all(&path).map_err(|error| CleanupRefusal::at(&path, error))?;
                }
                _ => return Err(CleanupRefusal::at(&path, "unknown staged file")),
            }
        }
        if !busy.is_empty() {
            return Ok(busy);
        }
        fs::remove_file(&marker).map_err(|error| CleanupRefusal::at(&marker, error))?;
        sync_parent(&marker).map_err(|error| CleanupRefusal::at(&marker, error))?;
        after_marker();
    }
    // rmdir never deletes contents, even if an unrelated file appears after
    // the checks or the marker was deleted by an interrupted cleanup.
    fs::remove_dir(dir).map_err(|error| CleanupRefusal::at(dir, error))?;
    sync_parent(dir).map_err(|error| CleanupRefusal::at(dir, error))?;
    Ok(Vec::new())
}

#[cfg(windows)]
fn cleanup_is_busy(path: &Path, error: &io::Error) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    let in_use = |error: &io::Error| matches!(error.raw_os_error(), Some(32 | 33 | 1224));
    if in_use(error) {
        return true;
    }
    // Deleting a mapped image may report Access Denied rather than a sharing
    // violation. Probe the already checked regular file without writing it.
    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    error.raw_os_error() == Some(5)
        && OpenOptions::new()
            .write(true)
            .custom_flags(OPEN_REPARSE_POINT)
            .open(path)
            .is_err_and(|error| in_use(&error))
}

#[cfg(not(windows))]
fn cleanup_is_busy(_path: &Path, _error: &io::Error) -> bool {
    false
}

fn directory_identity(dir: &Path) -> Result<String, String> {
    let descriptor = open_staging_directory(dir).map_err(|error| refusal(dir, error))?;
    let info = descriptor.metadata().map_err(|error| refusal(dir, error))?;
    if !info.is_dir() || is_reparse_point(&info) {
        return Err(refusal(dir, "staging path is not a plain directory").to_string());
    }
    let identity =
        subc_os::retained_file_identity(&descriptor).map_err(|error| refusal(dir, error))?;
    #[cfg(unix)]
    return Ok(format!("unix:{}:{}", identity.device, identity.inode));
    #[cfg(windows)]
    return Ok(format!(
        "windows:{}:{:02x?}",
        identity.volume_serial_number, identity.file_id
    ));
}

#[cfg(unix)]
fn open_staging_directory(path: &Path) -> io::Result<fs::File> {
    use rustix::fs::{open, Mode, OFlags};
    Ok(fs::File::from(open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?))
}

#[cfg(windows)]
fn open_staging_directory(path: &Path) -> io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const READ_ATTRIBUTES: u32 = 0x80;
    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    OpenOptions::new()
        .access_mode(READ_ATTRIBUTES)
        .custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS)
        .open(path)
}

pub(super) fn create_stage(id: &str, dir: &Path) -> Result<(), String> {
    subc_os::create_private_directory_exclusive(dir).map_err(|error| refusal(dir, error))?;
    let marker = dir.join(MARKER);
    create_bytes(&marker, id.as_bytes(), 0o600, false, false)?;
    sync_parent(&marker)?;
    sync_parent(dir)
}

pub(super) fn owned_stage(id: &str, dir: &Path) -> Result<bool, String> {
    let Some(info) = metadata(dir)? else {
        return Ok(false);
    };
    let marker = dir.join(MARKER);
    if !info.is_dir()
        || is_reparse_point(&info)
        || !metadata(&marker)?.is_some_and(|marker| marker.is_file() && !is_reparse_point(&marker))
    {
        return Err(refusal(dir, "staging directory has no valid transaction marker").to_string());
    }
    let mut recorded = Vec::new();
    subc_os::open_regular_nofollow(&marker)
        .map_err(|error| refusal(&marker, error))?
        .take(id.len() as u64 + 1)
        .read_to_end(&mut recorded)
        .map_err(|error| refusal(&marker, error))?;
    if recorded != id.as_bytes() {
        return Err(
            refusal(&marker, "staging directory belongs to another transaction").to_string(),
        );
    }
    Ok(true)
}

/// A first install must rule out unrelated stage contents before recovery can
/// append undo records or remove anything. Ordinary recovery may encounter
/// more kinds of artifacts, such as a retained previous executable.
pub(super) fn inspect_first_install_stage(
    id: &str,
    step: &Step,
    cleanup_identity: Option<&str>,
    target_present: bool,
    restoring: bool,
) -> Result<(), String> {
    let file = step.action.file().expect("bootstrap file step");
    let dir = &file.staging_directory;
    if metadata(dir)?.is_none() {
        return if target_present {
            Err(refusal(dir, "missing stage for the published executable").to_string())
        } else {
            Ok(())
        };
    }
    super::super::install_lock::check_existing_root(dir)?;
    if let Some(identity) = cleanup_identity {
        if directory_identity(dir)? != identity {
            return Err(
                refusal(dir, "staging identity differs from the cleanup record").to_string(),
            );
        }
        // Cleanup removes the marker last. With no marker, only an empty
        // directory can be left by interrupted cleanup.
        if metadata(&dir.join(MARKER))?.is_none() {
            return if fs::read_dir(dir)
                .map_err(|error| refusal(dir, error))?
                .next()
                .is_none()
            {
                Ok(())
            } else {
                Err(refusal(dir, "unmarked staging directory is not empty").to_string())
            };
        }
    }
    if let Err(error) = owned_stage(id, dir) {
        return if !target_present && interrupted_empty_stage(id, dir)? {
            Ok(())
        } else {
            Err(error)
        };
    }
    let mut has_next = false;
    let mut has_undone = false;
    for entry in fs::read_dir(dir).map_err(|error| refusal(dir, error))? {
        let entry = entry.map_err(|error| refusal(dir, error))?;
        let path = entry.path();
        if entry.file_name() == MARKER {
            continue;
        }
        if target_present
            || !metadata(&path)?.is_some_and(|info| info.is_file() && !is_reparse_point(&info))
        {
            return Err(refusal(&path, "unexpected bootstrap staging entry").to_string());
        }
        match entry.file_name().to_str() {
            // Staging may have been interrupted while copying the candidate.
            Some("next") => has_next = true,
            Some("undone") if restoring && digest(&path)? == file.after => has_undone = true,
            _ => return Err(refusal(&path, "unexpected bootstrap staging entry").to_string()),
        }
    }
    if has_next && has_undone {
        return Err(refusal(dir, "candidate and undone images cannot both be staged").to_string());
    }
    Ok(())
}

/// An interrupted mkdir/marker write cannot have made any backups. Only
/// authorize cleanup when there is nothing except the partial marker.
fn interrupted_empty_stage(id: &str, dir: &Path) -> Result<bool, String> {
    if !metadata(dir)?.is_some_and(|info| info.is_dir() && !is_reparse_point(&info)) {
        return Ok(false);
    }
    let mut entries = fs::read_dir(dir).map_err(|error| refusal(dir, error))?;
    let Some(first) = entries
        .next()
        .transpose()
        .map_err(|error| refusal(dir, error))?
    else {
        return Ok(true);
    };
    if first.file_name() != MARKER || entries.next().is_some() {
        return Ok(false);
    }
    let marker = first.path();
    let mut bytes = Vec::new();
    subc_os::open_regular_nofollow(&marker)
        .map_err(|error| refusal(&marker, error))?
        .take(id.len() as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| refusal(&marker, error))?;
    Ok(bytes.len() < id.len() && id.as_bytes().starts_with(&bytes))
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(refusal(path, error).to_string()),
    }
}

/// The digest of the program at `path`, also if it lies in a module's app.
pub(in crate::setup) fn program_digest(path: &Path) -> Result<Option<String>, String> {
    digest(&crate::setup::app_bundle::program_file(path))
}

/// [`program_digest`], but of an unchanged file that was read before.
pub(in crate::setup) fn remembered_program_digest(path: &Path) -> Result<Option<String>, String> {
    remembered_digest(&crate::setup::app_bundle::program_file(path))
}

/// The digest of the bytes in the file now.
pub(in crate::setup) fn digest(path: &Path) -> Result<Option<String>, String> {
    digest_by(path, known_digests::read)
}

/// The digest of the file, without reading it if this process has read it
/// before and nobody has changed it since. This is for a look whether a file
/// changed between two steps. What was just copied or published, and what an
/// undo brings back, needs [`digest`].
pub(in crate::setup) fn remembered_digest(path: &Path) -> Result<Option<String>, String> {
    digest_by(path, known_digests::recall)
}

fn digest_by(
    path: &Path,
    hash: fn(&Path, &mut fs::File) -> io::Result<String>,
) -> Result<Option<String>, String> {
    let Some(mut fd) = file_op(
        path,
        "open for digest",
        || match subc_os::open_regular_nofollow(path) {
            Ok(fd) => Ok(Some(fd)),
            Err(subc_os::OpenRegularError::Io(error))
                if error.kind() == io::ErrorKind::NotFound =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        },
    )?
    else {
        return Ok(None);
    };
    hash(path, &mut fd)
        .map(Some)
        .map_err(|error| refusal(path, error).to_string())
}

fn verify_digest(path: &Path, expected: &Option<String>) -> Result<(), BootstrapError> {
    verify_with(path, expected, digest)
}

fn verify_with(path: &Path, expected: &Option<String>, look: Look) -> Result<(), BootstrapError> {
    if look(path).map_err(BootstrapError::local)? != *expected {
        return Err(refusal(
            path,
            "file does not have the digest recorded in the journal",
        ));
    }
    Ok(())
}

fn recheck_digest(path: &Path, expected: Option<&Option<String>>) -> Result<(), String> {
    if let Some(expected) = expected {
        verify_digest(path, expected)?;
    }
    Ok(())
}

fn create_bytes(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    retry_open: bool,
    exact_mode: bool,
) -> Result<(), BootstrapError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    let mut file = if retry_open {
        file_op(path, "open new file", || options.open(path))?
    } else {
        options
            .open(path)
            .map_err(|error| refusal_error(path, error))?
    };
    #[cfg(unix)]
    if exact_mode {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(mode))
            .map_err(|error| refusal_error(path, error))?;
    }
    #[cfg(not(unix))]
    let _ = exact_mode;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| refusal_error(path, error))
}

pub(super) fn copy(source: &Path, target: &Path) -> Result<(), BootstrapError> {
    let mut input = file_op(target, "open copy source", || {
        subc_os::open_regular_nofollow(source)
    })?;
    let mut output = file_op(target, "open copy destination", || {
        OpenOptions::new().write(true).create_new(true).open(target)
    })?;
    let refuse = |error| refusal_error(target, error);
    io::copy(&mut input, &mut output).map_err(refuse)?;
    // Preserve Unix execute bits. On Windows the staged file must remain
    // writable so the rename can open it and flush the publication to disk.
    #[cfg(unix)]
    output
        .set_permissions(input.metadata().map_err(refuse)?.permissions())
        .map_err(refuse)?;
    output.sync_all().map_err(refuse)
}

fn replace(
    source: &Path,
    target: &Path,
    public_target: Option<&Option<String>>,
) -> Result<(), BootstrapError> {
    guarded_file_op(
        target,
        "durable replace",
        || subc_os::durable_replace(source, target),
        || recheck_digest(target, public_target),
    )?;
    sync_parent(source).map_err(BootstrapError::local)?;
    #[cfg(test)]
    super::may_be_cut_off();
    Ok(())
}

pub(super) fn file_op<T, E: std::error::Error + 'static>(
    path: &Path,
    operation: &str,
    run: impl FnMut() -> Result<T, E>,
) -> Result<T, BootstrapError> {
    guarded_file_op(path, operation, run, || Ok(()))
}

fn guarded_file_op<T, E: std::error::Error + 'static>(
    path: &Path,
    operation: &str,
    mut run: impl FnMut() -> Result<T, E>,
    recheck: impl FnMut() -> Result<(), String>,
) -> Result<T, BootstrapError> {
    if cfg!(windows) {
        retry_file_op(path, operation, run, recheck, std::thread::sleep)
    } else {
        run().map_err(|error| refusal_error(path, error))
    }
}

fn retry_file_op<T, E: std::error::Error + 'static>(
    path: &Path,
    operation: &str,
    mut run: impl FnMut() -> Result<T, E>,
    mut recheck: impl FnMut() -> Result<(), String>,
    mut sleep: impl FnMut(Duration),
) -> Result<T, BootstrapError> {
    // A scanner or the image loader can briefly deny sharing on a new or
    // recently run executable. Leave permanent errors and other failures alone.
    let mut delays = [20, 40, 80, 160, 200, 200, 200, 200, 200, 200, 200, 200].into_iter();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut attempts = 1;
    loop {
        let error = match run() {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        if !is_retryable_file_error(&error) {
            return Err(refusal_error(path, error));
        }
        if let Some(delay) = delays.next().map(Duration::from_millis) {
            if Instant::now() + delay < deadline {
                sleep(delay);
                if Instant::now() < deadline {
                    recheck().map_err(BootstrapError::local)?;
                    if Instant::now() < deadline {
                        attempts += 1;
                        continue;
                    }
                }
            }
        }
        return Err(BootstrapError::from_cause(
            refusal(
                path,
                format!("{operation} failed after {attempts} attempt(s): {error}"),
            )
            .to_string(),
            &error,
        ));
    }
}

fn is_retryable_file_error(error: &(dyn std::error::Error + 'static)) -> bool {
    // If publication occurred or its outcome is unknown, the old pathname
    // may no longer refer to the source file. Never retry the file operation.
    if error
        .downcast_ref::<subc_os::DurableReplaceError>()
        .is_some_and(subc_os::DurableReplaceError::renamed)
    {
        return false;
    }
    let io_error = error
        .downcast_ref::<io::Error>()
        .or_else(|| error.source()?.downcast_ref());
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    matches!(
        io_error.and_then(io::Error::raw_os_error),
        Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
    )
}

fn refusal(path: &Path, detail: impl std::fmt::Display) -> BootstrapError {
    BootstrapError::local(format!(
        "refusal: install journal file {}: {detail}",
        path.display()
    ))
}

fn refusal_error<E: std::error::Error + 'static>(path: &Path, error: E) -> BootstrapError {
    BootstrapError::from_cause(
        format!("refusal: install journal file {}: {error}", path.display()),
        &error,
    )
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    #[test]
    fn windows_file_retry_succeeds_after_sharing_violations() {
        let mut attempts = 0;
        let result = retry_file_op(
            Path::new("ck.exe"),
            "MoveFileExW",
            || {
                attempts += 1;
                if attempts <= 3 {
                    Err(io::Error::from_raw_os_error(32))
                } else {
                    Ok("moved")
                }
            },
            || Ok(()),
            |_| {},
        );
        assert_eq!(result.unwrap(), "moved");
        assert_eq!(attempts, 4);
    }

    #[test]
    fn windows_file_retry_is_bounded_and_reports_the_final_lock_violation() {
        let path = Path::new("ck.exe");
        let mut attempts = 0;
        let mut waited = Duration::ZERO;
        let result = retry_file_op(
            path,
            "open for digest",
            || {
                attempts += 1;
                Err::<(), _>(io::Error::from_raw_os_error(if attempts == 1 {
                    32
                } else {
                    33
                }))
            },
            || Ok(()),
            |delay| waited += delay,
        );
        assert_eq!(attempts, 13);
        assert_eq!(waited, Duration::from_millis(1900));
        assert_eq!(
            result.unwrap_err(),
            refusal(
                path,
                format!(
                    "open for digest failed after 13 attempt(s): {}",
                    io::Error::from_raw_os_error(33)
                )
            )
        );
    }

    #[test]
    fn windows_file_retry_returns_other_errors_without_waiting() {
        let path = Path::new("ck.exe");
        let result = retry_file_op(
            path,
            "MoveFileExW",
            || Err::<(), _>(io::Error::from_raw_os_error(5)),
            || panic!("access denied must not trigger a recheck"),
            |_| panic!("access denied must not trigger a delay"),
        );
        assert_eq!(
            result.unwrap_err(),
            refusal(path, io::Error::from_raw_os_error(5))
        );
    }

    #[test]
    fn windows_file_retry_refuses_to_move_a_changed_public_file() {
        let root = ScratchDir::new("ck-rename-retry");
        let public = root.join("ck.exe");
        let moved = root.join("previous");
        let replacement = root.join("operator.exe");
        fs::write(&public, b"recorded image").unwrap();
        fs::write(&replacement, b"user image").unwrap();
        let expected = digest(&public).unwrap();
        let mut attempts = 0;

        let result = retry_file_op(
            &public,
            "MoveFileExW",
            || {
                attempts += 1;
                if attempts == 1 {
                    Err(io::Error::from_raw_os_error(32))
                } else {
                    fs::rename(&public, &moved)
                }
            },
            || recheck_digest(&public, Some(&expected)),
            |_| {
                fs::rename(&replacement, &public).unwrap();
            },
        );

        assert_eq!(
            result.unwrap_err(),
            refusal(
                &public,
                "file does not have the digest recorded in the journal"
            )
        );
        assert_eq!(attempts, 1);
        assert_eq!(fs::read(&public).unwrap(), b"user image");
        assert!(!moved.exists());
    }
}

#[cfg(test)]
mod remembered_tests;

#[cfg(test)]
mod create_only_tests {
    use super::*;
    use crate::setup::install_journal::bootstrap::FileRecovery;
    use cortexkit_test_support::ScratchDir;

    #[test]
    fn module_settings_race_keeps_equal_bytes_and_unrelated_siblings_after_recovery() {
        let root = ScratchDir::new("ck-settings-race");
        let manifest = root.join("inventory.json");
        let file = root.join("broca.jsonc");
        let sibling = root.join("operator.tmp");
        fs::write(&sibling, "keep").unwrap();
        let mut journal = Journal::create(&manifest).unwrap();
        assert!(!create_only_with(&mut journal, &file, b"equal", 0o600, || {
            fs::write(&file, b"equal").unwrap();
        })
        .unwrap());
        drop(journal);
        assert_eq!(
            Journal::open(&manifest)
                .unwrap()
                .unwrap()
                .recover(&mut FileRecovery)
                .unwrap(),
            super::super::Outcome::Undone
        );
        assert_eq!(fs::read(&file).unwrap(), b"equal");
        assert_eq!(fs::read(&sibling).unwrap(), b"keep");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn module_settings_race_keeps_dangling_link_after_recovery() {
        let root = ScratchDir::new("ck-settings-dangling");
        let manifest = root.join("inventory.json");
        let file = root.join("fusiform.jsonc");
        let mut journal = Journal::create(&manifest).unwrap();
        assert!(
            !create_only_with(&mut journal, &file, b"settings", 0o600, || {
                std::os::unix::fs::symlink("absent", &file).unwrap();
            })
            .unwrap()
        );
        drop(journal);
        Journal::open(&manifest)
            .unwrap()
            .unwrap()
            .recover(&mut FileRecovery)
            .unwrap();
        assert_eq!(fs::read_link(&file).unwrap(), Path::new("absent"));
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }
}
