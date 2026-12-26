//! Download everything that an upgrade needs before it changes anything. A
//! download that fails then leaves the installation as it was, and little is
//! left to do once the service restarts.
//!
//! The steps of the upgrade keep downloading on their own. They get the file
//! from here when it has been downloaded already, and check it again. They get
//! the program where it has been unpacked already.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    thread,
};

#[cfg(unix)]
use super::file_modes;
use super::{
    components::host_alpha_target,
    download_watch::{self, Seen, STANDS_STILL},
    model::{Component, UpgradeTarget},
    owner_control,
    release_index::{self, IndexAsset, Said},
    runtime::SystemCommandRunner,
    upgrade_assets::{sha256_file, Download, PreparedUpgradeAsset, UpgradeAssetError},
    upgrade_executor::{UpgradeExecutionFailure, UpgradeExecutionReport},
    upgrade_preview::UpgradePreview,
    upgrade_workspace,
};

/// What [`prefetch`] says while it downloads.
#[derive(Clone, Copy, Debug)]
pub enum Downloading {
    /// How much of a row of the plan is there, and the size of the row.
    Part { part: usize, done: u64, total: u64 },
    /// Nothing arrives, and the download tries again, in these words.
    StandsStill(&'static str),
}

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

/// What was downloaded and no step has taken yet.
enum Ready {
    /// A verified archive.
    Archive(PathBuf),
    /// A program that was unpacked ahead, or why that failed. The step that
    /// needs the program reports the failure.
    Unpacked(Result<PreparedUpgradeAsset, UpgradeAssetError>),
}

impl Ready {
    fn delete(self) {
        match self {
            Self::Archive(file) => {
                let _ = fs::remove_file(file);
            }
            Self::Unpacked(program) => {
                let _ = program.map(PreparedUpgradeAsset::cleanup);
            }
        }
    }
}

/// The downloads of this process, by their addresses.
static READY: Mutex<BTreeMap<String, Ready>> = Mutex::new(BTreeMap::new());

fn ready() -> std::sync::MutexGuard<'static, BTreeMap<String, Ready>> {
    READY.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Give a file that was downloaded before to the step that needs it now.
pub(super) fn take(url: &str, destination: &Path) -> bool {
    let file = {
        let mut ready = ready();
        match ready.get(url) {
            Some(Ready::Archive(file)) => {
                let file = file.clone();
                ready.remove(url);
                file
            }
            _ => return false,
        }
    };
    // Renamed, so that it never takes the space twice.
    let taken = fs::rename(&file, destination).is_ok() || fs::copy(&file, destination).is_ok();
    let _ = fs::remove_file(file);
    taken
}

/// Give a program that was unpacked before to the step that needs it now.
pub(super) fn take_unpacked(
    asset: &IndexAsset,
) -> Option<Result<PreparedUpgradeAsset, UpgradeAssetError>> {
    let mut ready = ready();
    if !matches!(ready.get(&asset.url), Some(Ready::Unpacked(_))) {
        return None;
    }
    let Some(Ready::Unpacked(program)) = ready.remove(&asset.url) else {
        return None;
    };
    Some(program)
}

/// Where a program lies that was unpacked before. It stays for the step that
/// needs it.
pub(super) fn unpacked(asset: &IndexAsset) -> Option<Result<PathBuf, UpgradeAssetError>> {
    match ready().get(&asset.url)? {
        Ready::Unpacked(program) => Some(
            program
                .as_ref()
                .map(|program| program.candidate.clone())
                .map_err(Clone::clone),
        ),
        Ready::Archive(_) => None,
    }
}

/// Keep an unpacked program for a later step.
pub(super) fn keep(asset: &IndexAsset, program: PreparedUpgradeAsset) -> Prefetched {
    let mut held = Prefetched::default();
    held.add(&asset.url, Ready::Unpacked(Ok(program)));
    held
}

/// Holds the downloads. What no step has taken is deleted with it.
#[derive(Default)]
pub struct Prefetched {
    folder: Option<PathBuf>,
    urls: Vec<String>,
}

impl Prefetched {
    fn add(&mut self, url: &str, download: Ready) {
        self.urls.push(url.to_owned());
        if let Some(before) = ready().insert(url.to_owned(), download) {
            before.delete();
        }
    }

    fn folder(&mut self) -> Result<PathBuf, UpgradeAssetError> {
        if let Some(folder) = &self.folder {
            return Ok(folder.clone());
        }
        let folder =
            upgrade_workspace::create("files").map_err(|reason| UpgradeAssetError::Io {
                asset: "downloads".into(),
                reason,
            })?;
        self.folder = Some(folder.clone());
        Ok(folder)
    }
}

impl Drop for Prefetched {
    fn drop(&mut self) {
        for url in &self.urls {
            let left = ready().remove(url);
            if let Some(left) = left {
                left.delete();
            }
        }
        if let Some(folder) = &self.folder {
            upgrade_workspace::remove(folder);
        }
    }
}

/// The service that this update asks about its new programs.
static SERVICE: Mutex<Option<Option<PathBuf>>> = Mutex::new(None);

/// Name the connection file of the service before [`prefetch`].
pub(super) fn set_service(connection: Option<&Path>) {
    *SERVICE.lock().unwrap_or_else(|poison| poison.into_inner()) =
        Some(connection.map(Path::to_owned));
}

/// Whether the service wants to see every new program before the first module
/// stops. Without settings protection each one is unpacked at its turn, because
/// the archives take less space until then.
fn service_checks_programs() -> bool {
    let service = SERVICE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    service.is_some_and(|connection| {
        matches!(
            owner_control::program_check(connection.as_deref(), Vec::new()),
            Ok((true, _))
        )
    })
}

/// Download the files of `preview`.
pub fn prefetch(
    preview: &UpgradePreview,
    say: &mut dyn FnMut(Downloading),
) -> Result<Prefetched, Box<UpgradeExecutionFailure>> {
    let unpack = !preview.assets.is_empty() && service_checks_programs();
    let size = |part: usize| preview.parts[part].download_bytes;
    let (held, failed) = download(
        &preview.assets,
        unpack,
        // A program that can't be unpacked is reported at its turn, so the
        // other downloads go on.
        false,
        &mut |part, seen| {
            say(match seen {
                Seen::Bytes(bytes) => Downloading::Part {
                    part,
                    done: bytes.min(size(part)),
                    total: size(part),
                },
                Seen::StandsStill => Downloading::StandsStill(STANDS_STILL),
            });
        },
    );
    match failed {
        None => Ok(held),
        Some((asset, error)) => Err(Box::new(UpgradeExecutionFailure {
            target: asset.target,
            stage: "download-and-verify",
            reason: error.to_string(),
            report: UpgradeExecutionReport::default(),
        })),
    }
}

/// Download and unpack programs that the next steps need at once, in the order
/// of these steps. They find a failure here as if they had met it themselves.
pub(super) fn prepare(assets: &[Asset]) -> Prefetched {
    let (mut held, failed) = download(assets, true, true, &mut |_, seen| {
        if seen == Seen::StandsStill {
            super::messages::progress(STANDS_STILL.into());
        }
    });
    if let Some((asset, error)) = failed {
        held.add(&asset.url, Ready::Unpacked(Err(error)));
    }
    held
}

/// The app is kept as the archive that was downloaded, and the catalog is no
/// program.
fn is_unpacked_ahead(target: UpgradeTarget) -> bool {
    target.component != Component::AlfonsoDesktop && !target.is_plexus_catalog()
}

enum Fetched {
    ToUnpack(Download),
    Archive(PathBuf),
}

/// A program that is being unpacked.
struct Unpacking<'scope, 'a> {
    asset: &'a Asset,
    thread: thread::ScopedJoinHandle<'scope, Result<PreparedUpgradeAsset, UpgradeAssetError>>,
}

impl Unpacking<'_, '_> {
    fn finish(self, held: &mut Prefetched) {
        let program = self.thread.join().unwrap_or_else(|_| {
            Err(UpgradeAssetError::Extraction {
                asset: self.asset.name.clone(),
                reason: "it stopped".into(),
            })
        });
        held.add(&self.asset.url, Ready::Unpacked(program));
    }
}

/// Download one file after another. With `unpack`, each program is unpacked on
/// a second thread while the next file downloads, so at most two archives lie
/// beside the unpacked programs. `stop_early` ends the downloads once a program
/// can't be unpacked. Returns the required file that couldn't be downloaded.
fn download<'a>(
    assets: &'a [Asset],
    unpack: bool,
    stop_early: bool,
    progress: &mut dyn FnMut(usize, Seen),
) -> (Prefetched, Option<(&'a Asset, UpgradeAssetError)>) {
    let mut held = Prefetched::default();
    let mut done: BTreeMap<usize, u64> = BTreeMap::new();
    let stop = AtomicBool::new(false);
    let failed = thread::scope(|scope| {
        let mut unpacking: Option<Unpacking> = None;
        let mut failed = None;
        for (index, asset) in assets.iter().enumerate() {
            let twice = |other: &Unpacking| other.asset.url == asset.url;
            if ready().contains_key(&asset.url) || unpacking.as_ref().is_some_and(twice) {
                continue;
            }
            let before = *done.entry(asset.part).or_insert_with(|| {
                progress(asset.part, Seen::Bytes(0));
                0
            });
            // The file is one of several of its row.
            let mut progress = |seen| {
                let seen = match seen {
                    Seen::Bytes(bytes) => Seen::Bytes(before + bytes),
                    Seen::StandsStill => seen,
                };
                progress(asset.part, seen);
            };
            let fetched = if unpack && is_unpacked_ahead(asset.target) {
                Download::new(asset.target, host_alpha_target()).and_then(|mut download| {
                    fetch(asset, &download.archive(), &stop, &mut progress)?;
                    download.sha256 = asset.sha256.to_ascii_lowercase();
                    Ok(Fetched::ToUnpack(download))
                })
            } else {
                held.folder().and_then(|folder| {
                    let file = folder.join(format!("{index}.zip"));
                    fetch(asset, &file, &stop, &mut progress)?;
                    Ok(Fetched::Archive(file))
                })
            };
            match fetched {
                Ok(download) => {
                    done.insert(asset.part, before + asset.bytes);
                    progress(Seen::Bytes(asset.bytes));
                    if let Some(last) = unpacking.take() {
                        last.finish(&mut held);
                    }
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    match download {
                        Fetched::ToUnpack(download) => {
                            let stop = &stop;
                            let thread = scope.spawn(move || {
                                download.unpack(&mut SystemCommandRunner).inspect_err(|_| {
                                    stop.store(stop_early, Ordering::Relaxed);
                                })
                            });
                            unpacking = Some(Unpacking { asset, thread });
                        }
                        Fetched::Archive(file) => held.add(&asset.url, Ready::Archive(file)),
                    }
                }
                Err(_) if stop.load(Ordering::Relaxed) => break,
                Err(error) if asset.required => {
                    failed = Some((asset, error));
                    break;
                }
                // Its own step tries again and says what that means.
                Err(error) => super::presentation::log(error.to_string()),
            }
        }
        if let Some(last) = unpacking {
            last.finish(&mut held);
        }
        failed
    });
    (held, failed)
}

fn fetch(
    asset: &Asset,
    file: &Path,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(Seen),
) -> Result<(), UpgradeAssetError> {
    let io = |reason| UpgradeAssetError::Io {
        asset: asset.name.clone(),
        reason,
    };
    #[cfg(unix)]
    file_modes::create_new_file(file, 0o600).map_err(io)?;
    let mut said = Vec::new();
    let download = || release_index::download_beside(&asset.url, file, stop, &mut said);
    let downloaded = download_watch::watched(file, download, progress)
        .unwrap_or_else(|_| Err("it stopped".into()));
    said.iter().for_each(Said::log);
    downloaded.map_err(|reason| UpgradeAssetError::Download {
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

#[cfg(all(test, unix))]
mod tests;
