//! Asking the service manager of an account that nobody is logged in to here.
//!
//! `systemctl --user` finds the account's systemd through XDG_RUNTIME_DIR. cron,
//! `su - name` and `sudo -u name` don't set it, although the account's service
//! runs. `ck` reaches that service all the same, so without this the same command
//! would find it and be told by systemd that it can't be asked about.

use std::process::Command;
#[cfg(unix)]
use std::{
    env,
    path::{Path, PathBuf},
};

#[cfg(unix)]
const RUNTIME_DIR: &str = "XDG_RUNTIME_DIR";

/// What a person can do when the service manager gives no answer.
pub(crate) const fn help() -> &'static str {
    if cfg!(target_os = "linux") {
        "Log in to this computer as the user who installed CortexKit, not with su or sudo, and try again. If this runs while nobody is logged in, type this once as that user: loginctl enable-linger"
    } else if cfg!(target_os = "macos") {
        "Sign in to this Mac's desktop as the user who installed CortexKit, then try again."
    } else {
        "Try again in a minute."
    }
}

/// Why nothing goes on when the service manager can't say whether the service
/// runs. `cause` is technical and goes to the log.
pub(crate) fn unanswered(cause: &str) -> String {
    crate::setup::presentation::log(format!("the service manager gave no answer: {cause}"));
    format!(
        "This computer didn't say whether CortexKit is running, so nothing was changed. {}",
        help()
    )
}

/// Let `command` find the account's systemd, if this process doesn't know where
/// it is.
#[cfg(unix)]
pub(in crate::setup) fn find_for(command: &mut Command) {
    if !cfg!(target_os = "linux") {
        return;
    }
    let set = |name| env::var_os(name).filter(|value| !value.is_empty());
    if set(RUNTIME_DIR).is_some() {
        return;
    }
    let home = set("HOME").map(PathBuf::from);
    let real_home = subc_os::real_user_home_dir().ok();
    let usual = PathBuf::from(format!("/run/user/{}", super::current_uid()));
    if let Some(folder) = usable(usual, home.as_deref(), real_home.as_deref()) {
        command.env(RUNTIME_DIR, folder);
    }
}

/// Windows has no systemd.
#[cfg(not(unix))]
pub(super) fn find_for(_: &mut Command) {}

/// `usual`, if it is this account's own folder. A run with a HOME of its own is
/// apart on purpose and must not reach the account's real service: finding the
/// connection file (`subc_transport::connection_file`) follows the same rule.
#[cfg(unix)]
fn usable(usual: PathBuf, home: Option<&Path>, real_home: Option<&Path>) -> Option<PathBuf> {
    if home.is_none() || home != real_home {
        return None;
    }
    let info = usual.symlink_metadata().ok()?;
    let own = std::os::unix::fs::MetadataExt::uid(&info) == rustix::process::geteuid().as_raw();
    (info.is_dir() && own).then_some(usual)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_shell_without_a_login_uses_the_accounts_own_folder_and_no_other() {
        let root = cortexkit_test_support::ScratchDir::new("user-manager");
        let (home, folder) = (root.join("home"), root.join("run"));
        let asked = |home: Option<&Path>, real: Option<&Path>| usable(folder.clone(), home, real);
        assert_eq!(asked(Some(&home), Some(&home)), None, "nobody is logged in");
        fs::create_dir(&folder).unwrap();
        assert_eq!(asked(Some(&home), Some(&home)), Some(folder.clone()));
        // A test's home, root's home after `sudo -u`, or none at all.
        assert_eq!(asked(Some(&root.join("other")), Some(&home)), None);
        assert_eq!(asked(None, Some(&home)), None);
        assert_eq!(asked(None, None), None);
        // A link or a file there isn't the folder that systemd made.
        let link = root.join("link");
        std::os::unix::fs::symlink(&folder, &link).unwrap();
        assert_eq!(usable(link, Some(&home), Some(&home)), None);
        let file = root.join("file");
        fs::write(&file, "").unwrap();
        assert_eq!(usable(file, Some(&home), Some(&home)), None);
        // Somebody else's.
        if !rustix::process::geteuid().is_root() {
            assert_eq!(usable("/".into(), Some(&home), Some(&home)), None);
        }
    }
}
