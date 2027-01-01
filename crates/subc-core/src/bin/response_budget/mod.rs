use super::{ck_terminal_confirm, CkClient, CkError};
use serde::Serialize;
use serde_json::Value;
use std::{future::Future, pin::pin, time::Duration};
use subc_control::ClientControlRequest;
use subc_core::stack::{UNANSWERED_AFTER, WAITS_ON_THE_SCREEN};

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

/// Sends a request that waits for a person's yes. When the answer takes a while, it
/// says where the question is, unless the question is in this terminal.
pub(super) async fn person<T: Serialize>(
    client: &mut CkClient,
    request: T,
    response_timeout: Duration,
) -> Result<Value, CkError> {
    let reply = client.rpc_value_with_timeout(request, response_timeout);
    while_waiting(reply, || {
        if !ck_terminal_confirm::asks_here_first() && !ck_terminal_confirm::is_asking() {
            eprintln!("{WAITS_ON_THE_SCREEN}");
        }
    })
    .await
}

async fn while_waiting<T>(reply: impl Future<Output = T>, say: impl FnOnce()) -> T {
    let mut reply = pin!(reply);
    match tokio::time::timeout(UNANSWERED_AFTER, reply.as_mut()).await {
        Ok(reply) => reply,
        Err(_) => {
            say();
            reply.await
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn only_an_answer_that_takes_a_while_says_where_the_question_is() {
        for (answers_after, says) in [(1, 0), (60, 1)] {
            let mut said = 0;
            let reply = async {
                tokio::time::sleep(Duration::from_secs(answers_after)).await;
                7
            };
            assert_eq!(while_waiting(reply, || said += 1).await, 7);
            assert_eq!(said, says, "answered after {answers_after} s");
        }
    }
}
