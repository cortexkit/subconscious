use std::{path::Path, time::Duration};

use super::{components, presentation};

pub(super) mod cuda_bundle;

// GPU detection can take about 20 seconds on Linux and Windows.
const BACKEND_CHECK_BOUND: Duration = Duration::from_secs(30);

/// Outcome of Local AI Engine's offline hardware check.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SynapseBackendCheck {
    Usable,
    UsableExperimental,
    Unsupported,
    Uncertain,
}

impl SynapseBackendCheck {
    pub(super) fn skip_reason(self) -> Option<&'static str> {
        match self {
            Self::Usable | Self::UsableExperimental => None,
            Self::Unsupported => Some("not supported on this computer: no usable GPU"),
            Self::Uncertain => {
                Some("could not check GPU support; setup will check again next time")
            }
        }
    }

    pub fn experimental_notice(self) -> Option<&'static str> {
        (self == Self::UsableExperimental)
            .then_some("Experimental on this computer: not yet tested on this hardware.")
    }
}

pub(super) fn check_backend(binary_home: &Path) -> SynapseBackendCheck {
    let path = components::desired_binary_path(binary_home, "ck-synapse");
    match components::run_probe_with_args(
        &path,
        &["--check-backend", "--json"],
        BACKEND_CHECK_BOUND,
    ) {
        Ok(output) if output.status.success() => check_usable_backends(&output.stdout),
        Ok(output) if output.status.code() == Some(2) => SynapseBackendCheck::Unsupported,
        result => {
            match result {
                Ok(output) => presentation::log(format!("backend check exited {}", output.status)),
                Err(error) => presentation::log(format!("could not run backend check: {error}")),
            }
            SynapseBackendCheck::Uncertain
        }
    }
}

fn check_usable_backends(stdout: &[u8]) -> SynapseBackendCheck {
    #[derive(serde::Deserialize)]
    struct Probe {
        backends: Vec<Backend>,
    }

    #[derive(serde::Deserialize)]
    struct Backend {
        runnable: bool,
        #[serde(default)]
        experimental: bool,
    }

    match serde_json::from_slice::<Probe>(stdout) {
        Ok(probe) => {
            let mut runnable = probe.backends.iter().filter(|row| row.runnable).peekable();
            if runnable.peek().is_some() && runnable.all(|row| row.experimental) {
                return SynapseBackendCheck::UsableExperimental;
            }
        }
        Err(error) => presentation::log(format!("could not parse backend check JSON: {error}")),
    }
    SynapseBackendCheck::Usable
}
