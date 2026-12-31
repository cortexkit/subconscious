use super::{components, SetupBackend};
use crate::setup::{conversion::REQUIRED_COMPONENTS, model::Component, presentation};

pub(in crate::setup) const STOPPED: &str = "setup was stopped";
pub(in crate::setup) const OFFLINE: &str = "The network could not be reached.";

/// A part's own error is safe to leave behind only after its transaction has
/// been undone. Shared steps and transaction failures never call this policy.
pub(in crate::setup) fn stops_setup(component: Component, reason: &str) -> bool {
    REQUIRED_COMPONENTS.contains(&component)
        || reason == STOPPED
        || reason.starts_with(OFFLINE)
        // The extension and catalog downloaders pass through their tool's
        // diagnostic rather than the typed failure of a program download.
        || reason.starts_with("could not download ")
            && [
                "curl: (6)",
                "curl: (7)",
                "Network is unreachable",
                "No connection could be made",
            ]
            .iter()
            .any(|marker| reason.contains(marker))
        // The journal and unpacking helpers include the OS error or tool output.
        || [
            "No space left on device",
            "not enough space on the disk",
            "There is not enough space",
            "Disk quota exceeded",
            "install lock was lost",
            "ck daemon triage",
            "ck module rescan failed:",
            "CortexKit service at ",
            "no owner-local service answered",
            "operator_declined",
            "operator_presence_unavailable",
        ]
        .iter()
        .any(|marker| reason.contains(marker))
        || reason.lines().next().is_some_and(|line| {
            (line.starts_with("ck module start ") || line.starts_with("ck module restart "))
                && line.contains(" failed:")
        })
}

impl SetupBackend {
    pub(super) fn note_failed_install(&mut self, component: Component, reason: &str) {
        let kept = components::is_installed(component, &self.paths.binary_home, &self.inventory);
        self.component_steps.insert(
            component,
            super::ComponentSteps {
                install_failed: true,
                ..Default::default()
            },
        );
        presentation::install_failed(component, kept, reason);
        self.active_part = None;
    }
}
