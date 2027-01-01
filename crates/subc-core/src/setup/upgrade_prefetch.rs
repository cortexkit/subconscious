//! Download everything that an upgrade needs before it changes anything. A
//! download that fails then leaves the installation as it was, and little is
//! left to do once the service restarts.
//!
//! The steps of the upgrade keep downloading on their own. They get the file
//! from here when it has been downloaded already, and check it again. They get
//! the program where it has been unpacked already.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
};

#[cfg(unix)]
use super::file_modes;
use super::{
    archive_cache::{self, ArchiveCache},
    archive_source::{self, Addresses, FileError, Run},
    components::host_alpha_target,
    download_batch::{self, Batch, Failure, Report},
    download_watch::{self, Seen, STANDS_STILL},
    model::{Component, UpgradeTarget},
    owner_control,
    release_index::{self, IndexAsset, Said},
    runtime::SystemCommandRunner,
    update_run::UpdateRun,
    upgrade_assets::{Download, PreparedUpgradeAsset, UpgradeAssetError},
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
    pub(super) source_url: Option<String>,
    pub(super) sha256: String,
    pub(super) bytes: u64,
    /// Without it the upgrade can't start.
    pub(super) required: bool,
}

impl Asset {
    pub(super) fn chrome(zip: &IndexAsset, part: usize, required: bool) -> Self {
        let target = super::upgrade_chrome::TARGET;
        Self {
            target,
            part,
            name: format!("{}-{}.zip", target.label(), host_alpha_target().label()),
            url: zip.url.clone(),
            source_url: zip.source_url.clone(),
            sha256: zip.sha256.clone(),
            bytes: zip.bytes,
            required,
        }
    }
}

/// What was downloaded and no step has taken yet.
enum Ready {
    /// A verified archive.
    Archive(Archive),
    /// A program that was unpacked ahead, or why that failed. The step that
    /// needs the program reports the failure.
    Unpacked(Result<PreparedUpgradeAsset, UpgradeAssetError>),
}

impl Ready {
    fn delete(self) {
        match self {
            Self::Archive(_) => {}
            Self::Unpacked(program) => {
                let _ = program.map(PreparedUpgradeAsset::cleanup);
            }
        }
    }
}

/// A checked or partial file that must go away even if the batch is stopped
/// before its next step can take it.
struct Archive(PathBuf);

impl Drop for Archive {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// The downloads of this process, by their signed archive digests.
static READY: Mutex<BTreeMap<String, Ready>> = Mutex::new(BTreeMap::new());

fn ready() -> std::sync::MutexGuard<'static, BTreeMap<String, Ready>> {
    READY.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Give a file that was downloaded before to the step that needs it now.
pub(super) fn take(digest: &str, destination: &Path) -> bool {
    let file = {
        let mut ready = ready();
        if !matches!(ready.get(digest), Some(Ready::Archive(_))) {
            return false;
        }
        let Some(Ready::Archive(file)) = ready.remove(digest) else {
            return false;
        };
        file
    };
    // Renamed, so that it never takes the space twice.
    fs::rename(&file.0, destination).is_ok() || fs::copy(&file.0, destination).is_ok()
}

/// Give a program that was unpacked before to the step that needs it now.
pub(super) fn take_unpacked(
    asset: &IndexAsset,
) -> Option<Result<PreparedUpgradeAsset, UpgradeAssetError>> {
    let mut ready = ready();
    let digest = asset.sha256.to_ascii_lowercase();
    if !matches!(ready.get(&digest), Some(Ready::Unpacked(_))) {
        return None;
    }
    let Some(Ready::Unpacked(program)) = ready.remove(&digest) else {
        return None;
    };
    Some(program)
}

/// Where a program lies that was unpacked before. It stays for the step that
/// needs it.
pub(super) fn unpacked(asset: &IndexAsset) -> Option<Result<PathBuf, UpgradeAssetError>> {
    match ready().get(&asset.sha256.to_ascii_lowercase())? {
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
    held.add(&asset.sha256, Ready::Unpacked(Ok(program)));
    held
}

/// Holds the downloads. What no step has taken is deleted with it.
#[derive(Default)]
pub struct Prefetched {
    folder: Option<PathBuf>,
    digests: Vec<String>,
}

impl Prefetched {
    fn add(&mut self, digest: &str, download: Ready) {
        let digest = digest.to_ascii_lowercase();
        self.digests.push(digest.clone());
        if let Some(before) = ready().insert(digest, download) {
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
        for digest in &self.digests {
            let left = ready().remove(digest);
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
    prefetch_for_run(preview, None, say)
}

#[doc(hidden)]
pub fn prefetch_for_run(
    preview: &UpgradePreview,
    run: Option<&UpdateRun>,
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
        &|| run.is_some_and(UpdateRun::stop_requested),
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
    let (mut held, failed) = download(assets, true, true, &|| false, &mut |_, seen| {
        if seen == Seen::StandsStill {
            super::messages::progress(STANDS_STILL.into());
        }
    });
    if let Some((asset, error)) = failed {
        held.add(&asset.sha256, Ready::Unpacked(Err(error)));
    }
    held
}

pub(super) fn prefetch_chrome(zip: &IndexAsset) -> Result<Prefetched, UpgradeAssetError> {
    let assets = [Asset::chrome(zip, 0, true)];
    let (held, failed) = download(&assets, false, false, &|| false, &mut |_, _| {});
    match failed {
        Some((_, error)) => Err(error),
        None => Ok(held),
    }
}

/// Auxiliary files and the app stay as archives for the steps that place them.
fn is_unpacked_ahead(target: UpgradeTarget) -> bool {
    target.component != Component::AlfonsoDesktop
        && !target.is_plexus_catalog()
        && target != super::upgrade_chrome::TARGET
}

enum Fetched {
    ToUnpack(Download),
    Archive(Archive),
}

enum FetchError {
    Asset(UpgradeAssetError),
    Network(release_index::DownloadFailure),
}

impl FetchError {
    fn local(error: UpgradeAssetError) -> Failure<Self> {
        Failure {
            error: Self::Asset(error),
            connecting: false,
        }
    }

    fn for_asset(self, asset: &Asset) -> UpgradeAssetError {
        match self {
            Self::Asset(error) => error,
            Self::Network(failure) => UpgradeAssetError::Download {
                asset: asset.name.clone(),
                reason: if asset.required {
                    failure.reason()
                } else {
                    failure.without_proxy()
                },
            },
        }
    }
}

struct PendingReady(Option<Ready>);

impl Drop for PendingReady {
    fn drop(&mut self) {
        if let Some(ready) = self.0.take() {
            ready.delete();
        }
    }
}

/// With `unpack`, verified programs go to one unpacker. `stop_early` ends the
/// downloads once a program can't be unpacked.
fn download<'a>(
    assets: &'a [Asset],
    unpack: bool,
    stop_early: bool,
    stopping: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(usize, Seen),
) -> (Prefetched, Option<(&'a Asset, UpgradeAssetError)>) {
    download_on(
        assets,
        unpack,
        stop_early,
        stopping,
        |files| upgrade_workspace::download_lanes(files.iter().map(|file| file.bytes)),
        progress,
    )
}

fn download_on<'a>(
    assets: &'a [Asset],
    unpack: bool,
    stop_early: bool,
    stopping: &dyn Fn() -> bool,
    lanes: impl FnOnce(&[download_batch::File]) -> usize,
    progress: &mut dyn FnMut(usize, Seen),
) -> (Prefetched, Option<(&'a Asset, UpgradeAssetError)>) {
    let lock = archive_cache::upgrade_lock();
    let cache = lock.as_ref().map(|lock| lock.archive_cache());
    download_with_cache(
        assets,
        unpack,
        stop_early,
        stopping,
        lanes,
        progress,
        cache.as_ref(),
    )
}

fn download_with_cache<'a>(
    assets: &'a [Asset],
    unpack: bool,
    stop_early: bool,
    stopping: &dyn Fn() -> bool,
    lanes: impl FnOnce(&[download_batch::File]) -> usize,
    progress: &mut dyn FnMut(usize, Seen),
    cache: Option<&ArchiveCache<'_>>,
) -> (Prefetched, Option<(&'a Asset, UpgradeAssetError)>) {
    let mut held = Prefetched::default();
    let mut seen = BTreeSet::new();
    let local = Run::default();
    let sources = cache.map_or(&local, ArchiveCache::sources);
    let assets: Vec<_> = {
        let ready = ready();
        assets
            .iter()
            .filter(|asset| {
                let digest = asset.sha256.to_ascii_lowercase();
                !ready.contains_key(&digest) && seen.insert(digest)
            })
            .collect()
    };
    let unpack_asset = |asset: &Asset| unpack && is_unpacked_ahead(asset.target);
    let folder = assets
        .iter()
        .any(|asset| !unpack_asset(asset))
        .then(|| held.folder());
    let files: Vec<_> = assets
        .iter()
        .map(|asset| download_batch::File {
            part: asset.part,
            bytes: asset.bytes,
            required: asset.required,
        })
        .collect();
    let mut failed = None;
    download_batch::run(
        Batch {
            files: &files,
            lanes: lanes(&files),
            in_order: false,
            stopping,
        },
        |index, stop, progress| {
            let asset = assets[index];
            if unpack_asset(asset) {
                let mut download =
                    Download::new(asset.target, host_alpha_target()).map_err(FetchError::local)?;
                fetch(asset, &download.archive(), cache, sources, stop, progress)?;
                download.sha256 = asset.sha256.to_ascii_lowercase();
                Ok(Fetched::ToUnpack(download))
            } else {
                let folder = folder
                    .as_ref()
                    .expect("archive needs a folder")
                    .as_ref()
                    .map_err(|error| FetchError::local(error.clone()))?;
                let file = Archive(folder.join(format!("{index}.zip")));
                fetch(asset, &file.0, cache, sources, stop, progress)?;
                Ok(Fetched::Archive(file))
            }
        },
        |index, fetched| {
            let ready = match fetched {
                Fetched::Archive(file) => Ready::Archive(file),
                Fetched::ToUnpack(download) => Ready::Unpacked(
                    std::panic::catch_unwind(|| download.unpack(&mut SystemCommandRunner))
                        .unwrap_or_else(|_| {
                            Err(UpgradeAssetError::Extraction {
                                asset: assets[index].name.clone(),
                                reason: "it stopped".into(),
                            })
                        }),
                ),
            };
            let stop = stop_early && matches!(ready, Ready::Unpacked(Err(_)));
            (PendingReady(Some(ready)), stop)
        },
        |event| match event {
            Report::Started(_index) => {}
            Report::Bytes {
                index,
                part_done,
                observed: _observed,
            } => progress(assets[index].part, Seen::Bytes(part_done)),
            Report::StandsStill => progress(0, Seen::StandsStill),
            Report::Finished(index, mut download) => held.add(
                &assets[index].sha256,
                download.0.take().expect("not handed off yet"),
            ),
            Report::Failed(index, error) if assets[index].required => {
                failed = Some((assets[index], error.for_asset(assets[index])))
            }
            // The step that needs the optional file can try again and report its failure.
            Report::Failed(index, error) => {
                super::presentation::log(error.for_asset(assets[index]).to_string())
            }
        },
    );
    (held, failed)
}

fn fetch(
    asset: &Asset,
    file: &Path,
    cache: Option<&ArchiveCache<'_>>,
    sources: &Run,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(Seen),
) -> Result<(), Failure<FetchError>> {
    let expected = asset.sha256.to_ascii_lowercase();
    if cache.is_some_and(|cache| cache.reuse(&expected, file).is_some()) {
        return Ok(());
    }
    let io = |reason| {
        FetchError::local(UpgradeAssetError::Io {
            asset: asset.name.clone(),
            reason,
        })
    };
    #[cfg(unix)]
    file_modes::create_new_file(file, 0o600).map_err(io)?;
    let mut said = Vec::new();
    let addresses = Addresses {
        primary: &asset.url,
        alternate: asset.source_url.as_deref(),
    };
    let download = || {
        archive_source::download_file(
            sources,
            addresses,
            &expected,
            file,
            Some(&|| stop.load(Ordering::Relaxed)),
            &mut said,
        )
    };
    let downloaded = download_watch::watched(file, download, progress).unwrap_or_else(|_| {
        Err(FileError::Download(release_index::DownloadFailure::plain(
            "it stopped".into(),
        )))
    });
    said.iter().for_each(Said::log);
    downloaded.map_err(|error| match error {
        FileError::Download(failure) => Failure {
            connecting: failure.connecting,
            error: FetchError::Network(failure),
        },
        FileError::Local(reason) => io(reason),
        FileError::Digest { expected, actual } => {
            FetchError::local(UpgradeAssetError::DigestMismatch {
                asset: asset.name.clone(),
                expected,
                actual,
            })
        }
    })?;
    if let Some(cache) = cache {
        cache.keep(file, &expected);
    }
    Ok(())
}

#[cfg(test)]
mod fallback_tests;

#[cfg(all(test, unix))]
mod tests;
