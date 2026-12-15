//! Session and shared-library checks for installing the menu companion.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DesktopSession {
    Ready,
    Headless,
    #[cfg(target_os = "linux")]
    MissingLibrary(&'static str),
}

pub(super) fn current() -> DesktopSession {
    #[cfg(feature = "test-support")]
    if std::env::var_os("CK_TEST_NO_DESKTOP_SESSION").is_some() {
        return DesktopSession::Headless;
    }
    #[cfg(target_os = "linux")]
    {
        // Setup and upgrade consult the same observation at several stages.
        static SESSION: std::sync::OnceLock<DesktopSession> = std::sync::OnceLock::new();
        *SESSION.get_or_init(linux::current)
    }
    #[cfg(not(target_os = "linux"))]
    if cfg!(any(target_os = "macos", windows)) {
        DesktopSession::Ready
    } else {
        DesktopSession::Headless
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{env, io, process::Output, thread, time::Duration};

    use tokio::process::Command;

    use super::DesktopSession;

    const GTK: &str = "libgtk-3.so.0";
    // The menu's GTK tray backend accepts either indicator library.
    const INDICATORS: [&str; 2] = ["libayatana-appindicator3.so.1", "libappindicator3.so.1"];

    pub(super) fn current() -> DesktopSession {
        let display = ["XDG_CURRENT_DESKTOP", "WAYLAND_DISPLAY", "DISPLAY"]
            .into_iter()
            .any(|key| env::var_os(key).is_some_and(|value| !value.is_empty()));
        observe(display, login_session, loadable)
    }

    fn observe(
        display: bool,
        login_session: impl FnOnce() -> bool,
        loadable: impl Fn(&str) -> bool,
    ) -> DesktopSession {
        if !display && !login_session() {
            DesktopSession::Headless
        } else if !loadable(GTK) {
            DesktopSession::MissingLibrary(GTK)
        } else if !INDICATORS.into_iter().any(loadable) {
            DesktopSession::MissingLibrary("libayatana-appindicator3.so.1 or libappindicator3.so.1")
        } else {
            DesktopSession::Ready
        }
    }

    fn login_session() -> bool {
        let session = env::var_os("XDG_SESSION_ID")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "self".into());
        let mut command = Command::new("loginctl");
        command
            .args(["show-session", "--property=Type", "--value", "--"])
            .arg(session);
        output(command).is_ok_and(|result| {
            result.status.success()
                && matches!(
                    String::from_utf8_lossy(&result.stdout).trim(),
                    "x11" | "wayland"
                )
        })
    }

    fn loadable(library: &str) -> bool {
        #[cfg(feature = "test-support")]
        if let Ok(libraries) = env::var("CK_TEST_MENU_LIBRARIES") {
            return libraries.split(',').any(|name| name == library);
        }
        // The glibc loader can ignore a failed preload and still exit zero.
        // Require clean stderr as well as success, and resolve imports eagerly.
        let mut command = Command::new("/bin/true");
        command
            .env_clear()
            .env("LD_PRELOAD", library)
            .env("LD_BIND_NOW", "1");
        output(command).is_ok_and(|result| result.status.success() && result.stderr.is_empty())
    }

    fn output(mut command: Command) -> io::Result<Output> {
        command.kill_on_drop(true);
        // These observations also run inside the CLI's Tokio runtime.
        thread::scope(|scope| {
            scope
                .spawn(move || {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?
                        .block_on(async {
                            tokio::time::timeout(Duration::from_secs(1), command.output())
                                .await
                                .map_err(io::Error::other)?
                        })
                })
                .join()
                .map_err(|_| io::Error::other("desktop session probe panicked"))?
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn menu_session_checks_require_display_gtk_and_either_indicator() {
            assert_eq!(
                observe(false, || false, |_| panic!("headless must not probe GTK")),
                DesktopSession::Headless
            );
            assert_eq!(
                observe(false, || true, |_| false),
                DesktopSession::MissingLibrary(GTK)
            );
            assert!(matches!(
                observe(true, || panic!("display already found"), |lib| lib == GTK),
                DesktopSession::MissingLibrary(name) if name.contains(INDICATORS[0])
            ));
            for indicator in INDICATORS {
                assert_eq!(
                    observe(false, || true, |lib| lib == GTK || lib == indicator),
                    DesktopSession::Ready
                );
            }
        }

        #[test]
        #[cfg(target_env = "gnu")]
        fn menu_session_checks_reject_a_missing_preload_even_if_true_succeeds() {
            assert!(loadable("libc.so.6"));
            assert!(!loadable("lib-cortexkit-missing-menu-test.so.0"));
        }
    }
}
