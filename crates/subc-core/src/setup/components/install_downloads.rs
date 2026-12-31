use std::{
    cell::Cell,
    sync::atomic::{AtomicBool, Ordering},
    thread,
};

use crate::cli_output::println;

use super::{
    super::{
        apply::failure,
        archive_cache::ArchiveCache,
        archive_source::{self, Addresses, FileError, Run},
        download_batch::{self, Batch, Failure, Report},
        download_watch::{self, Seen, STANDS_STILL},
        install_lock::InstallHold,
        messages, presentation,
        runtime::SystemCommandRunner,
    },
    *,
};

pub(super) struct InstallFile {
    component: Component,
    job: Result<Option<(&'static str, IndexAsset)>, String>,
}

pub(in crate::setup) enum PrefetchInstall {
    /// Downloads must precede removals or a request for settings approval.
    Required,
    /// Ordinary Setup leaves downloads at their install steps on a small disk.
    IfParallel,
}

impl ReleaseArtifactSource {
    pub(in crate::setup) fn prefetch_install(
        &mut self,
        components: impl Iterator<Item = Component>,
        binary_home: &Path,
        inventory: &Inventory,
        stopping: &dyn Fn() -> bool,
        announce: impl FnMut(Component),
        mode: PrefetchInstall,
    ) -> Result<Option<BTreeMap<Component, String>>, String> {
        self.prefetch_install_on(
            components,
            binary_home,
            inventory,
            stopping,
            announce,
            |plan| {
                let mut sizes = plan
                    .iter()
                    .filter_map(|file| file.asset().map(|asset| asset.bytes))
                    .peekable();
                if matches!(mode, PrefetchInstall::IfParallel) && sizes.peek().is_none() {
                    return None;
                }
                let lanes = upgrade_workspace::download_lanes(sizes);
                match mode {
                    PrefetchInstall::Required => Some(lanes),
                    PrefetchInstall::IfParallel => (lanes == 4).then_some(lanes),
                }
            },
        )
    }

    pub(super) fn prefetch_install_on(
        &mut self,
        components: impl Iterator<Item = Component>,
        binary_home: &Path,
        inventory: &Inventory,
        stopping: &dyn Fn() -> bool,
        mut announce: impl FnMut(Component),
        lanes: impl FnOnce(&[InstallFile]) -> Option<usize>,
    ) -> Result<Option<BTreeMap<Component, String>>, String> {
        let plan = self.install_files(components, binary_home, inventory);
        let Some(lanes) = lanes(&plan) else {
            return Ok(None);
        };
        let files: Vec<_> = plan
            .iter()
            .map(|file| download_batch::File {
                part: 0,
                bytes: file.asset().map_or(0, |asset| asset.bytes),
                required: false,
            })
            .collect();
        let target = self.target;
        let lock = self
            .cache_manifest
            .as_deref()
            .and_then(InstallHold::current_lock);
        let cache = lock.as_ref().map(|lock| lock.archive_cache());
        let local = Run::default();
        let sources = cache.as_ref().map_or(&local, ArchiveCache::sources);
        let abort = Cell::new(false);
        let reached_assets = AtomicBool::new(false);
        let mut fatal = None;
        let mut failures = BTreeMap::new();
        let mut staged = BTreeMap::<_, BTreeMap<_, _>>::new();
        let mut reports = OrderedProgress::new(&plan);

        download_batch::run(
            Batch {
                files: &files,
                lanes,
                in_order: true,
                stopping: &|| abort.get() || stopping(),
            },
            |index, stop, seen| {
                let job = plan[index]
                    .job
                    .as_ref()
                    .map_err(|why| DownloadError::File(why.clone()).failure())?;
                job.as_ref()
                    .map(|(binary, asset)| {
                        let fetched = download_checked(
                            binary,
                            target,
                            asset,
                            (cache.as_ref(), sources),
                            stop,
                            || Ok(()),
                            seen,
                        );
                        if fetched.is_ok() || matches!(&fetched, Err(DownloadError::Network(error)) if error.kind == archive_source::FailureKind::RetryElsewhere) {
                            reached_assets.store(true, Ordering::Relaxed);
                        }
                        fetched.map_err(DownloadError::failure)
                    })
                    .transpose()
            },
            |index, fetched| {
                let result = fetched.map(|(mut fetched, bytes)| {
                    let (binary, _) = plan[index]
                        .job
                        .as_ref()
                        .ok()
                        .and_then(Option::as_ref)
                        .expect("downloaded from the plan");
                    let unpacked = Self::unpack_with(
                        target,
                        &mut SystemCommandRunner,
                        plan[index].component,
                        binary,
                        &mut fetched,
                    );
                    (unpacked.map(|()| fetched), bytes)
                });
                (result, false)
            },
            |event| {
                if abort.get() || stopping() {
                    return;
                }
                let finished = matches!(&event, Report::Finished(..) | Report::Failed(..));
                let result = match event {
                    Report::Started(index) => {
                        reports.started[index] = true;
                        reports.open(&mut announce);
                        Ok(())
                    }
                    Report::Bytes {
                        index,
                        observed: Some(bytes),
                        ..
                    } => {
                        reports.bytes(index, bytes);
                        Ok(())
                    }
                    Report::Bytes { observed: None, .. } => Ok(()),
                    Report::StandsStill => {
                        messages::progress(STANDS_STILL.into());
                        Ok(())
                    }
                    Report::Failed(index, error) => {
                        let binary = plan[index]
                            .job
                            .as_ref()
                            .ok()
                            .and_then(Option::as_ref)
                            .map_or("", |(binary, _)| *binary);
                        Err(self.download_error(
                            binary,
                            error,
                            reached_assets.load(Ordering::Relaxed),
                        ))
                    }
                    Report::Finished(index, fetched) => (|| {
                        if let Some((fetched, bytes)) = fetched {
                            let (binary, asset) = plan[index]
                                .job
                                .as_ref()
                                .ok()
                                .and_then(Option::as_ref)
                                .expect("downloaded from the plan");
                            let component = plan[index].component;
                            if !failures.contains_key(&component) {
                                report_verified(component, binary, asset.bytes, bytes);
                                staged
                                    .entry(component)
                                    .or_default()
                                    .insert(*binary, fetched?);
                                if component == Component::AlfonsoDesktop {
                                    presentation::working(component, "downloaded");
                                }
                            }
                        }
                        Ok(())
                    })(),
                };
                if let Err(error) = result {
                    let component = plan[reports.next].component;
                    if failure::stops_setup(component, &error) {
                        fatal = Some(error);
                        abort.set(true);
                        return;
                    }
                    staged.remove(&component);
                    failures.entry(component).or_insert(error);
                }
                if finished {
                    reports.next += 1;
                    reports.open(&mut announce);
                }
            },
        );
        if let Some(error) = fatal {
            return Err(error);
        }
        if stopping() {
            return Err(failure::STOPPED.into());
        }
        for (component, programs) in staged {
            self.prefetched
                .entry(component)
                .or_default()
                .extend(programs);
        }
        Ok(Some(failures))
    }

    fn install_files(
        &mut self,
        components: impl Iterator<Item = Component>,
        binary_home: &Path,
        inventory: &Inventory,
    ) -> Vec<InstallFile> {
        let mut plan = Vec::new();
        for component in components {
            let binaries = match self.release_binaries(component) {
                Ok(binaries) => binaries,
                Err(error) => {
                    plan.push(InstallFile {
                        component,
                        job: Err(error),
                    });
                    continue;
                }
            };
            for binary in binaries {
                let destination = desired_binary_path(binary_home, binary);
                // An existing app needs the launch check before Setup knows
                // whether to fetch a replacement, even without a receipt.
                if destination.is_file()
                    && (component == Component::AlfonsoDesktop
                        || OWNED_BINARY_KINDS
                            .iter()
                            .any(|kind| inventory.owns_path(kind, &destination)))
                {
                    continue;
                }
                let job = self
                    .lookup_asset(component, binary)
                    .map(|asset| Some((binary, asset)));
                let missing = job.is_err();
                plan.push(InstallFile { component, job });
                if missing {
                    break;
                }
            }
        }
        plan
    }

    pub(super) fn download_candidate(
        &mut self,
        component: Component,
        binary: &str,
        show_progress: bool,
        meanwhile: impl FnOnce(&mut Self) -> Result<(), String>,
    ) -> Result<FetchedCandidate, String> {
        let asset = match self.lookup_asset(component, binary) {
            Ok(asset) => asset,
            Err(error) => {
                meanwhile(self)?;
                return Err(error);
            }
        };
        if show_progress {
            presentation::working(component, "downloading");
        }
        let lock = self
            .cache_manifest
            .as_deref()
            .and_then(InstallHold::current_lock);
        let cache = lock.as_ref().map(|lock| lock.archive_cache());
        let local = Run::default();
        let sources = cache.as_ref().map_or(&local, ArchiveCache::sources);
        let (fetched, bytes) = download_checked(
            binary,
            self.target,
            &asset,
            (cache.as_ref(), sources),
            &AtomicBool::new(false),
            || meanwhile(self),
            &mut |seen| match seen {
                Seen::Bytes(done) if show_progress && (done == 0 || done < asset.bytes) => {
                    progress(component, done, asset.bytes)
                }
                Seen::Bytes(_) => {}
                Seen::StandsStill => messages::progress(STANDS_STILL.into()),
            },
        )
        .map_err(|error| self.download_error(binary, error, false))?;
        if show_progress {
            report_verified(component, binary, asset.bytes, bytes);
        }
        Ok(fetched)
    }

    fn download_error(&self, binary: &str, error: DownloadError, reached_assets: bool) -> String {
        match error {
            DownloadError::Network(raw) => {
                let kind = raw.kind;
                let detail = self.network_download_error(binary, &raw.reason());
                match kind {
                    archive_source::FailureKind::Unreachable if !reached_assets => {
                        format!("{} {detail}", failure::OFFLINE)
                    }
                    // A peer in this batch got through. One unavailable
                    // origin does not mean Setup has lost its connection.
                    archive_source::FailureKind::Unreachable => {
                        format!("A release file could not be downloaded: {detail}")
                    }
                    archive_source::FailureKind::Stopped => failure::STOPPED.into(),
                    _ => detail,
                }
            }
            DownloadError::File(reason) => reason,
        }
    }
}

impl InstallFile {
    fn asset(&self) -> Option<&IndexAsset> {
        self.job.as_ref().ok()?.as_ref().map(|(_, asset)| asset)
    }
}

/// A faster, later file must not move Setup's screen ahead of the one that is
/// next to be unpacked. Replay its progress when it reaches the front.
struct OrderedProgress<'a> {
    plan: &'a [InstallFile],
    next: usize,
    component: Option<Component>,
    started: Vec<bool>,
    pending: Vec<Vec<u64>>,
}

impl<'a> OrderedProgress<'a> {
    fn new(plan: &'a [InstallFile]) -> Self {
        Self {
            plan,
            next: 0,
            component: None,
            started: vec![false; plan.len()],
            pending: vec![Vec::new(); plan.len()],
        }
    }

    fn open(&mut self, announce: &mut impl FnMut(Component)) {
        let Some(file) = self.plan.get(self.next).filter(|_| self.started[self.next]) else {
            return;
        };
        if self.component != Some(file.component) {
            self.component = Some(file.component);
            announce(file.component);
        }
        if let Some(asset) = file.asset() {
            for bytes in self.pending[self.next].drain(..) {
                progress(file.component, bytes, asset.bytes);
            }
        }
    }

    fn bytes(&mut self, index: usize, bytes: u64) {
        let file = &self.plan[index];
        if let Some(asset) = file
            .asset()
            .filter(|asset| bytes == 0 || bytes < asset.bytes)
        {
            if index == self.next {
                progress(file.component, bytes, asset.bytes);
            } else {
                let pending = &mut self.pending[index];
                // Remember restarts and the latest progress of each try. There
                // is no need to replay every intermediate size in a burst.
                if let Some(last) = pending.last_mut().filter(|last| **last != 0 && bytes != 0) {
                    *last = bytes;
                } else {
                    pending.push(bytes);
                }
            }
        }
    }
}

fn progress(component: Component, done: u64, total: u64) {
    presentation::emit(presentation::SetupEvent::DownloadProgress {
        component,
        state: presentation::PartState::Working {
            phrase: "downloading".into(),
        },
        done_bytes: Some(done),
        total_bytes: Some(total),
        redraw_terminal: false,
    });
}

fn report_verified(component: Component, binary: &str, total: u64, bytes: u64) {
    progress(component, bytes, total);
    let name = if component == Component::AlfonsoDesktop {
        "Alfonso"
    } else {
        binary
    };
    println!(
        "  downloaded and verified {name} ({})",
        format_mebibytes(bytes)
    );
}

enum DownloadError {
    Network(release_index::DownloadFailure),
    File(String),
}

impl DownloadError {
    fn stopped() -> Self {
        Self::Network(release_index::DownloadFailure::plain("it stopped".into()))
    }

    fn failure(self) -> Failure<Self> {
        let connecting = matches!(&self, Self::Network(error) if error.connecting);
        Failure {
            error: self,
            connecting,
        }
    }
}

/// Both a Setup batch and a single program check use the same permission,
/// digest and retry rules. With only one address, a digest mismatch retries
/// that address once.
fn download_checked(
    binary: &str,
    target: AlphaTarget,
    asset: &IndexAsset,
    (cache, sources): (Option<&ArchiveCache<'_>>, &Run),
    stop: &AtomicBool,
    meanwhile: impl FnOnce() -> Result<(), String>,
    seen: &mut dyn FnMut(Seen),
) -> Result<(FetchedCandidate, u64), DownloadError> {
    let archive_name = format!("{binary}-{}.zip", target.label());
    let started = FetchedCandidate::workspace(binary, None);
    #[cfg(unix)]
    let started = started.and_then(|fetched| {
        file_modes::create_new_file(&fetched.archive, 0o600)?;
        Ok(fetched)
    });
    let mut fetched = match started {
        Ok(fetched) => fetched,
        Err(error) => {
            meanwhile().map_err(DownloadError::File)?;
            return Err(DownloadError::File(error));
        }
    };
    let archive = &fetched.archive;
    let expected = asset.sha256.to_ascii_lowercase();
    let addresses = Addresses::from(asset);
    let download = || {
        let mut said = Vec::new();
        if cache.is_some_and(|cache| cache.reuse(&expected, archive).is_some()) {
            return (said, Ok(()));
        }
        let downloaded = if upgrade_prefetch::take(&expected, archive) {
            file_modes::set_new_file_mode(archive, 0o600).map_err(FileError::Local)
        } else {
            archive_source::download_file(
                sources,
                addresses,
                &expected,
                archive,
                Some(&|| stop.load(Ordering::Relaxed)),
                &mut said,
            )
        };
        if let Some(cache) = cache {
            if downloaded.is_ok() {
                cache.keep(archive, &expected);
            }
        }
        (said, downloaded)
    };
    let finish = |(said, downloaded): (Vec<release_index::Said>, Result<(), FileError>)| {
        said.iter().for_each(release_index::Said::log);
        downloaded.map_err(|error| match error {
            FileError::Download(error) => DownloadError::Network(error),
            FileError::Local(error) => DownloadError::File(error),
            FileError::Digest { expected, actual } => DownloadError::File(format!(
                "digest mismatch for {archive_name}: expected {expected} but downloaded {actual}"
            )),
        })
    };
    let first = thread::scope(|scope| {
        let first = scope.spawn(download);
        meanwhile()
            .inspect_err(|_| stop.store(true, Ordering::Relaxed))
            .map_err(DownloadError::File)?;
        seen(Seen::Bytes(0));
        download_watch::follow(archive, || first.is_finished(), seen);
        first.join().map_err(|_| DownloadError::stopped())
    })?;
    if addresses.alternate().is_none() {
        if let (said, Err(FileError::Digest { expected, actual })) = &first {
            said.iter().for_each(release_index::Said::log);
            presentation::log(format!("digest mismatch for {archive_name}: expected {expected} but downloaded {actual}. Downloading it again."));
            seen(Seen::Bytes(0));
            let again = download_watch::watched(archive, download, seen)
                .map_err(|_| DownloadError::stopped())?;
            finish(again)?;
        } else {
            finish(first)?;
        }
    } else {
        finish(first)?;
    }
    let bytes = fs::metadata(archive)
        .map_err(|error| DownloadError::File(format!("could not inspect {archive_name}: {error}")))?
        .len();
    fetched.archive_sha256 = expected;
    Ok((fetched, bytes))
}
