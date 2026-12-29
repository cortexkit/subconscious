use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

use super::{
    app_bundle::{self, AppBundle},
    file_modes,
    model::{AlphaTarget, UpgradeTarget},
    release_index::{self, ReleaseIndexStores, SignedIndex},
    update_check::upgrade_target_index_path,
    upgrade_workspace,
};

/// Archive and binary names derived from the upgrade target and host tuple.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpgradeAssetNames {
    pub archive: String,
    pub binary: String,
}

pub fn convention_asset_names(target: UpgradeTarget, platform: AlphaTarget) -> UpgradeAssetNames {
    let binary = if super::synapse::cuda_bundle::applies(target.component, platform, target.binary)
    {
        super::synapse::cuda_bundle::worker_file(platform).into()
    } else if target.component == super::model::Component::AlfonsoDesktop {
        super::desktop::PROGRAM.into()
    } else {
        platform_binary(target.label())
    };
    UpgradeAssetNames {
        archive: format!("{}-{}.zip", target.label(), platform.label()),
        binary,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UpgradeAssetError {
    ReleaseIncomplete {
        missing_asset: String,
    },
    Download {
        asset: String,
        reason: String,
    },
    DigestMismatch {
        asset: String,
        expected: String,
        actual: String,
    },
    Extraction {
        asset: String,
        reason: String,
    },
    Io {
        asset: String,
        reason: String,
    },
}

impl std::fmt::Display for UpgradeAssetError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReleaseIncomplete { missing_asset } => {
                write!(
                    formatter,
                    "release-incomplete: missing asset {missing_asset}"
                )
            }
            Self::Download { asset, reason } => write!(formatter, "refusal: could not download {asset}: {reason}; try `ck upgrade` again when the release host is reachable"),
            Self::DigestMismatch {
                asset,
                expected,
                actual,
            } => write!(
                formatter,
                "refusal: SHA-256 mismatch for {asset}: expected {expected}, downloaded {actual}"
            ),
            Self::Extraction { asset, reason } => {
                write!(formatter, "refusal: could not extract {asset}: {reason}")
            }
            Self::Io { asset, reason } => write!(formatter, "refusal: {asset}: {reason}"),
        }
    }
}

impl std::error::Error for UpgradeAssetError {}

/// A downloaded candidate remains in its private workspace until the executor
/// has made a rollback copy and is ready to atomically replace its destination.
#[derive(Clone, Debug)]
pub struct PreparedUpgradeAsset {
    pub names: UpgradeAssetNames,
    pub candidate: PathBuf,
    /// Digest of the verified zip. Currency records this, not the extracted binary.
    pub archive_sha256: String,
    pub(super) replacement_step: Option<usize>,
    /// The staged steps for a program that lies in an app now or will after this.
    #[cfg(unix)]
    pub(super) app_placement: Option<super::install_journal::program::Placement>,
    pub(super) cuda_bundle: Option<super::synapse::cuda_bundle::Bundle>,
    pub(super) notices: Option<String>,
    pub(super) workspace: PathBuf,
}

impl PreparedUpgradeAsset {
    #[cfg(test)]
    pub(super) fn test_candidate(candidate: PathBuf, target: UpgradeTarget) -> Self {
        Self {
            names: convention_asset_names(target, AlphaTarget::LinuxX64),
            workspace: candidate.parent().unwrap().to_path_buf(),
            candidate,
            archive_sha256: "00".into(),
            replacement_step: None,
            #[cfg(unix)]
            app_placement: None,
            cuda_bundle: None,
            notices: None,
        }
    }

    /// Whether everything that this download replaces is kept already.
    pub(super) fn is_staged(&self) -> bool {
        #[cfg(unix)]
        if self.app_placement.is_some() {
            return true;
        }
        self.replacement_step.is_some()
    }

    /// The verified download itself. Only the app's is still there.
    pub(super) fn archive(&self) -> PathBuf {
        self.workspace.join(&self.names.archive)
    }

    pub fn cleanup(self) {
        upgrade_workspace::remove(&self.workspace);
    }
}

/// The unpacked programs that wait for their turn, by their names. Those that
/// got none, because the update ended before, are deleted with this.
#[derive(Default)]
pub(super) struct WaitingAssets(BTreeMap<String, PreparedUpgradeAsset>);

impl std::ops::Deref for WaitingAssets {
    type Target = BTreeMap<String, PreparedUpgradeAsset>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for WaitingAssets {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for WaitingAssets {
    fn drop(&mut self) {
        for asset in std::mem::take(&mut self.0).into_values() {
            asset.cleanup();
        }
    }
}

pub trait UpgradeAssetFetcher {
    /// Download the archive for `target` on `platform` and return the expected sha256.
    fn fetch_archive(
        &mut self,
        target: UpgradeTarget,
        platform: AlphaTarget,
        destination: &Path,
    ) -> Result<String, UpgradeAssetError>;
}

/// Downloads the archive URL named by a previously fetched signed index.
pub struct ReleaseUpgradeAssetFetcher {
    index: SignedIndex,
}

impl ReleaseUpgradeAssetFetcher {
    pub fn from_signed_index(index: SignedIndex) -> Self {
        Self { index }
    }

    #[cfg(test)]
    pub fn from_index(index: release_index::ReleaseIndex) -> Self {
        Self::from_signed_index(SignedIndex::unsigned_fixture(index))
    }

    pub(super) fn signed_index(&self) -> &SignedIndex {
        &self.index
    }

    pub(super) fn asset(
        &self,
        target: UpgradeTarget,
        platform: AlphaTarget,
    ) -> Option<&release_index::IndexAsset> {
        let (component, binary) = upgrade_target_index_path(target);
        self.index
            .components
            .get(component)?
            .assets
            .get(platform.label())?
            .get(binary)
    }

    pub(super) fn data_formats(
        &self,
        component: super::model::Component,
    ) -> Option<Result<super::release_stores::ReleaseFormats, String>> {
        self.index.data_formats_for(component)
    }

    pub(super) fn plexus_catalog(
        &self,
        platform: AlphaTarget,
    ) -> Option<&release_index::IndexAsset> {
        self.index
            .components
            .get("plexus")?
            .assets
            .get(platform.label())?
            .get(super::plexus_catalog::ASSET)
    }

    pub fn accepts_reported_version(&self, target: UpgradeTarget, platform: AlphaTarget) -> bool {
        self.asset(target, platform)
            .is_some_and(|asset| asset.reports.is_none())
    }

    /// The text that the program's `--version` must contain, if the list names one.
    pub(super) fn reports(&self, target: UpgradeTarget, platform: AlphaTarget) -> Option<String> {
        self.asset(target, platform)?.reports.clone()
    }
}

impl UpgradeAssetFetcher for ReleaseUpgradeAssetFetcher {
    fn fetch_archive(
        &mut self,
        target: UpgradeTarget,
        platform: AlphaTarget,
        destination: &Path,
    ) -> Result<String, UpgradeAssetError> {
        let (_, binary) = upgrade_target_index_path(target);
        let missing = || UpgradeAssetError::ReleaseIncomplete {
            missing_asset: format!("{}-{}.zip", binary, platform.label()),
        };
        let asset = self.asset(target, platform).ok_or_else(missing)?;
        let lock = super::archive_cache::upgrade_lock();
        let cache = lock.as_ref().map(|lock| lock.archive_cache());
        let expected = asset.sha256.to_ascii_lowercase();
        use super::archive_source::FileError;
        let name = || format!("{}-{}.zip", binary, platform.label());
        super::archive_cache::download(cache.as_ref(), asset.into(), &expected, destination)
            .map_err(|error| match error {
                FileError::Download(error) => UpgradeAssetError::Download {
                    asset: name(),
                    reason: error.reason(),
                },
                FileError::Local(reason) => UpgradeAssetError::Io {
                    asset: name(),
                    reason,
                },
                FileError::Digest { expected, actual } => UpgradeAssetError::DigestMismatch {
                    asset: name(),
                    expected,
                    actual,
                },
            })?;
        Ok(expected)
    }
}

/// Download the archive named by the index and verify it against the index
/// digest. Extraction is after the digest check: a corrupt archive must never
/// reach an extractor or a managed destination.
pub fn prepare_upgrade_asset<F: UpgradeAssetFetcher>(
    fetcher: &mut F,
    target: UpgradeTarget,
    platform: AlphaTarget,
) -> Result<PreparedUpgradeAsset, UpgradeAssetError> {
    prepare_upgrade_asset_with_runner(
        fetcher,
        target,
        platform,
        &mut super::runtime::SystemCommandRunner,
    )
}

pub(super) fn prepare_upgrade_asset_with_runner<
    F: UpgradeAssetFetcher,
    R: super::runtime::CommandRunner,
>(
    fetcher: &mut F,
    target: UpgradeTarget,
    platform: AlphaTarget,
    runner: &mut R,
) -> Result<PreparedUpgradeAsset, UpgradeAssetError> {
    let mut download = Download::new(target, platform)?;
    let names = &download.names;
    let archive = download.archive();

    #[cfg(unix)]
    file_modes::create_new_file(&archive, 0o600).map_err(|reason| UpgradeAssetError::Io {
        asset: names.archive.clone(),
        reason,
    })?;
    let expected = fetcher.fetch_archive(target, platform, &archive)?;
    file_modes::set_new_file_mode(&archive, 0o600).map_err(|reason| UpgradeAssetError::Io {
        asset: names.archive.clone(),
        reason,
    })?;
    let actual = sha256_file(&archive).map_err(|reason| UpgradeAssetError::Io {
        asset: names.archive.clone(),
        reason,
    })?;
    if actual != expected {
        return Err(UpgradeAssetError::DigestMismatch {
            asset: names.archive.clone(),
            expected,
            actual,
        });
    }
    download.sha256 = expected;
    download.unpack(runner)
}

/// An archive in its own workspace, on its way to a [`PreparedUpgradeAsset`].
pub(super) struct Download {
    target: UpgradeTarget,
    platform: AlphaTarget,
    names: UpgradeAssetNames,
    workspace: WorkspaceGuard,
    /// What the release list says about the archive, once it was checked.
    pub(super) sha256: String,
}

impl Download {
    pub(super) fn new(
        target: UpgradeTarget,
        platform: AlphaTarget,
    ) -> Result<Self, UpgradeAssetError> {
        Ok(Self {
            target,
            platform,
            names: convention_asset_names(target, platform),
            workspace: WorkspaceGuard(temporary_workspace(target)?),
            sha256: String::new(),
        })
    }

    /// Where the archive has to be downloaded to.
    pub(super) fn archive(&self) -> PathBuf {
        self.workspace.0.join(&self.names.archive)
    }

    /// Unpack the archive, which must have been checked, and look whether the
    /// program is in it.
    pub(super) fn unpack<R: super::runtime::CommandRunner>(
        self,
        runner: &mut R,
    ) -> Result<PreparedUpgradeAsset, UpgradeAssetError> {
        let archive = self.archive();
        let Self {
            target,
            platform,
            names,
            workspace,
            sha256,
        } = self;
        let extracted = workspace.0.join("extracted");
        let bundle =
            AppBundle::in_package(platform, target.binary, &archive).map_err(|reason| {
                UpgradeAssetError::Extraction {
                    asset: names.archive.clone(),
                    reason,
                }
            })?;
        let mut cuda_bundle = None;
        let extraction = if let Some(bundle) = &bundle {
            #[cfg(unix)]
            file_modes::create_private_directory(&extracted).map_err(|reason| {
                UpgradeAssetError::Io {
                    asset: names.archive.clone(),
                    reason,
                }
            })?;
            app_bundle::extract(&archive, &extracted, runner)
                .and_then(|()| bundle.read_notices(&extracted))
        } else if super::synapse::cuda_bundle::applies(target.component, platform, target.binary) {
            super::synapse::cuda_bundle::Bundle::extract(&archive, &extracted, platform).map(
                |(prepared, notices)| {
                    cuda_bundle = Some(prepared);
                    notices
                },
            )
        } else {
            super::release_zip::extract(&archive, &extracted, &names.binary)
        };
        let notices = extraction.map_err(|reason| UpgradeAssetError::Extraction {
            asset: names.archive.clone(),
            reason,
        })?;
        let candidate = if let Some(bundle) = &bundle {
            bundle.archive_executable(&extracted)
        } else {
            extracted.join(&names.binary)
        };
        if !candidate.is_file() {
            return Err(UpgradeAssetError::Extraction {
                asset: names.archive,
                reason: format!("archive did not contain {} at its root", names.binary),
            });
        }
        // The binary is executed after placement whatever mode the archive gave it.
        // File modes aren't part of an app bundle's signature.
        file_modes::set_new_file_mode(&candidate, 0o755).map_err(|reason| {
            UpgradeAssetError::Extraction {
                asset: names.archive.clone(),
                reason,
            }
        })?;
        #[cfg(not(target_os = "macos"))]
        if target.component == super::model::Component::AlfonsoDesktop {
            super::desktop::validate_helpers(&candidate).map_err(|reason| {
                UpgradeAssetError::Extraction {
                    asset: names.archive.clone(),
                    reason,
                }
            })?;
        }
        if target.component != super::model::Component::AlfonsoDesktop {
            let _ = fs::remove_file(&archive);
        }
        Ok(PreparedUpgradeAsset {
            names,
            candidate,
            archive_sha256: sha256,
            replacement_step: None,
            #[cfg(unix)]
            app_placement: None,
            cuda_bundle,
            notices,
            workspace: workspace.hand_off(),
        })
    }
}

/// Removes the temporary workspace on drop so every early return between
/// its creation and the handoff to a `PreparedUpgradeAsset` still cleans
/// up. The handoff disarms the guard: from then on
/// `PreparedUpgradeAsset::cleanup` owes the removal.
struct WorkspaceGuard(PathBuf);

impl WorkspaceGuard {
    fn hand_off(self) -> PathBuf {
        let workspace = self.0.clone();
        std::mem::forget(self);
        workspace
    }
}

impl Drop for WorkspaceGuard {
    fn drop(&mut self) {
        upgrade_workspace::remove(&self.0);
    }
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    // In pieces, because a release archive can have hundreds of megabytes.
    let mut hash = Sha256::new();
    fs::File::open(path)
        .and_then(|mut file| std::io::copy(&mut file, &mut hash))
        .map_err(|error| format!("could not read {}: {error}", path.display()))?;
    Ok(format!("{:x}", hash.finalize()))
}

fn temporary_workspace(target: UpgradeTarget) -> Result<PathBuf, UpgradeAssetError> {
    upgrade_workspace::create(target.label()).map_err(|reason| UpgradeAssetError::Io {
        asset: target.label().to_string(),
        reason,
    })
}

fn platform_binary(binary: &str) -> String {
    if cfg!(windows) {
        format!("{binary}.exe")
    } else {
        binary.to_string()
    }
}

#[cfg(test)]
#[test]
fn download_failure_does_not_claim_the_release_asset_is_missing() {
    let root = cortexkit_test_support::ScratchDir::new("upgrade-download-refusal");
    let target = super::components::upgrade_roster([super::model::Component::Aft])[0];
    let index: release_index::ReleaseIndex = serde_json::from_value(serde_json::json!({
        "schema":1, "channel":"alpha", "generated_at_ms":0,
        "components":{"aft":{"release":"v1.0.0", "version":"1.0.0",
            "assets":{"linux-x64":{"ck-aft":{"url":"http://127.0.0.1:0/ck-aft.zip", "sha256":"00"}}}}}
    })).unwrap();
    let error = ReleaseUpgradeAssetFetcher::from_index(index)
        .fetch_archive(target, AlphaTarget::LinuxX64, &root.join("archive.zip"))
        .unwrap_err();
    assert!(
        !matches!(error, UpgradeAssetError::ReleaseIncomplete { .. }),
        "{error}"
    );
    assert!(error.to_string().contains("download"), "{error}");
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use zip::{write::SimpleFileOptions, ZipWriter};

    use super::*;
    use crate::setup::{components::upgrade_roster, model::Component};

    fn upgrade_target(binary: &str) -> UpgradeTarget {
        upgrade_roster(Component::ALL)
            .into_iter()
            .find(|target| target.label() == binary)
            .unwrap_or_else(|| panic!("missing upgrade target {binary}"))
    }

    #[test]
    fn release_notices_macos_menu_asset_reads_resources_and_keeps_every_file() {
        use crate::setup::runtime::{CommandResult, CommandRunner};

        #[derive(Default)]
        struct Ditto(usize);
        impl CommandRunner for Ditto {
            fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
                assert_eq!(program, "ditto");
                assert_eq!(&args[..2], ["-x", "-k"]);
                assert_eq!(fs::read(&args[2]).unwrap(), b"zip bytes");
                let image = Path::new(&args[3]).join("CortexKit.app/Contents/MacOS/ck-menu");
                fs::create_dir_all(image.parent().unwrap()).unwrap();
                fs::write(&image, "menu executable").unwrap();
                let resources = image.parent().unwrap().parent().unwrap().join("Resources");
                fs::create_dir(&resources).unwrap();
                fs::write(
                    resources.join(super::super::release_notices::NAME),
                    "Menu licenses",
                )
                .unwrap();
                fs::write(resources.join("other-resource"), [0, 1, 2, 255]).unwrap();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    fs::set_permissions(&image, fs::Permissions::from_mode(0o644)).unwrap();
                }
                self.0 += 1;
                Ok(CommandResult {
                    success: true,
                    ..CommandResult::default()
                })
            }
        }

        let target = UpgradeTarget {
            component: Component::Core,
            binary: "ck-menu",
            module_id: None,
        };
        let archive = "ck-menu-darwin-arm64.zip";
        let bytes = b"zip bytes";
        let digest = format!("{:x}", Sha256::digest(bytes));
        let mut fetcher = MemoryFetcher::default();
        fetcher.assets.insert(archive.into(), bytes.to_vec());
        fetcher.digests.insert(archive.into(), "bad digest".into());
        let mut runner = Ditto::default();
        let platform = AlphaTarget::DarwinArm64;
        assert!(matches!(
            prepare_upgrade_asset_with_runner(&mut fetcher, target, platform, &mut runner),
            Err(UpgradeAssetError::DigestMismatch { .. })
        ));
        assert_eq!(runner.0, 0);

        fetcher.digests.insert(archive.into(), digest.clone());
        let prepared =
            prepare_upgrade_asset_with_runner(&mut fetcher, target, platform, &mut runner).unwrap();
        assert_eq!(runner.0, 1);
        assert_eq!(prepared.archive_sha256, digest);
        assert!(prepared
            .candidate
            .ends_with("CortexKit.app/Contents/MacOS/ck-menu"));
        assert_eq!(fs::read(&prepared.candidate).unwrap(), b"menu executable");
        assert_eq!(prepared.notices.as_deref(), Some("Menu licenses"));
        let contents = prepared.candidate.parent().unwrap().parent().unwrap();
        assert_eq!(
            fs::read(contents.join("Resources/THIRD-PARTY-NOTICES.md")).unwrap(),
            b"Menu licenses"
        );
        assert_eq!(
            fs::read(contents.join("Resources/other-resource")).unwrap(),
            [0, 1, 2, 255]
        );
        assert_eq!(fs::read_dir(contents.join("Resources")).unwrap().count(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(&prepared.candidate)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o755,
                "the program must be executable whatever mode the archive gave it"
            );
        }
        prepared.cleanup();
    }

    #[derive(Default)]
    struct MemoryFetcher {
        assets: BTreeMap<String, Vec<u8>>,
        digests: BTreeMap<String, String>,
        calls: Vec<String>,
        destinations: Vec<PathBuf>,
    }

    impl UpgradeAssetFetcher for MemoryFetcher {
        fn fetch_archive(
            &mut self,
            target: UpgradeTarget,
            platform: AlphaTarget,
            destination: &Path,
        ) -> Result<String, UpgradeAssetError> {
            let names = convention_asset_names(target, platform);
            self.calls.push(names.archive.clone());
            self.destinations.push(destination.to_path_buf());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = fs::metadata(destination).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600, "nobody else may read a download");
            }
            let bytes = self.assets.get(&names.archive).ok_or_else(|| {
                UpgradeAssetError::ReleaseIncomplete {
                    missing_asset: names.archive.clone(),
                }
            })?;
            fs::write(destination, bytes).map_err(|error| UpgradeAssetError::Io {
                asset: names.archive.clone(),
                reason: error.to_string(),
            })?;
            self.digests.get(&names.archive).cloned().ok_or({
                UpgradeAssetError::ReleaseIncomplete {
                    missing_asset: names.archive,
                }
            })
        }
    }

    type ZipFixture = ZipWriter<Cursor<Vec<u8>>>;

    fn add_file(zip: &mut ZipFixture, name: &str, mode: u32, bytes: &[u8]) {
        zip.start_file(name, SimpleFileOptions::default().unix_permissions(mode))
            .unwrap();
        zip.write_all(bytes).unwrap();
    }

    fn prepare_zip(
        build: impl FnOnce(&mut ZipFixture),
    ) -> Result<PreparedUpgradeAsset, UpgradeAssetError> {
        let target = upgrade_target("ck-aft");
        let platform = AlphaTarget::LinuxX64;
        let names = convention_asset_names(target, platform);
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        build(&mut zip);
        let bytes = zip.finish().unwrap().into_inner();
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let mut fetcher = MemoryFetcher::default();
        fetcher.assets.insert(names.archive.clone(), bytes);
        fetcher.digests.insert(names.archive, digest);
        prepare_upgrade_asset(&mut fetcher, target, platform)
    }

    fn assert_zip_refusal(result: Result<PreparedUpgradeAsset, UpgradeAssetError>, reason: &str) {
        match result {
            Err(UpgradeAssetError::Extraction { reason: actual, .. }) => {
                assert!(
                    actual.contains(reason),
                    "expected {reason:?}, got {actual:?}"
                );
            }
            Err(error) => panic!("expected extraction refusal: {error}"),
            Ok(asset) => {
                asset.cleanup();
                panic!("expected extraction refusal: {reason}");
            }
        }
    }

    #[test]
    fn release_zip_refuses_unsafe_entry_paths() {
        for unsafe_path in [
            "/absolute",
            "dir/../escaped",
            "../escaped",
            "dir\\..\\escaped",
            "C:drive-relative",
            "C:\\absolute",
            "\\\\server\\share\\unc",
        ] {
            let result = prepare_zip(|zip| {
                add_file(zip, &platform_binary("ck-aft"), 0o755, b"binary");
                add_file(zip, unsafe_path, 0o644, b"unsafe");
            });
            assert_zip_refusal(result, "invalid entry path");
        }
    }

    #[test]
    fn release_zip_refuses_symlink_entries() {
        let result = prepare_zip(|zip| {
            add_file(zip, &platform_binary("ck-aft"), 0o755, b"binary");
            zip.add_symlink("alias", "ck-aft", SimpleFileOptions::default())
                .unwrap();
        });
        assert_zip_refusal(result, "symlink entry");
    }

    #[test]
    fn release_zip_requires_the_expected_binary_at_the_root() {
        let result = prepare_zip(|zip| {
            add_file(
                zip,
                &format!("bin/{}", platform_binary("ck-aft")),
                0o755,
                b"nested binary",
            );
        });
        assert_zip_refusal(
            result,
            &format!("did not contain {} at its root", platform_binary("ck-aft")),
        );
    }

    #[cfg(unix)]
    #[test]
    fn release_zip_makes_the_binary_executable_and_keeps_other_modes() {
        use std::os::unix::fs::PermissionsExt as _;

        let asset = prepare_zip(|zip| {
            add_file(zip, "ck-aft", 0o644, b"binary");
            add_file(zip, "docs/README", 0o640, b"documentation");
        })
        .unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let executable_mode = mode(&asset.candidate);
        let documentation_mode = mode(&asset.candidate.with_file_name("docs").join("README"));
        let private_modes = [
            mode(&asset.workspace),
            mode(asset.candidate.parent().unwrap()),
        ];
        asset.cleanup();
        assert_eq!(executable_mode, 0o755);
        assert_eq!(documentation_mode, 0o640);
        assert_eq!(private_modes, [0o700, 0o700]);
    }

    #[test]
    fn asset_names_are_directly_derived_for_every_alpha_tuple() {
        for platform in AlphaTarget::ALL {
            let names = convention_asset_names(upgrade_target("ck-aft"), platform);
            assert_eq!(names.archive, format!("ck-aft-{}.zip", platform.label()));
        }
    }

    #[test]
    fn missing_archive_is_a_typed_refusal_that_names_the_exact_asset() {
        let mut fetcher = MemoryFetcher::default();
        let names = convention_asset_names(upgrade_target("ck-aft"), AlphaTarget::LinuxX64);

        let error = prepare_upgrade_asset(
            &mut fetcher,
            upgrade_target("ck-aft"),
            AlphaTarget::LinuxX64,
        )
        .expect_err("missing archive must refuse");
        assert_eq!(
            error,
            UpgradeAssetError::ReleaseIncomplete {
                missing_asset: names.archive.clone()
            }
        );
        assert_eq!(fetcher.calls, vec![names.archive]);
    }

    #[test]
    fn missing_index_digest_is_a_typed_refusal_that_names_the_exact_asset() {
        let mut fetcher = MemoryFetcher::default();
        let names = convention_asset_names(upgrade_target("ck-aft"), AlphaTarget::LinuxX64);
        fetcher
            .assets
            .insert(names.archive.clone(), b"archive".to_vec());

        let error = prepare_upgrade_asset(
            &mut fetcher,
            upgrade_target("ck-aft"),
            AlphaTarget::LinuxX64,
        )
        .expect_err("missing digest must refuse");
        assert_eq!(
            error,
            UpgradeAssetError::ReleaseIncomplete {
                missing_asset: names.archive.clone()
            }
        );
        assert_eq!(fetcher.calls, vec![names.archive]);
    }

    /// Whoever finishes first deletes its folder, so a shared one would take the
    /// files of the other away.
    #[test]
    fn preparations_at_the_same_moment_never_share_a_workspace() {
        let target = upgrade_target("ck-aft");
        let folders = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        (0..500)
                            .map(|_| temporary_workspace(target).unwrap())
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            threads
                .into_iter()
                .flat_map(|thread| thread.join().unwrap())
                .collect::<Vec<_>>()
        });
        let distinct: std::collections::BTreeSet<_> = folders.iter().collect();
        let (made, distinct) = (folders.len(), distinct.len());
        for folder in &folders {
            upgrade_workspace::remove(folder);
        }
        assert_eq!(made, distinct);
    }

    /// All programs of an update can wait unpacked for their turn. Their
    /// downloads must not take space beside them.
    #[test]
    fn waiting_programs_take_only_their_unpacked_size() {
        let mut waiting = Vec::new();
        for size in [70_000, 50_000, 30_000] {
            let program = vec![7; size];
            let prepared =
                prepare_zip(|zip| add_file(zip, &platform_binary("ck-aft"), 0o755, &program))
                    .unwrap();
            waiting.push((prepared, size as u64));
        }
        let held = |folder: &Path| crate::window::journal::content::tree_size(folder).unwrap();
        for (prepared, size) in &waiting {
            assert_eq!(held(&prepared.workspace), *size);
            assert!(!prepared.archive().exists());
        }
        for (prepared, _) in waiting {
            let workspace = prepared.workspace.clone();
            prepared.cleanup();
            assert!(!workspace.exists());
        }
    }

    /// A failed preparation must not leave its temporary workspace behind:
    /// every early return between creating it and handing it to the caller
    /// still owes a `remove_dir_all`.
    #[test]
    fn a_failed_preparation_removes_its_temporary_workspace() {
        let mut fetcher = MemoryFetcher::default();
        let names = convention_asset_names(upgrade_target("ck-subc-mcp"), AlphaTarget::LinuxX64);
        fetcher
            .assets
            .insert(names.archive.clone(), b"corrupted".to_vec());
        fetcher
            .digests
            .insert(names.archive.clone(), "0".repeat(64));

        let error = prepare_upgrade_asset(
            &mut fetcher,
            upgrade_target("ck-subc-mcp"),
            AlphaTarget::LinuxX64,
        )
        .expect_err("digest mismatch must refuse");
        assert!(matches!(error, UpgradeAssetError::DigestMismatch { .. }));
        let workspace = fetcher.destinations[0]
            .parent()
            .expect("the archive lives inside the workspace")
            .to_path_buf();
        assert!(
            !workspace.exists(),
            "a refused preparation leaks its workspace: {}",
            workspace.display()
        );
    }

    #[test]
    fn corrupted_download_refuses_before_extraction() {
        let mut fetcher = MemoryFetcher::default();
        let names = convention_asset_names(upgrade_target("ck-subc-mcp"), AlphaTarget::LinuxX64);
        fetcher
            .assets
            .insert(names.archive.clone(), b"corrupted".to_vec());
        fetcher
            .digests
            .insert(names.archive.clone(), "0".repeat(64));

        let error = prepare_upgrade_asset(
            &mut fetcher,
            upgrade_target("ck-subc-mcp"),
            AlphaTarget::LinuxX64,
        )
        .expect_err("digest mismatch must refuse");
        assert!(matches!(error, UpgradeAssetError::DigestMismatch { .. }));
        assert_eq!(fetcher.calls, vec![names.archive]);
    }
}
