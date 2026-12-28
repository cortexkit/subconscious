//! The restore of a lost computer (`ck restore`): what a module's program asks
//! about it, and what an app on this computer shows and does.

use super::*;
use crate::module_restore::{active_run, names_op, without_op};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

impl SubcConsumer {
    /// Ask for the facts the service can confirm about a particular backup.
    pub async fn restore_source(
        &self,
        request: &subc_control::restore::RestoreSourceRequest,
    ) -> Result<subc_control::restore::RestoreSourceReply, CallError> {
        self.control_read(
            subc_control::restore::RESTORE_SOURCE,
            request,
            Instant::now() + self.shared.opts.call_timeout,
        )
        .await
    }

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
        self.restore_read(&json!({"op": "restore.run", "run": run}), timeout)
            .await
    }

    /// The id of the restore run that is under way on this computer
    /// (`restore.active`), or `None`. The errors are those of
    /// [`SubcConsumer::restore_run`]; a service that doesn't know the question has
    /// no runs.
    pub async fn restore_active(&self, timeout: Duration) -> Result<Option<String>, CallError> {
        let reply = self
            .restore_read(&json!({"op": "restore.active"}), timeout)
            .await?;
        active_run(&reply).map_err(CallError::invalid_response)
    }

    async fn restore_read(&self, request: &Value, timeout: Duration) -> Result<Value, CallError> {
        let op = request["op"].as_str().unwrap_or_default();
        let reply = self
            .control_read(op, request, Instant::now() + timeout)
            .await?;
        names_op(request, &reply).map_err(CallError::invalid_response)?;
        Ok(reply)
    }

    /// What an app on this computer shows of a restore (`restore.status`), as JSON:
    /// the one that runs or waits for a decision, the last ones, and the to-do
    /// list. Its `run.can` names what may be done now: `stop` and `undo` are
    /// `ck restore --stop` and `--undo`, `try_again` is [`Self::restore_resume`],
    /// `dismiss` is [`Self::restore_dismiss`]. A finished restore has no `run` any
    /// more; while its `todo` is there, `todo.run` can be dismissed. The service answers only a local
    /// connection that isn't a module's; a module uses `ModuleHandle::restore_status`.
    pub async fn restore_status(&self) -> Result<Value, CallError> {
        let mut status = self
            .restore_read(
                &json!({"op": "restore.status"}),
                self.shared.opts.call_timeout,
            )
            .await?;
        without_op(&mut status);
        Ok(status)
    }

    /// Follow [`Self::restore_status`]: its first event is the state now. A lost
    /// connection ends it; then open a new one.
    pub async fn restore_watch(&self) -> Result<RestoreWatch, CallError> {
        let inner = self
            .control_subscribe(&json!({"op": "restore.watch"}))
            .await?;
        Ok(RestoreWatch {
            inner,
            finished: false,
        })
    }

    /// Mark a row of the to-do list, or take the mark away.
    pub async fn restore_todo(&self, id: &str, done: bool) -> Result<(), CallError> {
        self.restore_change(&json!({"op": "restore.todo", "id": id, "done": done}))
            .await
    }

    /// Let a restore that stopped go on (`try_again`). The person's yes to its
    /// plan still counts.
    pub async fn restore_resume(&self, run: &str) -> Result<(), CallError> {
        self.restore_change(&json!({"op": "restore.resume", "run": run}))
            .await
    }

    /// Put an ended restore and its to-do list away.
    pub async fn restore_dismiss(&self, run: &str) -> Result<(), CallError> {
        self.restore_change(&json!({"op": "restore.dismiss", "run": run}))
            .await
    }

    /// Sent once: after a lost connection, the status says whether it counted.
    async fn restore_change(&self, request: &Value) -> Result<(), CallError> {
        let body =
            serde_json::to_vec(request).map_err(|err| CallError::not_sent(err.to_string()))?;
        let deadline = Instant::now() + self.shared.opts.call_timeout;
        match self.shared.control_call(body, deadline).await? {
            TerminalFrame::Response { body, .. } => serde_json::from_slice(&body)
                .map_err(|err| err.to_string())
                .and_then(|reply| names_op(request, &reply))
                .map_err(CallError::invalid_response),
            TerminalFrame::Error { body, .. } => Err(CallError::Module(body)),
            TerminalFrame::StreamEnd => Err(CallError::invalid_response(
                "a restore change returned StreamEnd".to_owned(),
            )),
        }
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

/// A feed of restore states. Dropping it cancels it.
pub struct RestoreWatch {
    inner: Subscription,
    finished: bool,
}

impl RestoreWatch {
    /// The next `status`, as in [`SubcConsumer::restore_status`]. `None` when the
    /// service ended the feed.
    pub async fn next(&mut self) -> Result<Option<Value>, CallError> {
        while !self.finished {
            let Some(body) = self.inner.events().recv().await else {
                self.finished = true;
                return self.inner.closed().await.map(|()| None);
            };
            let mut event: Value = serde_json::from_slice(&body).map_err(|err| {
                self.finished = true;
                let _ = self.inner.unsubscribe();
                CallError::invalid_response(format!("invalid restore.watch event: {err}"))
            })?;
            // A later service may send events of other kinds.
            if event["kind"] == "status" && event["status"].is_object() {
                return Ok(Some(event["status"].take()));
            }
        }
        Ok(None)
    }

    pub fn unsubscribe(&self) -> Result<(), CallError> {
        self.inner.unsubscribe()
    }
}
