//! Whether a person can use an app with windows on this computer.
//!
//! Setup offers Alfonso only where this is certain. It isn't the same question as
//! `desktop_session`, which asks whether the menu program can start right now:
//! somebody who installs over SSH may sit down at the same computer later.

use super::runtime::CommandRunner;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Desktop {
    Present,
    Absent,
    /// Nothing on this computer says it for certain.
    Unknown,
}

#[cfg_attr(
    not(target_os = "macos"),
    expect(unused_variables, reason = "only macOS asks another program")
)]
pub(super) fn look(runner: &mut impl CommandRunner) -> Desktop {
    #[cfg(feature = "test-support")]
    if let Some(desktop) = for_tests() {
        return desktop;
    }
    #[cfg(target_os = "macos")]
    return macos(runner);
    #[cfg(windows)]
    return windows::look();
    #[cfg(target_os = "linux")]
    return linux::look(
        std::path::Path::new("/"),
        subc_os::login_session::has_graphical_session(subc_os::effective_uid()),
    );
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    Desktop::Absent
}

#[cfg(feature = "test-support")]
fn for_tests() -> Option<Desktop> {
    match std::env::var("CK_TEST_DESKTOP_COMPUTER").ok().as_deref() {
        Some("present") => Some(Desktop::Present),
        Some("absent") => Some(Desktop::Absent),
        Some("unknown") => Some(Desktop::Unknown),
        _ => std::env::var_os("CK_TEST_NO_DESKTOP_SESSION").map(|_| Desktop::Absent),
    }
}

/// launchd has a `gui` domain for an account from its login at the screen until
/// its logout, also while another account uses the screen. A login over SSH alone
/// has none, and setup itself refuses to run without it.
#[cfg(any(target_os = "macos", test))]
fn macos(runner: &mut impl CommandRunner) -> Desktop {
    let domain = format!("gui/{}", super::runtime::current_uid());
    match runner.run("launchctl", &["print".into(), domain]) {
        Ok(result) if result.success => Desktop::Present,
        Ok(_) => Desktop::Absent,
        Err(_) => Desktop::Unknown,
    }
}

#[cfg(any(windows, test))]
mod windows {
    use super::Desktop;

    #[cfg(windows)]
    pub(super) fn look() -> Desktop {
        let edition = winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE)
            .open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
            .and_then(|key| key.get_value::<String, _>("InstallationType"))
            .ok();
        decide(
            edition.as_deref(),
            subc_os::runs_on_visible_desktop().unwrap_or(false),
        )
    }

    /// `edition` is Windows' own word for what is installed: "Client", "Server",
    /// "Server Core" or "Nano Server". The last two come without a desktop, but a
    /// login at their screen still has a visible window with a command prompt.
    pub(super) fn decide(edition: Option<&str>, visible: bool) -> Desktop {
        match edition {
            Some("Server Core" | "Nano Server") => Desktop::Absent,
            Some(_) if visible => Desktop::Present,
            // A service or a login over SSH, on a computer that may have a desktop.
            _ => Desktop::Unknown,
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::Desktop;
    use std::{fs, path::Path};

    /// Where systemd looks for a unit, in its order.
    const UNITS: [&str; 5] = [
        "etc/systemd/system",
        "run/systemd/system",
        "usr/local/lib/systemd/system",
        "usr/lib/systemd/system",
        "lib/systemd/system",
    ];
    const SESSIONS: [&str; 2] = ["usr/share/xsessions", "usr/share/wayland-sessions"];

    /// `session`: whether this account is logged in with a desktop now.
    pub(super) fn look(root: &Path, session: bool) -> Desktop {
        if session {
            return Desktop::Present;
        }
        // Server systems have `graphical.target` as their default too, so it says
        // nothing without a desktop to start into.
        if !has_desktop(root) {
            return Desktop::Absent;
        }
        match starts_graphically(root) {
            Some(true) => Desktop::Present,
            Some(false) => Desktop::Absent,
            None => Desktop::Unknown,
        }
    }

    fn has_desktop(root: &Path) -> bool {
        // The link that a display manager gets when it is enabled. Its target can
        // lie under another root, so only the link itself is looked at.
        let manager = root
            .join(UNITS[0])
            .join("display-manager.service")
            .symlink_metadata()
            .is_ok();
        manager
            || SESSIONS.iter().any(|folder| {
                fs::read_dir(root.join(folder)).is_ok_and(|entries| {
                    entries.flatten().any(|entry| {
                        Path::new(&entry.file_name())
                            .extension()
                            .is_some_and(|extension| extension == "desktop")
                    })
                })
            })
    }

    /// Whether systemd's default target is the graphical one. `None` if it isn't
    /// one of systemd's own targets, or can't be read.
    fn starts_graphically(root: &Path) -> Option<bool> {
        let link = UNITS
            .iter()
            .map(|folder| root.join(folder).join("default.target"))
            .find(|path| path.symlink_metadata().is_ok())?;
        let target = fs::read_link(link).ok()?;
        match target.file_name()?.to_str()? {
            "graphical.target" | "runlevel5.target" => Some(true),
            "multi-user.target" | "runlevel2.target" | "runlevel3.target" | "runlevel4.target" => {
                Some(false)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::runtime::CommandResult;

    #[test]
    fn a_mac_has_a_desktop_while_launchd_has_the_accounts_graphical_domain() {
        struct Launchd(Result<bool, ()>);
        impl CommandRunner for Launchd {
            fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
                assert_eq!(program, "launchctl");
                assert_eq!(args[0], "print");
                assert!(args[1].starts_with("gui/"), "{args:?}");
                self.0
                    .map(|success| CommandResult {
                        success,
                        exit_code: Some(if success { 0 } else { 125 }),
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                    .map_err(|()| "could not run launchctl".into())
            }
        }
        for (answer, expected) in [
            (Ok(true), Desktop::Present),
            (Ok(false), Desktop::Absent),
            (Err(()), Desktop::Unknown),
        ] {
            assert_eq!(macos(&mut Launchd(answer)), expected);
        }
    }

    #[test]
    fn windows_has_a_desktop_where_this_run_can_show_a_window() {
        for (edition, visible, expected) in [
            (Some("Client"), true, Desktop::Present),
            (Some("Server"), true, Desktop::Present),
            // Over SSH, or from a service.
            (Some("Client"), false, Desktop::Unknown),
            (Some("Server"), false, Desktop::Unknown),
            (Some("Server Core"), true, Desktop::Absent),
            (Some("Server Core"), false, Desktop::Absent),
            (Some("Nano Server"), false, Desktop::Absent),
            (None, true, Desktop::Unknown),
        ] {
            assert_eq!(
                windows::decide(edition, visible),
                expected,
                "{edition:?} {visible}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_has_a_desktop_now_or_when_it_starts_into_an_installed_one() {
        use std::{fs, os::unix::fs::symlink};

        let root = cortexkit_test_support::ScratchDir::new("desktop-computer");
        let etc = root.join("etc/systemd/system");
        let usr = root.join("usr/lib/systemd/system");
        fs::create_dir_all(&etc).unwrap();
        fs::create_dir_all(&usr).unwrap();
        let look = |session| linux::look(root.path(), session);

        // A server: Debian and Ubuntu ship this default without any desktop.
        symlink("graphical.target", usr.join("default.target")).unwrap();
        assert_eq!(look(false), Desktop::Absent);
        assert_eq!(look(true), Desktop::Present);

        let sessions = root.join("usr/share/wayland-sessions");
        fs::create_dir_all(&sessions).unwrap();
        assert_eq!(look(false), Desktop::Absent);
        fs::write(sessions.join("gnome.desktop"), "").unwrap();
        assert_eq!(look(false), Desktop::Present);

        // The administrator's choice comes before the system's.
        let choice = etc.join("default.target");
        symlink("/lib/systemd/system/multi-user.target", &choice).unwrap();
        assert_eq!(look(false), Desktop::Absent);
        fs::remove_file(&choice).unwrap();
        symlink("/etc/systemd/system/kiosk.target", &choice).unwrap();
        assert_eq!(look(false), Desktop::Unknown);
        fs::remove_file(&choice).unwrap();

        // A display manager alone is enough, even if its unit can't be followed.
        fs::remove_dir_all(&sessions).unwrap();
        symlink(
            "/lib/systemd/system/gdm.service",
            etc.join("display-manager.service"),
        )
        .unwrap();
        assert_eq!(look(false), Desktop::Present);
        fs::remove_file(usr.join("default.target")).unwrap();
        assert_eq!(look(false), Desktop::Unknown);
    }
}
