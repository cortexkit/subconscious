//! Undo an update that brought nothing but a new version of the app. Such an
//! update has no record, because the installed files didn't change.

use std::{path::Path, time::Duration};

use crate::window::update::KeptApp;

use super::{
    super::{
        desktop::Place,
        install_journal::Journal,
        install_lock::InstallHold,
        inventory::Inventory,
        model::{Component, PlatformObservation},
        unfinished_install, upgrade,
    },
    discard, find, forget_result,
};

/// What became of the version that should not be installed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Removal {
    Removed,
    /// It was put in place before the lock was free.
    AlreadyInstalled,
    /// Another command removed or replaced it.
    Changed,
}

/// The version that waits, whatever update brought it.
pub(crate) fn waiting_version(root: &Path) -> Option<String> {
    find(root).map(|waiting| waiting.record.version)
}

/// The version that waits, if it was kept after `finished_ms`, when the newest
/// recorded update ended. Without such an update any waiting version counts.
pub(crate) fn kept_after(root: &Path, finished_ms: Option<u64>) -> Option<String> {
    find(root)
        .filter(|waiting| {
            finished_ms.is_none_or(|finished| waiting.record.verified_at_ms > Some(finished))
        })
        .map(|waiting| waiting.record.version)
}

/// Delete the waiting `version` and nothing else, once no other command works on
/// the installation.
pub(crate) fn remove_alone(root: &Path, version: &str, wait: Duration) -> Result<Removal, String> {
    let manifest = root.join("installer-manifest.json");
    let _hold = InstallHold::take(&manifest, "ck upgrade --undo", wait)?;
    if Journal::exists(&manifest)? {
        return Err(unfinished_install(&manifest));
    }
    let inventory =
        Inventory::load_snapshot(&manifest, &PlatformObservation::current().to_string())?;
    let app = Place::installed(&inventory)?.app;
    let installed = |key: &str| upgrade::inventory_string(&inventory, &app, key);
    let Some(waiting) = find(root) else {
        return Ok(if installed("version").as_deref() == Some(version) {
            Removal::AlreadyInstalled
        } else {
            Removal::Changed
        });
    };
    if installed("archive_sha256").as_ref() == Some(&waiting.record.archive_sha256) {
        return Ok(Removal::AlreadyInstalled);
    }
    if waiting.record.version != version {
        return Ok(Removal::Changed);
    }
    discard(root);
    forget_result(root);
    if find(root).is_some() {
        return Err(format!(
            "The download of {} {version} could not be deleted.",
            Component::AlfonsoDesktop
                .display_name()
                .unwrap_or("the app")
        ));
    }
    Ok(Removal::Removed)
}

#[derive(Debug)]
pub(crate) enum UndoApp {
    Removed(String),
    Unchanged(String),
}

/// Undo already holds the install lock. Leave a download from another update alone.
pub(crate) fn undo_update(root: &Path, began_ms: u64, kept: Option<&KeptApp>) -> Option<UndoApp> {
    let waiting = find(root).filter(|waiting| {
        waiting.record.verified_at_ms >= Some(began_ms)
            && kept.is_none_or(|app| {
                app.version == waiting.record.version
                    && app.archive_sha256 == waiting.record.archive_sha256
            })
    });
    if waiting.is_some() {
        discard(root);
        forget_result(root);
    }
    // Older records don't say which version they brought. Preserve their removal
    // behavior, but don't infer what happened to the app from a timestamp alone.
    let kept = kept?;
    let installed = (|| {
        let inventory = Inventory::load_snapshot(
            root.join("installer-manifest.json"),
            &PlatformObservation::current().to_string(),
        )
        .ok()?;
        let app = Place::installed(&inventory).ok()?.app;
        let archive = upgrade::inventory_string(&inventory, &app, "archive_sha256")?;
        (archive == kept.archive_sha256)
            .then(|| upgrade::inventory_string(&inventory, &app, "version"))
            .flatten()
    })();
    if let Some(version) = installed {
        Some(UndoApp::Unchanged(version))
    } else if waiting.is_some() && find(root).is_none() {
        Some(UndoApp::Removed(kept.version.clone()))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{super::records, *};
    use serde_json::json;
    use std::fs;

    fn keep(root: &Path, at_ms: u64) {
        let folder = records::folder(root).join("ab");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(records::ARCHIVE), b"archive").unwrap();
        let record = json!({"version": "1.3.0", "target": "any", "archive_sha256": "ab",
            "index_pair_sha256": "cd", "verified_at_ms": at_ms});
        fs::write(folder.join(records::RECORD), record.to_string()).unwrap();
    }

    fn installed(root: &Path, version: &str, archive: &str) {
        let app = Place::placement_default().unwrap().app;
        let manifest = json!({"schema_version": 1,
            "platform": PlatformObservation::current().to_string(),
            "mutations": [{"kind": "managed-binary", "path": app, "version": version,
                "archive_sha256": archive}]});
        fs::write(root.join("installer-manifest.json"), manifest.to_string()).unwrap();
    }

    #[test]
    fn waiting_app_is_removed_only_under_the_lock_and_after_another_look() {
        let root = cortexkit_test_support::ScratchDir::new("waiting-app-remove");
        let remove = || remove_alone(&root, "1.3.0", Duration::ZERO);
        installed(&root, "1.2.0", "00");
        keep(&root, 5);

        // Another command, for example a placement, has the lock.
        let lock = fs::File::create(root.join("installer.lock")).unwrap();
        lock.lock().unwrap();
        fs::write(root.join("installer.lock.holder"), "pid 1, another\n").unwrap();
        assert!(remove().is_err());
        assert!(find(&root).is_some());

        // It has placed the version, before or after it cleaned up.
        installed(&root, "1.3.0", "ab");
        // Dropping the file isn't enough to free the lock: a child process that another
        // test is just starting has a copy of the open file until it runs its own program.
        lock.unlock().unwrap();
        drop(lock);
        assert_eq!(remove(), Ok(Removal::AlreadyInstalled));
        assert!(find(&root).is_some());
        discard(&root);
        assert_eq!(remove(), Ok(Removal::AlreadyInstalled));

        // It has removed the version, or a newer one waits.
        installed(&root, "1.2.0", "00");
        assert_eq!(remove(), Ok(Removal::Changed));
        keep(&root, 5);
        assert_eq!(
            remove_alone(&root, "1.2.9", Duration::ZERO),
            Ok(Removal::Changed)
        );
        assert_eq!(remove(), Ok(Removal::Removed));
        assert!(find(&root).is_none());
    }

    #[test]
    fn waiting_app_belongs_to_the_newest_update_until_that_has_ended() {
        let root = cortexkit_test_support::ScratchDir::new("waiting-app-after");
        assert_eq!(kept_after(&root, None), None);
        keep(&root, 5);
        assert!(kept_after(&root, None).is_some());
        assert!(kept_after(&root, Some(4)).is_some());
        assert_eq!(kept_after(&root, Some(5)), None);
    }
}
