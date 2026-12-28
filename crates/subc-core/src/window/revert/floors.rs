use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use serde_json::Value;

use crate::setup::install_journal::is_reparse_point;
use crate::setup::{
    listed_formats::of_program,
    owner_control,
    release_stores::NamedFormats,
    runtime::{self, RuntimePlatform},
    Component,
};
use crate::window::update::{ChangeAction, ChangeState, UpdateMetadata};

use super::{
    files,
    journal::{
        self,
        paths::{self, error_at},
        Action, Role, Snapshot,
    },
    placement,
};

const FLOOR_NAME: &str = "format-floor.json";
const MAX_DEPTH: usize = 4;

pub(super) fn check_daemon_version(
    root: &Path,
    dir: &Path,
    snapshot: &Snapshot,
    metadata: Option<&UpdateMetadata>,
    platform: RuntimePlatform,
) -> Result<(), String> {
    const UNREADABLE: &str =
        "Can't read the settings store to check which versions of the service can read it";
    let home = root.join("bin");
    let paths = runtime::runtime_paths(platform, &home, root);
    let body = owner_control::read_store_body(&paths.config_store_root).map_err(|_| UNREADABLE)?;
    let Some(floor) = body
        .as_ref()
        .and_then(|body| body.get("min_daemon_version"))
    else {
        return Ok(());
    };
    let floor = floor.as_str().ok_or(UNREADABLE)?;
    let minimum = semver::Version::parse(floor).map_err(|_| UNREADABLE)?;
    let target = restored_daemon_version(dir, snapshot, metadata, platform, &home, &paths.daemon);
    if target.is_none_or(|target| target.cmp_precedence(&minimum).is_lt()) {
        return Err(format!("The settings on this computer need version {floor} of the CortexKit service or a later one, so this update can't be undone"));
    }
    Ok(())
}

fn restored_daemon_version(
    dir: &Path,
    snapshot: &Snapshot,
    metadata: Option<&UpdateMetadata>,
    platform: RuntimePlatform,
    home: &Path,
    daemon: &Path,
) -> Option<semver::Version> {
    let bundle = (platform == RuntimePlatform::Macos)
        .then(|| daemon.ancestors().nth(3))
        .flatten();
    let legacy = home.join("ck-subc");
    let mut removes_daemon = false;
    // Undo runs newest to oldest, so the first still-applicable step for the
    // installed daemon names the final prior image, not an intermediate one.
    for (i, entry) in snapshot.steps.iter().enumerate() {
        if entry.undone || !applies(metadata, i + 1) {
            continue;
        }
        let target = &entry.step.target;
        let is_bundle = bundle.is_some_and(|bundle| paths::same_path(bundle, target));
        if !is_bundle
            && !paths::same_path(daemon, target)
            && !(platform == RuntimePlatform::Macos && paths::same_path(&legacy, target))
        {
            continue;
        }
        let Some((kind, prior, _)) = placement::placement(&entry.step) else {
            continue;
        };
        if prior.digest.is_none() {
            removes_daemon = true;
            continue;
        }
        placement::verify_copy(dir, i + 1, kind, &prior).ok()?;
        let saved = placement::saved(dir, i + 1);
        return if is_bundle {
            owner_control::installed_image_daemon_version(
                &saved.join(daemon.strip_prefix(bundle?).ok()?),
            )
        } else {
            probe_saved_file(&saved, prior.digest.as_deref()?)
        };
    }
    if removes_daemon {
        return None;
    }
    owner_control::installed_image_daemon_version(daemon)
}

fn probe_saved_file(saved: &Path, digest: &str) -> Option<semver::Version> {
    use std::fs;
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    // Journal file copies are deliberately not executable and have numeric
    // names. Probe a verified, private copy without changing the saved image.
    let nonce = getrandom::u64().ok()?;
    let dir = std::env::temp_dir().join(format!("ck-undo-build-{nonce:016x}"));
    let create = fs::DirBuilder::new();
    #[cfg(unix)]
    let create = {
        let mut create = create;
        std::os::unix::fs::DirBuilderExt::mode(&mut create, 0o700);
        create
    };
    create.create(&dir).ok()?;
    let scratch = Scratch(dir);
    let image = scratch.0.join(if cfg!(windows) {
        "ck-subc.exe"
    } else {
        "ck-subc"
    });
    if journal::content::copy_checked(saved, &image).ok()? != digest {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&image, fs::Permissions::from_mode(0o500)).ok()?;
    }
    owner_control::installed_image_daemon_version(&image)
}

pub(super) fn check(
    data: &Path,
    dir: &Path,
    snapshot: &Snapshot,
    metadata: Option<&UpdateMetadata>,
) -> Result<(), String> {
    let mut checked = BTreeSet::new();
    for (i, entry) in snapshot.steps.iter().enumerate() {
        let step = &entry.step;
        let (Some(module), Some(Role::Binary)) = (&step.module, step.role) else {
            continue;
        };
        if !applies(metadata, i + 1)
            || step
                .action
                .placement()
                .is_none_or(|(before, _)| before.is_none())
        {
            continue;
        }
        if !checked.insert((module, &step.target)) {
            continue;
        }
        let native = metadata.and_then(|meta| meta.native_stores.get(module));
        let tree = native.map_or_else(|| data.join(module), |store| store.folder.clone());
        let projected = projected_floors(&tree, dir, snapshot, metadata, native.is_some())?;
        if let Some(metadata) = metadata.filter(|_| native.is_some()) {
            check_kept_data(module, &tree, snapshot, metadata, &projected)?;
        }
        if projected.is_empty() {
            continue;
        }
        let (map, json) = if let Some(native) = native {
            let listed = if native.named_formats.is_empty() {
                listed_formats(dir, i + 1, step)
            } else {
                None
            };
            let named = listed.as_ref().unwrap_or(&native.named_formats);
            let versions = native
                .formats
                .iter()
                .chain(named)
                .collect::<BTreeMap<_, _>>();
            (
                "prior inventory".to_owned(),
                serde_json::to_value(versions).map_err(|error| error.to_string())?,
            )
        } else {
            let map = map_path(dir, snapshot, module, &step.target)?.ok_or_else(|| {
                error_at(
                    &step.target,
                    format!(
                        "{module} has format floors under {} but no format-versions map",
                        tree.display()
                    ),
                )
            })?;
            (map.display().to_string(), read_json(&map)?)
        };
        let versions = json
            .as_object()
            .ok_or_else(|| format!("{map}: format-versions map is not an object"))?;
        for (display, path) in projected {
            let floor = read_json(&path)?;
            let floor = floor
                .get("floors")
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    error_at(&display, "invalid format floors: expected a floors object")
                })?;
            for (format, required) in floor {
                let required = integer(required).ok_or_else(|| {
                    error_at(&display, format!("floor for {format} is not an integer"))
                })?;
                let have = versions.get(format).and_then(integer);
                if have.is_none_or(|have| have < required) {
                    let have = have.map_or_else(|| "nothing".into(), |have| have.to_string());
                    let name = Component::module_name(None, module);
                    return Err(format!(
                        "{name} has saved data that its previous version can't read, so this update can't be undone.\n({module}: {format} floor {required}, restored image reads {have}, map {map}, {})",
                        display.display()
                    ));
                }
            }
        }
    }
    Ok(())
}

/// The formats that the saved program of a step can read, if the update didn't
/// write them down: an older `ck` made it, or had installed that program. The list
/// that the update replaced stands in the window's own folder, and the current one
/// beside the windows.
fn listed_formats(dir: &Path, index: usize, step: &journal::Step) -> Option<NamedFormats> {
    let (kind, prior, _) = placement::placement(step)?;
    placement::verify_copy(dir, index, kind, &prior).ok()?;
    let saved = placement::saved(dir, index);
    let kept = dir.join("saved").join("release-index");
    let current = dir.ancestors().nth(2)?.join("release-index");
    of_program(&current, &[&kept, &current], |name, asset| {
        let listed = asset.executable_sha256.as_deref();
        let program = match kind {
            files::Kind::File => prior.digest.clone(),
            files::Kind::Bundle => files::Kind::File
                .digest(&saved.join("Contents/MacOS").join(name))
                .ok()
                .flatten(),
        };
        listed.is_some() && program.as_deref() == listed
    })
}

/// A floor file holds the floors of everything in its folder, and it goes back as
/// a whole with a database. For data that stays as it is now, that must not lower
/// the floor: the old program would no longer be warned of it.
fn check_kept_data(
    module: &str,
    tree: &Path,
    snapshot: &Snapshot,
    metadata: &UpdateMetadata,
    projected: &BTreeMap<PathBuf, PathBuf>,
) -> Result<(), String> {
    let tree = paths::canonical(tree)?;
    // Floors name a database by its path in the module's data folder.
    let mut goes_back = BTreeSet::new();
    let mut trees = Vec::new();
    for (i, entry) in snapshot.steps.iter().enumerate() {
        if !matches!(entry.step.action, Action::Store { .. })
            || entry.undone
            || !applies(Some(metadata), i + 1)
            || !under(&entry.step.target, &tree)
        {
            continue;
        }
        let depth = depth_under(&entry.step.target, &tree).expect("store in the data folder");
        let mut parts: Vec<_> = entry.step.target.components().rev().take(depth).collect();
        parts.reverse();
        let name: PathBuf = parts.into_iter().collect();
        goes_back.insert(name.to_string_lossy().replace('\\', "/"));
        trees.push(entry.step.target.parent().expect("store directory"));
    }
    goes_back.extend(
        metadata
            .changes
            .iter()
            .filter_map(|change| match &change.action {
                ChangeAction::AbsentStore {
                    module: id,
                    relative,
                    ..
                } if id == module && change.state == ChangeState::Done => Some(relative.clone()),
                _ => None,
            }),
    );
    let floors = |path: &Path| -> Result<serde_json::Map<String, Value>, String> {
        read_json(path)?
            .get("floors")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| error_at(path, "invalid format floors: expected a floors object"))
    };
    for path in live_floors(&tree, true)? {
        if !trees.iter().any(|tree| under(&path, tree)) {
            continue;
        }
        let now = floors(&path)?;
        let after = match projected.get(&path) {
            Some(saved) => floors(saved)?,
            None => serde_json::Map::new(),
        };
        for (format, required) in now {
            if goes_back.contains(&format) {
                continue;
            }
            let required = integer(&required)
                .ok_or_else(|| error_at(&path, format!("floor for {format} is not an integer")))?;
            let left = after.get(&format).and_then(integer);
            if left.is_none_or(|left| left < required) {
                let left = left.map_or_else(|| "none".into(), |left| left.to_string());
                return Err(format!(
                    "{} has saved data that its previous version may not be able to read and that this undo can't put back, so this update can't be undone.\n({module}: {format} floor {required} would become {left}, {})",
                    Component::module_name(None, module),
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn applies(metadata: Option<&UpdateMetadata>, index: usize) -> bool {
    metadata.is_none_or(|meta| {
        meta.changes.iter().find(|change| {
            matches!(change.action, ChangeAction::Journal { index: n } | ChangeAction::Snapshot { index: n, .. } if n == index)
        }).is_none_or(|change| change.state == ChangeState::Done)
    })
}

fn integer(value: &Value) -> Option<i128> {
    value
        .as_i64()
        .map(i128::from)
        .or_else(|| value.as_u64().map(i128::from))
}

fn map_path(
    dir: &Path,
    snapshot: &Snapshot,
    module: &str,
    binary: &Path,
) -> Result<Option<PathBuf>, String> {
    for (index, entry) in snapshot.steps.iter().enumerate() {
        let step = &entry.step;
        if step.module.as_deref() == Some(module) && step.role == Some(Role::FormatMap) {
            if entry.undone {
                return Ok(journal::content::file_info(&step.target)?.map(|_| step.target.clone()));
            }
            let (prior, _) = step
                .action
                .placement()
                .expect("only files have a format-map role");
            return Ok(prior.map(|_| placement::saved(dir, index + 1)));
        }
    }
    let primary = files::suffix(binary, ".format-versions.json");
    if journal::content::file_info(&primary)?.is_some() {
        return Ok(Some(primary));
    }
    let fallback = binary
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("SIGNED."))
        .map(|name| binary.with_file_name(format!("{name}.format-versions.json")));
    match fallback {
        Some(path) if journal::content::file_info(&path)?.is_some() => Ok(Some(path)),
        _ => Ok(None),
    }
}

/// Every floor file that is below `tree` now.
fn live_floors(tree: &Path, native: bool) -> Result<Vec<PathBuf>, String> {
    let mut found = Vec::new();
    let live = paths::info(tree)?;
    if live.as_ref().is_some_and(is_reparse_point) {
        return Err(error_at(tree, "module data tree is redirected"));
    }
    let tree = paths::canonical(tree)?;
    if live.is_some_and(|metadata| metadata.is_dir()) {
        // Do not traverse symlinks or reparse points. Every ordinary tree at
        // this depth matters, not just the directory containing a known store.
        let mut dirs = vec![(tree, 0)];
        while let Some((directory, depth)) = dirs.pop() {
            for path in journal::entries(&directory)? {
                let metadata =
                    paths::info(&path)?.ok_or_else(|| error_at(&path, "data entry disappeared"))?;
                if is_reparse_point(&metadata) {
                    continue;
                }
                if metadata.is_file() && path.file_name().is_some_and(|name| name == FLOOR_NAME) {
                    found.push(path);
                } else if metadata.is_dir() && (native || depth + 1 < MAX_DEPTH) {
                    dirs.push((path, depth + 1));
                }
            }
        }
    }
    Ok(found)
}

fn projected_floors(
    tree: &Path,
    dir: &Path,
    snapshot: &Snapshot,
    metadata: Option<&UpdateMetadata>,
    native: bool,
) -> Result<BTreeMap<PathBuf, PathBuf>, String> {
    let mut result: BTreeMap<_, _> = live_floors(tree, native)?
        .into_iter()
        .map(|path| (path.clone(), path))
        .collect();
    let tree = paths::canonical(tree)?;
    // Apply the same reverse order as undo. A store restore replaces the
    // entire floor inventory of its directory, including floors deleted since
    // it was recorded and floors whose live contents need not be readable.
    for (i, entry) in snapshot.steps.iter().enumerate().rev() {
        let Action::Store { floors, .. } = &entry.step.action else {
            continue;
        };
        if entry.undone || !applies(metadata, i + 1) {
            continue;
        }
        let store_tree = entry.step.target.parent().expect("store directory");
        result.retain(|path, _| !under(path, store_tree));
        let saved = placement::saved(dir, i + 1).join("floors");
        for floor in floors {
            let path = store_tree.join(&floor.path);
            if depth_under(&path, &tree).is_some_and(|depth| native || depth <= MAX_DEPTH) {
                result.insert(path, saved.join(&floor.path));
            }
        }
    }
    Ok(result)
}

fn under(path: &Path, top: &Path) -> bool {
    depth_under(path, top).is_some()
}

fn depth_under(path: &Path, top: &Path) -> Option<usize> {
    path.ancestors()
        .enumerate()
        .find_map(|(depth, ancestor)| paths::same_path(ancestor, top).then_some(depth))
}

fn read_json(path: &Path) -> Result<Value, String> {
    let file = subc_os::open_regular_nofollow(path).map_err(|error| error_at(path, error))?;
    serde_json::from_reader(file).map_err(|error| error_at(path, error))
}
