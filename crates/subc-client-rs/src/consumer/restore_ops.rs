//! What a module asks about the restore of a lost computer (`ck restore`).

use super::*;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

impl SubcConsumer {
    /// What the service knows about a restore run (`restore.run`), as JSON.
    /// `cortexkit_restore::run` has the types for it.
    ///
    /// Any connection of the same user can ask, so a module's program can do it
    /// over [`SubcConsumer::connect_default_local`] while its module is stopped,
    /// and a module over its own connection before it is ready. The question
    /// changes nothing. `timeout` covers all tries.
    ///
    /// Three outcomes mean different things to a module that is about to replace
    /// or delete data, and only a reply whose `state` is `running` allows it:
    ///
    /// - [`CallError::Module`] is the service's answer: the code is `run_unknown`
    ///   for a run it doesn't know, and `unknown_control_op` from a service that is
    ///   too old for restores.
    /// - Every other error means that there was no answer in time or no
    ///   connection. Asking again later is safe.
    pub async fn restore_run(&self, run: &str, timeout: Duration) -> Result<Value, CallError> {
        self.control_read(
            "restore.run",
            &json!({"op": "restore.run", "run": run}),
            Instant::now() + timeout,
        )
        .await
    }

    /// The id of the restore run that is under way on this computer
    /// (`restore.active`), or `None`. The errors are those of
    /// [`SubcConsumer::restore_run`]; a service that doesn't know the question has
    /// no runs.
    pub async fn restore_active(&self, timeout: Duration) -> Result<Option<String>, CallError> {
        #[derive(serde::Deserialize)]
        struct Reply {
            run: Option<String>,
        }
        let reply: Reply = self
            .control_read(
                "restore.active",
                &json!({"op": "restore.active"}),
                Instant::now() + timeout,
            )
            .await?;
        Ok(reply.run)
    }

    /// Ask the service something on channel 0 that changes nothing, again after a
    /// lost connection until `deadline`.
    pub(super) async fn control_read<T: DeserializeOwned>(
        &self,
        op: &str,
        request: &impl serde::Serialize,
        deadline: Instant,
    ) -> Result<T, CallError> {
        let body = serde_json::to_vec(request)
            .map_err(|err| CallError::not_sent(format!("failed to encode {op}: {err}")))?;
        let mut attempt = 0usize;
        loop {
            attempt = attempt.saturating_add(1);
            match self.shared.control_call(body.clone(), deadline).await {
                Ok(TerminalFrame::Response { body, .. }) => {
                    return serde_json::from_slice(&body).map_err(|err| {
                        CallError::invalid_response(format!(
                            "failed to decode {op} response: {err}"
                        ))
                    });
                }
                Ok(TerminalFrame::Error { body, .. }) => return Err(CallError::Module(body)),
                Ok(TerminalFrame::StreamEnd) => {
                    return Err(CallError::invalid_response(format!(
                        "{op} returned StreamEnd"
                    )));
                }
                Err(err)
                    if is_retryable_catalog_transport_error(&err) && Instant::now() < deadline =>
                {
                    let delay = self.shared.jittered(
                        self.shared
                            .opts
                            .reconnect_backoff
                            .delay_after_attempt(attempt),
                    );
                    self.shared.sleep_until_retry(deadline, delay).await?;
                }
                Err(err) => return Err(err),
            }
        }
    }
}
