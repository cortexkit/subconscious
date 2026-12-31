use std::path::{Path, PathBuf};

use super::{
    files::{self, Kind, Reading},
    journal::{
        durable,
        paths::{self, error_at},
        Action, RestoredTarget, Snapshot, Step,
    },
};

#[derive(Clone)]
pub(super) struct Undo {
    pub index: usize,
    pub target: PathBuf,
    pub kind: Kind,
    pub prior: Reading,
    expected: Reading,
    parent: subc_os::RetainedFileIdentity,
    placed: Option<String>,
}

pub(super) fn placement(step: &Step) -> Option<(Kind, Reading, Option<&str>)> {
    let (prior, placed) = step.action.placement()?;
    let (kind, mode) = match step.action {
        Action::File { mode, .. } => (Kind::File, mode),
        Action::Bundle { .. } => (Kind::Bundle, None),
        _ => unreachable!("only file and bundle steps have placed content"),
    };
    Some((
        kind,
        Reading {
            digest: prior.map(str::to_owned),
            mode,
        },
        placed,
    ))
}

pub(super) fn saved(dir: &Path, index: usize) -> PathBuf {
    dir.join("saved").join(index.to_string())
}

pub(super) fn verify_copy(
    dir: &Path,
    index: usize,
    kind: Kind,
    prior: &Reading,
) -> Result<(), String> {
    if let Some(sha) = &prior.digest {
        let source = saved(dir, index);
        files::check_parent(&source)?;
        kind.verify(&source, sha)?;
    }
    Ok(())
}

fn aside(dir: &Path, index: usize) -> PathBuf {
    dir.join("aside").join(index.to_string())
}

pub(super) fn plan(dir: &Path, snapshot: &Snapshot) -> Result<Vec<Undo>, String> {
    let mut plan = Vec::<Undo>::new();
    for (i, entry) in snapshot
        .steps
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, entry)| !entry.undone)
    {
        let Some((kind, _, _)) = placement(&entry.step) else {
            continue;
        };
        let target = &entry.step.target;
        let newer = plan
            .iter()
            .rev()
            .find(|undo| paths::same_path(&undo.target, target));
        plan.push(Undo::prepare(
            dir,
            i + 1,
            &entry.step,
            newer.map_or_else(|| kind.snapshot(target), |newer| Ok(newer.prior.clone()))?,
            newer.is_none() && (!entry.done || snapshot.revert_owner.is_some()),
            snapshot.revert_owner.is_some(),
        )?);
    }
    Ok(plan)
}

impl Undo {
    pub(super) fn prepare(
        dir: &Path,
        index: usize,
        step: &Step,
        expected: Reading,
        allow_prior: bool,
        resume: bool,
    ) -> Result<Self, String> {
        let (kind, prior, placed) = placement(step).expect("placement step");
        let target = &step.target;
        verify_copy(dir, index, kind, &prior)?;
        let live = expected.digest.as_deref();
        let previous = prior.digest.as_deref();
        if previous.is_none() || kind == Kind::Bundle && live != previous {
            files::check_absent_parent(target)?;
        }
        let placed_or_prior = live == placed || (allow_prior && live == previous);
        if !placed_or_prior {
            let aside = aside(dir, index);
            let was_moved = allow_prior
                && resume
                && (kind == Kind::Bundle || crate::setup::moves_mapped_image(target))
                && live.is_none()
                && placed.is_some()
                && paths::info(&aside)?.is_some();
            if !was_moved {
                return Err(error_at(
                    target,
                    format!(
                        "step {index}: expected placed sha256 {}, found {}",
                        placed.unwrap_or("absent"),
                        live.unwrap_or("absent")
                    ),
                ));
            }
            files::check_parent(&aside)?;
            kind.verify(&aside, placed.expect("checked placed digest"))?;
        }
        Ok(Self {
            index,
            target: target.clone(),
            kind,
            prior,
            expected,
            parent: files::parent_identity(target)?,
            placed: placed.map(str::to_owned),
        })
    }

    pub(super) fn check_current(&self) -> Result<(), String> {
        files::require_parent(&self.target, &self.parent)?;
        files::require_reading(self.kind, &self.target, &self.expected)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn replaces_menu(&self) -> bool {
        self.kind == Kind::File
            && self.prior.digest.is_some()
            && self.expected.digest.is_some()
            && self.prior.digest != self.expected.digest
            && crate::setup::menu_lifecycle::is_menu_program(&self.target)
    }

    pub(super) fn apply(&self, dir: &Path) -> Result<(), String> {
        let Self {
            index,
            target,
            kind,
            prior,
            expected,
            parent,
            placed,
        } = self;
        self.check_current()?;
        let mapped = *kind == Kind::File && crate::setup::moves_mapped_image(target);
        if *kind == Kind::Bundle || mapped {
            let aside = aside(dir, *index);
            if paths::info(&aside)?.is_some() {
                files::check_parent(&aside)?;
                kind.verify(
                    &aside,
                    placed.as_deref().ok_or("unexpected set-aside copy")?,
                )?;
                durable::parent(&aside)?;
            }
        }
        #[cfg(unix)]
        if let (Kind::Bundle, Some(sha), true) = (
            *kind,
            &prior.digest,
            expected != prior
                && expected.digest.is_some()
                && (crate::setup::is_module_app(target) || desktop_contents(target))
                && paths::info(&aside(dir, *index))?.is_none(),
        ) {
            // The program at `bin/` is a link into this app.
            let source = saved(dir, *index);
            files::check_parent(&source)?;
            let dest = aside(dir, *index);
            durable::ensure_dir(dir, dest.parent().expect("aside parent"))?;
            files::exchange_bundle(&source, target, sha, expected, &dest)?;
            files::require_parent(target, parent)?;
            touch_desktop(target)?;
            return files::require_reading(*kind, target, prior);
        }
        if expected != prior {
            let mut current = expected.clone();
            if let Some(sha) = &current.digest {
                if *kind == Kind::Bundle || mapped {
                    let dest = aside(dir, *index);
                    durable::ensure_dir(dir, dest.parent().expect("aside parent"))?;
                    files::require_reading(*kind, target, expected)?;
                    if mapped {
                        crate::setup::move_install_image(target, &dest, &expected.digest)?;
                        durable::parent(target)?;
                        durable::parent(&dest)?;
                    } else {
                        files::set_aside(*kind, target, &dest, sha)?;
                    }
                    current = Reading::default();
                }
            }
            if let Some(sha) = &prior.digest {
                let source = saved(dir, *index);
                files::check_parent(&source)?;
                files::restore_copy(*kind, &source, target, sha, prior.mode, &current)?;
            } else if current.digest.is_some() {
                files::remove_checked(*kind, target, &current)?;
            }
        }
        // A previous process may have published the prior bytes and failed its
        // directory sync. Establish durability here even when no write is needed.
        durable::parent(target)?;
        files::require_parent(target, parent)?;
        if prior.digest.is_some() {
            touch_desktop(target)?;
        }
        files::require_reading(*kind, target, prior)
    }
}

#[cfg(unix)]
fn desktop_contents(path: &Path) -> bool {
    cfg!(target_os = "macos") && path.ends_with("Alfonso.app/Contents")
}

fn touch_desktop(_path: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    if desktop_contents(_path) {
        crate::setup::touch_desktop_folder(_path.parent().expect("Contents has a bundle"))?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) fn remove_empty_desktop_folders(
    snapshot: &Snapshot,
) -> impl Iterator<Item = String> + '_ {
    snapshot.steps.iter().filter_map(|entry| {
        let target = &entry.step.target;
        if desktop_contents(target)
            && matches!(entry.step.action, Action::Bundle { before: None, .. })
        {
            crate::setup::remove_empty_desktop_folder(
                target.parent().expect("Contents has a bundle"),
            )
        } else {
            None
        }
    })
}

/// The folder of a module's app goes with the last app in it. Before the undo of
/// an update that took an app away, make it again.
pub(super) fn prepare_module_homes(snapshot: &Snapshot) -> Result<(), String> {
    for entry in snapshot.steps.iter().filter(|entry| !entry.undone) {
        let target = &entry.step.target;
        let returns = matches!(
            entry.step.action,
            Action::Bundle {
                before: Some(_),
                ..
            }
        );
        if returns && crate::setup::is_module_app(target) {
            let home = target.parent().expect("a module's app has a folder");
            crate::setup::file_modes::ensure_private_parents(home)?;
        }
    }
    Ok(())
}

/// Take away folders that hold no app.
pub(super) fn remove_empty_homes(snapshot: &Snapshot) {
    for entry in &snapshot.steps {
        crate::setup::remove_empty_home(&entry.step.target);
    }
}

/// After a complete undo: take away what it kept of a module's app only for
/// itself, and the app's folder if no app is left in it.
pub(super) fn forget_module_apps(dir: &Path, snapshot: &Snapshot) {
    for (i, entry) in snapshot.steps.iter().enumerate() {
        let target = &entry.step.target;
        if matches!(entry.step.action, Action::Bundle { .. }) && crate::setup::is_module_app(target)
        {
            let _ = durable::remove_artifact(&aside(dir, i + 1));
        }
    }
    remove_empty_homes(snapshot);
}

pub(super) fn final_targets(snapshot: &Snapshot) -> Vec<RestoredTarget> {
    let mut targets = Vec::<RestoredTarget>::new();
    for entry in &snapshot.steps {
        let Some((_, prior, _)) = placement(&entry.step) else {
            continue;
        };
        let target = &entry.step.target;
        if !targets
            .iter()
            .any(|row| paths::same_path(&row.target, target))
        {
            targets.push(RestoredTarget {
                target: target.clone(),
                sha256: prior.digest,
                mode: prior.mode,
            });
        }
    }
    targets
}

pub(super) fn check_restored(
    snapshot: &Snapshot,
    targets: &[RestoredTarget],
) -> Result<(), String> {
    for row in targets {
        let kind = snapshot
            .steps
            .iter()
            .find_map(|entry| {
                paths::same_path(&entry.step.target, &row.target)
                    .then(|| placement(&entry.step))
                    .flatten()
                    .map(|(kind, _, _)| kind)
            })
            .expect("restored target has a file or bundle step");
        files::require_reading(
            kind,
            &row.target,
            &Reading {
                digest: row.sha256.clone(),
                mode: row.mode,
            },
        )?;
    }
    Ok(())
}
