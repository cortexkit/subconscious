//! Download everything that an upgrade needs before it changes anything. A
//! download that fails then leaves the installation as it was, and little is
//! left to do once the service restarts.
//!
//! The steps of the upgrade keep downloading on their own. They get the file
//! from here when it has been downloaded already, and check it again.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use super::{
    file_modes,
    model::UpgradeTarget,
    release_index,
    upgrade_assets::{sha256_file, UpgradeAssetError},
    upgrade_executor::{UpgradeExecutionFailure, UpgradeExecutionReport},
    upgrade_preview::UpgradePreview,
};

/// How often the size of a growing download is looked at.
const LOOK_EVERY: Duration = Duration::from_millis(500);

/// One file of the release list.
#[derive(Clone, Debug)]
pub(super) struct Asset {
    pub(super) target: UpgradeTarget,
    /// The row of the plan that it belongs to.
    pub(super) part: usize,
    pub(super) name: String,
    pub(super) url: String,
    pub(super) sha256: String,
    pub(super) bytes: u64,
    /// Without it the upgrade can't start.
    pub(super) required: bool,
}

/// The downloaded files of this process, by their addresses.
static READY: Mutex<BTreeMap<String, PathBuf>> = Mutex::new(BTreeMap::new());

fn ready() -> std::sync::MutexGuard<'static, BTreeMap<String, PathBuf>> {
    READY.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Give a file that was downloaded before to the step that needs it now.
pub(super) fn take(url: &str, destination: &Path) -> bool {
    let Some(file) = ready().remove(url) else {
        return false;
    };
    let taken = fs::copy(&file, destination).is_ok();
    let _ = fs::remove_file(file);
    taken
}

/// Copy a file that was downloaded before, and keep it for the step that needs
/// it.
pub(super) fn copy(url: &str, destination: &Path) -> bool {
    ready()
        .get(url)
        .is_some_and(|file| fs::copy(file, destination).is_ok())
}

/// Holds the downloaded files. What no step has taken is deleted with it.
pub struct Prefetched(Option<PathBuf>);

impl Drop for Prefetched {
    fn drop(&mut self) {
        if let Some(folder) = &self.0 {
            ready().retain(|_, file| !file.starts_with(folder));
            let _ = fs::remove_dir_all(folder);
        }
    }
}

/// Download the files of `preview`. `progress` gets the row, how much of it is
/// there, and its size.
pub fn prefetch(
    preview: &UpgradePreview,
    progress: &mut dyn FnMut(usize, u64, u64),
) -> Result<Prefetched, Box<UpgradeExecutionFailure>> {
    let mut held = Prefetched(None);
    let mut done: BTreeMap<usize, u64> = BTreeMap::new();
    for (index, asset) in preview.assets.iter().enumerate() {
        if ready().contains_key(&asset.url) {
            continue;
        }
        let total = preview.parts[asset.part].download_bytes;
        let before = *done.entry(asset.part).or_insert_with(|| {
            progress(asset.part, 0, total);
            0
        });
        let fetched = folder(&mut held).and_then(|folder| {
            let file = folder.join(format!("{index}.zip"));
            fetch(asset, &file, &mut |bytes| {
                progress(asset.part, (before + bytes).min(total), total);
            })
            .map(|()| file)
        });
        match fetched {
            Ok(file) => {
                ready().insert(asset.url.clone(), file);
                done.insert(asset.part, before + asset.bytes);
                progress(asset.part, (before + asset.bytes).min(total), total);
            }
            Err(error) if asset.required => {
                return Err(Box::new(UpgradeExecutionFailure {
                    target: asset.target,
                    stage: "download-and-verify",
                    reason: error.to_string(),
                    report: UpgradeExecutionReport::default(),
                }))
            }
            // Its own step tries again and says what that means.
            Err(error) => super::presentation::log(error.to_string()),
        }
    }
    Ok(held)
}

fn folder(held: &mut Prefetched) -> Result<PathBuf, UpgradeAssetError> {
    if let Some(folder) = &held.0 {
        return Ok(folder.clone());
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_nanos());
    let folder =
        std::env::temp_dir().join(format!("ck-upgrade-files-{}-{nonce}", std::process::id()));
    file_modes::create_private_directory(&folder).map_err(|reason| UpgradeAssetError::Io {
        asset: "downloads".into(),
        reason,
    })?;
    held.0 = Some(folder.clone());
    Ok(folder)
}

fn fetch(
    asset: &Asset,
    file: &Path,
    progress: &mut dyn FnMut(u64),
) -> Result<(), UpgradeAssetError> {
    let io = |reason| UpgradeAssetError::Io {
        asset: asset.name.clone(),
        reason,
    };
    #[cfg(unix)]
    file_modes::create_new_file(file, 0o600).map_err(io)?;
    thread::scope(|scope| {
        let download = scope.spawn(|| release_index::download(&asset.url, file));
        let mut shown = 0;
        let mut wait = Duration::ZERO;
        while !download.is_finished() {
            thread::sleep(Duration::from_millis(20));
            wait += Duration::from_millis(20);
            if wait >= LOOK_EVERY {
                wait = Duration::ZERO;
                let bytes = fs::metadata(file).map_or(0, |info| info.len());
                if bytes > shown {
                    shown = bytes;
                    progress(bytes);
                }
            }
        }
        download.join().unwrap_or_else(|_| Err("it stopped".into()))
    })
    .map_err(|reason| UpgradeAssetError::Download {
        asset: asset.name.clone(),
        reason,
    })?;
    let actual = sha256_file(file).map_err(io)?;
    let expected = asset.sha256.to_ascii_lowercase();
    if actual != expected {
        let _ = fs::remove_file(file);
        return Err(UpgradeAssetError::DigestMismatch {
            asset: asset.name.clone(),
            expected,
            actual,
        });
    }
    Ok(())
}
