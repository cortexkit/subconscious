use std::{fs, io, path::Path};

use sha2::{Digest, Sha256};

use super::{components, BootstrapHandoff, Inventory, ReleaseArtifactSource, SetupPaths};
use crate::setup::{
    bootstrap_index, install_journal::bootstrap, install_lock::InstallHold,
    model::PlatformObservation, prompt::PromptSnapshot,
};

pub(super) struct Preflight {
    pub(super) artifacts: ReleaseArtifactSource,
    approval_state: PromptSnapshot,
}

impl Preflight {
    pub(super) fn new(
        handoff: &BootstrapHandoff<'_>,
        manifest: &Path,
        executable: &Path,
        paths: &SetupPaths,
    ) -> Result<Self, String> {
        let artifacts = release_source(handoff.archive, handoff.allow_test_source)?;
        check(&artifacts, manifest, executable)?;
        let _hold = take_lock(manifest)?;
        check(&artifacts, manifest, executable)?;
        let approval_state = PromptSnapshot::capture(
            manifest,
            [
                paths.config_path.clone(),
                paths.runtime_paths.definition.clone(),
            ],
        )
        .map_err(|detail| refusal(&detail))?;
        Ok(Self {
            artifacts,
            approval_state,
        })
    }

    pub(super) fn retake(&self, manifest: &Path, executable: &Path) -> Result<InstallHold, String> {
        let hold = take_lock(manifest)?;
        check(&self.artifacts, manifest, executable)?;
        self.approval_state
            .check()
            .map_err(|detail| refusal(&detail))?;
        Ok(hold)
    }
}

pub(super) fn take_lock(manifest: &Path) -> Result<InstallHold, String> {
    InstallHold::take_existing(manifest, "ck setup").map_err(|detail| refusal(&detail))
}

pub(super) fn owns_daemon(inventory: &Inventory, daemon: &Path) -> bool {
    let Ok(actual) = crate::setup::install_journal::files::digest(daemon) else {
        return false;
    };
    actual.is_some_and(|actual| {
        components::OWNED_BINARY_KINDS.iter().any(|kind| {
            inventory
                .entry_for_path(kind, daemon)
                .and_then(|row| row["sha256"].as_str())
                == Some(actual.as_str())
        })
    })
}

fn release_source(archive: &str, allow_test_source: bool) -> Result<ReleaseArtifactSource, String> {
    if archive.len() != 64
        || !archive
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    {
        return Err(refusal("the expected archive digest is malformed"));
    }
    let PlatformObservation::Supported(target) = PlatformObservation::current() else {
        return Err(refusal("this computer has no supported release"));
    };
    let index =
        bootstrap_index::fetch(allow_test_source).map_err(|detail| refusal(&detail.to_string()))?;
    crate::setup::intel::check_bootstrap(&index, target, true)
        .map_err(|error| error.sentence().into_owned())?;
    Ok(ReleaseArtifactSource::from_signed_index(index, target)
        .with_bootstrap_expectation(archive, allow_test_source))
}

pub(super) fn check(
    artifacts: &ReleaseArtifactSource,
    manifest: &Path,
    executable: &Path,
) -> Result<(), String> {
    let Some(archive) = artifacts.expected_bootstrap_archive() else {
        return Ok(());
    };
    verify(artifacts, manifest, executable, archive).map_err(|detail| refusal(&detail))
}

fn verify(
    artifacts: &ReleaseArtifactSource,
    manifest: &Path,
    executable: &Path,
    archive: &str,
) -> Result<(), String> {
    let PlatformObservation::Supported(target) = PlatformObservation::current() else {
        return Err("this computer has no supported release".into());
    };
    let core = artifacts
        .observed_index()
        .and_then(|index| index.components.get("core"))
        .ok_or("the verified index has no core release")?;
    let version = env!("CARGO_PKG_VERSION");
    if core.version.as_deref() != Some(version) || core.release != format!("subc-core-v{version}") {
        return Err("the signed core release does not match the running ck version".into());
    }
    let asset = core
        .assets
        .get(target.label())
        .and_then(|assets| assets.get("ck"))
        .ok_or("the signed core release has no ck for this computer")?;
    if asset.sha256 != archive {
        return Err("the signed ck archive does not match the expected archive".into());
    }

    let installed = bootstrap::destination(
        manifest
            .parent()
            .ok_or("the installer manifest has no parent")?,
    );
    let inventory = Inventory::load_snapshot(manifest, target.label())?;
    let row = inventory
        .entry_for_path("managed-binary", &installed)
        .ok_or("the installed ck has no managed-binary record")?;
    if row["archive_sha256"].as_str() != Some(archive) {
        return Err("the installed ck was not recorded from the expected archive".into());
    }
    if row["version"].as_str() != Some(version) {
        return Err("the installed ck record does not match the running ck version".into());
    }
    let digest = installed_image_digest(&installed, executable)?;
    if asset.executable_sha256.as_deref() != Some(digest.as_str()) {
        return Err("the running ck does not match the signed executable digest".into());
    }
    if row["sha256"].as_str() != Some(digest.as_str()) {
        return Err("the installed ck record does not match the running ck digest".into());
    }
    Ok(())
}

fn installed_image_digest(installed: &Path, executable: &Path) -> Result<String, String> {
    let mut file = subc_os::open_regular_nofollow(installed).map_err(|error| error.to_string())?;
    if fs::canonicalize(installed).map_err(|error| error.to_string())? != executable {
        return Err("the running ck is not the regular installed ck".into());
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt as _;
        // A rename can replace the installed pathname without changing the
        // image this process is executing. Hash that image and require that it
        // still identifies the installed file.
        let image = fs::File::open("/proc/self/exe").map_err(|error| error.to_string())?;
        let running = image.metadata().map_err(|error| error.to_string())?;
        let metadata = file.metadata().map_err(|error| error.to_string())?;
        if (metadata.dev(), metadata.ino()) != (running.dev(), running.ino()) {
            return Err("the running ck no longer identifies the installed ck".into());
        }
        file = image;
    }
    let mut digest = Sha256::new();
    io::copy(&mut file, &mut digest).map_err(|error| error.to_string())?;
    Ok(format!("{:x}", digest.finalize()))
}

pub(super) const REFUSAL_PREFIX: &str = "refusal: bootstrap release expectation: ";

pub(super) fn refusal(detail: &str) -> String {
    format!("{REFUSAL_PREFIX}{detail}")
}
