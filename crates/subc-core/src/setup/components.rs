use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process,
    time::{SystemTime, UNIX_EPOCH},
};

use crate::cli_output::println;
use cortexkit_release_index::IndexComponent;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::{
    app_bundle::AppBundle,
    config,
    desktop_session::{self, DesktopSession},
    file_modes,
    inspected_network::{self, Obstacle},
    inventory::Inventory,
    local_mcp,
    model::{
        AlphaTarget, Component, CoreVersion, PlatformObservation, ReleaseAvailability,
        UnownedBinary,
    },
    proxy,
    release_index::{
        self, IndexAsset, IndexRefusal, ReleaseIndex, ReleaseIndexStores, SignedIndex,
    },
    synapse::{cuda_bundle, nvidia_driver},
    upgrade_assets::PreparedUpgradeAsset,
    upgrade_prefetch, upgrade_workspace,
};

mod install_downloads;
pub(super) use install_downloads::PrefetchInstall;

/// Digests of the two files involved in a managed placement.
///
/// `binary_sha256` is the extracted executable on disk and is the ownership
/// proof uninstall checks before deleting. `archive_sha256` is the zip the
/// binary was extracted from and is what currency compares to the release
/// index asset digest. They are hashes of different files and must not be
/// substituted for each other.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlacementDigests {
    pub binary_sha256: String,
    pub archive_sha256: String,
}

pub trait ArtifactSource {
    fn store_formats(
        &mut self,
        _component: Component,
    ) -> Result<super::release_stores::StoreFormats, String> {
        Ok(Default::default())
    }

    fn named_formats(
        &mut self,
        _component: Component,
    ) -> Result<super::release_stores::NamedFormats, String> {
        Ok(Default::default())
    }

    /// Required programs plus the optional companions this source's chosen
    /// release actually publishes for its target.
    fn release_binaries(&mut self, component: Component) -> Result<Vec<&'static str>, String> {
        Ok(setup_binaries_for_target(component, host_alpha_target()).to_vec())
    }

    fn install(
        &mut self,
        component: Component,
        binary: &str,
        destination: &Path,
    ) -> Result<PlacementDigests, String>;

    /// What `binary` of `component` must prove on its `--version` line.
    fn acceptance(&mut self, component: Component, binary: &str) -> Result<Acceptance, String>;

    /// Confirm the placed binary meets `acceptance`. The default executes
    /// `<destination> --version`, which is what every production source relies
    /// on; a test source may answer from the bytes it wrote instead, because a
    /// fake binary is not executable on every platform.
    fn verify(&mut self, destination: &Path, acceptance: &Acceptance) -> Result<(), String> {
        verify_acceptance(destination, acceptance)
    }

    /// Place using the component's open install transaction. The release
    /// source records the before and after digests before publishing bytes.
    fn install_recorded(
        &mut self,
        component: Component,
        binary: &str,
        destination: &Path,
        inventory: &mut Inventory,
    ) -> Result<PlacementDigests, String> {
        let _ = inventory;
        self.install(component, binary, destination)
    }

    /// A binary already at `destination` that no inventory row owns: are its
    /// bytes exactly the release's? `Some(digests)` adopts it without writing;
    /// `None` leaves the refusal in place. The default adopts nothing, so a
    /// source that cannot compare (a test fake) keeps today's refusal.
    fn adopt_if_identical(
        &mut self,
        _component: Component,
        _binary: &str,
        _destination: &Path,
    ) -> Result<Option<PlacementDigests>, String> {
        Ok(None)
    }
}

/// Downloads archives named by the signed release index and verifies each
/// archive against the index digest before extracting the binary into the
/// managed home. The sidecar files on GitHub are not fetched: the index is
/// the digest source.
pub struct ReleaseArtifactSource {
    pub(super) runner: Box<dyn super::runtime::CommandRunner>,
    target: AlphaTarget,
    index_url: String,
    index: Option<Result<SignedIndex, IndexRefusal>>,
    /// Looked for only after the index couldn't be downloaded.
    obstacle: Option<Obstacle>,
    expected_bootstrap_archive: Option<String>,
    bootstrap_test_source: Option<bool>,
    cache_manifest: Option<PathBuf>,
    prefetched: BTreeMap<Component, BTreeMap<&'static str, FetchedCandidate>>,
    keep_prefetched: bool,
    retry_component: Component,
    verbose: bool,
}

pub(super) struct ComponentReleaseSummary {
    pub release: String,
    pub target: AlphaTarget,
    pub assets: Vec<(&'static str, u64)>,
}

impl ReleaseArtifactSource {
    pub fn current() -> Self {
        Self {
            runner: Box::new(super::runtime::SystemCommandRunner),
            target: host_alpha_target(),
            index_url: release_index::index_url(),
            index: None,
            obstacle: None,
            expected_bootstrap_archive: None,
            bootstrap_test_source: None,
            cache_manifest: None,
            prefetched: BTreeMap::new(),
            keep_prefetched: false,
            retry_component: Component::Core,
            verbose: false,
        }
    }

    #[cfg(test)]
    pub fn from_index(index: ReleaseIndex, target: AlphaTarget) -> Self {
        Self::from_signed_index(SignedIndex::unsigned_fixture(index), target)
    }

    pub(super) fn from_signed_index(index: SignedIndex, target: AlphaTarget) -> Self {
        Self {
            runner: Box::new(super::runtime::SystemCommandRunner),
            target,
            index_url: String::new(),
            index: Some(Ok(index)),
            obstacle: None,
            expected_bootstrap_archive: None,
            bootstrap_test_source: None,
            cache_manifest: None,
            prefetched: BTreeMap::new(),
            keep_prefetched: false,
            retry_component: Component::Core,
            verbose: false,
        }
    }

    pub(super) fn with_setup_index(mut self, index: SignedIndex) -> Self {
        self.index = Some(Ok(index));
        self
    }

    pub(super) fn with_bootstrap_expectation(mut self, archive: &str, test_source: bool) -> Self {
        self.expected_bootstrap_archive = Some(archive.to_owned());
        self.bootstrap_test_source = Some(test_source);
        self
    }

    pub(super) fn use_archive_cache(&mut self, manifest: &Path) {
        self.cache_manifest = Some(manifest.to_owned());
    }

    /// Read the same online source again without replacing the index which
    /// authorized this install, or emitting any download diagnostics.
    pub(super) fn release_recheck(&self) -> Option<impl FnOnce() -> Option<SignedIndex>> {
        let url = self.index_url.clone();
        let bootstrap = self.bootstrap_test_source;
        let online = url.parse::<ureq::http::Uri>().ok().is_some_and(|uri| {
            matches!(uri.scheme_str(), Some("https" | "http")) && uri.host().is_some()
        });
        if !online && bootstrap.is_none() {
            return None;
        }
        Some(move || {
            let deadline = super::TARGET_CHECK_BUDGET;
            if let Some(test_source) = bootstrap {
                super::bootstrap_index::Source::select(test_source, deadline, |name| {
                    std::env::var_os(name)
                })
                .and_then(|source| source.fetch_index())
                .ok()
            } else {
                release_index::fetch_index(&url, deadline).ok()
            }
        })
    }

    pub(super) fn expected_bootstrap_archive(&self) -> Option<&str> {
        self.expected_bootstrap_archive.as_deref()
    }

    /// Records the command that can retry a setup download before setup fetches
    /// its shared release index. The raw transport details stay behind verbose
    /// mode because they diagnose a network path, not a corrupt release.
    pub fn set_download_context(&mut self, component: Component, verbose: bool) {
        self.retry_component = component;
        self.verbose = verbose;
    }

    /// Fetch the signed index once. A failure is about the document, not a
    /// single component, so setup must not plan any installation from it.
    pub fn ensure_index(&mut self) -> Result<(), String> {
        self.loaded_index().map(|_| ())
    }

    /// Returns the same signed index generation used for artifact planning.
    /// Fetching again could compare a floor from generation N+1 with assets
    /// already selected from generation N.
    pub(super) fn cloned_index(&mut self) -> Result<ReleaseIndex, String> {
        Ok(self.loaded_index()?.index.clone())
    }

    pub fn release_availability(
        &mut self,
        component: Component,
    ) -> Result<ReleaseAvailability, String> {
        let target = self.target;
        let mut needed = required_setup_assets(component, target);
        let index = self.loaded_index()?;
        let Some(entry) = index.components.get(component.label()) else {
            if component == Component::Mc {
                return Ok(ReleaseAvailability::DeclaredUnavailable {
                    message: super::text::MC_UNPUBLISHED_NOTE.to_string(),
                });
            }
            let missing_asset = needed
                .next()
                .map(|binary| format!("{}-{}.zip", binary, target.label()))
                .unwrap_or_else(|| component.label().to_string());
            return Ok(ReleaseAvailability::NotYetPublished {
                release_tag: "no published release".to_string(),
                missing_asset,
            });
        };
        let target_assets = if component == Component::Synapse
            && matches!(target, AlphaTarget::LinuxArm64 | AlphaTarget::WindowsArm64)
            && predates_synapse_arm_workers(entry)
        {
            None
        } else {
            entry.assets.get(target.label())
        };
        let missing =
            needed.find(|binary| !target_assets.is_some_and(|assets| assets.contains_key(*binary)));
        Ok(match missing {
            Some(MENU_BINARY) => {
                let version = entry.version.as_deref().unwrap_or(&entry.release);
                let missing_asset = format!("{MENU_BINARY}-{}.zip", target.label());
                ReleaseAvailability::DeclaredUnavailable {
                    message: format!("This CortexKit release ({version}) has no menu app for this computer (missing {missing_asset})."),
                }
            }
            Some(binary) => ReleaseAvailability::NotYetPublished {
                release_tag: entry.release.clone(),
                missing_asset: format!("{binary}-{}.zip", target.label()),
            },
            None if component == Component::AlfonsoDesktop => {
                super::desktop::listed_program(index, target).map_or_else(
                    |reason| ReleaseAvailability::Unresolvable { reason },
                    |_| ReleaseAvailability::Available,
                )
            }
            None => ReleaseAvailability::Available,
        })
    }

    pub(super) fn release_summary(
        &mut self,
        component: Component,
    ) -> Result<ComponentReleaseSummary, String> {
        let target = self.target;
        let index = self.loaded_index()?;
        let binaries = component_release_binaries_for_target(component, target, index);
        let entry = index
            .components
            .get(component.label())
            .ok_or_else(|| format!("no release is published for {component}"))?;
        let target_assets = entry
            .assets
            .get(target.label())
            .ok_or_else(|| format!("{component} has no {} release", target.label()))?;
        let assets = binaries
            .iter()
            .map(|binary| {
                target_assets
                    .get(*binary)
                    .map(|asset| (*binary, asset.bytes))
                    .ok_or_else(|| format!("{} has no {binary} asset", entry.release))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ComponentReleaseSummary {
            release: entry.release.clone(),
            target,
            assets,
        })
    }

    /// The digest of the release archive that holds one of a component's programs.
    pub(super) fn archive_digest(&mut self, component: Component, binary: &str) -> Option<String> {
        let target = self.target;
        let entry = self
            .loaded_index()
            .ok()?
            .components
            .get(component.label())?;
        Some(
            entry
                .assets
                .get(target.label())?
                .get(binary)?
                .sha256
                .clone(),
        )
    }

    /// Return the signed size of an auxiliary asset already named by a plan step.
    pub(super) fn asset_bytes(
        &mut self,
        component: Component,
        sha256: &str,
    ) -> Result<Option<u64>, String> {
        let target = self.target;
        let index = self.loaded_index()?;
        Ok(index
            .components
            .get(component.label())
            .and_then(|entry| entry.assets.get(target.label()))
            .and_then(|assets| {
                assets
                    .values()
                    .find(|asset| asset.sha256.eq_ignore_ascii_case(sha256))
                    .map(|asset| asset.bytes)
            }))
    }

    pub(super) fn auxiliary_addresses<'a>(
        &'a self,
        component: Component,
        name: &str,
        url: &'a str,
        sha256: &str,
    ) -> super::archive_source::Addresses<'a> {
        let alternate = self
            .observed_index()
            .and_then(|index| index.components.get(component.label()))
            .and_then(|entry| entry.assets.get(self.target.label()))
            .and_then(|assets| assets.get(name))
            .filter(|asset| asset.url == url && asset.sha256 == sha256)
            .and_then(|asset| asset.source_url.as_deref());
        super::archive_source::Addresses {
            primary: url,
            alternate,
        }
    }

    pub(super) fn loaded_index(&mut self) -> Result<&SignedIndex, String> {
        if self.index.is_none() {
            let index =
                release_index::fetch_index(&self.index_url, release_index::INSTALL_INDEX_DEADLINE);
            if let Err(IndexRefusal::Unreachable { reason, .. }) = &index {
                // Nothing more to find out if the download names the proxy already.
                if proxy::named_in(reason).is_none()
                    && super::download_clock::ClockWrong::from_downloader(reason).is_none()
                {
                    self.obstacle = inspected_network::find();
                }
            }
            self.index = Some(index);
        }
        match self.index.as_ref() {
            Some(Ok(index)) => Ok(index),
            Some(Err(IndexRefusal::Unreachable { reason, .. })) => {
                Err(self.network_index_error(reason))
            }
            Some(Err(refusal)) => Err(refusal.to_string()),
            None => unreachable!("index is inserted before this match"),
        }
    }

    pub(super) fn observed_index(&self) -> Option<&SignedIndex> {
        self.index.as_ref().and_then(|index| index.as_ref().ok())
    }

    fn network_index_error(&self, raw: &str) -> String {
        if let Some(message) = self.clock_problem(raw) {
            return message;
        }
        let retry = self.retry_component.label();
        let cause = proxy::explained(raw)
            .or_else(|| {
                let obstacle = self.obstacle.as_ref().filter(|found| found.stops())?;
                let (sentence, hint) = obstacle.message();
                Some(format!("{sentence} {hint}"))
            })
            .map_or_else(String::new, |cause| cause + " ");
        let message = format!(
            "could not reach CortexKit to download the release index (network error); nothing was installed. {cause}Retry: ck setup {retry}"
        );
        if self.verbose {
            format!("{message}\n{raw}")
        } else {
            message
        }
    }

    fn network_download_error(&self, binary: &str, raw: &str) -> String {
        if let Some(message) = self.clock_problem(raw) {
            return message;
        }
        let retry = self.retry_component.label();
        let cause = proxy::explained(raw).map_or_else(String::new, |cause| cause + " ");
        let message = format!(
            "could not reach GitHub to download {binary} (network error); nothing was installed. {cause}Retry: ck setup {retry}"
        );
        if self.verbose {
            format!("{message}\n{raw}")
        } else {
            message
        }
    }

    fn clock_problem(&self, raw: &str) -> Option<String> {
        let message = super::download_clock::ClockWrong::from_downloader(raw)?.sentence();
        super::presentation::log(raw);
        Some(if self.verbose {
            format!("{message}\n{raw}")
        } else {
            message
        })
    }

    fn lookup_asset(&mut self, component: Component, binary: &str) -> Result<IndexAsset, String> {
        let target = self.target;
        let index = self.loaded_index()?;
        index
            .components
            .get(local_mcp::release_component(component, binary).label())
            .and_then(|entry| entry.assets.get(target.label()))
            .and_then(|assets| assets.get(binary))
            .cloned()
            .ok_or_else(|| {
                format!(
                    "release-incomplete: no {binary}-{} asset for {component}",
                    target.label()
                )
            })
    }
}

/// A release asset downloaded, digest-verified, and extracted into a temp dir
/// that is removed on drop. `candidate` is the binary at the archive root.
pub(super) struct FetchedCandidate {
    temp: PathBuf,
    /// The verified download itself.
    pub(super) archive: PathBuf,
    pub(super) candidate: PathBuf,
    pub(super) archive_sha256: String,
    cuda_bundle: Option<cuda_bundle::Bundle>,
    pub(super) notices: Option<String>,
}

impl FetchedCandidate {
    /// An empty private folder to unpack `archive` in. Without one, the archive
    /// is downloaded into the same folder.
    fn workspace(binary: &str, archive: Option<&Path>) -> Result<Self, String> {
        // Two downloads can read the same clock value, so the counter keeps their
        // folders apart.
        static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let temp = upgrade_workspace::temporary_folder().join(format!(
            "ck-setup-{binary}-{}-{}-{sequence}",
            process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|error| format!("clock before Unix epoch: {error}"))?
                .as_nanos()
        ));
        file_modes::create_private_directory(&temp)?;
        Ok(Self {
            archive: archive.map_or_else(|| temp.join("archive.zip"), Path::to_owned),
            temp,
            candidate: PathBuf::new(),
            archive_sha256: String::new(),
            cuda_bundle: None,
            notices: None,
        })
    }
}

impl From<PreparedUpgradeAsset> for FetchedCandidate {
    fn from(program: PreparedUpgradeAsset) -> Self {
        Self {
            archive: program.archive(),
            temp: program.workspace,
            candidate: program.candidate,
            archive_sha256: program.archive_sha256,
            cuda_bundle: program.cuda_bundle,
            notices: program.notices,
        }
    }
}

impl Drop for FetchedCandidate {
    fn drop(&mut self) {
        upgrade_workspace::remove(&self.temp);
    }
}

impl ReleaseArtifactSource {
    pub(super) fn target(&self) -> AlphaTarget {
        self.target
    }

    /// The app's row in the release list for this computer.
    pub(super) fn lookup_app_asset(&mut self) -> Result<IndexAsset, String> {
        self.lookup_asset(Component::AlfonsoDesktop, Component::AlfonsoDesktop.label())
    }

    pub(super) fn prefetch_program(
        &mut self,
        component: Component,
        binary: &'static str,
        show_progress: bool,
    ) -> Result<&FetchedCandidate, String> {
        if !self
            .prefetched
            .get(&component)
            .is_some_and(|programs| programs.contains_key(binary))
        {
            let candidate = self.fetch_candidate_with_progress(component, binary, show_progress)?;
            self.prefetched
                .entry(component)
                .or_default()
                .insert(binary, candidate);
        }
        Ok(&self.prefetched[&component][binary])
    }

    pub(super) fn repair_recorded(
        &mut self,
        component: Component,
        binary: &str,
        destination: &Path,
        inventory: &mut Inventory,
    ) -> Result<PlacementDigests, String> {
        self.place_recorded(component, binary, destination, inventory, true)
    }

    pub(super) fn take_candidate(
        &mut self,
        component: Component,
        binary: &str,
    ) -> Result<FetchedCandidate, String> {
        let prefetched = self
            .prefetched
            .get_mut(&component)
            .and_then(|binaries| binaries.remove(binary));
        match prefetched {
            Some(candidate) => Ok(candidate),
            None => self.fetch_candidate(component, binary),
        }
    }

    /// Settings approval stages all parts in one transaction. If a part fails,
    /// the surviving parts can be staged again without fetching another copy.
    pub(super) fn keep_prefetched_for_restage(&mut self, keep: bool) {
        self.keep_prefetched = keep;
    }

    pub(super) fn fetch_candidate(
        &mut self,
        component: Component,
        binary: &str,
    ) -> Result<FetchedCandidate, String> {
        self.fetch_candidate_with_progress(component, binary, true)
    }

    fn fetch_candidate_with_progress(
        &mut self,
        component: Component,
        binary: &str,
        show_progress: bool,
    ) -> Result<FetchedCandidate, String> {
        let unpacked = upgrade_prefetch::take_unpacked(&self.lookup_asset(component, binary)?);
        if let Some(Ok(program)) = unpacked {
            return Ok(program.into());
        }
        let mut fetched = self.download_candidate(component, binary, show_progress, |_| Ok(()))?;
        self.unpack(component, binary, &mut fetched)?;
        Ok(fetched)
    }

    /// Unpack an archive that was downloaded and verified earlier. It stays
    /// where it is.
    pub(super) fn candidate_from(
        &mut self,
        component: Component,
        binary: &str,
        archive: &Path,
        archive_sha256: &str,
    ) -> Result<FetchedCandidate, String> {
        let mut fetched = FetchedCandidate::workspace(binary, Some(archive))?;
        fetched.archive_sha256 = archive_sha256.to_owned();
        self.unpack(component, binary, &mut fetched)?;
        Ok(fetched)
    }

    fn unpack(
        &mut self,
        component: Component,
        binary: &str,
        fetched: &mut FetchedCandidate,
    ) -> Result<(), String> {
        Self::unpack_with(self.target, &mut *self.runner, component, binary, fetched)
    }

    fn unpack_with(
        target: AlphaTarget,
        runner: &mut dyn super::runtime::CommandRunner,
        component: Component,
        binary: &str,
        fetched: &mut FetchedCandidate,
    ) -> Result<(), String> {
        let bundle = AppBundle::in_package(target, binary, &fetched.archive)
            .map_err(|error| format!("{binary}-{}.zip: {error}", target.label()))?;
        let binary_name = if component == Component::AlfonsoDesktop {
            super::desktop::PROGRAM.to_owned()
        } else {
            platform_binary(binary)
        };
        let archive_name = format!("{}-{}.zip", binary, target.label());
        let archive = fetched.archive.clone();
        let extracted = fetched.temp.join("extracted");
        let candidate = if let Some(bundle) = &bundle {
            #[cfg(unix)]
            file_modes::create_private_directory(&extracted)?;
            super::app_bundle::extract(&archive, &extracted, runner)?;
            fetched.notices = bundle.read_notices(&extracted)?;
            bundle.archive_executable(&extracted)
        } else if cuda_bundle::applies(component, target, binary) {
            let (cuda, notices) = cuda_bundle::Bundle::extract(&archive, &extracted, target)
                .map_err(|error| format!("could not extract {archive_name}: {error}"))?;
            fetched.cuda_bundle = Some(cuda);
            fetched.notices = notices;
            extracted.join(cuda_bundle::worker_file(target))
        } else {
            fetched.notices = super::release_zip::extract(&archive, &extracted, &binary_name)
                .map_err(|error| format!("could not extract {}: {error}", archive.display()))?;
            extracted.join(&binary_name)
        };
        if !candidate.is_file() {
            return Err(format!(
                "{archive_name} did not contain {binary_name} at its archive root"
            ));
        }
        // The binary is executed after placement whatever mode the archive gave it.
        // File modes aren't part of an app bundle's signature.
        file_modes::set_new_file_mode(&candidate, 0o755)?;
        #[cfg(not(target_os = "macos"))]
        if component == Component::AlfonsoDesktop {
            super::desktop::validate_helpers(&candidate)?;
        }
        fetched.candidate = candidate;
        // Only the app's archive is kept for later. One that isn't in this
        // folder was kept before.
        if component != Component::AlfonsoDesktop && archive.starts_with(&fetched.temp) {
            let _ = fs::remove_file(&archive);
        }
        Ok(())
    }
}

impl ArtifactSource for ReleaseArtifactSource {
    fn release_binaries(&mut self, component: Component) -> Result<Vec<&'static str>, String> {
        let target = self.target;
        let index = self.loaded_index()?;
        Ok(component_release_binaries_for_target(
            component, target, index,
        ))
    }

    fn store_formats(
        &mut self,
        component: Component,
    ) -> Result<super::release_stores::StoreFormats, String> {
        Ok(self
            .loaded_index()?
            .data_formats_for(component)
            .transpose()?
            .and_then(|formats| formats.stores)
            .unwrap_or_default())
    }

    fn named_formats(
        &mut self,
        component: Component,
    ) -> Result<super::release_stores::NamedFormats, String> {
        Ok(self
            .loaded_index()?
            .data_formats_for(component)
            .transpose()?
            .unwrap_or_default()
            .named)
    }

    fn install(
        &mut self,
        component: Component,
        binary: &str,
        destination: &Path,
    ) -> Result<PlacementDigests, String> {
        let binary_name = platform_binary(binary);
        if AppBundle::for_release(self.target, binary).is_some() {
            return Err("internal: macOS app bundles are placed with install_recorded".into());
        }
        if cuda_bundle::applies(component, self.target, binary) {
            return Err("CUDA bundle placement requires an install transaction".into());
        }
        let fetched = self.take_candidate(component, binary)?;
        let candidate = fetched.candidate.clone();
        let parent = destination.parent().ok_or_else(|| {
            format!(
                "managed binary destination {} has no parent",
                destination.display()
            )
        })?;
        file_modes::ensure_owned_directory(parent, 0o755)?;
        let temporary = destination.with_extension("setup.tmp");
        file_modes::copy_file_with_mode(&candidate, &temporary, 0o755).map_err(|error| {
            format!(
                "could not place {binary_name} at {}: {error}",
                destination.display()
            )
        })?;
        fs::rename(&temporary, destination).map_err(|error| {
            format!(
                "could not replace managed binary {}: {error}",
                destination.display()
            )
        })?;
        let binary_sha256 = digest_file(destination)?;
        Ok(PlacementDigests {
            binary_sha256,
            archive_sha256: fetched.archive_sha256.clone(),
        })
    }

    /// The ownership record can be lost while the binary stays: a bootstrap
    /// re-run before 0.17.25 rewrote the manifest wholesale. Bytes are the
    /// only proof left, so the release is fetched and compared byte for byte
    /// with what is on disk; identical adopts, anything else keeps the refusal
    /// because a binary that is not the release's cannot be called managed.
    fn adopt_if_identical(
        &mut self,
        component: Component,
        binary: &str,
        destination: &Path,
    ) -> Result<Option<PlacementDigests>, String> {
        let owned;
        let fetched = if self.keep_prefetched
            && self
                .prefetched
                .get(&component)
                .is_some_and(|programs| programs.contains_key(binary))
        {
            &self.prefetched[&component][binary]
        } else {
            owned = self.take_candidate(component, binary)?;
            &owned
        };
        // Matching the worker alone does not establish ownership of its bundle.
        if fetched
            .cuda_bundle
            .as_ref()
            .is_some_and(cuda_bundle::Bundle::has_side_files)
        {
            return Err(super::text::unowned_binary_refusal(destination));
        }
        let on_disk = digest_file(destination)?;
        if digest_file(&fetched.candidate)? != on_disk {
            return Ok(None);
        }
        // The same program in another form isn't the release: macOS refuses a
        // program that was taken out of its app.
        if !super::app_bundle::same_form(destination, &fetched.candidate, binary)? {
            return Ok(None);
        }
        Ok(Some(PlacementDigests {
            binary_sha256: on_disk,
            archive_sha256: fetched.archive_sha256.clone(),
        }))
    }

    fn acceptance(&mut self, component: Component, binary: &str) -> Result<Acceptance, String> {
        let asset = self.lookup_asset(component, binary)?;
        Ok(match asset.reports {
            _ if digest_only_binary(binary) => Acceptance::DigestOnly,
            Some(reports) => Acceptance::Reports(reports),
            None => Acceptance::RunsAndReports,
        })
    }

    fn verify(&mut self, destination: &Path, acceptance: &Acceptance) -> Result<(), String> {
        #[cfg(feature = "test-support")]
        if std::env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some() {
            return Ok(());
        }
        verify_acceptance(destination, acceptance)
    }

    fn install_recorded(
        &mut self,
        component: Component,
        binary: &str,
        destination: &Path,
        inventory: &mut Inventory,
    ) -> Result<PlacementDigests, String> {
        self.place_recorded(component, binary, destination, inventory, false)
    }
}

impl ReleaseArtifactSource {
    fn place_recorded(
        &mut self,
        component: Component,
        binary: &str,
        destination: &Path,
        inventory: &mut Inventory,
        repair: bool,
    ) -> Result<PlacementDigests, String> {
        let notices_path = super::release_notices::path(
            inventory
                .manifest()
                .parent()
                .ok_or("installer manifest has no parent")?,
            component,
            binary,
        )?;
        if inventory.transaction_is_open() {
            let owned;
            let fetched = if self.keep_prefetched
                && self
                    .prefetched
                    .get(&component)
                    .is_some_and(|programs| programs.contains_key(binary))
            {
                &self.prefetched[&component][binary]
            } else {
                owned = self.take_candidate(component, binary)?;
                &owned
            };
            let binary_sha256 = digest_file(&fetched.candidate)?;
            super::app_bundle::check_place(destination, &fetched.candidate, binary, inventory)?;
            let transaction = inventory
                .transaction()
                .ok_or("release placement requires an install transaction")?;
            #[cfg(unix)]
            if let Some(kind) = AppBundle::for_release(self.target, binary) {
                let staged = kind
                    .containing_bundle(&fetched.candidate)
                    .ok_or("download did not contain the expected app bundle")?;
                let bundle = kind
                    .containing_bundle(destination)
                    .ok_or("managed executable path is not inside its app bundle")?;
                super::install_journal::bundle::place(
                    transaction.journal(),
                    bundle,
                    staged,
                    &mut self.runner,
                )?;
                super::release_notices::place(
                    transaction,
                    &notices_path,
                    fetched.notices.as_deref(),
                )?;
                return Ok(PlacementDigests {
                    binary_sha256,
                    archive_sha256: fetched.archive_sha256.clone(),
                });
            }
            #[cfg(unix)]
            let app = transaction.prepare_module_app(
                destination,
                &fetched.candidate,
                &mut self.runner,
            )?;
            #[cfg(not(unix))]
            let app: Option<()> = None;
            match app {
                #[cfg(unix)]
                Some(app) => transaction.place_module_app(&app, &mut self.runner)?,
                _ => transaction.replace(destination, &fetched.candidate)?,
            }
            #[cfg(feature = "test-support")]
            super::install_journal::crash_hook("program-placed-before-notices");
            super::release_notices::place(transaction, &notices_path, fetched.notices.as_deref())?;
            if let Some(bundle) = &fetched.cuda_bundle {
                if repair {
                    bundle.repair(destination, &fetched.candidate, inventory)?;
                } else {
                    bundle.place(destination, &fetched.candidate, inventory)?;
                }
            }
            return Ok(PlacementDigests {
                binary_sha256,
                archive_sha256: fetched.archive_sha256.clone(),
            });
        }
        Err("release placement requires an install transaction".into())
    }
}

pub fn component_binaries(component: Component) -> &'static [&'static str] {
    component_binaries_for_target(component, host_alpha_target())
}

/// The binary the daemon spawns for a module. Target-independent by name:
/// what varies per target is the sidecar set beside it, never the program.
/// Core is not a module the daemon spawns, so it has no program here.
///
/// This is the name the configuration writer records, so it must be the
/// first managed binary on every target that carries the component at all
/// — `module_program_leads_every_target_set` pins that against the
/// per-target table. Two tables encoding one fact drift unless a test binds
/// them; that test is what makes a second table admissible.
pub fn module_program(component: Component) -> Option<&'static str> {
    match component {
        Component::Core | Component::Account | Component::AlfonsoDesktop => None,
        Component::Aft => Some("ck-aft"),
        Component::Mc => Some("ck-mc"),
        Component::Insula => Some("ck-insula"),
        Component::Claustrum => Some("ck-claustrum"),
        Component::Synapse => Some("ck-synapse"),
        Component::Fusiform => Some("ck-fusiform"),
        Component::Cingulate => Some("ck-cingulate"),
        Component::Entorhinal => Some("ck-entorhinal"),
        Component::Astrocyte => Some("ck-astrocyte"),
        Component::Striatum => Some("ck-striatum"),
        Component::Broca => Some("ck-broca"),
        Component::Cerebellum => Some("ck-cerebellum"),
        Component::Plexus => Some("ck-plexus"),
        Component::Basal => Some("ck-basal"),
        Component::Callosum => Some("ck-callosum"),
        Component::Thalamus => Some("ck-thalamus-harness"),
        Component::Prefrontal => Some("ck-prefrontal"),
        Component::Occipital => Some("ck-occipital"),
        Component::Colliculus => Some("ck-colliculus"),
        Component::Engram => Some("ck-engram"),
        Component::Motor => Some("ck-motor"),
        Component::Wernicke => Some("ck-wernicke"),
    }
}

const SUPERVISED_MODULE_IDS: &[(&str, &str)] = &[
    // Core has supervised companions, but the daemon itself is not a module.
    ("ck-subc-mcp", "subc-mcp"),
    (local_mcp::ADAPTER, local_mcp::MODULE),
    ("ck-bus", "ckbus"),
    ("ck-aft", "aft"),
    ("ck-mc", "magic-context"),
    ("ck-insula", "insula"),
    ("ck-claustrum", "claustrum"),
    ("ck-synapse", "synapse"),
    ("ck-fusiform", "fusiform"),
    ("ck-cingulate", "cingulate"),
    ("ck-entorhinal", "entorhinal"),
    ("ck-astrocyte", "astrocyte"),
    ("ck-striatum", "striatum"),
    ("ck-broca", "broca"),
    ("ck-cerebellum", "cerebellum"),
    ("ck-plexus", "plexus"),
    ("ck-basal", "basal"),
    ("ck-callosum", "callosum"),
    ("ck-thalamus-harness", "thalamus-harness"),
    ("ck-prefrontal", "prefrontal"),
    ("ck-occipital", "occipital"),
    ("ck-colliculus", "colliculus"),
    ("ck-engram", "engram"),
    ("ck-motor", "motor"),
    ("ck-wernicke", "wernicke"),
];

/// Returns the managed program names and their corresponding daemon supervisor IDs.
pub fn supervised_module_ids() -> &'static [(&'static str, &'static str)] {
    SUPERVISED_MODULE_IDS
}

/// Maps managed program binaries to daemon supervisor ids. Sidecar binaries
/// deliberately have no row and therefore never trigger a module restart.
pub fn supervised_module_id(binary: &str) -> Option<&'static str> {
    SUPERVISED_MODULE_IDS
        .iter()
        .find_map(|(program, module_id)| (*program == binary).then_some(*module_id))
}

pub(super) fn component_needs(component: Component) -> &'static [Component] {
    use Component::*;
    match component {
        Core => &[],
        Aft | Mc | Insula | Claustrum | Synapse | Fusiform | Cingulate => &[Core],
        Account => &[Claustrum],
        Entorhinal => &[Core, Claustrum],
        Astrocyte | Striatum => &[Core, Claustrum, Fusiform],
        // Model Runner asks routing for an account before every run.
        Broca => &[Core, Claustrum, Fusiform, Striatum],
        Cerebellum => &[Core, Claustrum, Cingulate, Entorhinal],
        Plexus => &[Claustrum, Entorhinal],
        Basal => &[Core, Cingulate, Entorhinal],
        Callosum | Thalamus => &[Core, Claustrum],
        Colliculus => &[Core, Striatum, Claustrum, Fusiform],
        Motor => &[Core, Account],
        Wernicke => &[Prefrontal, Claustrum],
        Prefrontal | Occipital | Engram | AlfonsoDesktop => &[Core],
    }
}

/// Returns the picks and all their transitive needs in installation order.
pub(super) fn needs_closure(picks: impl IntoIterator<Item = Component>) -> BTreeSet<Component> {
    let mut selected = BTreeSet::new();
    let mut pending = picks.into_iter().collect::<Vec<_>>();
    while let Some(component) = pending.pop() {
        if selected.insert(component) {
            pending.extend_from_slice(component_needs(component));
        }
    }
    selected
}

pub(super) fn has_checklist_build(component: Component, target: AlphaTarget) -> bool {
    !component_binaries_for_target(component, target).is_empty()
}

fn predates_synapse_arm_workers(entry: &IndexComponent) -> bool {
    let first = semver::Version::parse("0.1.0-alpha.3").expect("valid Synapse release version");
    std::iter::once(entry.release.as_str())
        .chain(entry.version.as_deref())
        .find_map(|value| {
            let value = value.strip_prefix("synapse-").unwrap_or(value);
            semver::Version::parse(value.strip_prefix('v').unwrap_or(value)).ok()
        })
        .is_some_and(|version| version < first)
}

pub(super) const NATIVE_HOST: &str = "ck-cerebellum-native-host";
pub(super) const CEREBELLUM_PIM: &str = "ck-cerebellum-pim";
pub(super) const CEREBELLUM_FDA: &str = "ck-cerebellum-fda";
const DESKTOP_BINARIES: &[&str] = &[Component::AlfonsoDesktop.label()];
pub(super) const MENU_BINARY: &str = "ck-menu";
const CORE_WITH_MENU: &[&str] = &[
    "ck-subc",
    "ck-subc-mcp",
    "ck-script-runner-bun",
    "ck-script-runner-python",
    "ck-nats-engine",
    "ck-nats-server",
    "ck-bus",
    MENU_BINARY,
];

pub(super) fn digest_only_binary(binary: &str) -> bool {
    matches!(binary, NATIVE_HOST | CEREBELLUM_PIM | CEREBELLUM_FDA)
        || binary == Component::AlfonsoDesktop.label()
}

pub(super) fn is_new_component_module(component: Component, binary: &str) -> bool {
    component.is_installed_by_module_program() && module_program(component) == Some(binary)
}

fn extra_required_assets(component: Component, target: AlphaTarget) -> &'static [&'static str] {
    match (component, target) {
        (Component::Cerebellum, target) if target.is_macos() => &[super::apply::extension::ASSET],
        (Component::Plexus, _) => &[super::plexus_catalog::ASSET],
        _ => &[],
    }
}

pub(super) fn required_setup_assets(
    component: Component,
    target: AlphaTarget,
) -> impl Iterator<Item = &'static str> {
    setup_binaries_for_target(component, target)
        .iter()
        .chain(extra_required_assets(component, target))
        .copied()
}

/// Programs a target may ship beside its component's required programs. Their
/// absence from a release asset map is supported and never makes that release
/// incomplete.
pub fn component_optional_binaries_for_target(
    component: Component,
    target: AlphaTarget,
) -> &'static [&'static str] {
    match (component, target) {
        (Component::Cerebellum, AlphaTarget::DarwinArm64 | AlphaTarget::DarwinX64) => {
            &[CEREBELLUM_PIM, CEREBELLUM_FDA]
        }
        // Releases for these systems began without the Chrome native host.
        (
            Component::Cerebellum,
            AlphaTarget::LinuxX64
            | AlphaTarget::LinuxArm64
            | AlphaTarget::WindowsX64
            | AlphaTarget::WindowsArm64,
        ) => &[NATIVE_HOST],
        _ => &[],
    }
}

/// One system may require a program that another only offers, so a program that
/// this computer requires is never optional here.
pub(super) fn is_optional_companion(component: Component, binary: &str) -> bool {
    !component_binaries(component).contains(&binary)
        && AlphaTarget::ALL.into_iter().any(|target| {
            component_optional_binaries_for_target(component, target).contains(&binary)
        })
}

pub(super) fn component_release_binaries_for_target(
    component: Component,
    target: AlphaTarget,
    index: &ReleaseIndex,
) -> Vec<&'static str> {
    let listed = index
        .components
        .get(component.label())
        .and_then(|entry| entry.assets.get(target.label()));
    setup_binaries_for_target(component, target)
        .iter()
        .copied()
        .chain(
            component_optional_binaries_for_target(component, target)
                .iter()
                .copied()
                .filter(|binary| listed.is_some_and(|assets| assets.contains_key(*binary))),
        )
        .collect()
}

/// Release asset sets are data, not filesystem discovery, so setup never loses
/// a synapse worker merely because a different worker happens to be installed.
///
/// The one exception is the Local AI Engine's program for NVIDIA cards, which
/// belongs to the set only on a computer with NVIDIA's driver. Everything that
/// counts, downloads or misses programs reads this set and so agrees on it.
pub fn component_binaries_for_target(
    component: Component,
    target: AlphaTarget,
) -> &'static [&'static str] {
    match (component, target) {
        // The unconditional set also supplies names to the command dispatcher.
        // The menu is a desktop companion, not a module command.
        (Component::Core, _) => CORE_WITH_MENU
            .strip_suffix(&[MENU_BINARY])
            .expect("menu is the final Core binary"),
        // The managed name is the daemon-placed name (`ck-aft`), not the
        // crate's own binary name: the spec inventory, `ck upgrade`, and the
        // release inventory gate all key on it, so setup must too or an
        // installed aft is never upgradable.
        (Component::Aft, _) => &["ck-aft"],
        (Component::Mc, _) => &["ck-mc"],
        (Component::Insula, _) => &["ck-insula"],
        (Component::Claustrum, _) => &["ck-claustrum", "ck-auth"],
        (Component::Account, _) => &["ck-account"],
        // The macOS release ships the direct Apple Neural Engine worker. The
        // retired CoreML launcher and its Swift executable are not release assets.
        (Component::Synapse, AlphaTarget::DarwinArm64) => &[
            "ck-synapse",
            "ck-synapse-worker-ane-direct",
            "ck-synapse-worker-llama",
        ],
        (Component::Synapse, AlphaTarget::DarwinX64) => &["ck-synapse", "ck-synapse-worker-llama"],
        (Component::Synapse, _)
            if cuda_bundle::applies(component, target, cuda_bundle::WORKER)
                && nvidia_driver::present() =>
        {
            &[
                "ck-synapse",
                "ck-synapse-worker-llama",
                cuda_bundle::WORKER,
                "ck-synapse-worker-vulkan",
            ]
        }
        // Windows Arm releases have no program for NVIDIA cards at all.
        (Component::Synapse, _) => &[
            "ck-synapse",
            "ck-synapse-worker-llama",
            "ck-synapse-worker-vulkan",
        ],
        (Component::Fusiform, _) => &["ck-fusiform", "ck-models"],
        (Component::Cingulate, _) => &["ck-cingulate"],
        (Component::Entorhinal, _) => &["ck-entorhinal"],
        (Component::Astrocyte, _) => &["ck-astrocyte"],
        (Component::Striatum, _) => &["ck-striatum"],
        (Component::Broca, _) => &["ck-broca", "broca-session"],
        (Component::Cerebellum, AlphaTarget::DarwinArm64 | AlphaTarget::DarwinX64) => {
            &["ck-cerebellum", NATIVE_HOST]
        }
        // Linux and Windows releases may also carry the Chrome native host and
        // the extension; see `component_optional_binaries_for_target`.
        (
            Component::Cerebellum,
            AlphaTarget::LinuxX64
            | AlphaTarget::LinuxArm64
            | AlphaTarget::WindowsX64
            | AlphaTarget::WindowsArm64,
        ) => &["ck-cerebellum"],
        (Component::Plexus, _) => &["ck-plexus", "ck-plexus-admin"],
        (Component::Basal, _) => &["ck-basal", "ck-basal-worker"],
        (Component::Callosum, _) => &["ck-callosum"],
        (Component::Thalamus, _) => &["ck-thalamus-harness"],
        (Component::Prefrontal, _) => &["ck-prefrontal"],
        (Component::Occipital, _) => &["ck-occipital"],
        (Component::Colliculus, _) => &["ck-colliculus"],
        (Component::Engram, _) => &["ck-engram"],
        (Component::Motor, _) => &["ck-motor"],
        (Component::Wernicke, _) => &["ck-wernicke"],
        (Component::AlfonsoDesktop, _) => DESKTOP_BINARIES,
    }
}

pub(super) fn setup_binaries_for_target(
    component: Component,
    target: AlphaTarget,
) -> &'static [&'static str] {
    setup_binaries_for_session(component, target, desktop_session::current())
}

fn setup_binaries_for_session(
    component: Component,
    target: AlphaTarget,
    session: DesktopSession,
) -> &'static [&'static str] {
    if component == Component::Core && session == DesktopSession::Ready {
        CORE_WITH_MENU
    } else {
        component_binaries_for_target(component, target)
    }
}

pub fn component_binary_paths(
    component: Component,
    binary_home: &Path,
    inventory: &Inventory,
) -> Vec<std::path::PathBuf> {
    component_binaries(component)
        .iter()
        .map(|binary| installed_binary_path(binary_home, binary, inventory))
        .collect()
}

pub(super) fn desired_binary_path(binary_home: &Path, binary: &str) -> PathBuf {
    if binary == Component::AlfonsoDesktop.label() {
        if let Ok(place) = super::desktop::Place::placement_default() {
            return place.app;
        }
    }
    if cfg!(target_os = "macos") {
        if let Some(bundle) = AppBundle::for_release(AlphaTarget::DarwinArm64, binary) {
            return bundle.destination(binary_home);
        }
    }
    binary_home.join(platform_binary(binary))
}

/// Where a program is now. On a Mac, Alfonso stays in the home folder's Applications, where
/// earlier versions put it, until a new version moves it, so its receipt says where it is.
pub(super) fn installed_binary_path(
    binary_home: &Path,
    binary: &str,
    inventory: &Inventory,
) -> PathBuf {
    if binary == Component::AlfonsoDesktop.label() {
        if let Ok(place) = super::desktop::Place::installed(inventory) {
            return place.app;
        }
    }
    let desired = desired_binary_path(binary_home, binary);
    if cfg!(target_os = "macos") && binary == "ck-subc" && !desired.is_file() {
        return binary_home.join("ck-subc");
    }
    desired
}

/// Whether `component` is installed: every required binary is on disk and
/// owned by the inventory under either kind. The menu is not required for Core
/// to be installed; setup can add it separately. A binary `ck upgrade` placed
/// (`binary-placement`) is as installed as one setup placed; the two writers
/// disagreeing here made `ck setup claustrum` on an upgraded machine plan a
/// core reinstall it then refused. The Local AI Engine likewise counts as
/// installed without its program for NVIDIA cards, because the driver can
/// arrive long after the engine; `partial_install` finds what to add.
pub fn is_installed(component: Component, binary_home: &Path, inventory: &Inventory) -> bool {
    component_is_owned(component, binary_home, inventory)
        && component_binaries(component)
            .iter()
            .filter(|binary| !cuda_bundle::is_worker(component, binary))
            .all(|binary| desired_binary_is_owned(binary_home, binary, inventory))
}

pub(super) fn is_setup_installed(
    component: Component,
    binary_home: &Path,
    inventory: &Inventory,
) -> bool {
    is_setup_installed_for_session(
        component,
        binary_home,
        inventory,
        desktop_session::current(),
    )
}

fn is_setup_installed_for_session(
    component: Component,
    binary_home: &Path,
    inventory: &Inventory,
    session: DesktopSession,
) -> bool {
    is_installed(component, binary_home, inventory)
        && (component != Component::Core
            || session != DesktopSession::Ready
            || desired_binary_is_owned(binary_home, MENU_BINARY, inventory))
}

pub(super) fn desired_binary_is_owned(
    binary_home: &Path,
    binary: &str,
    inventory: &Inventory,
) -> bool {
    let path = if binary == Component::AlfonsoDesktop.label() {
        installed_binary_path(binary_home, binary, inventory)
    } else {
        desired_binary_path(binary_home, binary)
    };
    path.is_file()
        && OWNED_BINARY_KINDS
            .iter()
            .any(|kind| inventory.owns_path(kind, &path))
}

pub(super) fn installation_binary_paths(component: Component, binary_home: &Path) -> Vec<PathBuf> {
    component_binaries(component)
        .iter()
        .map(|binary| desired_binary_path(binary_home, binary))
        .collect()
}

/// Whether a module whose programs only work as a pair has some of them on disk,
/// for a caller that knows that they aren't all there. With none on disk, such as
/// after an uninstall, which keeps the settings, no old program is left that a new
/// one could break.
pub(super) fn is_half_a_pair(
    component: Component,
    binary_home: &Path,
    registered: bool,
    inventory: &Inventory,
) -> bool {
    let paths = installation_binary_paths(component, binary_home);
    component.stops_before_upgrade()
        && paths.iter().any(|path| fs::symlink_metadata(path).is_ok())
        && (registered
            || paths.iter().any(|path| {
                OWNED_BINARY_KINDS
                    .iter()
                    .any(|kind| inventory.owns_path(kind, path))
            }))
}

/// Every destination a component removal may own, including companions that
/// the current release no longer publishes.
pub(super) fn removal_binary_paths(
    component: Component,
    binary_home: &Path,
    inventory: &Inventory,
) -> Result<Vec<PathBuf>, String> {
    let mut paths: Vec<_> = component_binaries(component)
        .iter()
        .chain(component_optional_binaries_for_target(
            component,
            host_alpha_target(),
        ))
        .map(|&binary| {
            if binary == Component::AlfonsoDesktop.label() {
                installed_binary_path(binary_home, binary, inventory)
            } else {
                desired_binary_path(binary_home, binary)
            }
        })
        .collect();
    if component == Component::Synapse {
        // Also without the driver: it may have been there when setup ran.
        paths.extend(cuda_bundle::installed_files(
            binary_home,
            host_alpha_target(),
            inventory,
        )?);
        let mut seen = BTreeSet::new();
        paths.retain(|path| seen.insert(path.clone()));
    }
    if component == Component::Plexus {
        paths.extend(local_mcp::paths(binary_home, host_alpha_target()));
    }
    Ok(paths)
}

pub(super) fn partial_install(
    component: Component,
    binary_home: &Path,
    inventory: &Inventory,
    index: &ReleaseIndex,
    target: AlphaTarget,
) -> Option<(Vec<&'static str>, bool)> {
    if !matches!(
        component,
        Component::Core
            | Component::Fusiform
            | Component::Broca
            | Component::Cerebellum
            | Component::Plexus
            | Component::Synapse
    ) {
        return None;
    }
    // Only the program for NVIDIA cards can be added to an installed engine.
    // One that lacks anything else is installed anew.
    if component == Component::Synapse && !is_installed(component, binary_home, inventory) {
        return None;
    }
    let binaries = component_release_binaries_for_target(component, target, index);
    let (program, commands) = binaries.split_first()?;
    let path = installed_binary_path(binary_home, program, inventory);
    if !path.is_file() {
        return None;
    }
    let row = OWNED_BINARY_KINDS
        .iter()
        .find_map(|kind| inventory.entry_for_path(kind, &path))?;
    let missing_commands = commands
        .iter()
        .copied()
        .filter(|binary| component != Component::Core || is_later_companion(component, binary))
        .filter(|binary| {
            let path = installed_binary_path(binary_home, binary, inventory);
            (matches!(component, Component::Core | Component::Synapse) && !path.is_file())
                || !OWNED_BINARY_KINDS
                    .iter()
                    .any(|kind| inventory.owns_path(kind, &path))
        })
        .collect::<Vec<_>>();
    // An optional companion left by an earlier release is also a partial
    // installation when the selected release no longer lists it. Returning a
    // partial plan lets setup remove it in the same component transaction.
    let has_retired_companion = component_optional_binaries_for_target(component, target)
        .iter()
        .filter(|binary| !binaries.contains(binary))
        .any(|binary| {
            let path = installed_binary_path(binary_home, binary, inventory);
            fs::symlink_metadata(&path).is_ok()
                || OWNED_BINARY_KINDS
                    .iter()
                    .any(|kind| inventory.owns_path(kind, &path))
        });
    if missing_commands.is_empty() && !has_retired_companion {
        return None;
    }
    let release = index
        .components
        .get(component.label())
        .and_then(|entry| entry.assets.get(target.label()))
        .and_then(|assets| assets.get(*program));
    let same_release = component == Component::Core
        || release.is_some_and(|asset| {
            row.get("archive_sha256").and_then(Value::as_str) == Some(asset.sha256.as_str())
        });
    Some((missing_commands, same_release))
}

pub(super) fn observe_unowned_binaries(
    component: Component,
    binary_home: &Path,
    inventory: &Inventory,
    index: &ReleaseIndex,
    target: AlphaTarget,
) -> Vec<UnownedBinary> {
    let entry = index.components.get(component.label());
    if component == Component::AlfonsoDesktop {
        // The app is more than its main program: look at everything setup
        // would place, and never run any of it for a version.
        let occupied = super::desktop::Place::placement_default()
            .and_then(|place| place.occupied(Some(inventory)))
            .ok()
            .flatten();
        return occupied
            .into_iter()
            .map(|path| UnownedBinary {
                path,
                version: None,
                release_version: entry.and_then(|entry| entry.version.clone()),
            })
            .collect();
    }
    let binaries = setup_binaries_for_target(component, target)
        .iter()
        .copied()
        .chain(
            component_optional_binaries_for_target(component, target)
                .iter()
                .copied(),
        )
        .collect::<Vec<_>>();
    unowned_binary_paths(&binaries, binary_home, inventory)
        .into_iter()
        .map(|(binary, path)| {
            let release_version = entry.and_then(|entry| {
                entry
                    .assets
                    .get(target.label())
                    .and_then(|assets| assets.get(binary))
                    .and_then(|asset| asset.reports.clone())
                    .or_else(|| entry.version.clone())
            });
            UnownedBinary {
                version: if digest_only_binary(binary)
                    || binary == "ck-bus"
                    || (component == Component::Account && !is_real_file(&path))
                {
                    None
                } else {
                    observed_binary_version(&path)
                },
                path,
                release_version,
            }
        })
        .collect()
}

/// Ownership checks use directory entries, including broken symlinks. An
/// upgrade must refuse an unowned destination without executing that binary.
pub(super) fn unowned_binary_paths<'a>(
    binaries: &'a [&'a str],
    binary_home: &Path,
    inventory: &Inventory,
) -> Vec<(&'a str, PathBuf)> {
    binaries
        .iter()
        .filter_map(|&binary| {
            let path = installed_binary_path(binary_home, binary, inventory);
            (fs::symlink_metadata(&path).is_ok()
                && !OWNED_BINARY_KINDS
                    .iter()
                    .any(|kind| inventory.owns_path(kind, &path)))
            .then_some((binary, path))
        })
        .collect()
}

pub(super) fn observed_binary_version(path: &Path) -> Option<String> {
    // The caller found this path and nothing here has verified what is at it,
    // so it gets the bound an unowned binary gets.
    let output = run_probe_tolerating_text_busy(path, "--version", ProbeSubject::Unowned).ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .map(|token| token.trim_start_matches('v'))
        .find(|token| CoreVersion::from_release(token).is_ok() || token.starts_with("ck-mc-"))
        .map(ToOwned::to_owned)
}

fn is_real_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
}

/// The inventory kinds under which a managed binary is owned. Setup records
/// `managed-binary`; the bootstrap installers and `ck upgrade` record
/// `binary-placement`. Upgrade discovery and the roster must agree on this
/// list or a machine upgraded once reads as having nothing installed — which
/// is what the macOS drive showed when the roster counted one kind and the
/// owned set counted both.
pub const OWNED_BINARY_KINDS: [&str; 2] = ["managed-binary", "binary-placement"];

/// The current location of `ck`, followed by the older location Setup accepts.
pub(crate) fn ck_candidates(root: &Path) -> [PathBuf; 2] {
    [
        super::install_journal::bootstrap::destination(root),
        root.join("bin").join(platform_binary("ck")),
    ]
}

/// Every binary path the inventory owns under either kind.
pub fn owned_binary_paths(inventory: &Inventory) -> Vec<PathBuf> {
    OWNED_BINARY_KINDS
        .iter()
        .flat_map(|kind| inventory.paths_for_kind(kind))
        .collect()
}

/// Companions added after the original component release are not prerequisites
/// for recognizing an older installation. Setup still requires the companions
/// that belong on the current host.
pub(super) fn is_later_companion(component: Component, binary: &str) -> bool {
    (component == Component::Core
        && matches!(
            binary,
            "ck-script-runner-bun"
                | "ck-script-runner-python"
                | "ck-nats-engine"
                | "ck-nats-server"
                | "ck-bus"
                | MENU_BINARY
        ))
        || is_optional_companion(component, binary)
        || cuda_bundle::is_worker(component, binary)
        || local_mcp::is_program(component, binary)
}

/// Whether the original binaries of `component` are on disk and inventory-owned.
/// An older Core remains upgradable before its new runner companion is installed.
pub fn component_is_owned(component: Component, binary_home: &Path, inventory: &Inventory) -> bool {
    let paths = component_binaries(component)
        .iter()
        .filter(|binary| !is_later_companion(component, binary))
        .map(|binary| installed_binary_path(binary_home, binary, inventory))
        .collect::<Vec<_>>();
    // A component with no binaries on this target (MC on Windows) has nothing
    // to own, and `all` over nothing is true; it must read as not installed.
    !paths.is_empty()
        && paths.iter().all(|path| {
            path.is_file()
                && (component != Component::Account || is_real_file(path))
                && OWNED_BINARY_KINDS
                    .iter()
                    .any(|kind| inventory.owns_path(kind, path))
        })
}

pub fn installed_components(inventory: &Inventory) -> Vec<Component> {
    let binary_homes = owned_binary_paths(inventory)
        .into_iter()
        .filter_map(|path| {
            if cfg!(target_os = "macos") && super::daemon_bundle::containing_bundle(&path).is_some()
            {
                super::daemon_bundle::binary_home(&path).ok()
            } else {
                path.parent().map(Path::to_path_buf)
            }
        })
        .collect::<BTreeSet<_>>();
    Component::ALL
        .into_iter()
        .filter(|component| {
            binary_homes
                .iter()
                .any(|binary_home| component_is_owned(*component, binary_home, inventory))
        })
        .collect()
}

/// Builds the upgrade ladder directly from installed components and their
/// host-target binary sets.
pub fn upgrade_roster(
    installed: impl IntoIterator<Item = Component>,
) -> Vec<super::model::UpgradeTarget> {
    upgrade_roster_for_session(installed, desktop_session::current())
}

/// The names of all programs and files that an update can replace.
pub(super) fn upgrade_labels() -> Vec<&'static str> {
    upgrade_roster_for_session(Component::ALL, DesktopSession::Ready)
        .into_iter()
        .map(|target| target.label())
        .collect()
}

fn upgrade_roster_for_session(
    installed: impl IntoIterator<Item = Component>,
    session: DesktopSession,
) -> Vec<super::model::UpgradeTarget> {
    use super::model::UpgradeTarget;

    let installed = installed.into_iter().collect::<BTreeSet<_>>();
    let mut roster = Vec::new();

    // The daemon goes first. A module built against a newer wire crate can
    // send a HELLO the old daemon refuses (the manifest diet dropped fields
    // the pre-0.17.20 daemon required), so a module replaced ahead of the
    // daemon would come back from its restart unable to register, and the
    // ladder would refuse before the daemon that accepts it was ever
    // touched. The other direction is safe: the daemon parses old manifests
    // leniently, and the catalog_update test that registers a pre-diet
    // manifest is the premise this order stands on. ck goes last because it
    // is the process running the ladder.
    if installed.contains(&Component::Core) {
        // Place both NATS companions before restarting the daemon, which
        // launches ck-nats-server in place of the stock nats-server process.
        for binary in ["ck-nats-engine", "ck-nats-server"] {
            roster.push(UpgradeTarget {
                component: Component::Core,
                binary,
                module_id: None,
            });
        }
        let daemon = component_binaries(Component::Core)
            .iter()
            .copied()
            .find(|binary| *binary == "ck-subc")
            .expect("Core's binary table must contain ck-subc");
        roster.push(UpgradeTarget {
            component: Component::Core,
            binary: daemon,
            module_id: supervised_module_id(daemon),
        });
    }

    for component in Component::ALL {
        if !installed.contains(&component) {
            continue;
        }
        for binary in component_binaries(component).iter().copied().chain(
            component_optional_binaries_for_target(component, host_alpha_target())
                .iter()
                .copied(),
        ) {
            if component == Component::Core
                && matches!(binary, "ck-subc" | "ck-nats-engine" | "ck-nats-server")
            {
                continue;
            }
            roster.push(UpgradeTarget {
                component,
                binary,
                module_id: supervised_module_id(binary),
            });
        }
        if component == Component::Plexus {
            roster.push(UpgradeTarget {
                component,
                binary: super::plexus_catalog::ASSET,
                module_id: None,
            });
            for &binary in local_mcp::programs(host_alpha_target()) {
                roster.push(UpgradeTarget {
                    component,
                    binary,
                    module_id: supervised_module_id(binary),
                });
            }
        }
    }

    if installed.contains(&Component::Core) {
        if session == DesktopSession::Ready {
            roster.push(UpgradeTarget {
                component: Component::Core,
                binary: MENU_BINARY,
                module_id: None,
            });
        }
        roster.push(UpgradeTarget {
            component: Component::Core,
            binary: "ck",
            module_id: None,
        });
    }
    // Keep the other upgrades in their existing order. The menu and ck still
    // go after the modules, and the download kept for the app goes last.
    roster.sort_by_key(|target| match target.component {
        Component::AlfonsoDesktop => 3,
        _ if target.is_self_replacing() || target.binary == MENU_BINARY => 2,
        component if component.can_take_long_to_restart() => 1,
        _ => 0,
    });
    roster
}

#[cfg(test)]
pub fn install_component<S: ArtifactSource>(
    component: Component,
    binary_home: &Path,
    inventory: &mut Inventory,
    source: &mut S,
) -> Result<(), String> {
    install_component_for_target(
        component,
        host_alpha_target(),
        binary_home,
        inventory,
        source,
    )
    .map(|_| ())
}

/// Program digests from this run's signed downloads, not from ownership records.
#[derive(Debug)]
pub(super) struct InstalledPrograms(Vec<(PathBuf, String)>);

impl InstalledPrograms {
    // Only tests with an executable shell script need it.
    #[cfg(all(test, unix))]
    pub(super) fn none() -> Self {
        Self(Vec::new())
    }

    pub(super) fn check_on_disk(&self) -> Result<(), String> {
        for (path, expected) in &self.0 {
            if super::install_journal::files::program_digest(path)?.as_ref() != Some(expected) {
                return Err(format!(
                    "{} no longer matches the release.",
                    display_home_path(path)
                ));
            }
        }
        Ok(())
    }
}

pub(super) fn install_component_for_target<S: ArtifactSource>(
    component: Component,
    target: AlphaTarget,
    binary_home: &Path,
    inventory: &mut Inventory,
    source: &mut S,
) -> Result<Option<InstalledPrograms>, String> {
    let formats = super::release_stores::ReleaseFormats {
        stores: Some(source.store_formats(component)?),
        named: source.named_formats(component)?,
    };
    let binaries = source.release_binaries(component)?;
    let mut verified = Vec::new();
    for binary in &binaries {
        let destination = desired_binary_path(binary_home, binary);
        if let Some(bundle) = AppBundle::for_release(host_alpha_target(), binary) {
            bundle.check_destination(&destination, inventory)?;
        }
        // Account finds the data root from its canonical path, so even a link
        // to the right release bytes would not be a valid installation.
        if component == Component::Account
            && fs::symlink_metadata(&destination).is_ok_and(|metadata| !metadata.is_file())
        {
            return Err(format!(
                "refusal: {} is not a regular file; move it aside and run ck setup again",
                display_home_path(&destination)
            ));
        }
        if destination.is_file() {
            if let Some(record) = OWNED_BINARY_KINDS
                .iter()
                .find_map(|kind| inventory.entry_for_path(kind, &destination))
            {
                let digest = record["sha256"].as_str().and_then(|sha| sha.get(..12));
                super::presentation::log(format!(
                    "{binary}: kept the installer-owned file (receipt digest {}).",
                    digest.unwrap_or("not recorded")
                ));
                continue;
            }
        }
        if destination.exists() {
            match source.adopt_if_identical(component, binary, &destination)? {
                Some(digests) => {
                    verified.push((destination.clone(), digests.binary_sha256.clone()));
                    super::presentation::log(format!(
                        "{binary}: adopted the file matching the signed release ({}).",
                        digests
                            .binary_sha256
                            .get(..12)
                            .unwrap_or(&digests.binary_sha256)
                    ));
                    record_placement(
                        component,
                        binary,
                        &destination,
                        digests,
                        &formats,
                        None,
                        inventory,
                    )?;
                    println!(
                        "  adopted {} (byte-identical to the release)",
                        display_home_path(&destination)
                    );
                    continue;
                }
                None => {
                    return Err(format!(
                        "refusal: {} exists without inventory ownership and is not the release's bytes; \
                         if it is yours, move it aside and run ck setup again",
                        display_home_path(&destination)
                    ));
                }
            }
        }
        let digests = source.install_recorded(component, binary, &destination, inventory)?;
        // Acceptance precedes the ownership record. A failed check leaves the
        // journal to restore the component rather than adopting the candidate.
        let accepted = source
            .acceptance(component, binary)
            .and_then(|acceptance| source.verify(&destination, &acceptance));
        #[cfg(test)]
        if let Err(error) = &accepted {
            if !inventory.transaction_is_open() {
                // Direct fixture sources place plain files, not app bundles.
                std::fs::remove_file(&destination).map_err(|cleanup| format!("{error}; additionally could not remove the unaccepted fixture binary at {}: {cleanup}", destination.display()))?;
            }
        }
        accepted?;
        verified.push((destination.clone(), digests.binary_sha256.clone()));
        super::presentation::log(format!(
            "{binary}: placed and checked the signed release ({}).",
            digests
                .binary_sha256
                .get(..12)
                .unwrap_or(&digests.binary_sha256)
        ));
        record_placement(
            component,
            binary,
            &destination,
            digests,
            &formats,
            None,
            inventory,
        )?;
        println!("  placed {}", display_home_path(&destination));
    }
    for binary in &binaries {
        if supervised_module_id(binary).is_some() {
            super::cli_faces::place(component, binary_home, binary, inventory)?;
        }
    }
    remove_retired_optional_companions(component, target, &binaries, binary_home, inventory)?;
    Ok((!verified.is_empty() && verified.len() == binaries.len())
        .then_some(InstalledPrograms(verified)))
}

fn remove_retired_optional_companions(
    component: Component,
    target: AlphaTarget,
    release_binaries: &[&str],
    binary_home: &Path,
    inventory: &mut Inventory,
) -> Result<(), String> {
    for &binary in component_optional_binaries_for_target(component, target) {
        if release_binaries.contains(&binary) {
            continue;
        }
        let destination = desired_binary_path(binary_home, binary);
        let owned = OWNED_BINARY_KINDS
            .map(|kind| (kind, inventory.entry_for_path(kind, &destination).is_some()));
        if !owned.iter().any(|(_, owned)| *owned) {
            if fs::symlink_metadata(&destination).is_ok() {
                return Err(format!(
                    "refusal: retired companion {} exists without inventory ownership",
                    display_home_path(&destination)
                ));
            }
            continue;
        }
        let digest = fs::symlink_metadata(&destination)
            .is_ok()
            .then(|| digest_file(&destination))
            .transpose()?;
        for (kind, _) in owned.iter().filter(|(_, owned)| *owned) {
            if let (Some(row), Some(digest)) = (
                inventory.entry_for_path(kind, &destination),
                digest.as_ref(),
            ) {
                if row.get("sha256").and_then(Value::as_str) != Some(digest.as_str()) {
                    return Err(format!(
                        "refusal: retired companion {} differs from the inventory",
                        display_home_path(&destination)
                    ));
                }
            }
        }
        if digest.is_some() {
            if let Some(transaction) = inventory.transaction() {
                transaction.remove(&destination)?;
            } else {
                fs::remove_file(&destination).map_err(|error| {
                    format!(
                        "could not remove retired companion {}: {error}",
                        destination.display()
                    )
                })?;
            }
        }
        super::release_notices::remove(inventory, component, binary)?;
        for (kind, owned) in owned {
            if owned {
                inventory.remove_owned_path(kind, &destination);
            }
        }
        println!("  removed {}", display_home_path(&destination));
    }
    Ok(())
}

pub(super) fn record_placement(
    component: Component,
    binary: &str,
    destination: &Path,
    digests: PlacementDigests,
    formats: &super::release_stores::ReleaseFormats,
    signed_version: Option<&str>,
    inventory: &mut Inventory,
) -> Result<(), String> {
    let mut fields = Map::new();
    fields.insert(
        "component".to_string(),
        Value::String(component.label().to_string()),
    );
    fields.insert("sha256".to_string(), Value::String(digests.binary_sha256));
    if let Some(tree) = super::app_bundle::placed_tree(destination)? {
        fields.insert(super::app_bundle::TREE_DIGEST.into(), Value::String(tree));
    }
    fields.insert(
        "archive_sha256".to_string(),
        Value::String(digests.archive_sha256),
    );
    // Version text helps operators identify an update, but currency compares
    // the archive digest to the index asset. The extracted-binary digest is
    // a different file and is kept as the ownership proof for uninstall.
    let version = if digest_only_binary(binary) {
        signed_version.map(str::to_owned)
    } else {
        super::upgrade::binary_version(destination).ok()
    };
    if let Some(version) = version {
        fields.insert("version".to_string(), Value::String(version));
    }
    if let Some(value) = formats
        .stores
        .as_ref()
        .and_then(super::release_stores::inventory_field)
    {
        fields.insert("stores".into(), value);
    }
    if let Some(value) = super::release_stores::inventory_field(&formats.named) {
        fields.insert("formats".into(), value);
    }
    inventory.record("managed-binary", destination, fields);
    #[cfg(test)]
    if !inventory.transaction_is_open() {
        inventory.save()?;
    }
    Ok(())
}

pub fn configure_component(
    component: Component,
    config_path: &Path,
    binary_home: &Path,
    claustrum_key_path: Option<&Path>,
    data_dir: &Path,
    inventory: &mut Inventory,
) -> Result<Option<config::ConfigChange>, String> {
    let plan = config::plan_component_config(
        config_path,
        component,
        binary_home,
        claustrum_key_path,
        Some(data_dir),
        is_installed(component, binary_home, inventory),
    )
    .map_err(|conflict| {
        format!(
            "refusal: conflicting user-owned configuration key '{}'; {} was not changed",
            conflict.key,
            config_path.display()
        )
    })?;
    if let Some(change) = &plan.change {
        config::apply_recorded(change, inventory)?;
        if let Some(notice) = plan.removed_key_notice {
            super::presentation::emit_with_stream(
                super::presentation::SetupEvent::Notice { line: notice },
                super::presentation::SetupEvent::Notice {
                    line: "Removed a saved vault key location that pointed to a missing file inside the vault's data folder.".into(),
                },
            );
        }
        let configured = component.module_id().unwrap_or(component.label());
        println!(
            "  configured {configured} in {}",
            display_home_path(config_path)
        );
        let mut fields = Map::new();
        fields.insert(
            "component".to_string(),
            Value::String(component.label().to_string()),
        );
        inventory.record("configuration", config_path, fields);
    }
    Ok(plan.change)
}

pub(super) fn format_mebibytes(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

pub(crate) fn display_home_path(path: &Path) -> String {
    // Windows sets USERPROFILE; HOME exists there only in shells such as Git Bash.
    let home = std::env::var_os("HOME")
        .or_else(|| {
            cfg!(windows)
                .then(|| std::env::var_os("USERPROFILE"))
                .flatten()
        })
        .map(PathBuf::from);
    display_path_from(path, home.as_deref())
}

fn display_path_from(path: &Path, home: Option<&Path>) -> String {
    let shown = match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(relative) if relative.as_os_str().is_empty() => "~".to_string(),
        Some(relative) => format!("~/{}", relative.display()),
        None => path.display().to_string(),
    };
    // Settings paths are joined from fixed "dir/file" pieces, so a Windows path can
    // mix both separators. Show it with Windows' own.
    let windows_path = shown.starts_with('~')
        || matches!(
            path.components().next(),
            Some(std::path::Component::Prefix(_))
        );
    if cfg!(windows) && windows_path {
        shown.replace('/', "\\")
    } else {
        shown
    }
}

#[cfg(all(test, unix))]
mod prefetch_tests;

#[cfg(test)]
mod display_path_tests {
    use super::*;

    #[test]
    fn a_path_is_shown_from_the_home_folder_with_the_systems_own_separator() {
        #[cfg(not(windows))]
        let cases = [
            (
                "/home/a/.config/cortexkit/subc.jsonc",
                Some("/home/a"),
                "~/.config/cortexkit/subc.jsonc",
            ),
            ("/home/a", Some("/home/a"), "~"),
            ("/home/ab/x", Some("/home/a"), "/home/ab/x"),
            ("/srv/x", None, "/srv/x"),
        ];
        #[cfg(windows)]
        let cases = [
            (
                r"C:\Users\a\AppData\Roaming\cortexkit/subc.jsonc",
                Some(r"C:\Users\a"),
                r"~\AppData\Roaming\cortexkit\subc.jsonc",
            ),
            (r"C:\Users\a", Some(r"C:\Users\a"), "~"),
            (
                r"D:\data\cortexkit/subc.jsonc",
                Some(r"C:\Users\a"),
                r"D:\data\cortexkit\subc.jsonc",
            ),
            (r"D:\x/y", None, r"D:\x\y"),
            ("bin/ck", Some(r"C:\Users\a"), "bin/ck"),
        ];
        for (path, home, shown) in cases {
            assert_eq!(
                display_path_from(Path::new(path), home.map(Path::new)),
                shown
            );
        }
    }
}

/// What a placed binary can prove about the release it came from, read off
/// its `--version` line. The index digest already proves the bytes are the
/// release's; this is the second, independent check that the binary reports
/// what the index said it would.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Acceptance {
    /// `--version` output must contain this substring, copied from the
    /// index asset's `reports` field.
    Reports(String),
    /// The index did not name a substring. The binary must execute and print
    /// a name and a version; provenance rests on the verified sha256.
    RunsAndReports,
    /// This command has no version probe; the verified archive is the evidence.
    DigestOnly,
}

/// Why `<program> --version` failed, for the person who runs setup.
pub(super) fn version_probe_failed(path: &Path, output: &std::process::Output) -> String {
    let said = String::from_utf8_lossy(&output.stderr);
    let why = output
        .status
        .code()
        .filter(|_| cfg!(windows))
        .and_then(windows_start_failure)
        .map(|reason| format!("couldn't start: {reason} ({})", output.status))
        .unwrap_or_else(|| format!("--version exited {}: {}", output.status, said.trim()));
    format!("refusal: {} {why}", path.display())
}

/// Windows ends a program that it can't load with one of these codes, without
/// a word on the program's own output.
fn windows_start_failure(code: i32) -> Option<&'static str> {
    match code as u32 {
        0xC000_0135 => Some("a DLL it needs is missing on this computer"),
        0xC000_0139 => Some("a DLL on this computer is too old for it"),
        0xC000_007B => Some("it or one of its DLLs is damaged or for another processor"),
        _ => None,
    }
}

/// Runs the placed binary before configuration and checks its `--version`
/// line against what the release lets it prove. Prevents a release that
/// carries the wrong binary from becoming a supervised module, and pays the
/// first-exec toll on the destination inode before the daemon spawns it.
pub(super) fn verify_acceptance(path: &Path, acceptance: &Acceptance) -> Result<(), String> {
    if *acceptance == Acceptance::DigestOnly {
        return Ok(());
    }
    let output = run_probe_tolerating_text_busy(path, "--version", ProbeSubject::PlacedBySetup)
        .map_err(|error| format!("could not run {} --version: {error}", path.display()))?;
    if !output.status.success() {
        return Err(version_probe_failed(path, &output));
    }
    let reported = String::from_utf8_lossy(&output.stdout);
    check_reported(&reported, acceptance).map_err(|reason| {
        format!(
            "refusal: {} --version {reason}: {reported:?}",
            path.display()
        )
    })
}

/// An executable setup found and does not own may not implement `--version`,
/// or may hang, so its probe is bounded tightly: planning must never stall on
/// a foreign program.
const UNOWNED_PROBE_BOUND: std::time::Duration = std::time::Duration::from_secs(2);

/// The probe of a binary this run placed from a release archive whose SHA-256
/// it verified. For setup's acceptance check this is the file's first run, and
/// a first run can be delayed by the system's security checks, or by antivirus
/// software scanning a new executable, before the program starts. A slow start
/// gets up to this long; a placed binary that still hasn't answered by then is
/// refused like any other probe that times out.
const PLACED_PROBE_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

/// Which binary a probe is about to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProbeSubject {
    /// A binary this process was handed and verified itself, such as the
    /// release asset it just installed or upgraded.
    PlacedBySetup,
    /// A binary found on disk whose bytes nothing in this run has checked,
    /// including one an earlier setup or upgrade placed: the short bound keeps
    /// a program that hangs from stalling planning.
    Unowned,
}

#[cfg(test)]
thread_local! {
    /// Replaces the time limit for the probe of a placed program, so that a test
    /// with a program that hangs ends soon.
    pub(super) static PLACED_BOUND: std::cell::Cell<Option<std::time::Duration>> = const { std::cell::Cell::new(None) };
}

impl ProbeSubject {
    fn bound(self) -> std::time::Duration {
        #[cfg(test)]
        if let (Self::PlacedBySetup, Some(bound)) = (self, PLACED_BOUND.get()) {
            return bound;
        }
        match self {
            ProbeSubject::PlacedBySetup => PLACED_PROBE_BOUND,
            ProbeSubject::Unowned => UNOWNED_PROBE_BOUND,
        }
    }
}

/// Executes an offline binary probe of `subject`, retrying briefly on ETXTBSY.
/// On Linux a `fork` in another thread of this process inherits every open
/// descriptor, including the write end of a binary that a sibling thread is
/// still finishing; until that child execs (which closes it), the kernel
/// refuses to execute the file as "text busy". The window is microseconds but
/// the error is real, and the fix belongs here rather than in a test because
/// the same race exists for any multi-threaded caller of this probe helper.
pub(super) fn run_probe_tolerating_text_busy(
    path: &Path,
    argument: &str,
    subject: ProbeSubject,
) -> std::io::Result<std::process::Output> {
    run_probe_with_args(path, &[argument], subject.bound())
}

pub(super) fn run_probe_with_args(
    path: &Path,
    args: &[&str],
    bound: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    // Bound both execution and output collection before accepting or trusting
    // a probe's result.
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(async {
                        tokio::time::timeout(bound, probe_output(path, args))
                            .await
                            .map_err(|_| {
                                std::io::Error::new(
                                    std::io::ErrorKind::TimedOut,
                                    format!("{} timed out", args.join(" ")),
                                )
                            })?
                    })
            })
            .join()
            .map_err(|_| std::io::Error::other("offline binary probe panicked"))?
    })
}

async fn probe_output(path: &Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    const TEXT_BUSY: i32 = 26;
    let mut attempts = 0;
    let mut command = tokio::process::Command::new(path);
    command.args(args).kill_on_drop(true);
    // Many developers have `BUN_INSTALL` or a `PYTHON…` variable in their shell.
    // CortexKit's script runners refuse them, also for `--version`. The service
    // starts the runners without them, too.
    for (name, _) in std::env::vars_os() {
        if subc_daemon::supervise::forbidden_script_env(&name.to_string_lossy()) {
            command.env_remove(name);
        }
    }
    loop {
        match command.output().await {
            Err(error) if error.raw_os_error() == Some(TEXT_BUSY) && attempts < 20 => {
                attempts += 1;
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            Ok(output) => {
                super::presentation::command_output(
                    &path.to_string_lossy(),
                    &args
                        .iter()
                        .map(|arg| (*arg).to_string())
                        .collect::<Vec<_>>(),
                    &output,
                );
                return Ok(output);
            }
            Err(error) => return Err(error),
        }
    }
}

/// The pure half of acceptance, over the captured `--version` line.
fn check_reported(reported: &str, acceptance: &Acceptance) -> Result<(), String> {
    match acceptance {
        Acceptance::Reports(expected) => {
            if !reported.contains(expected.as_str()) {
                return Err(format!("did not report {expected}"));
            }
        }
        Acceptance::RunsAndReports => {
            if reported.split_whitespace().count() < 2 {
                return Err("did not self-report a name and version".to_string());
            }
        }
        Acceptance::DigestOnly => {}
    }
    Ok(())
}

pub fn digest_file(path: &Path) -> Result<String, String> {
    // In pieces, because a release archive can have hundreds of megabytes.
    let mut hash = Sha256::new();
    fs::File::open(path)
        .and_then(|mut file| std::io::copy(&mut file, &mut hash))
        .map_err(|error| format!("could not hash {}: {error}", path.display()))?;
    Ok(format!("{:x}", hash.finalize()))
}

/// The host tuple the artifact source fetches for. Derived from the SAME
/// os/arch parse the planner's platform gate uses, never from a second
/// os-only table: a second table mapped every Linux to linux-x64, so on an
/// arm64 host the gate admitted the tuple, the fetch pulled the x64
/// archive, and the placed daemon failed acceptance with "Exec format
/// error" — rolled back, correctly, but for a reason the operator could
/// not see. On a host the gate refuses, no asset lookup will succeed
/// anyway; the fallback only has to be a real tuple so the refusal, not
/// a panic, is what the operator reads.
pub(super) fn host_alpha_target() -> AlphaTarget {
    match PlatformObservation::current() {
        PlatformObservation::Supported(target) => target,
        PlatformObservation::Unsupported(_) => AlphaTarget::LinuxX64,
    }
}

pub(super) fn platform_binary(binary: &str) -> String {
    if cfg!(windows) {
        format!("{binary}.exe")
    } else {
        binary.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    #[test]
    fn a_program_that_cannot_start_says_why() {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt;
        let failed = |status| {
            let output = std::process::Output {
                status: std::process::ExitStatus::from_raw(status),
                stdout: Vec::new(),
                stderr: b"no library\n".to_vec(),
            };
            version_probe_failed(Path::new("ck-example"), &output)
        };
        // The raw status of exit code 127 is shifted on Unix.
        let text = failed(if cfg!(windows) { 127 } else { 127 << 8 });
        assert!(text.ends_with(": no library"), "{text}");
        assert!(windows_start_failure(127).is_none());
        #[cfg(windows)]
        assert_eq!(
            failed(0xC000_0135),
            "refusal: ck-example couldn't start: a DLL it needs is missing on this computer (exit code: 0xc0000135)"
        );
        #[cfg(not(windows))]
        assert!(windows_start_failure(0xC000_0135_u32 as i32).is_some());
    }

    /// An uninstall removes the programs and keeps the settings.
    #[test]
    fn a_pair_that_is_gone_can_be_installed_again() {
        let root = ScratchDir::new("setup-half-a-pair");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let inventory = Inventory::load(root.join("manifest.json"), "darwin-arm64").unwrap();
        for component in [Component::Basal, Component::Cerebellum] {
            assert!(!is_half_a_pair(component, &bin, true, &inventory));
            let paths = installation_binary_paths(component, &bin);
            for path in &paths {
                fs::write(path, "program").unwrap();
                assert!(is_half_a_pair(component, &bin, true, &inventory));
                // Somebody else's file, and no module of CortexKit's.
                assert!(!is_half_a_pair(component, &bin, false, &inventory));
                fs::remove_file(path).unwrap();
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_bundle_discovery_accepts_both_shapes_but_not_absence() {
        for bundled in [false, true] {
            let root = ScratchDir::new("bundle-discovery");
            let bin = root.join("bin");
            fs::create_dir_all(&bin).unwrap();
            let daemon = if bundled {
                root.join("apps/Subconscious.app/Contents/MacOS/ck-subc")
            } else {
                bin.join("ck-subc")
            };
            fs::create_dir_all(daemon.parent().unwrap()).unwrap();
            let mut inventory =
                Inventory::load(root.join("manifest.json"), "darwin-arm64").unwrap();
            for path in [&daemon, &bin.join("ck-subc-mcp")] {
                fs::write(path, "owned executable").unwrap();
                inventory.record("managed-binary", path, Map::new());
            }
            assert!(
                component_is_owned(Component::Core, &bin, &inventory),
                "bundled={bundled}"
            );
            assert!(installed_components(&inventory).contains(&Component::Core));
            fs::remove_file(&daemon).unwrap();
            assert!(!component_is_owned(Component::Core, &bin, &inventory));
            assert!(!installed_components(&inventory).contains(&Component::Core));
        }
    }

    /// On unix the fake is a real shell script and the default `--version`
    /// execution runs unchanged, so the install path is exercised end to end.
    /// Windows cannot execute a script named `.exe`, so there the fake answers
    /// from the bytes it wrote; the execution arm is covered by the alpha CI
    /// workflow against real archives.
    #[derive(Default)]
    struct FakeSource;

    #[cfg(target_os = "macos")]
    struct FixtureBundleTools;

    #[cfg(target_os = "macos")]
    impl crate::setup::runtime::CommandRunner for FixtureBundleTools {
        fn run(
            &mut self,
            program: &str,
            args: &[String],
        ) -> Result<crate::setup::runtime::CommandResult, String> {
            use crate::setup::runtime::{CommandResult, SystemCommandRunner};
            let stdout = match program {
                "ditto" => {
                    return crate::setup::runtime::CommandRunner::run(
                        &mut SystemCommandRunner,
                        "/usr/bin/ditto",
                        args,
                    )
                }
                "/usr/libexec/PlistBuddy" => "5R5846NBPW.io.cortexkit.daemon".into(),
                "/usr/bin/codesign" | "codesign" | "openssl" => String::new(),
                _ => return Err(format!("unexpected bundle test command {program}")),
            };
            Ok(CommandResult {
                success: true,
                exit_code: Some(0),
                stdout,
                stderr: String::new(),
            })
        }
    }

    impl ArtifactSource for FakeSource {
        fn install(
            &mut self,
            _component: Component,
            binary: &str,
            destination: &Path,
        ) -> Result<PlacementDigests, String> {
            let script = format!("#!/bin/sh\necho {binary} 1.2.3\n");
            // On unix the default verification executes this script, so it is
            // written through a child process; see `test_exec` for why.
            #[cfg(unix)]
            {
                fs::create_dir_all(destination.parent().unwrap()).unwrap();
                crate::setup::test_exec::write_executable(destination, script.as_bytes());
            }
            #[cfg(not(unix))]
            fs::write(destination, script).map_err(|error| error.to_string())?;
            fake_placement_digests(destination)
        }

        fn install_recorded(
            &mut self,
            component: Component,
            binary: &str,
            destination: &Path,
            inventory: &mut Inventory,
        ) -> Result<PlacementDigests, String> {
            let Some(transaction) = inventory.transaction() else {
                return self.install(component, binary, destination);
            };
            let staging = fixture_dir("candidate-binary");
            #[cfg(target_os = "macos")]
            if let Some(kind) = AppBundle::for_release(AlphaTarget::DarwinArm64, binary) {
                let target = kind.containing_bundle(destination).unwrap();
                let candidate = staging.join(kind.name());
                let image = candidate.join(destination.strip_prefix(target).unwrap());
                let digests = self.install(component, binary, &image)?;
                crate::setup::install_journal::bundle::place(
                    transaction.journal(),
                    target,
                    &candidate,
                    &mut FixtureBundleTools,
                )?;
                return Ok(digests);
            }
            let candidate = staging.join("image");
            let digests = self.install(component, binary, &candidate)?;
            transaction.replace(destination, &candidate)?;
            Ok(digests)
        }

        fn acceptance(
            &mut self,
            _component: Component,
            _binary: &str,
        ) -> Result<Acceptance, String> {
            Ok(Acceptance::Reports("1.2.3".to_string()))
        }

        #[cfg(windows)]
        fn verify(&mut self, destination: &Path, acceptance: &Acceptance) -> Result<(), String> {
            let content = fs::read_to_string(destination).map_err(|error| error.to_string())?;
            // The fake writes `echo <name> <version>`; read the line the real
            // binary would print and run the same pure check over it.
            let reported = content
                .lines()
                .find_map(|line| line.strip_prefix("echo "))
                .unwrap_or("");
            check_reported(reported, acceptance)
                .map_err(|reason| format!("fake binary at {} {reason}", destination.display()))
        }
    }

    /// A source whose placed binary is a shell script that sleeps on its first
    /// run only, standing in for a system that checks a new program before it
    /// starts: the first run is slow, and every later run is immediate.
    #[cfg(unix)]
    struct SlowFirstRunSource {
        ledger: PathBuf,
        first_run_delay: std::time::Duration,
    }

    #[cfg(unix)]
    impl ArtifactSource for SlowFirstRunSource {
        fn install(
            &mut self,
            _component: Component,
            _binary: &str,
            destination: &Path,
        ) -> Result<PlacementDigests, String> {
            let milliseconds = self.first_run_delay.as_millis();
            let script = format!(
                "#!/bin/sh\n\
                 if [ ! -e \"{ledger}\" ]; then\n\
                 \t: > \"{ledger}\"\n\
                 \tsleep {seconds}.{fraction:03}\n\
                 fi\n\
                 echo {name} 1.2.3\n",
                ledger = self.ledger.display(),
                seconds = milliseconds / 1000,
                fraction = milliseconds % 1000,
                name = destination
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            );
            {
                fs::create_dir_all(destination.parent().unwrap()).unwrap();
                crate::setup::test_exec::write_executable(destination, script.as_bytes());
            }
            fake_placement_digests(destination)
        }

        fn acceptance(
            &mut self,
            _component: Component,
            _binary: &str,
        ) -> Result<Acceptance, String> {
            Ok(Acceptance::Reports("1.2.3".to_string()))
        }
    }

    fn fixture_dir(name: &str) -> ScratchDir {
        ScratchDir::new(name)
    }

    fn fixture_binary_path(binary_home: &Path, binary: &str) -> PathBuf {
        let path = desired_binary_path(binary_home, binary);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        path
    }

    fn fake_placement_digests(destination: &Path) -> Result<PlacementDigests, String> {
        Ok(PlacementDigests {
            binary_sha256: digest_file(destination)?,
            // Distinct from the extracted bytes so tests cannot confuse the two.
            archive_sha256: format!("{:x}", Sha256::digest(b"fake-archive")),
        })
    }

    /// The program table and the per-target binary table encode one fact
    /// twice; this is the binding that keeps them from drifting. Every
    /// target that carries a module at all must list its program first, and
    /// CortexKit, Account and Alfonso Desktop have no supervised module program.
    #[test]
    fn module_program_leads_every_target_set() {
        for component in Component::ALL {
            for target in AlphaTarget::ALL {
                let set = component_binaries_for_target(component, target);
                match module_program(component) {
                    None => assert!(
                        matches!(
                            component,
                            Component::Core | Component::Account | Component::AlfonsoDesktop
                        ),
                        "{component} needs a program"
                    ),
                    Some(program) => {
                        if let Some(first) = set.first() {
                            assert_eq!(
                                *first, program,
                                "{component} on {target:?}: the daemon-spawned program must lead the set"
                            );
                        }
                    }
                }
            }
        }
        for target in [AlphaTarget::WindowsX64, AlphaTarget::WindowsArm64] {
            assert_eq!(
                component_binaries_for_target(Component::Mc, target),
                ["ck-mc"]
            );
        }
        assert_eq!(module_program(Component::Mc), Some("ck-mc"));
    }

    #[test]
    fn account_component_places_an_owned_real_file_that_upgrades_and_uninstalls() {
        use super::super::{
            model::{UpgradeObserved, UpgradeOperation, UpgradeState, UpgradeTarget},
            planner::plan_upgrade,
            runtime::{RuntimePaths, RuntimePlatform, SystemCommandRunner},
            uninstall::uninstall,
        };

        let account = Component::ALL
            .into_iter()
            .find(|c| c.label() == "account")
            .expect("Account is a setup component");
        for target in AlphaTarget::ALL {
            assert_eq!(
                component_binaries_for_target(account, target),
                ["ck-account"]
            );
        }
        assert_eq!(module_program(account), None);

        let root = fixture_dir("account-binary-only");
        let bin = root.join("bin");
        fs::create_dir(&bin).unwrap();
        let executable = bin.join(if cfg!(windows) {
            "ck-account.exe"
        } else {
            "ck-account"
        });
        let config = root.join("subc.jsonc");
        let mut inventory =
            Inventory::load(root.join("inventory.json"), host_alpha_target().label()).unwrap();
        #[cfg(unix)]
        {
            let other = root.join("elsewhere");
            FakeSource.install(account, "ck-account", &other).unwrap();
            std::os::unix::fs::symlink(&other, &executable).unwrap();
            inventory.record("managed-binary", &executable, Map::new());
            assert!(!is_installed(account, &bin, &inventory));
            let error =
                install_component(account, &bin, &mut inventory, &mut FakeSource).unwrap_err();
            assert!(error.contains("not a regular file"), "{error}");
            assert_eq!(fs::read_link(&executable).unwrap(), other);
            fs::remove_file(&executable).unwrap();
            inventory.remove_owned_path("managed-binary", &executable);
        }
        install_component(account, &bin, &mut inventory, &mut FakeSource).unwrap();
        assert!(fs::symlink_metadata(&executable).unwrap().is_file());
        assert!(!config.exists());
        let row = inventory
            .entry_for_path("managed-binary", &executable)
            .unwrap();
        assert_eq!(row["component"], "account");
        assert_ne!(row["sha256"], row["archive_sha256"]);
        assert_eq!(installed_components(&inventory), [account]);
        let target = UpgradeTarget {
            component: account,
            binary: "ck-account",
            module_id: None,
        };
        let roster = upgrade_roster(installed_components(&inventory));
        assert_eq!(roster, [target]);
        let mut observed = UpgradeObserved::for_roster(roster);
        observed.targets.insert(
            "ck-account".into(),
            UpgradeState::UpdateAvailable {
                from: "1.2.3".into(),
                to: "1.2.4".into(),
                reason: None,
            },
        );
        assert_eq!(
            plan_upgrade(&observed).operations,
            [
                UpgradeOperation::ObservePlatform,
                UpgradeOperation::DownloadAndVerify { target },
                UpgradeOperation::CreateRollbackCopy { target },
                UpgradeOperation::ReplaceDestination { target },
                UpgradeOperation::WarmExecute { target },
                UpgradeOperation::PostVerify { target },
            ]
        );

        let report = uninstall(
            RuntimePlatform::Linux,
            &RuntimePaths {
                definition: root.join("unit"),
                daemon: bin.join("ck-subc"),
                config_store_root: root.join("config-store"),
            },
            None,
            &mut SystemCommandRunner,
            &mut inventory,
            &config,
            &[],
        )
        .unwrap();
        assert_eq!(report.removed.as_slice(), std::slice::from_ref(&executable));
        assert!(!executable.exists());
        assert!(installed_components(&inventory).is_empty());
    }

    #[test]
    fn upgrade_roster_follows_installed_component_binary_tables() {
        fn inventory_with(
            name: &str,
            components: &[Component],
        ) -> (ScratchDir, PathBuf, Inventory) {
            let root = fixture_dir(name);
            let binary_home = root.join("bin");
            fs::create_dir_all(&binary_home).expect("binary home");
            let mut inventory = Inventory::load(
                root.join("installer-manifest.json"),
                host_alpha_target().label(),
            )
            .expect("inventory");
            for component in components {
                for binary in component_binaries(*component) {
                    let path = fixture_binary_path(&binary_home, binary);
                    fs::write(&path, binary).expect("fixture binary");
                    inventory.record("managed-binary", &path, Map::new());
                }
            }
            (root, binary_home, inventory)
        }

        let (_root, binary_home, inventory) = inventory_with(
            "upgrade-roster",
            &[Component::Core, Component::Claustrum, Component::Synapse],
        );
        let installed = installed_components(&inventory);
        assert_eq!(
            installed,
            [Component::Core, Component::Claustrum, Component::Synapse]
        );
        assert!(installed.iter().all(|component| is_installed(
            *component,
            &binary_home,
            &inventory
        )));

        let roster = upgrade_roster(installed);
        let labels = roster
            .iter()
            .map(|target| target.label())
            .collect::<Vec<_>>();
        let mut expected = vec!["ck-nats-engine", "ck-nats-server", "ck-subc"];
        expected.extend(
            component_binaries(Component::Core)
                .iter()
                .copied()
                .filter(|binary| {
                    !matches!(*binary, "ck-subc" | "ck-nats-engine" | "ck-nats-server")
                }),
        );
        expected.extend(component_binaries(Component::Claustrum).iter().copied());
        expected.extend(component_binaries(Component::Synapse).iter().copied());
        if desktop_session::current() == DesktopSession::Ready {
            expected.push(MENU_BINARY);
        }
        expected.push("ck");
        assert_eq!(labels, expected);
        assert!(labels.contains(&"ck-claustrum"));
        for binary in component_binaries(Component::Synapse) {
            assert!(labels.contains(binary), "missing synapse binary {binary}");
        }
        assert_eq!(labels.first(), Some(&"ck-nats-engine"));
        assert_eq!(labels.last(), Some(&"ck"));

        // A component with an empty binary set on this target is not
        // installed, even though `all` over nothing would say so.
        let empty_home = fixture_dir("empty-set-home");
        let empty_inventory = Inventory::load(
            empty_home.join("installer-manifest.json"),
            host_alpha_target().label(),
        )
        .expect("inventory");
        for component in Component::ALL {
            if component_binaries(component).is_empty() {
                assert!(!component_is_owned(
                    component,
                    empty_home.path(),
                    &empty_inventory
                ));
            }
        }

        // The rows `ck upgrade` itself writes are `binary-placement`; a
        // machine upgraded once must still read as installed, or the next
        // upgrade sees nothing to do.
        let root = fixture_dir("placement-rows");
        let binary_home = root.join("bin");
        fs::create_dir_all(&binary_home).expect("binary home");
        let mut placed = Inventory::load(
            root.join("installer-manifest.json"),
            host_alpha_target().label(),
        )
        .expect("inventory");
        for binary in component_binaries(Component::Core) {
            let path = fixture_binary_path(&binary_home, binary);
            fs::write(&path, binary).expect("fixture binary");
            placed.record("binary-placement", &path, Map::new());
        }
        assert_eq!(installed_components(&placed), [Component::Core]);

        let (_root, _, core_inventory) = inventory_with("core-upgrade-roster", &[Component::Core]);
        assert_eq!(
            upgrade_roster_for_session(
                installed_components(&core_inventory),
                DesktopSession::Headless
            )
            .into_iter()
            .map(|target| target.label())
            .collect::<Vec<_>>(),
            [
                "ck-nats-engine",
                "ck-nats-server",
                "ck-subc",
                "ck-subc-mcp",
                "ck-script-runner-bun",
                "ck-script-runner-python",
                "ck-bus",
                "ck"
            ]
        );
    }

    #[test]
    fn roster_restart_targets_are_bound_to_component_programs_and_module_ids() {
        let roster = upgrade_roster(Component::ALL);
        let bus = roster
            .iter()
            .position(|target| target.binary == "ck-bus")
            .unwrap();
        let daemon = roster
            .iter()
            .position(|target| target.binary == "ck-subc")
            .unwrap();
        assert!(daemon < bus);
        assert_eq!(roster[bus].module_id(), Some("ckbus"));
        for component in Component::ALL {
            let Some(module_id) = component.module_id() else {
                continue;
            };
            let program = module_program(component).expect("module component has a program");
            assert_eq!(supervised_module_id(program), Some(module_id));
            if component_binaries(component).is_empty() {
                // Not shipped on this host target: the table
                // rows still hold, but there is no roster entry to bind.
                continue;
            }
            let restart_target = roster
                .iter()
                .find(|target| target.component == component && target.module_id().is_some())
                .unwrap_or_else(|| panic!("{component} has no restart target"));
            assert_eq!(restart_target.binary, program);
            assert_eq!(restart_target.module_id(), Some(module_id));
        }

        for (binary, module_id) in SUPERVISED_MODULE_IDS {
            assert!(
                Component::ALL.into_iter().any(|component| {
                    AlphaTarget::ALL.into_iter().any(|target| {
                        component_binaries_for_target(component, target).contains(binary)
                            || local_mcp::is_program(component, binary)
                    })
                }),
                "supervisor row {binary} -> {module_id} has no managed binary"
            );
        }
    }

    #[test]
    fn installed_binaries_are_inventory_owned_and_repeated_install_is_a_noop() {
        let root = fixture_dir("inventory");
        let binary_home = root.join("bin");
        fs::create_dir_all(&binary_home).expect("binary home");
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").expect("inventory");
        let mut source = FakeSource;
        install_component(Component::Core, &binary_home, &mut inventory, &mut source)
            .expect("install core");
        assert!(is_installed(Component::Core, &binary_home, &inventory));
        install_component(Component::Core, &binary_home, &mut inventory, &mut source)
            .expect("repeat core install");
        assert_eq!(
            inventory.paths_for_kind("managed-binary").len(),
            if desktop_session::current() == DesktopSession::Ready {
                8
            } else {
                7
            }
        );
        let placed = desired_binary_path(&binary_home, "ck-subc");
        let entry = inventory
            .entry_for_path("managed-binary", &placed)
            .expect("owned ck-subc");
        let binary = entry.get("sha256").and_then(Value::as_str);
        let archive = entry.get("archive_sha256").and_then(Value::as_str);
        assert!(binary.is_some(), "ownership digest of the extracted binary");
        assert!(
            archive.is_some(),
            "archive digest currency compares to the index"
        );
        assert_ne!(binary, archive, "the two hashes are of two different files");
    }

    #[test]
    fn package_roster_setup_requires_menu_only_on_desktop_without_changing_core_install_status() {
        let root = fixture_dir("core-before-menu");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let target = host_alpha_target();
        let mut inventory = Inventory::load(root.join("inventory.json"), target.label()).unwrap();
        for &binary in component_binaries(Component::Core) {
            let path = fixture_binary_path(&bin, binary);
            fs::write(&path, binary).unwrap();
            inventory.record("managed-binary", &path, Map::new());
        }

        assert!(is_later_companion(Component::Core, MENU_BINARY));
        assert!(is_installed(Component::Core, &bin, &inventory));
        assert_eq!(installed_components(&inventory), [Component::Core]);
        for (session, menu_required) in [
            (DesktopSession::Ready, true),
            (DesktopSession::Headless, false),
        ] {
            assert_eq!(
                setup_binaries_for_session(Component::Core, target, session).contains(&MENU_BINARY),
                menu_required
            );
            assert_eq!(
                is_setup_installed_for_session(Component::Core, &bin, &inventory, session),
                !menu_required
            );
        }
        let menu = fixture_binary_path(&bin, MENU_BINARY);
        fs::write(&menu, MENU_BINARY).unwrap();
        inventory.record("binary-placement", &menu, Map::new());
        assert!(is_installed(Component::Core, &bin, &inventory));
        assert!(is_setup_installed_for_session(
            Component::Core,
            &bin,
            &inventory,
            DesktopSession::Ready
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn setup_records_macos_menu_executable_inside_its_bundle() {
        let root = fixture_dir("menu-bundle-placement");
        let bin = root.join("bin");
        let mut inventory = Inventory::load(root.join("inventory.json"), "darwin-arm64").unwrap();
        let expected = bin.join("CortexKit.app/Contents/MacOS/ck-menu");
        assert_eq!(desired_binary_path(&bin, MENU_BINARY), expected);
        install_component(Component::Core, &bin, &mut inventory, &mut FakeSource).unwrap();
        assert!(inventory.owns_path("managed-binary", &expected));
        assert!(expected.is_file());
        assert!(!bin.join(MENU_BINARY).exists());
        assert!(is_installed(Component::Core, &bin, &inventory));
    }

    #[test]
    fn package_roster_menu_is_before_ck_and_is_the_only_desktop_difference() {
        let installed = [Component::Core, Component::Aft];
        let labels = |session| {
            upgrade_roster_for_session(installed, session)
                .into_iter()
                .map(|target| target.label())
                .collect::<Vec<_>>()
        };
        let mut desktop = labels(DesktopSession::Ready);
        assert_eq!(desktop.pop(), Some("ck"));
        assert_eq!(desktop.pop(), Some(MENU_BINARY));
        desktop.push("ck");
        assert_eq!(desktop, labels(DesktopSession::Headless));
    }

    #[test]
    fn pre_runner_install_still_counts_as_core_but_setup_adds_the_runner() {
        let root = fixture_dir("core-before-runner");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let mut inventory = Inventory::load(root.join("inventory.json"), "linux-x64").unwrap();
        for binary in ["ck-subc", "ck-subc-mcp"] {
            let path = fixture_binary_path(&bin, binary);
            fs::write(&path, binary).unwrap();
            inventory.record("managed-binary", &path, Map::new());
        }
        assert!(component_is_owned(Component::Core, &bin, &inventory));
        assert_eq!(installed_components(&inventory), [Component::Core]);
        assert!(!is_installed(Component::Core, &bin, &inventory));
        install_component(Component::Core, &bin, &mut inventory, &mut FakeSource).unwrap();
        for binary in ["ck-script-runner-bun", "ck-script-runner-python"] {
            let runner = bin.join(platform_binary(binary));
            assert!(runner.is_file());
            assert!(inventory.owns_path("managed-binary", &runner));
        }
        assert!(is_installed(Component::Core, &bin, &inventory));
        for platform in AlphaTarget::ALL {
            assert!(component_binaries_for_target(Component::Core, platform)
                .contains(&"ck-script-runner-bun"));
            assert!(component_binaries_for_target(Component::Core, platform)
                .contains(&"ck-script-runner-python"));
        }
    }

    /// A source that knows the release's bytes and can say whether a file
    /// already on disk is them, the way the release source compares an
    /// extracted candidate with the destination.
    struct ComparingSource {
        release_bytes: Vec<u8>,
        fetches: usize,
    }

    impl ArtifactSource for ComparingSource {
        fn install(
            &mut self,
            _component: Component,
            _binary: &str,
            destination: &Path,
        ) -> Result<PlacementDigests, String> {
            fs::write(destination, &self.release_bytes).map_err(|e| e.to_string())?;
            fake_placement_digests(destination)
        }

        fn acceptance(
            &mut self,
            _component: Component,
            _binary: &str,
        ) -> Result<Acceptance, String> {
            Ok(Acceptance::RunsAndReports)
        }

        fn verify(&mut self, _destination: &Path, _acceptance: &Acceptance) -> Result<(), String> {
            Ok(())
        }

        fn adopt_if_identical(
            &mut self,
            _component: Component,
            _binary: &str,
            destination: &Path,
        ) -> Result<Option<PlacementDigests>, String> {
            self.fetches += 1;
            let on_disk = fs::read(destination).map_err(|e| e.to_string())?;
            if on_disk != self.release_bytes {
                return Ok(None);
            }
            fake_placement_digests(destination).map(Some)
        }
    }

    /// A machine whose manifest lost its rows (a bootstrap re-run before
    /// 0.17.25 rewrote it wholesale) still has the release's binaries on
    /// disk. Setup must adopt a binary whose bytes are the release's and
    /// keep refusing one whose bytes are not, naming why.
    #[test]
    fn unowned_binary_at_a_managed_destination_is_adopted_only_when_byte_identical() {
        let root = fixture_dir("adopt-identical");
        let binary_home = root.join("bin");
        fs::create_dir_all(&binary_home).expect("binary home");
        let release = b"the release's exact bytes".to_vec();
        for binary in component_binaries(Component::Claustrum) {
            fs::write(binary_home.join(platform_binary(binary)), &release).unwrap();
        }
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").expect("inventory");
        assert!(!is_installed(
            Component::Claustrum,
            &binary_home,
            &inventory
        ));

        let mut source = ComparingSource {
            release_bytes: release.clone(),
            fetches: 0,
        };
        install_component(
            Component::Claustrum,
            &binary_home,
            &mut inventory,
            &mut source,
        )
        .expect("adopt identical binaries");
        assert_eq!(
            source.fetches,
            component_binaries(Component::Claustrum).len()
        );
        assert!(is_installed(Component::Claustrum, &binary_home, &inventory));
        for binary in component_binaries(Component::Claustrum) {
            let path = fixture_binary_path(&binary_home, binary);
            assert_eq!(
                fs::read(&path).unwrap(),
                release,
                "adoption must not rewrite the file"
            );
            assert!(inventory.owns_path("managed-binary", &path));
        }

        // The same shape with foreign bytes on disk: refused, and the reason
        // says the bytes are not the release's rather than only "unowned".
        let root = fixture_dir("adopt-foreign");
        let binary_home = root.join("bin");
        fs::create_dir_all(&binary_home).expect("binary home");
        for binary in component_binaries(Component::Claustrum) {
            fs::write(
                binary_home.join(platform_binary(binary)),
                b"somebody else's build",
            )
            .unwrap();
        }
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").expect("inventory");
        let mut source = ComparingSource {
            release_bytes: release,
            fetches: 0,
        };
        let error = install_component(
            Component::Claustrum,
            &binary_home,
            &mut inventory,
            &mut source,
        )
        .expect_err("foreign bytes must refuse");
        assert!(error.contains("not the release's bytes"), "{error}");
        assert!(!is_installed(
            Component::Claustrum,
            &binary_home,
            &inventory
        ));
    }

    /// Binaries `ck upgrade` placed are `binary-placement` rows; setup must
    /// read them as installed instead of planning a reinstall it then refuses.
    #[test]
    fn setup_treats_upgrade_placed_binaries_as_installed() {
        let root = fixture_dir("placement-installed");
        let binary_home = root.join("bin");
        fs::create_dir_all(&binary_home).expect("binary home");
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").expect("inventory");
        // An upgrade on a desktop also places the menu; an already placed Core
        // must include everything setup would install on this host.
        for binary in setup_binaries_for_target(Component::Core, host_alpha_target()) {
            let path = fixture_binary_path(&binary_home, binary);
            fs::write(&path, binary).unwrap();
            inventory.record("binary-placement", &path, Map::new());
        }
        assert!(is_installed(Component::Core, &binary_home, &inventory));
        // And install_component leaves them alone rather than refusing them.
        let mut source = FakeSource;
        install_component(Component::Core, &binary_home, &mut inventory, &mut source)
            .expect("owned under binary-placement is owned");
        assert_eq!(inventory.paths_for_kind("managed-binary").len(), 0);
    }

    /// A source whose placed bytes never satisfy acceptance: the binary says
    /// 1.2.3, the release says 9.9.9. Stands in for a wrong-release archive.
    struct WrongReleaseSource;

    impl ArtifactSource for WrongReleaseSource {
        fn install(
            &mut self,
            component: Component,
            binary: &str,
            destination: &Path,
        ) -> Result<PlacementDigests, String> {
            FakeSource.install(component, binary, destination)
        }

        fn install_recorded(
            &mut self,
            component: Component,
            binary: &str,
            destination: &Path,
            inventory: &mut Inventory,
        ) -> Result<PlacementDigests, String> {
            FakeSource.install_recorded(component, binary, destination, inventory)
        }

        fn acceptance(
            &mut self,
            _component: Component,
            _binary: &str,
        ) -> Result<Acceptance, String> {
            Ok(Acceptance::Reports("9.9.9".to_string()))
        }

        #[cfg(windows)]
        fn verify(&mut self, destination: &Path, acceptance: &Acceptance) -> Result<(), String> {
            FakeSource.verify(destination, acceptance)
        }
    }

    /// A wrong-version daemon must leave neither an inventory entry nor an unowned
    /// executable or app bundle. Use the real journal to undo placement.
    #[test]
    fn refused_acceptance_removes_the_placed_binary_so_setup_can_rerun() {
        let root = fixture_dir("refused-acceptance");
        let binary_home = root.join("bin");
        fs::create_dir_all(&binary_home).expect("binary home");
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").expect("inventory");
        use crate::setup::{install_journal::system::SystemRecovery, runtime};
        let platform = runtime::RuntimePlatform::current();
        let paths = runtime::runtime_paths(platform, &binary_home, root.path());
        #[cfg(target_os = "macos")]
        let mut runner = FixtureBundleTools;
        #[cfg(not(target_os = "macos"))]
        let mut runner = runtime::SystemCommandRunner;
        let mut recovery = SystemRecovery {
            module_control: None,
            lifecycle: Default::default(),
            executable: Path::new("ck"),
            connection: None,
            platform,
            paths: &paths,
            runner: &mut runner,
        };
        inventory.start_transaction().unwrap();
        let error = install_component(
            Component::Core,
            &binary_home,
            &mut inventory,
            &mut WrongReleaseSource,
        )
        .expect_err("wrong-release binary must be refused");
        assert!(
            error.contains("9.9.9"),
            "refusal names the expected version: {error}"
        );
        let placed = desired_binary_path(&binary_home, "ck-subc");
        assert!(
            placed.exists(),
            "the candidate reached the acceptance check"
        );
        inventory.undo_transaction(&mut recovery).unwrap();
        assert!(
            !placed.exists(),
            "refused binary must not survive at {}",
            placed.display()
        );
        #[cfg(target_os = "macos")]
        assert!(!crate::setup::daemon_bundle::containing_bundle(&placed)
            .unwrap()
            .exists());
        assert!(inventory.paths_for_kind("managed-binary").is_empty());
        // The re-run is now the ordinary first-install path, not a foreign-file refusal.
        inventory.start_transaction().unwrap();
        install_component(
            Component::Core,
            &binary_home,
            &mut inventory,
            &mut FakeSource,
        )
        .expect("re-run after a refused acceptance installs cleanly");
        inventory.commit_transaction(&mut recovery).unwrap();
        assert!(is_installed(Component::Core, &binary_home, &inventory));
    }

    /// Accepts the first binary of a component and refuses the second. Stands
    /// in for the real macOS drive shape: `ck-subc` accepted, `ck-subc-mcp`
    /// refused, then a re-run.
    struct SecondBinaryRefusesSource;

    impl ArtifactSource for SecondBinaryRefusesSource {
        fn install(
            &mut self,
            component: Component,
            binary: &str,
            destination: &Path,
        ) -> Result<PlacementDigests, String> {
            FakeSource.install(component, binary, destination)
        }

        fn acceptance(
            &mut self,
            _component: Component,
            binary: &str,
        ) -> Result<Acceptance, String> {
            Ok(Acceptance::Reports(
                if binary == "ck-subc" {
                    "1.2.3"
                } else {
                    "9.9.9"
                }
                .to_string(),
            ))
        }

        #[cfg(windows)]
        fn verify(&mut self, destination: &Path, acceptance: &Acceptance) -> Result<(), String> {
            FakeSource.verify(destination, acceptance)
        }
    }

    /// Ownership used to be saved once at the end of the whole plan, so a
    /// refusal on the second binary lost the record for the first,
    /// already-accepted one: it stayed on disk, unowned, and the re-run
    /// refused it as foreign. The record must
    /// survive on disk the moment the binary does; proven by reloading the
    /// inventory from disk between the refused run and the re-run.
    #[test]
    fn accepted_binaries_stay_owned_on_disk_when_a_later_one_is_refused() {
        let root = fixture_dir("partial-refusal");
        let binary_home = root.join("bin");
        fs::create_dir_all(&binary_home).expect("binary home");
        let manifest_path = root.join("installer-manifest.json");
        {
            let mut inventory =
                Inventory::load(manifest_path.clone(), "linux-x64").expect("inventory");
            install_component(
                Component::Core,
                &binary_home,
                &mut inventory,
                &mut SecondBinaryRefusesSource,
            )
            .expect_err("second binary must be refused");
            // Deliberately NOT saving here: the record must already be on disk.
        }
        assert!(desired_binary_path(&binary_home, "ck-subc").is_file());
        assert!(!binary_home.join(platform_binary("ck-subc-mcp")).exists());

        let mut reloaded = Inventory::load(manifest_path, "linux-x64").expect("reload from disk");
        assert!(
            reloaded.owns_path(
                "managed-binary",
                &desired_binary_path(&binary_home, "ck-subc")
            ),
            "the accepted binary's ownership record must have survived on disk"
        );
        // Re-run with a source that accepts the rest: the first is a no-op.
        install_component(
            Component::Core,
            &binary_home,
            &mut reloaded,
            &mut FakeSource,
        )
        .expect("re-run after a partial refusal installs the rest cleanly");
        assert!(is_installed(Component::Core, &binary_home, &reloaded));
        let mut expected = vec![
            "ck-subc",
            "ck-subc-mcp",
            "ck-script-runner-bun",
            "ck-script-runner-python",
            "ck-nats-engine",
            "ck-nats-server",
            "ck-bus",
        ];
        if desktop_session::current() == DesktopSession::Ready {
            expected.push("ck-menu");
        }
        let expected = expected
            .into_iter()
            .map(|binary| desired_binary_path(&binary_home, binary))
            .collect::<BTreeSet<_>>();
        let recorded = reloaded.paths_for_kind("managed-binary");
        assert_eq!(recorded.len(), expected.len());
        assert_eq!(recorded.into_iter().collect::<BTreeSet<_>>(), expected);
    }

    #[test]
    fn synapse_uses_the_full_declared_platform_asset_sets() {
        assert_eq!(
            component_binaries_for_target(Component::Synapse, AlphaTarget::DarwinArm64),
            [
                "ck-synapse",
                "ck-synapse-worker-ane-direct",
                "ck-synapse-worker-llama",
            ]
        );
        for target in [
            AlphaTarget::LinuxX64,
            AlphaTarget::LinuxArm64,
            AlphaTarget::WindowsX64,
        ] {
            for driver in [true, false] {
                let mut expected = vec![
                    "ck-synapse",
                    "ck-synapse-worker-llama",
                    "ck-synapse-worker-cuda",
                    "ck-synapse-worker-vulkan",
                ];
                expected.retain(|binary| driver || *binary != "ck-synapse-worker-cuda");
                assert_eq!(
                    nvidia_driver::with(driver, || component_binaries_for_target(
                        Component::Synapse,
                        target
                    )),
                    expected
                );
            }
        }
        assert_eq!(
            nvidia_driver::with(true, || component_binaries_for_target(
                Component::Synapse,
                AlphaTarget::WindowsArm64
            )),
            [
                "ck-synapse",
                "ck-synapse-worker-llama",
                "ck-synapse-worker-vulkan",
            ]
        );
    }

    #[test]
    fn synapse_arm_release_requires_the_workers_and_is_not_older_than_the_first_arm_release() {
        for target in [AlphaTarget::LinuxArm64, AlphaTarget::WindowsArm64] {
            for (tag, version, has_vulkan, available) in [
                ("v0.1.0-alpha.2", None, true, false),
                ("v0.1.0-alpha.2", Some("0.1.0"), true, false),
                ("synapse-v0.1.0-alpha.2", None, true, false),
                ("latest", Some("0.1.0-alpha.2"), true, false),
                ("v0.1.0-alpha.3", None, false, false),
                ("v0.1.0-alpha.3", None, true, true),
                ("v0.1.0-alpha.10", None, true, true),
                ("latest", None, true, true),
            ] {
                let mut index = index_with_core_linux();
                let mut synapse = index.components["core"].clone();
                synapse.release = tag.into();
                synapse.version = version.map(str::to_owned);
                let mut assets = BTreeMap::from([
                    ("ck-synapse".into(), asset(None)),
                    ("ck-synapse-worker-llama".into(), asset(None)),
                ]);
                if target == AlphaTarget::LinuxArm64 {
                    assets.insert("ck-synapse-worker-cuda".into(), asset(None));
                }
                if has_vulkan {
                    assets.insert("ck-synapse-worker-vulkan".into(), asset(None));
                }
                synapse.assets.insert(target.label().into(), assets);
                index.components.insert("synapse".into(), synapse);
                let mut source = ReleaseArtifactSource::from_index(index, target);
                let availability = source.release_availability(Component::Synapse).unwrap();
                assert_eq!(
                    availability == ReleaseAvailability::Available,
                    available,
                    "{target} {tag} {version:?} {has_vulkan}: {availability:?}"
                );
            }
        }
    }

    #[test]
    fn synapse_release_is_available_with_or_without_the_retired_opctl() {
        for ships_opctl in [true, false] {
            let mut index = index_with_core_linux();
            let mut synapse = index.components["core"].clone();
            let mut assets = std::collections::BTreeMap::from([
                ("ck-synapse".into(), asset(Some("0.16.0"))),
                ("ck-synapse-worker-llama".into(), asset(None)),
                ("ck-synapse-worker-cuda".into(), asset(None)),
                ("ck-synapse-worker-vulkan".into(), asset(None)),
            ]);
            if ships_opctl {
                assets.insert("ck-synapse-opctl".into(), asset(None));
            }
            synapse.assets.insert("linux-x64".into(), assets);
            index.components.insert("synapse".into(), synapse);
            let mut source = ReleaseArtifactSource::from_index(index, AlphaTarget::LinuxX64);
            assert_eq!(
                source.release_availability(Component::Synapse).unwrap(),
                ReleaseAvailability::Available
            );
            // The size that setup announces is the sum of these.
            for driver in [true, false] {
                let mut expected = vec![
                    ("ck-synapse", 12_345),
                    ("ck-synapse-worker-llama", 12_345),
                    ("ck-synapse-worker-cuda", 12_345),
                    ("ck-synapse-worker-vulkan", 12_345),
                ];
                expected.retain(|(binary, _)| driver || *binary != "ck-synapse-worker-cuda");
                let summary =
                    nvidia_driver::with(driver, || source.release_summary(Component::Synapse));
                assert_eq!(summary.unwrap().assets, expected);
            }
        }
    }

    #[test]
    fn setup_stack_binary_sets_match_the_target_releases_and_upgrade_roster() {
        for (component, module_id, binaries) in [
            (Component::Callosum, "callosum", &["ck-callosum"][..]),
            (
                Component::Thalamus,
                "thalamus-harness",
                &["ck-thalamus-harness"][..],
            ),
            (Component::Prefrontal, "prefrontal", &["ck-prefrontal"][..]),
            (Component::Occipital, "occipital", &["ck-occipital"][..]),
            (Component::Colliculus, "colliculus", &["ck-colliculus"][..]),
            (Component::Engram, "engram", &["ck-engram"][..]),
            (Component::Motor, "motor", &["ck-motor"][..]),
            (Component::Wernicke, "wernicke", &["ck-wernicke"][..]),
        ] {
            for target in AlphaTarget::ALL {
                assert_eq!(
                    component_binaries_for_target(component, target),
                    binaries,
                    "{target}"
                );
            }
            let upgrades = upgrade_roster([component]);
            assert_eq!(
                upgrades
                    .iter()
                    .map(|entry| entry.binary)
                    .collect::<Vec<_>>(),
                binaries
            );
            assert_eq!(upgrades[0].module_id(), Some(module_id));
            assert!(upgrades[1..]
                .iter()
                .all(|entry| entry.module_id().is_none()));
        }
    }

    fn asset(reports: Option<&str>) -> super::super::release_index::IndexAsset {
        super::super::release_index::IndexAsset {
            url: "http://127.0.0.1/archive.zip".to_string(),
            source_url: None,
            sha256: "ab".repeat(32),
            bytes: 12_345,
            reports: reports.map(str::to_string),
            executable_sha256: None,
        }
    }

    #[test]
    fn pre_python_install_still_counts_as_core_but_setup_adds_python() {
        let root = fixture_dir("core-before-python");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let mut inventory = Inventory::load(root.join("inventory.json"), "linux-x64").unwrap();
        for binary in ["ck-subc", "ck-subc-mcp", "ck-script-runner-bun"] {
            let path = fixture_binary_path(&bin, binary);
            fs::write(&path, binary).unwrap();
            inventory.record("managed-binary", &path, Map::new());
        }
        assert!(component_is_owned(Component::Core, &bin, &inventory));
        assert_eq!(installed_components(&inventory), [Component::Core]);
        assert!(!is_installed(Component::Core, &bin, &inventory));
        install_component(Component::Core, &bin, &mut inventory, &mut FakeSource).unwrap();
        let python = bin.join(platform_binary("ck-script-runner-python"));
        assert!(python.is_file());
        assert!(inventory.owns_path("managed-binary", &python));
        assert!(is_installed(Component::Core, &bin, &inventory));
        assert_eq!(
            fs::read(bin.join(platform_binary("ck-script-runner-bun"))).unwrap(),
            b"ck-script-runner-bun"
        );
    }

    fn index_with_core_linux() -> ReleaseIndex {
        use super::super::release_index::fixture_component;

        let mut binaries = std::collections::BTreeMap::new();
        binaries.insert("ck-subc".to_string(), asset(Some("0.16.0")));
        binaries.insert("ck-subc-mcp".to_string(), asset(None));
        binaries.insert("ck-script-runner-bun".to_string(), asset(None));
        binaries.insert("ck-script-runner-python".to_string(), asset(None));
        binaries.insert("ck-nats-engine".to_string(), asset(None));
        binaries.insert("ck-nats-server".to_string(), asset(None));
        binaries.insert("ck-bus".to_string(), asset(Some("0.3.0")));
        binaries.insert(MENU_BINARY.to_string(), asset(Some("0.16.0")));
        let mut targets = std::collections::BTreeMap::new();
        targets.insert("linux-x64".to_string(), binaries);
        let mut components = std::collections::BTreeMap::new();
        components.insert(
            "core".to_string(),
            fixture_component("subc-core-v0.16.0", "0.16.0", targets),
        );
        ReleaseIndex {
            schema: 1,
            channel: "alpha".to_string(),
            generated_at_ms: 1_788_425_000_000,
            components,
        }
    }

    #[test]
    fn core_adds_ck_bus_without_replacing_daemon_from_a_different_release() {
        use super::super::model::{
            ComponentState, PartialInstall, PlatformObservation, SetupObserved, SetupOperation,
            SetupRequest,
        };

        let index = index_with_core_linux();
        let daemon_digest = &index.components["core"].assets["linux-x64"]["ck-subc"].sha256;
        for digest in [daemon_digest.clone(), "cd".repeat(32)] {
            let root = fixture_dir("pre-bus-core");
            let bin = root.join("bin");
            fs::create_dir_all(&bin).unwrap();
            let mut inventory = Inventory::load(root.join("inventory.json"), "linux-x64").unwrap();
            for &binary in setup_binaries_for_target(Component::Core, AlphaTarget::LinuxX64)
                .iter()
                .filter(|&&binary| binary != "ck-bus")
            {
                let path = fixture_binary_path(&bin, binary);
                fs::write(&path, binary).unwrap();
                let fields =
                    serde_json::from_value(serde_json::json!({"archive_sha256": digest})).unwrap();
                inventory.record("managed-binary", &path, fields);
            }
            assert!(component_is_owned(Component::Core, &bin, &inventory));
            assert!(is_later_companion(Component::Core, "ck-bus"));
            let (missing_commands, module_matches_release) = partial_install(
                Component::Core,
                &bin,
                &inventory,
                &index,
                AlphaTarget::LinuxX64,
            )
            .unwrap();
            assert_eq!(missing_commands, ["ck-bus"]);
            assert!(module_matches_release);
            let mut observed = SetupObserved::unconfigured_current_host();
            observed.platform = PlatformObservation::Supported(AlphaTarget::LinuxX64);
            observed
                .components
                .insert(Component::Claustrum, ComponentState::Correct);
            observed.owned_auth_version = Some(super::super::planner::SETUP_VAULT_FLOOR.parse());
            observed.partial_installs.insert(
                Component::Core,
                PartialInstall {
                    missing_commands,
                    module_matches_release,
                    module_state: ComponentState::Correct,
                },
            );
            let plan = super::super::planner::plan_setup(
                &observed,
                &SetupRequest::install(vec![Component::Claustrum]),
            );
            assert!(plan.is_authorized(), "{}", plan.render());
            assert!(plan.operations.contains(&SetupOperation::InstallComponent {
                component: Component::Core
            }));
            assert!(plan
                .operations
                .contains(&SetupOperation::ConfigureMessageBus));
            assert!(!plan.render().contains("run ck upgrade, then ck setup"));
            install_component(Component::Core, &bin, &mut inventory, &mut FakeSource).unwrap();
            assert!(is_installed(Component::Core, &bin, &inventory));
            for &binary in setup_binaries_for_target(Component::Core, AlphaTarget::LinuxX64)
                .iter()
                .filter(|&&binary| binary != "ck-bus")
            {
                assert_eq!(
                    fs::read(installed_binary_path(&bin, binary, &inventory)).unwrap(),
                    binary.as_bytes()
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn setup_refuses_unowned_ck_bus_without_running_its_version_probe() {
        use super::super::model::{PlanOutcome, PlatformObservation, SetupObserved, SetupRequest};
        let root = fixture_dir("setup-unowned-ck-bus");
        let bus = root.join("ck-bus");
        let sentinel = root.join("version-probe-ran");
        let inventory = Inventory::load(root.join("inventory.json"), "linux-x64").unwrap();
        let index = index_with_core_linux();
        for version in ["0.3.0", "0.0.1"] {
            crate::setup::test_exec::write_executable(
                &bus,
                format!(
                    "#!/bin/sh\ntouch '{}'\necho 'ck-bus {version}'\n",
                    sentinel.display()
                )
                .as_bytes(),
            );
            let mut observed = SetupObserved::unconfigured_current_host();
            observed.platform = PlatformObservation::Supported(AlphaTarget::LinuxX64);
            observed.unowned_binaries.insert(
                Component::Core,
                observe_unowned_binaries(
                    Component::Core,
                    root.path(),
                    &inventory,
                    &index,
                    AlphaTarget::LinuxX64,
                ),
            );
            let plan =
                super::super::planner::plan_setup(&observed, &SetupRequest::install(Vec::new()));
            assert!(!sentinel.exists(), "setup ran the unowned ck-bus probe");
            assert_eq!(
                plan.blocking_outcome(),
                Some(&PlanOutcome::Refusal {
                    reason: super::super::text::unowned_binary_refusal(&bus),
                })
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn observation_records_only_unowned_destinations_and_their_versions() {
        let root = ScratchDir::new("setup-unowned-observation");
        let daemon = root.join("ck-subc");
        let mcp = root.join("ck-subc-mcp");
        crate::setup::test_exec::write_executable(
            &daemon,
            b"#!/bin/sh\necho 'ck-subc 0.20.98+local'\n",
        );
        fs::write(&mcp, "not executable").unwrap();
        let inventory = Inventory::load(root.join("inventory.json"), "linux-x64").unwrap();
        let binaries = observe_unowned_binaries(
            Component::Core,
            root.path(),
            &inventory,
            &index_with_core_linux(),
            AlphaTarget::LinuxX64,
        );
        assert_eq!(
            binaries,
            vec![
                UnownedBinary {
                    path: daemon.clone(),
                    version: Some("0.20.98+local".to_string()),
                    release_version: Some("0.16.0".to_string())
                },
                UnownedBinary {
                    path: mcp,
                    version: None,
                    release_version: Some("0.16.0".to_string())
                },
            ]
        );
        let mut inventory = inventory;
        inventory.record("managed-binary", &daemon, Map::new());
        assert_eq!(
            observe_unowned_binaries(
                Component::Core,
                root.path(),
                &inventory,
                &index_with_core_linux(),
                AlphaTarget::LinuxX64
            )
            .len(),
            1
        );
    }

    /// The first `--version` of a freshly placed binary is one half of its
    /// acceptance: setup runs it directly after writing it, and nothing has run
    /// that file before. When that first run is slow, the short bound meant for
    /// a foreign program must not refuse setup's own fresh placement.
    #[cfg(unix)]
    #[test]
    fn acceptance_probe_outlasts_a_slow_first_run_of_a_placed_binary() {
        let root = fixture_dir("setup-slow-first-run-acceptance");
        let binary_home = root.join("bin");
        fs::create_dir_all(&binary_home).expect("binary home");
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").expect("inventory");
        let mut source = SlowFirstRunSource {
            ledger: root.join("first-run-ledger"),
            first_run_delay: std::time::Duration::from_millis(2_500),
        };

        install_component(Component::Core, &binary_home, &mut inventory, &mut source)
            .expect("a placed binary's slow first run must not refuse its acceptance");
        assert!(is_installed(Component::Core, &binary_home, &inventory));

        // The same component installed again is a no-op: the ownership rows
        // are what setup placed, read back unchanged.
        install_component(Component::Core, &binary_home, &mut inventory, &mut source)
            .expect("repeat install after a slow first run");
        assert_eq!(
            inventory.paths_for_kind("managed-binary").len(),
            setup_binaries_for_target(Component::Core, host_alpha_target()).len()
        );
    }

    /// The short bound is for binaries setup does not own. A foreign program
    /// at a managed destination that hangs on `--version` must still be
    /// refused quickly; the longer bound for setup's own fresh placements
    /// must not leak into it.
    #[cfg(unix)]
    #[test]
    fn unowned_binary_that_hangs_on_version_is_refused_within_the_short_bound() {
        let root = fixture_dir("setup-unowned-hang");
        let hang = root.join("hang");
        crate::setup::test_exec::write_executable(&hang, b"#!/bin/sh\nexec sleep 60\n");
        let start = std::time::Instant::now();
        assert_eq!(observed_binary_version(&hang), None);
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(4),
            "an unowned binary that hangs must be refused within the short bound, waited {elapsed:?}"
        );
    }

    #[test]
    fn absent_component_is_not_yet_published() {
        let mut source =
            ReleaseArtifactSource::from_index(index_with_core_linux(), AlphaTarget::LinuxX64);
        assert_eq!(
            source
                .release_availability(Component::Aft)
                .expect("availability"),
            ReleaseAvailability::NotYetPublished {
                release_tag: "no published release".to_string(),
                missing_asset: "ck-aft-linux-x64.zip".to_string(),
            }
        );
    }

    #[test]
    fn present_component_missing_host_target_names_the_missing_asset() {
        let mut source =
            ReleaseArtifactSource::from_index(index_with_core_linux(), AlphaTarget::DarwinArm64);
        assert_eq!(
            source
                .release_availability(Component::Core)
                .expect("availability"),
            ReleaseAvailability::NotYetPublished {
                release_tag: "subc-core-v0.16.0".to_string(),
                missing_asset: "ck-subc-darwin-arm64.zip".to_string(),
            }
        );
    }

    #[test]
    fn complete_host_assets_are_available() {
        let mut source =
            ReleaseArtifactSource::from_index(index_with_core_linux(), AlphaTarget::LinuxX64);
        assert_eq!(
            source
                .release_availability(Component::Core)
                .expect("availability"),
            ReleaseAvailability::Available
        );
    }

    #[test]
    fn clock_failure_in_setup_downloads_preserves_raw_detail_only_for_verbose_or_the_log() {
        let mut source =
            ReleaseArtifactSource::from_index(index_with_core_linux(), AlphaTarget::LinuxX64);
        let raw = "curl: (60) SSL certificate problem: certificate is not yet valid";
        let logged = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = logged.clone();
        super::super::presentation::with_test_listener(
            std::sync::Arc::new(move |event| {
                if let super::super::presentation::SetupEvent::Log { line } = event {
                    sink.lock().unwrap().push(line);
                }
            }),
            || {
                for sentence in [
                    source.network_download_error("ck-mc", raw),
                    source.network_index_error(raw),
                ] {
                    assert!(sentence.starts_with("This computer's clock may be wrong. It says "));
                    assert!(!sentence.contains(raw));
                }
            },
        );
        assert_eq!(*logged.lock().unwrap(), [raw, raw]);
        source.set_download_context(Component::Mc, true);
        assert!(source.network_download_error("ck-mc", raw).ends_with(raw));
    }

    #[test]
    fn network_download_refusal_names_the_retry_and_hides_transport_detail() {
        let mut source =
            ReleaseArtifactSource::from_index(index_with_core_linux(), AlphaTarget::LinuxX64);
        source.set_download_context(Component::Mc, false);
        let hidden = source.network_download_error("ck-mc", "curl: (7) connection refused");
        assert_eq!(
            hidden,
            "could not reach GitHub to download ck-mc (network error); nothing was installed. Retry: ck setup mc"
        );
        let index_hidden = source.network_index_error("curl: (7) connection refused");
        assert!(
            !index_hidden.contains("curl: (7) connection refused"),
            "index transport details must also stay behind --verbose: {index_hidden}"
        );
        source.set_download_context(Component::Mc, true);
        let verbose = source.network_download_error("ck-mc", "curl: (7) connection refused");
        assert!(
            verbose.contains("curl: (7) connection refused"),
            "{verbose}"
        );
        assert!(source
            .network_index_error("curl: (7) connection refused")
            .contains("curl: (7) connection refused"));
    }

    #[test]
    fn a_failed_index_download_names_an_inspecting_program_only_if_it_is_the_cause() {
        let mut source =
            ReleaseArtifactSource::from_index(index_with_core_linux(), AlphaTarget::LinuxX64);
        source.set_download_context(Component::Mc, false);
        let plain = source.network_index_error("");
        for accepted in [true, false] {
            source.obstacle = Some(Obstacle::Inspected(inspected_network::Inspected {
                accepted,
                reason: String::new(),
            }));
            let message = source.network_index_error("");
            assert_eq!(message == plain, accepted, "{message}");
            assert_eq!(
                message.contains("Ask the administrator to add the certificate"),
                !accepted,
                "{message}"
            );
            assert!(message.ends_with(" Retry: ck setup mc"), "{message}");
        }
    }

    #[test]
    fn reports_some_acceptance_passes_and_fails_on_the_version_line() {
        let mut source =
            ReleaseArtifactSource::from_index(index_with_core_linux(), AlphaTarget::LinuxX64);
        assert_eq!(
            source
                .acceptance(Component::Core, "ck-subc")
                .expect("acceptance"),
            Acceptance::Reports("0.16.0".to_string())
        );
        let reports = Acceptance::Reports("0.16.0".to_string());
        assert!(check_reported("ck-subc 0.16.0\n", &reports).is_ok());
        assert!(check_reported("ck-subc v0.16.0\n", &reports).is_ok());
        assert!(check_reported("ck-subc 0.15.0\n", &reports).is_err());
    }

    #[test]
    fn reports_none_requires_a_name_and_version() {
        let mut source =
            ReleaseArtifactSource::from_index(index_with_core_linux(), AlphaTarget::LinuxX64);
        assert_eq!(
            source
                .acceptance(Component::Core, "ck-subc-mcp")
                .expect("acceptance"),
            Acceptance::RunsAndReports
        );
        assert!(check_reported("ck-subc-mcp 0.1.0\n", &Acceptance::RunsAndReports).is_ok());
        assert!(check_reported("\n", &Acceptance::RunsAndReports).is_err());
    }

    #[test]
    fn available_core_index_plans_install_and_places_available_extras() {
        let mut source =
            ReleaseArtifactSource::from_index(index_with_core_linux(), AlphaTarget::LinuxX64);
        assert_eq!(
            source.release_availability(Component::Core).unwrap(),
            ReleaseAvailability::Available
        );
        let mut observed = super::super::model::SetupObserved::unconfigured_current_host();
        observed.platform =
            super::super::model::PlatformObservation::Supported(AlphaTarget::LinuxX64);
        observed
            .releases
            .insert(Component::Core, ReleaseAvailability::Available);
        observed
            .releases
            .insert(Component::Aft, ReleaseAvailability::Available);
        let plan = super::super::planner::plan_setup(
            &observed,
            &super::super::model::SetupRequest::install(Vec::new()),
        );
        assert!(plan.operations.iter().any(|operation| matches!(
            operation,
            super::super::model::SetupOperation::InstallComponent {
                component: Component::Core
            }
        )));
        assert!(plan.operations.iter().any(|operation| matches!(
            operation,
            super::super::model::SetupOperation::InstallComponent {
                component: Component::Aft
            }
        )));
    }

    fn index_with_all_components_linux() -> ReleaseIndex {
        let mut index = index_with_core_linux();
        let entry = index.components["core"].clone();
        for component in Component::ALL {
            let mut entry = entry.clone();
            if component == Component::Claustrum {
                let floor = super::super::planner::SETUP_VAULT_FLOOR;
                entry.release = format!("claustrum-v{floor}");
                entry.version = Some(floor.into());
            }
            entry.assets.insert(
                "linux-x64".to_string(),
                setup_binaries_for_session(component, AlphaTarget::LinuxX64, DesktopSession::Ready)
                    .iter()
                    .map(|binary| (binary.to_string(), asset(Some("0.16.0"))))
                    .chain(
                        extra_required_assets(component, AlphaTarget::LinuxX64)
                            .iter()
                            .map(|name| (name.to_string(), asset(None))),
                    )
                    .collect(),
            );
            index
                .components
                .insert(component.label().to_string(), entry);
        }
        let app = Component::AlfonsoDesktop.label();
        index
            .components
            .get_mut(app)
            .and_then(|entry| entry.assets.get_mut("linux-x64")?.get_mut(app))
            .unwrap()
            .executable_sha256 = Some("ab".repeat(32));
        index
    }

    fn setup_plan_from_source(
        source: &mut ReleaseArtifactSource,
        picks: Vec<Component>,
    ) -> super::super::planner::SetupPlan {
        use super::super::model::{PlatformObservation, SetupObserved, SetupRequest};

        let mut observed = SetupObserved::unconfigured_current_host();
        observed.platform = PlatformObservation::Supported(source.target);
        if matches!(
            source.target,
            AlphaTarget::WindowsX64 | AlphaTarget::WindowsArm64
        ) {
            observed.components.insert(
                Component::Core,
                super::super::model::ComponentState::Correct,
            );
        }
        for component in Component::ALL {
            let availability = source
                .release_availability(component)
                .unwrap_or_else(|reason| ReleaseAvailability::Unresolvable { reason });
            observed.releases.insert(component, availability);
        }
        observed.claustrum_release = source
            .loaded_index()
            .ok()
            .and_then(|index| index.components.get("claustrum"))
            .map(|entry| {
                (
                    entry.release.clone(),
                    entry
                        .version
                        .as_deref()
                        .and_then(|v| CoreVersion::from_release(v).ok()),
                )
            });
        super::super::planner::plan_setup(&observed, &SetupRequest::install(picks))
    }

    #[test]
    fn setup_without_mc_index_entry_declares_plugin_only_and_installs_siblings() {
        use super::super::model::{PlanOutcome, SetupOperation};

        let mut index = index_with_all_components_linux();
        index.components.remove("mc");
        let mut source = ReleaseArtifactSource::from_index(index, AlphaTarget::LinuxX64);
        let plan = setup_plan_from_source(&mut source, Component::ALL.to_vec());
        let note = "Magic Context's module (ck-mc) isn't published for public installs yet. Magic Context runs fully inside its OpenCode and Pi plugin, so you don't need the module. Install the plugin with:\n  OpenCode:    npx @cortexkit/magic-context@latest setup\n  Pi:          npx @cortexkit/magic-context@latest setup --harness pi\n  Oh My Pi:    npx @cortexkit/magic-context@latest setup --harness omp\nThe module will install through `ck setup mc` once a release is published.";

        let outcome = PlanOutcome::DeclaredUnavailable {
            component: Component::Mc,
            message: note.to_string(),
        };
        assert!(plan.outcomes.contains(&outcome), "{:?}", plan.outcomes);
        assert_eq!(outcome.to_string(), note);
        assert!(!outcome.blocks_execution());
        assert!(plan.is_authorized());
        for component in Component::ALL {
            assert_eq!(
                plan.operations
                    .contains(&SetupOperation::InstallComponent { component }),
                component != Component::Mc,
                "{component}"
            );
        }
        assert!(!plan.outcomes.iter().any(|outcome| matches!(
            outcome,
            PlanOutcome::ReleaseIncomplete { .. } | PlanOutcome::ReleaseUnresolvable { .. }
        )));
    }

    #[test]
    fn setup_with_mc_index_entry_still_installs_mc() {
        use super::super::model::{PlanOutcome, SetupOperation};

        let mut source = ReleaseArtifactSource::from_index(
            index_with_all_components_linux(),
            AlphaTarget::LinuxX64,
        );
        let plan = setup_plan_from_source(&mut source, Component::ALL.to_vec());

        assert!(plan.is_authorized());
        assert!(plan.operations.contains(&SetupOperation::InstallComponent {
            component: Component::Mc,
        }));
        assert!(!plan.outcomes.iter().any(|outcome| matches!(
            outcome,
            PlanOutcome::DeclaredUnavailable {
                component: Component::Mc,
                ..
            }
        )));
    }

    #[test]
    fn setup_windows_uses_target_assets_for_mc_and_prefrontal() {
        let binaries = [
            (Component::Mc, "ck-mc"),
            (Component::Prefrontal, "ck-prefrontal"),
        ];
        for target in [AlphaTarget::WindowsX64, AlphaTarget::WindowsArm64] {
            let mut index = index_with_all_components_linux();
            for (component, binary) in binaries {
                index
                    .components
                    .get_mut(component.label())
                    .unwrap()
                    .assets
                    .insert(target.label().into(), [(binary.into(), asset(None))].into());
            }
            let mut source = ReleaseArtifactSource::from_index(index, target);
            for (component, binary) in binaries {
                assert_eq!(
                    source.release_availability(component).unwrap(),
                    ReleaseAvailability::Available,
                    "{target}: {component}"
                );
                assert_eq!(
                    source.release_summary(component).unwrap().assets,
                    [(binary, 12_345)],
                    "{target}: {component}"
                );
            }
        }
    }

    #[test]
    fn setup_without_mc_index_entry_uses_the_owners_note_on_windows_too() {
        use super::super::model::PlanOutcome;

        for target in [AlphaTarget::WindowsX64, AlphaTarget::WindowsArm64] {
            let mut index = index_with_all_components_linux();
            index.components.remove("mc");
            let mut source = ReleaseArtifactSource::from_index(index, target);
            let plan = setup_plan_from_source(&mut source, vec![Component::Mc]);

            assert!(plan.outcomes.contains(&PlanOutcome::DeclaredUnavailable {
                component: Component::Mc,
                message: super::super::text::MC_UNPUBLISHED_NOTE.to_string(),
            }));
        }
    }

    #[test]
    fn setup_index_load_failure_blocks_core_without_installing_siblings() {
        use super::super::model::{PlanOutcome, SetupOperation};

        for refusal in [
            IndexRefusal::Unreachable {
                url: "https://example.invalid/index.json".to_string(),
                reason: "connection refused".to_string(),
            },
            IndexRefusal::Malformed {
                url: "https://example.invalid/index.json".to_string(),
                reason: "invalid index".to_string(),
            },
        ] {
            let mut source = ReleaseArtifactSource::from_index(
                index_with_all_components_linux(),
                AlphaTarget::LinuxX64,
            );
            source.index = Some(Err(refusal));
            let reason = source.ensure_index().expect_err("index must fail to load");
            let plan = setup_plan_from_source(&mut source, Component::ALL.to_vec());

            assert!(plan.outcomes.contains(&PlanOutcome::ReleaseUnresolvable {
                component: Component::Core,
                reason,
            }));
            assert!(!plan.is_authorized());
            assert!(!plan
                .operations
                .iter()
                .any(|operation| matches!(operation, SetupOperation::InstallComponent { .. })));
            assert!(!plan
                .outcomes
                .iter()
                .any(|outcome| matches!(outcome, PlanOutcome::DeclaredUnavailable { .. })));
        }
    }
    #[test]
    fn setup_component_needs_are_known_and_topological() {
        assert_eq!(component_needs(Component::Core), []);
        assert!(Component::ALL.windows(2).all(|pair| pair[0] < pair[1]));
        for (index, component) in Component::ALL.into_iter().enumerate() {
            for need in component_needs(component) {
                assert!(
                    Component::ALL[..index].contains(need),
                    "{component} needs {need}, which does not precede it"
                );
            }
        }
        // Every edge goes strictly earlier in the finite order, so none can
        // return to its starting component.
        assert_eq!(
            needs_closure([Component::Cerebellum])
                .into_iter()
                .collect::<Vec<_>>(),
            [
                Component::Core,
                Component::Claustrum,
                Component::Cingulate,
                Component::Entorhinal,
                Component::Cerebellum,
            ]
        );
    }

    #[test]
    fn setup_new_component_ids_and_repos_match_the_release_worker() {
        let worker = include_str!("../../../../infra/cortexkit-io-worker/src/components.ts");
        let components = worker
            .split_once("export const COMPONENTS: readonly ComponentSpec[] = [")
            .unwrap()
            .1
            .split_once("];")
            .unwrap()
            .0;
        for component in Component::ALL
            .into_iter()
            .filter(|component| component.is_installed_by_module_program())
        {
            let id = component.label();
            let row = format!("{{ id: \"{id}\", repository: \"cortexkit/{id}\",");
            assert!(
                components.lines().any(|line| line.trim().starts_with(&row)),
                "components.ts is missing the {id} → cortexkit/{id} release row"
            );
        }
    }

    fn darwin_cerebellum_index() -> ReleaseIndex {
        let mut index = index_with_core_linux();
        let mut entry = index.components["core"].clone();
        entry.assets.insert(
            "darwin-arm64".into(),
            [
                ("ck-cerebellum".into(), asset(Some("0.16.0"))),
                ("ck-cerebellum-native-host".into(), asset(None)),
            ]
            .into(),
        );
        index.components.insert("cerebellum".into(), entry);
        index
    }

    #[test]
    fn cerebellum_programs_per_target_and_only_macos_needs_the_native_host() {
        for (target, programs) in [
            (
                AlphaTarget::DarwinArm64,
                &["ck-cerebellum", "ck-cerebellum-native-host"][..],
            ),
            (AlphaTarget::LinuxX64, &["ck-cerebellum"][..]),
            (AlphaTarget::LinuxArm64, &["ck-cerebellum"][..]),
            (AlphaTarget::WindowsX64, &["ck-cerebellum"][..]),
            (AlphaTarget::WindowsArm64, &["ck-cerebellum"][..]),
        ] {
            assert_eq!(
                component_binaries_for_target(Component::Cerebellum, target),
                programs,
                "{target}"
            );
            assert!(
                has_checklist_build(Component::Cerebellum, target),
                "{target}"
            );
        }
        // Outside macOS a release with the module's program alone is complete.
        for target in NEW_CHROME_TARGETS {
            let mut index = darwin_cerebellum_index();
            let entry = index.components.get_mut("cerebellum").unwrap();
            entry.assets.clear();
            entry.assets.insert(
                target.label().into(),
                [("ck-cerebellum".into(), asset(Some("0.16.0")))].into(),
            );
            let mut source = ReleaseArtifactSource::from_index(index, target);
            assert_eq!(
                source.release_availability(Component::Cerebellum).unwrap(),
                ReleaseAvailability::Available,
                "{target}"
            );
            assert_eq!(
                source
                    .release_summary(Component::Cerebellum)
                    .unwrap()
                    .assets
                    .into_iter()
                    .map(|(binary, _)| binary)
                    .collect::<Vec<_>>(),
                ["ck-cerebellum"],
                "{target}"
            );
        }
    }

    const NEW_CHROME_TARGETS: [AlphaTarget; 4] = [
        AlphaTarget::LinuxX64,
        AlphaTarget::LinuxArm64,
        AlphaTarget::WindowsX64,
        AlphaTarget::WindowsArm64,
    ];

    #[test]
    fn linux_and_windows_place_the_native_host_only_when_the_release_has_it() {
        for target in NEW_CHROME_TARGETS {
            for listed in [false, true] {
                let mut index = darwin_cerebellum_index();
                let entry = index.components.get_mut("cerebellum").unwrap();
                let mut assets = entry.assets.remove("darwin-arm64").unwrap();
                if !listed {
                    assets.remove(NATIVE_HOST);
                }
                entry.assets.insert(target.label().into(), assets);
                let mut source = ReleaseArtifactSource::from_index(index, target);
                assert_eq!(
                    source.release_availability(Component::Cerebellum).unwrap(),
                    ReleaseAvailability::Available,
                    "{target}"
                );
                let release = source.release_binaries(Component::Cerebellum).unwrap();
                assert_eq!(release.contains(&NATIVE_HOST), listed, "{target}");

                let root = fixture_dir("cerebellum-native-host-optional");
                let binary_home = root.join("bin");
                fs::create_dir_all(&binary_home).unwrap();
                let mut inventory =
                    Inventory::load(root.join("installer-manifest.json"), target.label()).unwrap();
                install_component_for_target(
                    Component::Cerebellum,
                    target,
                    &binary_home,
                    &mut inventory,
                    &mut CompanionSource::release(&release),
                )
                .unwrap();
                let host = desired_binary_path(&binary_home, NATIVE_HOST);
                assert_eq!(host.is_file(), listed, "{target}");
                assert_eq!(inventory.owns_path("managed-binary", &host), listed);
                // Without the host, nothing about the installation is damaged.
                assert_eq!(
                    partial_install(
                        Component::Cerebellum,
                        &binary_home,
                        &inventory,
                        &source.cloned_index().unwrap(),
                        target
                    ),
                    None,
                    "{target}"
                );
            }
        }
    }

    #[test]
    fn removing_cerebellum_covers_the_native_host_on_every_system() {
        let root = fixture_dir("cerebellum-removal-paths");
        let inventory = Inventory::load(root.join("installer-manifest.json"), "test").unwrap();
        assert!(
            removal_binary_paths(Component::Cerebellum, &root, &inventory)
                .unwrap()
                .contains(&root.join(platform_binary(NATIVE_HOST)))
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn an_installation_without_the_native_host_counts_as_whole() {
        let root = fixture_dir("cerebellum-whole-without-host");
        let mut inventory = Inventory::load(root.join("installer-manifest.json"), "test").unwrap();
        let program = root.join(platform_binary("ck-cerebellum"));
        fs::write(&program, b"module").unwrap();
        inventory.record("managed-binary", &program, Map::new());
        assert!(is_installed(Component::Cerebellum, &root, &inventory));
        assert!(is_optional_companion(Component::Cerebellum, NATIVE_HOST));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_never_treats_the_native_host_as_optional() {
        assert!(!is_optional_companion(Component::Cerebellum, NATIVE_HOST));
        assert!(!is_later_companion(Component::Cerebellum, NATIVE_HOST));
    }

    #[test]
    fn setup_darwin_cerebellum_requires_the_extension_as_a_non_program_asset() {
        let mut source =
            ReleaseArtifactSource::from_index(darwin_cerebellum_index(), AlphaTarget::DarwinArm64);
        assert!(
            matches!(source.release_availability(Component::Cerebellum).unwrap(),
            ReleaseAvailability::NotYetPublished { missing_asset, .. } if missing_asset == "ck-cerebellum-extension-darwin-arm64.zip")
        );
        assert_eq!(
            component_binaries_for_target(Component::Cerebellum, AlphaTarget::DarwinArm64),
            ["ck-cerebellum", "ck-cerebellum-native-host"]
        );
    }

    #[test]
    fn setup_partial_cerebellum_uses_the_owned_program_archive_digest() {
        let root = fixture_dir("setup-partial-cerebellum");
        let program = root.join(platform_binary("ck-cerebellum"));
        fs::write(&program, b"module").unwrap();
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "darwin-arm64").unwrap();
        let index = darwin_cerebellum_index();
        let digest = &index.components["cerebellum"].assets["darwin-arm64"]["ck-cerebellum"].sha256;
        let observe = |inventory: &Inventory| {
            partial_install(
                Component::Cerebellum,
                &root,
                inventory,
                &index,
                AlphaTarget::DarwinArm64,
            )
        };
        assert_eq!(observe(&inventory), None);
        for (archive_sha256, same_release) in [("0".repeat(64), false), (digest.clone(), true)] {
            inventory.remove_owned_path("binary-placement", &program);
            inventory.record(
                "binary-placement",
                &program,
                [("archive_sha256".into(), Value::String(archive_sha256))]
                    .into_iter()
                    .collect(),
            );
            inventory.save().unwrap();
            let reloaded =
                Inventory::load(root.join("installer-manifest.json"), "darwin-arm64").unwrap();
            assert_eq!(
                observe(&reloaded),
                Some((vec!["ck-cerebellum-native-host"], same_release))
            );
        }
    }

    struct CompanionSource {
        release: Vec<&'static str>,
        fail_download: Option<&'static str>,
    }

    impl CompanionSource {
        fn release(release: &[&'static str]) -> Self {
            Self {
                release: release.to_vec(),
                fail_download: None,
            }
        }
    }

    impl ArtifactSource for CompanionSource {
        fn release_binaries(&mut self, _component: Component) -> Result<Vec<&'static str>, String> {
            Ok(self.release.clone())
        }

        fn install(
            &mut self,
            component: Component,
            binary: &str,
            destination: &Path,
        ) -> Result<PlacementDigests, String> {
            if self.fail_download == Some(binary) {
                return Err(format!(
                    "simulated download or checksum failure for {binary}"
                ));
            }
            FakeSource.install(component, binary, destination)
        }

        fn install_recorded(
            &mut self,
            component: Component,
            binary: &str,
            destination: &Path,
            inventory: &mut Inventory,
        ) -> Result<PlacementDigests, String> {
            if self.fail_download == Some(binary) {
                return Err(format!(
                    "simulated download or checksum failure for {binary}"
                ));
            }
            FakeSource.install_recorded(component, binary, destination, inventory)
        }

        fn acceptance(
            &mut self,
            _component: Component,
            binary: &str,
        ) -> Result<Acceptance, String> {
            if digest_only_binary(binary) {
                Ok(Acceptance::DigestOnly)
            } else {
                Ok(Acceptance::Reports("1.2.3".into()))
            }
        }

        #[cfg(windows)]
        fn verify(&mut self, destination: &Path, acceptance: &Acceptance) -> Result<(), String> {
            if *acceptance == Acceptance::DigestOnly {
                Ok(())
            } else {
                FakeSource.verify(destination, acceptance)
            }
        }
    }

    #[test]
    fn cerebellum_release_lists_optional_companions_without_requiring_them() {
        for with_helpers in [false, true] {
            let mut index = darwin_cerebellum_index();
            let assets = index
                .components
                .get_mut("cerebellum")
                .unwrap()
                .assets
                .get_mut("darwin-arm64")
                .unwrap();
            assets.insert("ck-cerebellum-extension".into(), asset(None));
            if with_helpers {
                assets.insert(CEREBELLUM_PIM.into(), asset(None));
                assets.insert(CEREBELLUM_FDA.into(), asset(None));
            }
            let mut source = ReleaseArtifactSource::from_index(index, AlphaTarget::DarwinArm64);
            assert_eq!(
                source.release_availability(Component::Cerebellum).unwrap(),
                ReleaseAvailability::Available
            );
            let summary = source.release_summary(Component::Cerebellum).unwrap();
            let names = summary
                .assets
                .into_iter()
                .map(|(binary, _)| binary)
                .collect::<Vec<_>>();
            let mut expected = vec!["ck-cerebellum", NATIVE_HOST];
            if with_helpers {
                expected.extend([CEREBELLUM_PIM, CEREBELLUM_FDA]);
            }
            assert_eq!(names, expected, "with_helpers={with_helpers}");
            for helper in [CEREBELLUM_PIM, CEREBELLUM_FDA] {
                assert!(digest_only_binary(helper));
            }
        }
        for target in NEW_CHROME_TARGETS {
            assert_eq!(
                component_optional_binaries_for_target(Component::Cerebellum, target),
                [NATIVE_HOST]
            );
        }
    }

    #[test]
    fn cerebellum_release_with_helpers_places_and_uninstalls_every_program() {
        use super::super::{
            runtime::{RuntimePaths, RuntimePlatform, SystemCommandRunner},
            uninstall::uninstall,
        };

        let root = fixture_dir("cerebellum-companions-install");
        let binary_home = root.join("bin");
        fs::create_dir_all(&binary_home).unwrap();
        let manifest = root.join("installer-manifest.json");
        let mut inventory = Inventory::load(manifest, "darwin-arm64").unwrap();
        let release = ["ck-cerebellum", NATIVE_HOST, CEREBELLUM_PIM, CEREBELLUM_FDA];
        install_component_for_target(
            Component::Cerebellum,
            AlphaTarget::DarwinArm64,
            &binary_home,
            &mut inventory,
            &mut CompanionSource::release(&release),
        )
        .unwrap();
        for binary in release {
            let path = desired_binary_path(&binary_home, binary);
            assert!(path.is_file(), "missing {}", path.display());
            assert_eq!(
                path.parent(),
                desired_binary_path(&binary_home, "ck-cerebellum").parent()
            );
            assert!(inventory.owns_path("managed-binary", &path), "{binary}");
        }
        let report = uninstall(
            RuntimePlatform::Linux,
            &RuntimePaths {
                definition: root.join("unit"),
                daemon: binary_home.join("ck-subc"),
                config_store_root: root.join("config-store"),
            },
            None,
            &mut SystemCommandRunner,
            &mut inventory,
            &root.join("subc.jsonc"),
            &[],
        )
        .unwrap();
        assert_eq!(report.removed.len(), release.len());
        for binary in release {
            assert!(!desired_binary_path(&binary_home, binary).exists());
        }
        assert!(inventory.paths_for_kind("managed-binary").is_empty());
    }

    #[test]
    fn cerebellum_release_without_helpers_places_only_the_existing_programs() {
        let root = fixture_dir("cerebellum-no-companions-install");
        let binary_home = root.join("bin");
        fs::create_dir_all(&binary_home).unwrap();
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "darwin-arm64").unwrap();
        install_component_for_target(
            Component::Cerebellum,
            AlphaTarget::DarwinArm64,
            &binary_home,
            &mut inventory,
            &mut CompanionSource::release(&["ck-cerebellum", NATIVE_HOST]),
        )
        .unwrap();
        for binary in ["ck-cerebellum", NATIVE_HOST] {
            assert!(desired_binary_path(&binary_home, binary).is_file());
        }
        for binary in [CEREBELLUM_PIM, CEREBELLUM_FDA] {
            assert!(!desired_binary_path(&binary_home, binary).exists());
        }
        assert_eq!(inventory.paths_for_kind("managed-binary").len(), 2);
    }

    #[test]
    fn failed_companion_download_rolls_back_every_new_cerebellum_program() {
        use crate::setup::install_journal::bootstrap::FileRecovery;

        let root = fixture_dir("cerebellum-companion-download-failure");
        let binary_home = root.join("bin");
        fs::create_dir_all(&binary_home).unwrap();
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "darwin-arm64").unwrap();
        let release = ["ck-cerebellum", NATIVE_HOST, CEREBELLUM_PIM, CEREBELLUM_FDA];
        let mut source = CompanionSource::release(&release);
        source.fail_download = Some(CEREBELLUM_PIM);
        inventory.start_transaction().unwrap();
        let error = install_component_for_target(
            Component::Cerebellum,
            AlphaTarget::DarwinArm64,
            &binary_home,
            &mut inventory,
            &mut source,
        )
        .unwrap_err();
        assert!(error.contains("download or checksum"), "{error}");
        assert!(
            desired_binary_path(&binary_home, "ck-cerebellum").is_file(),
            "the fixture must reach the helper after placing the main program"
        );
        inventory.undo_transaction(&mut FileRecovery).unwrap();
        for binary in release {
            let path = desired_binary_path(&binary_home, binary);
            assert!(!path.exists(), "rolled-back program remains: {binary}");
            assert!(!inventory.owns_path("managed-binary", &path));
        }
    }

    #[test]
    fn setup_removes_companions_omitted_by_the_selected_release() {
        let root = fixture_dir("cerebellum-companions-retired-by-setup");
        let binary_home = root.join("bin");
        fs::create_dir_all(&binary_home).unwrap();
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "darwin-arm64").unwrap();
        install_component_for_target(
            Component::Cerebellum,
            AlphaTarget::DarwinArm64,
            &binary_home,
            &mut inventory,
            &mut CompanionSource::release(&[
                "ck-cerebellum",
                NATIVE_HOST,
                CEREBELLUM_PIM,
                CEREBELLUM_FDA,
            ]),
        )
        .unwrap();
        install_component_for_target(
            Component::Cerebellum,
            AlphaTarget::DarwinArm64,
            &binary_home,
            &mut inventory,
            &mut CompanionSource::release(&["ck-cerebellum", NATIVE_HOST]),
        )
        .unwrap();
        for binary in [CEREBELLUM_PIM, CEREBELLUM_FDA] {
            let path = desired_binary_path(&binary_home, binary);
            assert!(!path.exists(), "retired program remains: {binary}");
            assert!(!inventory.owns_path("managed-binary", &path));
        }
        for binary in ["ck-cerebellum", NATIVE_HOST] {
            assert!(desired_binary_path(&binary_home, binary).is_file());
        }
    }

    #[cfg(unix)]
    #[test]
    fn setup_native_host_uses_digest_only_and_is_never_probed() {
        let root = fixture_dir("setup-unowned-native-host");
        let path = root.join("ck-cerebellum-native-host");
        let marker = root.join("was-executed");
        crate::setup::test_exec::write_executable(
            &path,
            format!(
                "#!/bin/sh\ntouch '{}'\necho 'native-host 0.16.0'\n",
                marker.display()
            )
            .as_bytes(),
        );
        let index = darwin_cerebellum_index();
        let inventory =
            Inventory::load(root.join("installer-manifest.json"), "darwin-arm64").unwrap();
        let findings = observe_unowned_binaries(
            Component::Cerebellum,
            &root,
            &inventory,
            &index,
            AlphaTarget::DarwinArm64,
        );
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].path, path);
        assert_eq!(findings[0].version, None);
        let mut source = ReleaseArtifactSource::from_index(index, AlphaTarget::DarwinArm64);
        let acceptance = source
            .acceptance(Component::Cerebellum, "ck-cerebellum-native-host")
            .unwrap();
        assert_eq!(acceptance, Acceptance::DigestOnly);
        verify_acceptance(&path, &acceptance).unwrap();
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[test]
    fn recording_setup_native_host_placement_never_probes_its_version() {
        let root = fixture_dir("setup-placed-native-host");
        let path = root.join(NATIVE_HOST);
        let marker = root.join(format!("{NATIVE_HOST}.was-run"));
        crate::setup::test_exec::write_executable(
            &path,
            b"#!/bin/sh\ntouch \"$0.was-run\"\necho 'native host 1.0.0'\n",
        );
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "darwin-arm64").unwrap();
        record_placement(
            Component::Cerebellum,
            NATIVE_HOST,
            &path,
            PlacementDigests {
                binary_sha256: digest_file(&path).unwrap(),
                archive_sha256: "12".repeat(32),
            },
            &Default::default(),
            None,
            &mut inventory,
        )
        .unwrap();
        assert!(
            !marker.exists(),
            "recording inventory must not execute the native host"
        );
        let row = inventory.entry_for_path("managed-binary", &path).unwrap();
        assert!(row.get("version").is_none());
        assert_eq!(row["archive_sha256"], "12".repeat(32));
    }
}
