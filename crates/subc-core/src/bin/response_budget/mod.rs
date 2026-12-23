use super::{CkClient, CkError};
use serde_json::Value;
use std::time::Duration;
use subc_control::ClientControlRequest;

// On Linux, explicit provenance waits for SHA-256 of both the module and
// daemon images; cold reads can outlast the ordinary control deadline. In CI,
// rescan was accepted at 00:45:44.157Z and the module registered at 00:45:44.202Z,
// but provenance dispatch finished at 00:45:54.303Z after 10,048 ms.
const PROVENANCE_RESPONSE_TIMEOUT: Duration = Duration::from_secs(120);

pub(super) async fn request_provenance(
    client: &mut CkClient,
    module_id: &str,
) -> Result<Value, CkError> {
    client
        .rpc_value_with_timeout(
            ClientControlRequest::SupervisorProvenance {
                module_id: Some(module_id.to_string()),
            },
            PROVENANCE_RESPONSE_TIMEOUT,
        )
        .await
        .map_err(|error| match error {
            CkError::ResponseTimeout { timeout } => CkError::Message(format!(
                "Timed out after {timeout:?} waiting for the service's executable image proof."
            )),
            error => error,
        })
}

/// Reserve time for the daemon to queue and deliver an operator prompt and
/// recover its provider. Even older daemons and log mode get the same budget:
/// the wire does not advertise whether a privileged request will prompt.
pub(super) fn operator() -> Duration {
    #[cfg(feature = "test-support")]
    if let Some(millis) = std::env::var_os("CK_TEST_OPERATOR_RESPONSE_BUDGET_MS")
        .and_then(|value| value.to_str()?.parse::<u64>().ok())
    {
        return Duration::from_millis(millis);
    }
    super::OPERATOR_RESPONSE_BUDGET
}

/// Two seconds is the production deadline for a domain's `--ck-domain` probe;
/// it is what keeps a wedged domain binary from holding `ck --help` hostage.
/// Test builds may widen it, because the CLI suite proves discovery with
/// shell-script domains on a host that is also running eight hundred other
/// tests, where a script's own startup has exceeded two seconds and a genuine
/// domain then read as refused.
pub(super) fn domain_probe() -> Duration {
    #[cfg(feature = "test-support")]
    if let Some(millis) = std::env::var_os("CK_TEST_DOMAIN_PROBE_TIMEOUT_MS")
        .and_then(|value| value.to_str()?.parse::<u64>().ok())
    {
        return Duration::from_millis(millis);
    }
    super::DOMAIN_PROBE_TIMEOUT
}

/// Two seconds is the production deadline for the bare `ck` dashboard's daemon
/// probe: a wedged daemon must not hold the screen. Test builds may widen it,
/// because on a loaded 2-vCPU CI runner a healthy test daemon has taken longer
/// than two seconds to answer, and the dashboard then rendered it as stopped.
pub(super) fn dashboard_probe() -> Duration {
    #[cfg(feature = "test-support")]
    if let Some(millis) = std::env::var_os("CK_TEST_DASHBOARD_PROBE_TIMEOUT_MS")
        .and_then(|value| value.to_str()?.parse::<u64>().ok())
    {
        return Duration::from_millis(millis);
    }
    super::DASHBOARD_PROBE_TIMEOUT
}
