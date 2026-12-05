use std::path::Path;

use super::{components, presentation};

pub(super) fn backend_skip_reason(binary_home: &Path) -> Option<String> {
    let path = components::desired_binary_path(binary_home, "ck-synapse");
    match components::run_probe_tolerating_text_busy(
        &path,
        "--check-backend",
        components::ProbeSubject::PlacedBySetup,
    ) {
        Ok(output) if output.status.success() => None,
        Ok(output) if output.status.code() == Some(2) => {
            let reason = [&output.stdout, &output.stderr]
                .into_iter()
                .map(|bytes| String::from_utf8_lossy(bytes))
                .find(|text| !text.trim().is_empty())
                .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
                .unwrap_or_else(|| "no supported GPU backend".into());
            Some(format!("not supported on this computer: {reason}"))
        }
        result => {
            match result {
                Ok(output) => presentation::log(format!("backend check exited {}", output.status)),
                Err(error) => presentation::log(format!("could not run backend check: {error}")),
            }
            Some("could not check GPU support; setup will check again next time".into())
        }
    }
}
