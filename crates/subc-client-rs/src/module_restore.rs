//! What a module asks the service about the restore of a lost computer
//! (`ck restore`), on its registered connection. The service decides by the
//! module's identity which of them it answers.

use serde::Serialize;
use serde_json::{json, Value};
use tokio::time::timeout;

use crate::{
    module_subscription::ModuleControlSubscription, ModuleHandle, ScopeCallError,
    CATALOG_UPDATE_TIMEOUT,
};
use subc_control::restore::{
    RestoreBackupReadyRequest, RestoreBackupSeenRequest, RestoreComputersSeenRequest,
    RestoreFormatsReply, RestoreOwnTodoRequest, RestorePreparedRequest, RestoreSeenBackup,
    RestoreSeenComputer,
};
use subc_protocol::FrameType;

/// While a restore runs, a change comes at most about once a second.
const UNREAD_EVENTS: usize = 64;

impl ModuleHandle {
    /// The restore that runs or waits for a decision, the last ones, and what is
    /// left to do (`restore.status`), as JSON, so that members of a later service
    /// reach the devices, too. An older service refuses with
    /// `unknown_control_op`.
    pub async fn restore_status(&self) -> Result<Value, ScopeCallError> {
        let mut status = self.restore_call(&json!({"op": "restore.status"})).await?;
        without_op(&mut status);
        Ok(status)
    }

    /// Mark this module's own rows of the run's to-do list with this cause `code`,
    /// for example when the person has done in the module what the row asks for.
    /// `false` means that there is no such row any more: the person has put the
    /// list away, or a later restore has. An older service refuses with
    /// `restore_sender_not_allowed`.
    pub async fn restore_own_todo(
        &self,
        run: &str,
        code: &str,
        done: bool,
    ) -> Result<bool, ScopeCallError> {
        let request = RestoreOwnTodoRequest::new(run.to_owned(), code.to_owned(), done);
        match self.restore_call(&request).await {
            Err(error) if error.code() == Some("run_unknown") => Ok(false),
            answer => answer.map(|_| true),
        }
    }

    /// Mark a row of the to-do list, or take the mark away (`restore.todo`). Only
    /// Connected Devices may mark any row, for the paired phones.
    pub async fn restore_todo(&self, id: &str, done: bool) -> Result<Value, ScopeCallError> {
        self.restore_call(&json!({"op": "restore.todo", "id": id, "done": done}))
            .await
    }

    /// Follow [`Self::restore_status`]: its first event is the state now. A lost
    /// connection ends it; open a new one after registering again.
    pub async fn restore_watch(&self) -> Result<RestoreSubscription, ScopeCallError> {
        self.control_value_request(&json!({"op": "restore.watch"}), Some(UNREAD_EVENTS))
            .await
            .map(RestoreSubscription)
    }

    /// The confirmed run with its plan and its open step (`restore.run`), as JSON.
    /// `cortexkit_restore::run` has the types for it.
    pub async fn restore_run(&self, run: &str) -> Result<Value, ScopeCallError> {
        self.restore_call(&json!({"op": "restore.run", "run": run}))
            .await
    }

    /// The id of the restore run that is under way on this computer
    /// (`restore.active`), or `None`.
    pub async fn restore_active(&self) -> Result<Option<String>, ScopeCallError> {
        let reply = self.restore_call(&json!({"op": "restore.active"})).await?;
        active_run(&reply).map_err(ScopeCallError::Protocol)
    }

    /// The whole answer to `restore.active`, as JSON: `run`, and in `half_placed` the
    /// modules whose data is only half replaced, which stand there without a run too. A
    /// service from 0.25.83 on names in `waiting` those that a restore still has to bring back.
    /// `cortexkit_restore::run::RestoreActiveReply` reads it. An answer whose `run` can't
    /// be read is an error, as in [`Self::restore_active`].
    pub async fn restore_active_reply(&self) -> Result<Value, ScopeCallError> {
        let reply = self.restore_call(&json!({"op": "restore.active"})).await?;
        active_run(&reply).map_err(ScopeCallError::Protocol)?;
        Ok(reply)
    }

    /// Which data formats the installed modules read (`restore.formats`), for
    /// Backup and Restore.
    pub async fn restore_formats(&self) -> Result<RestoreFormatsReply, ScopeCallError> {
        let reply = self.restore_call(&json!({"op": "restore.formats"})).await?;
        serde_json::from_value(reply)
            .map_err(|err| ScopeCallError::Protocol(format!("invalid restore.formats: {err}")))
    }

    /// Backup and Restore has the confirmed backup ready (`restore.backup_ready`).
    pub async fn restore_backup_ready(
        &self,
        request: &RestoreBackupReadyRequest,
    ) -> Result<(), ScopeCallError> {
        self.restore_call(request).await.map(drop)
    }

    /// Backup and Restore has made the folder of one module (`restore.prepared`).
    pub async fn restore_prepared(
        &self,
        request: &RestorePreparedRequest,
    ) -> Result<(), ScopeCallError> {
        self.restore_call(request).await.map(drop)
    }

    /// Tell the service about the backup that the next answer to `ck` is about
    /// (`restore.backup_seen`). Only Backup and Restore may. An older service
    /// refuses with `unknown_control_op` and doesn't need it. After any other
    /// error, refuse `ck`'s question too: the service would refuse the plan.
    pub async fn restore_backup_seen(
        &self,
        backup: RestoreSeenBackup,
    ) -> Result<(), ScopeCallError> {
        let request = RestoreBackupSeenRequest::new(backup);
        self.restore_call(&request).await.map(drop)
    }

    /// Tell the service which computers the account has (`restore.computers_seen`):
    /// after each registration and whenever the signed list changes. Only Connected
    /// Devices may. Signed out, pass no account and no computers. An older service
    /// refuses with `unknown_control_op` and doesn't need it.
    pub async fn restore_computers_seen(
        &self,
        account_id: Option<String>,
        computers: Vec<RestoreSeenComputer>,
    ) -> Result<(), ScopeCallError> {
        let request = RestoreComputersSeenRequest::new(account_id, computers);
        self.restore_call(&request).await.map(drop)
    }

    pub(crate) async fn control_value_call(
        &self,
        request: &impl Serialize,
        description: &str,
    ) -> Result<Value, ScopeCallError> {
        Self::control_value_call_on(self.shared(), request, description).await
    }

    pub(crate) async fn control_value_call_on(
        shared: std::sync::Arc<crate::ModuleHandleShared>,
        request: &impl Serialize,
        description: &str,
    ) -> Result<Value, ScopeCallError> {
        let request = serde_json::to_value(request)
            .map_err(|err| ScopeCallError::Protocol(err.to_string()))?;
        let mut answer = Self::control_value_request_on(shared, &request, None).await?;
        let frame = timeout(CATALOG_UPDATE_TIMEOUT, answer.next())
            .await
            .map_err(|_| ScopeCallError::Timeout)??
            .ok_or(ScopeCallError::ConnectionClosed)?;
        let reply = serde_json::from_slice(&frame.body).map_err(|err| {
            ScopeCallError::Protocol(format!("invalid {description} answer: {err}"))
        })?;
        names_op(&request, &reply).map_err(ScopeCallError::Protocol)?;
        Ok(reply)
    }

    pub(crate) async fn control_value_request(
        &self,
        request: &impl Serialize,
        events: Option<usize>,
    ) -> Result<ModuleControlSubscription, ScopeCallError> {
        Self::control_value_request_on(self.shared(), request, events).await
    }

    async fn control_value_request_on(
        shared: std::sync::Arc<crate::ModuleHandleShared>,
        request: &impl Serialize,
        events: Option<usize>,
    ) -> Result<ModuleControlSubscription, ScopeCallError> {
        shared
            .check_upgrade_fence()
            .map_err(ScopeCallError::from_control_error)?;
        let body =
            serde_json::to_vec(request).map_err(|err| ScopeCallError::Protocol(err.to_string()))?;
        Self::control_request(shared, body, events).await
    }

    async fn restore_call(&self, request: &impl Serialize) -> Result<Value, ScopeCallError> {
        self.control_value_call(request, "restore").await
    }
}

/// The service answers with the op that it was asked. A module lets go of work, or
/// starts it, after such an answer, so anything else must not look like one.
pub(crate) fn names_op(request: &Value, reply: &Value) -> Result<(), String> {
    let op = &request["op"];
    if op.is_string() && reply["op"] == *op {
        return Ok(());
    }
    Err(format!("the answer to {op} names another op, or none"))
}

/// The run in an answer to `restore.active`. Only an absent `run` means that there is
/// none: a member that can't be read says nothing.
pub(crate) fn active_run(reply: &Value) -> Result<Option<String>, String> {
    match reply.get("run") {
        None => Ok(None),
        Some(Value::String(run)) if !run.is_empty() => Ok(Some(run.clone())),
        Some(_) => Err("restore.active has a run that can't be read".into()),
    }
}

/// The answer to a question names its op. The status in a watch doesn't, and an
/// app gets one shape from both.
pub(crate) fn without_op(status: &mut Value) {
    if let Some(status) = status.as_object_mut() {
        status.remove("op");
    }
}

/// A feed of restore states. Dropping it cancels it.
pub struct RestoreSubscription(ModuleControlSubscription);

impl RestoreSubscription {
    /// The next `status`, as in [`ModuleHandle::restore_status`]. `None` when the
    /// service ended the feed.
    pub async fn next(&mut self) -> Result<Option<Value>, ScopeCallError> {
        while let Some(frame) = self.0.next().await? {
            if frame.header.ty != FrameType::StreamData {
                continue;
            }
            let mut event: Value = serde_json::from_slice(&frame.body).map_err(|err| {
                self.0.cancel();
                ScopeCallError::Protocol(format!("invalid restore.watch event: {err}"))
            })?;
            // A later service may send events of other kinds.
            if event["kind"] == "status" && event["status"].is_object() {
                return Ok(Some(event["status"].take()));
            }
        }
        Ok(None)
    }

    pub fn unsubscribe(&mut self) {
        self.0.cancel();
    }
}
