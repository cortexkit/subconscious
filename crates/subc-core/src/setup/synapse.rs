use std::{path::Path, time::Duration};

use super::{components, presentation};

// GPU detection can take about 20 seconds on Linux and Windows.
const BACKEND_CHECK_BOUND: Duration = Duration::from_secs(30);

/// Outcome of Local AI Engine's offline hardware check.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SynapseBackendCheck {
    Usable,
    Unsupported,
    Uncertain,
}

impl SynapseBackendCheck {
    pub(super) fn skip_reason(self) -> Option<&'static str> {
        match self {
            Self::Usable => None,
            Self::Unsupported => Some("not supported on this computer: no usable GPU"),
            Self::Uncertain => {
                Some("could not check GPU support; setup will check again next time")
            }
        }
    }
}

pub(super) fn check_backend(binary_home: &Path) -> SynapseBackendCheck {
    let path = components::desired_binary_path(binary_home, "ck-synapse");
    match components::run_probe_with_args(
        &path,
        &["--check-backend", "--json"],
        BACKEND_CHECK_BOUND,
    ) {
        Ok(output) if output.status.success() => SynapseBackendCheck::Usable,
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
