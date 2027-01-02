//! A new version of the app that waits until the app is closed. `app.open` is
//! such a moment: before it starts the app, it lets the installed `ck` put the
//! waiting version in place.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use subc_control::{AppPlaceReason, AppPlaceReport};

use super::ControlHandler;

/// How long one `app.open` waits for the placement.
const PLACE_BUDGET: Duration = Duration::from_secs(60);
/// A placement goes on after `app.open` gave up on it: stopping it halfway
/// would leave its cleanup to the next `ck`. This only ends one that hangs.
const PLACE_LIMIT: Duration = Duration::from_secs(10 * 60);

/// Whether a version waits in the installation at `install`.
fn waits(install: &Path) -> bool {
    std::fs::read_dir(crate::waiting_app::folder(install))
        .is_ok_and(|mut entries| entries.any(|entry| entry.is_ok()))
}

/// Whether the app must not be opened after this answer of `ck`. Only another
/// placement that runs right now is in the way. After every other answer, also
/// one that can't be read, the installed app is complete.
fn blocks(answer: &[u8]) -> bool {
    serde_json::from_slice::<AppPlaceReport>(answer)
        .is_ok_and(|report| report.reason == Some(AppPlaceReason::Placing))
}

impl ControlHandler {
    fn install_root(&self) -> Option<PathBuf> {
        #[cfg(target_os = "linux")]
        let lists = self.operator_app_policy.linux_release_index_dir.as_deref();
        #[cfg(windows)]
        let lists = self
            .operator_app_policy
            .windows_release_index_dir
            .as_deref();
        #[cfg(not(any(windows, target_os = "linux")))]
        let lists: Option<&Path> = None;
        Some(lists?.parent()?.to_owned())
    }

    /// Put a waiting version of the app in place. Returns whether the app is
    /// still being updated and must not be opened now.
    pub(super) async fn place_waiting_app(&self) -> bool {
        #[cfg(test)]
        if let Some(answer) = &self.app_open_test_place {
            return blocks(answer().as_bytes());
        }
        let Some(install) = self.install_root() else {
            return false;
        };
        if !tokio::task::spawn_blocking(move || waits(&install))
            .await
            .unwrap_or(false)
        {
            return false;
        }
        let ck = self.updates.ck().map(Path::to_owned);
        let run = tokio::spawn(async move {
            // Nothing is ever sent: the placement also outlives a stopping
            // service, which only closes the pipe it writes its answer to.
            let (_stop, mut stopped) = tokio::sync::oneshot::channel();
            let args = ["--json", "app", "place-waiting"].map(OsString::from);
            crate::updates::run_ck(ck.as_deref(), &args, PLACE_LIMIT, &mut stopped).await
        });
        let placed = tokio::time::timeout(PLACE_BUDGET, run).await;
        // Watchers see the new state now, not after the next check.
        self.updates.status(true);
        match placed {
            Err(_) => true,
            Ok(Ok(Some(Ok((answer, _))))) => blocks(&answer),
            Ok(failed) => {
                tracing::warn!(?failed, "could not place the waiting version of the app");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_running_placement_keeps_the_app_closed() {
        let answer = |state: &str, reason: &str| {
            format!(
                r#"{{"schema":"ck.app.place/v1","state":"{state}","version":"0.2.0","reopened":false,"reason":{reason},"sentence":""}}"#
            )
        };
        assert!(blocks(answer("waiting", "\"placing\"").as_bytes()));
        for (state, reason) in [
            ("nothing", "null"),
            ("placed", "null"),
            ("waiting", "\"busy\""),
            ("waiting", "\"app_running\""),
            ("failed", "\"place_failed\""),
            ("failed", "\"withdrawn\""),
            ("later", "\"unknown\""),
        ] {
            assert!(
                !blocks(answer(state, reason).as_bytes()),
                "{state} {reason}"
            );
        }
        assert!(!blocks(b"ck: unknown command"));
    }

    #[test]
    fn a_version_waits_only_when_its_folder_has_one() {
        let root = cortexkit_test_support::ScratchDir::new("app-next");
        assert!(!waits(&root));
        let folder = root.join("setup/app-next");
        std::fs::create_dir_all(&folder).unwrap();
        assert!(!waits(&root));
        std::fs::create_dir(folder.join("ab")).unwrap();
        assert!(waits(&root));
    }
}
