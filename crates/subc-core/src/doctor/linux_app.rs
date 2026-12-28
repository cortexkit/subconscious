use std::fs::{self, File};
use std::io;
use std::path::Path;

use cortexkit_release_index::kept;
use cortexkit_release_index::linux::{
    linux_release_floor, meets_linux_release_floor, LinuxPaths, LINUX_APP_ID,
};
use rustix::fs::{open, Mode, OFlags};
use sha2::{Digest, Sha256};
use subc_os::linux_app_child::kernel_can_launch;

use crate::setup::AlphaTarget;

const REPLACED_APP: &str =
    "the installed app does not match the signed executable digest; run `ck setup alfonso-desktop`.";
const OLD_APP: &str =
    "the installed app is an older release that is no longer accepted; run `ck upgrade`.";
const YAMA_OPEN: &str = "`kernel.yama.ptrace_scope` is 0; run `ck setup operator-prompt`.";
const NO_YAMA: &str =
    "this kernel has no `kernel.yama.ptrace_scope`, so other programs may change a running app.";
const OLD_KERNEL: &str = "opening the app needs Linux 5.9 or later (close_range).";

/// Report what this build can check locally without launching the app or asking
/// the daemon, which may be running a different build.
pub fn linux_app_host_line() -> String {
    format!("Alfonso Desktop (local Linux host): {}", current_status())
}

/// What the person has to change so that CortexKit can recognize the installed
/// app, or `None` when there is nothing for them to do. A setting that lets programs
/// look into each other isn't named here: it is a finding of its own, because it
/// keeps more from working than the app.
pub fn linux_app_host_advice() -> Option<&'static str> {
    advice(current_status())
}

fn advice(status: &str) -> Option<&'static str> {
    match status {
        REPLACED_APP => Some(
            "Alfonso was changed after CortexKit installed it, so CortexKit doesn't trust it. Run: ck setup alfonso-desktop",
        ),
        OLD_APP => Some(
            "CortexKit no longer accepts this version of Alfonso, because it is too old. Run: ck upgrade",
        ),
        NO_YAMA => Some(
            "CortexKit can't recognize Alfonso on this computer, because its Linux kernel can't keep other programs from changing a running one (it is built without Yama).",
        ),
        OLD_KERNEL => Some("CortexKit can open Alfonso only on Linux 5.9 or later."),
        _ => None,
    }
}

fn current_status() -> &'static str {
    match LinuxPaths::from_env() {
        Ok(paths) => host_status(
            &paths.release_index_dir(),
            &paths.app_install_path(),
            AlphaTarget::from_parts("linux", std::env::consts::ARCH).map(AlphaTarget::label),
            kernel_can_launch,
            ptrace_scope,
        ),
        Err(_) => "could not locate the local data directory.",
    }
}

fn host_status(
    index_root: &Path,
    install_path: &Path,
    target: Option<&str>,
    kernel_can_launch: impl FnOnce() -> bool,
    ptrace_scope: impl FnOnce() -> Option<u32>,
) -> &'static str {
    let index = match crate::setup::kept_app::read_current(index_root) {
        Ok((_, index)) => index,
        Err(kept::ReadError::Settled(
            kept::SettledError::CurrentAbsent | kept::SettledError::IncompleteGeneration,
        )) => {
            return "the signed release index is missing; run `ck setup alfonso-desktop`.";
        }
        Err(_) => return invalid_index(),
    };
    let Some((component, asset)) = index
        .components
        .get(LINUX_APP_ID)
        .and_then(|component| Some((component, component.assets.get(target?)?.get(LINUX_APP_ID)?)))
    else {
        return "the signed release index has no app asset for this Linux target.";
    };
    let Some(expected_digest) = &asset.executable_sha256 else {
        return "the app asset has no executable digest in the signed release index.";
    };
    let floor = linux_release_floor();
    if !meets_linux_release_floor(component.version.as_deref(), &floor) {
        return "the indexed app version does not meet the Linux release floor.";
    }
    let file = match open(
        install_path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => {
            return "app not installed; run `ck setup alfonso-desktop`."
        }
        Err(_) => return "the installed app could not be read as a regular file.",
    };
    let Ok(digest) = executable_digest(file) else {
        return "the installed app could not be read as a regular file.";
    };
    if &digest != expected_digest {
        // While a new version waits for the app to be closed, the newest list
        // names that version and the installed one comes from an older list.
        let versions = kept_versions(index_root, target, &digest);
        if versions.is_empty() {
            return REPLACED_APP;
        }
        if !versions.iter().any(|version| {
            meets_linux_release_floor(Some(version), &floor) && index.admits(LINUX_APP_ID, version)
        }) {
            return OLD_APP;
        }
    }
    // First what nobody can change on this computer, then the setting: changing
    // it would be in vain otherwise.
    if !kernel_can_launch() {
        return OLD_KERNEL;
    }
    match ptrace_scope() {
        None => return NO_YAMA,
        Some(0) => return YAMA_OPEN,
        Some(_) => {}
    }
    "the app is ready to be verified at launch."
}

/// The versions under which the verified lists on this computer name `digest` as
/// the app's program.
fn kept_versions(index_root: &Path, target: Option<&str>, digest: &str) -> Vec<String> {
    let keys = subc_daemon::release_trust::keys_for_kept(index_root);
    kept::generation_names(index_root)
        .unwrap_or_default()
        .iter()
        .filter_map(|name| kept::read_generation_with_next(index_root, name).ok())
        .filter_map(|pair| subc_daemon::release_trust::verify_kept(&pair, &keys).ok())
        .filter_map(|pair| {
            let component = pair.components.get(LINUX_APP_ID)?;
            let asset = component.assets.get(target?)?.get(LINUX_APP_ID)?;
            (asset.executable_sha256.as_deref() == Some(digest))
                .then(|| component.version.clone())
                .flatten()
        })
        .collect()
}

fn invalid_index() -> &'static str {
    "the signed release index could not be verified; run `ck setup alfonso-desktop`."
}

fn executable_digest(mut file: File) -> io::Result<String> {
    if !file.metadata()?.is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    let mut sha = Sha256::new();
    io::copy(&mut file, &mut sha)?;
    Ok(format!("{:x}", sha.finalize()))
}

/// `None` when the kernel has no such setting.
fn ptrace_scope() -> Option<u32> {
    let value = fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope").ok()?;
    value.trim().parse().ok()
}

#[cfg(all(test, feature = "test-support"))]
mod tests;
