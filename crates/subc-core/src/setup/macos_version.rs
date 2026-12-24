//! The oldest macOS that CortexKit supports, and whether this Mac has it.
//!
//! This is the only place in `ck` that knows the rule. Setup, updates and
//! `ck doctor` all ask here. The install script `scripts/install/install.sh`
//! has the same rule a second time, because it runs before there is a `ck`, and
//! `scripts/release/macos-minimum-version.sh` writes it into the apps we build.

use serde_json::{json, Value};

use super::app_glibc::Version;

/// Without `.0`, because `15` counts as older than `15.0`.
const OLDEST: &str = "15";
const UPDATE_MACOS: &str = "Update macOS in System Settings, General, Software Update";

/// This Mac's macOS is older than CortexKit supports.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MacosTooOld {
    has: Version,
}

impl MacosTooOld {
    /// The code in the streams, the update report and the JSON answers.
    pub const CODE: &'static str = "macos_too_old";

    /// The first sentence is also in the install script.
    pub fn fact(&self) -> String {
        format!(
            "CortexKit needs macOS {OLDEST} or newer. This Mac has macOS {}.",
            self.has
        )
    }

    pub fn for_setup(&self) -> String {
        self.with_way_out("run setup again")
    }

    pub fn for_update(&self) -> String {
        self.with_way_out("update CortexKit again")
    }

    fn with_way_out(&self, then: &str) -> String {
        format!("{} {UPDATE_MACOS}, then {then}.", self.fact())
    }

    /// The `error` member of `ck --json upgrade`.
    pub fn update_error(&self) -> Value {
        json!({"code": Self::CODE, "sentence": self.for_update()})
    }

    /// What `ck doctor` knows about it.
    pub(crate) fn evidence(&self) -> Value {
        json!({
            "version": self.has.to_string(), "oldest": OLDEST,
            "hint": format!("{UPDATE_MACOS}."),
        })
    }
}

enum Seen {
    /// Another system.
    NotMacos,
    Unreadable(String),
    Version(Version),
}

/// Reads what macOS said about its version.
fn seen(said: Option<String>) -> Seen {
    match said {
        None => Seen::NotMacos,
        Some(said) => Version::parse(&said).map_or_else(|| Seen::Unreadable(said), Seen::Version),
    }
}

/// `None` when this Mac's macOS is supported or can't be read, and on other
/// systems. A fact that can't be read must not lock anybody out.
pub fn macos_too_old() -> Option<MacosTooOld> {
    let oldest = Version::parse(OLDEST).expect("the oldest macOS is a version");
    match seen(said()) {
        Seen::Version(has) if has < oldest => Some(MacosTooOld { has }),
        _ => None,
    }
}

/// Say in the log of the setup or update that goes on that the version couldn't
/// be read. [`macos_too_old`] is asked before there is a log.
pub fn log_unreadable_macos() {
    if let Seen::Unreadable(said) = seen(said()) {
        super::presentation::log(format!(
            "could not read which macOS this is, so it counts as supported: {said:?}"
        ));
    }
}

/// What macOS says, empty when it says nothing. `None` on other systems.
#[cfg(not(test))]
fn said() -> Option<String> {
    // Published programs are built without this feature, so nothing in a
    // person's environment can change what they do.
    #[cfg(feature = "test-support")]
    if let Ok(said) = std::env::var("CK_TEST_MACOS_VERSION") {
        return Some(said);
    }
    cfg!(target_os = "macos").then(|| subc_os::macos_version().unwrap_or_default())
}

#[cfg(test)]
thread_local! {
    static SAID: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Unit tests never depend on the Mac that runs them: they aren't on macOS
/// unless a test says so with [`with`].
#[cfg(test)]
fn said() -> Option<String> {
    SAID.with_borrow(Clone::clone)
}

/// Run `f` as on a Mac that says `said` about its version.
#[cfg(test)]
pub(crate) fn with<T>(said: &str, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SAID.set(self.0.take());
        }
    }
    let _restore = Restore(SAID.replace(Some(said.into())));
    f()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::presentation::{listen, SetupEvent};
    use std::sync::{Arc, Mutex};

    fn refused(said: &str) -> bool {
        with(said, || macos_too_old().is_some())
    }

    #[test]
    fn macos_versions_are_compared_as_numbers() {
        // As text, "9.0" would be newer than "15", and "150" older than "16".
        for old in ["14.7", "14.7.8", "13", "10.16", "10.15.7", "9.0", "14.99"] {
            assert!(refused(old), "{old}");
        }
        for supported in [
            "15", "15.0", "15.0.1", "15.7", "16.0", "26.1", "27", "100.0",
        ] {
            assert!(!refused(supported), "{supported}");
        }
    }

    #[test]
    fn a_macos_version_that_cannot_be_read_is_supported_and_logged_once() {
        let lines = |said: &str| {
            let lines = Arc::new(Mutex::new(Vec::new()));
            let heard = lines.clone();
            let _listening = listen(Arc::new(move |event| {
                if let SetupEvent::Log { line } = event {
                    heard.lock().unwrap().push(line);
                }
            }));
            with(said, log_unreadable_macos);
            let lines = lines.lock().unwrap().clone();
            lines
        };
        for unreadable in ["", "Sequoia", "14.x", "14,7", "-14", "14.7 (23H124)"] {
            assert!(!refused(unreadable), "{unreadable:?}");
            let lines = lines(unreadable);
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0].contains(&format!("{unreadable:?}")), "{lines:?}");
        }
        assert!(lines("15.1").is_empty());
        assert!(lines("14.7").is_empty());
    }

    #[test]
    fn other_systems_are_not_asked_for_a_macos_version() {
        assert_eq!(macos_too_old(), None);
    }

    #[test]
    fn the_refusal_names_both_versions_and_the_way_out() {
        let old = with("14.7", macos_too_old).unwrap();
        assert_eq!(
            old.for_setup(),
            "CortexKit needs macOS 15 or newer. This Mac has macOS 14.7. Update macOS in System Settings, General, Software Update, then run setup again."
        );
        assert_eq!(
            old.for_update(),
            "CortexKit needs macOS 15 or newer. This Mac has macOS 14.7. Update macOS in System Settings, General, Software Update, then update CortexKit again."
        );
    }
}
