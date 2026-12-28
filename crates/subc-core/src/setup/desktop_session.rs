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
pub(super) use linux::prepare_launch;

#[cfg(target_os = "linux")]
mod linux {
    use std::{env, io, process::Output, thread, time::Duration};

    use tokio::process::Command;

    use crate::setup::runtime::user_manager;

    use super::DesktopSession;

    const GTK: &str = "libgtk-3.so.0";
    // The menu's GTK tray backend accepts either indicator library.
    const INDICATORS: [&str; 2] = ["libayatana-appindicator3.so.1", "libappindicator3.so.1"];
    const DISPLAY: [&str; 2] = ["WAYLAND_DISPLAY", "DISPLAY"];
    const DISPLAY_SESSION: [&str; 6] = [
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "XAUTHORITY",
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_TYPE",
        "XMODIFIERS",
    ];
    const SESSION_BUS: [&str; 2] = ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"];

    pub(super) fn current() -> DesktopSession {
        let display = DISPLAY.into_iter().any(in_environment);
        observe(display, login_session, loadable)
    }

    fn in_environment(key: &str) -> bool {
        env::var_os(key).is_some_and(|value| !value.is_empty())
    }

    pub(in crate::setup) fn prepare_launch(command: &mut std::process::Command) -> io::Result<()> {
        if DISPLAY.into_iter().any(in_environment) {
            return Ok(());
        }
        if !login_session() {
            return Err(io::Error::other("no graphical login session"));
        }
        let values = session_values(&manager_environment()?)?;
        // Keep the display and its authorization together. Do not copy settings
        // such as PATH or the data directory from the service manager.
        for key in DISPLAY_SESSION {
            command.env_remove(key);
        }
        user_manager::find_for(command);
        command.envs(values);
        Ok(())
    }

    fn manager_environment() -> io::Result<Vec<u8>> {
        #[cfg(feature = "test-support")]
        if let Ok(value) = env::var("CK_TEST_MENU_MANAGER_ENVIRONMENT") {
            return Ok(value.into_bytes());
        }
        let mut command = subc_os::user_scope::manager_environment_command()
            .ok_or_else(|| io::Error::other("the graphical session has no service manager bus"))?;
        user_manager::find_for(&mut command);
        let result = output(Command::from(command))?;
        if result.status.success() {
            Ok(result.stdout)
        } else {
            Err(io::Error::other(
                "could not read the desktop session environment",
            ))
        }
    }

    fn session_values(answer: &[u8]) -> io::Result<Vec<(String, String)>> {
        #[derive(serde::Deserialize)]
        struct Property {
            data: Vec<String>,
        }
        let property: Property = serde_json::from_slice(answer)?;
        let values: Vec<_> = property
            .data
            .into_iter()
            .filter_map(|line| {
                let (key, value) = line.split_once('=')?;
                (!value.is_empty()
                    && (DISPLAY_SESSION.contains(&key) || SESSION_BUS.contains(&key)))
                .then(|| (key.to_owned(), value.to_owned()))
            })
            .collect();
        if !values
            .iter()
            .any(|(key, _)| DISPLAY.contains(&key.as_str()))
        {
            return Err(io::Error::other(
                "the service manager's environment has no display",
            ));
        }
        Ok(values)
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
        #[cfg(feature = "test-support")]
        if env::var_os("CK_TEST_MENU_MANAGER_ENVIRONMENT").is_some() {
            return true;
        }
        if subc_os::login_session::has_graphical_session(subc_os::effective_uid()) {
            return true;
        }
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
        fn menu_launch_only_imports_the_desktop_session_values() {
            let values = session_values(br#"{"data":["HOME=/other","LD_PRELOAD=other.so","DISPLAY=","WAYLAND_DISPLAY=wayland-0","XAUTHORITY=/file=with-equals","XDG_RUNTIME_DIR=/run/user/1000"]}"#).unwrap();
            assert_eq!(
                values,
                [
                    ("WAYLAND_DISPLAY", "wayland-0"),
                    ("XAUTHORITY", "/file=with-equals"),
                    ("XDG_RUNTIME_DIR", "/run/user/1000"),
                ]
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
            );
            assert!(
                session_values(br#"{"data":["XDG_CURRENT_DESKTOP=GNOME","DISPLAY="]}"#).is_err()
            );
        }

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
