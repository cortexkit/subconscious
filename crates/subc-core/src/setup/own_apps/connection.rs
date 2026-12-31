use std::{path::Path, time::Duration};

use serde_json::Value;
use subc_control::config::{ConfigControlRequest as Request, ConfigControlResponse};
use tokio::time;

use crate::setup::install_lock::InstallHold;

use super::{
    protocol::{OwnAppsParts, Refusal},
    settings::transaction::Control,
};

pub(super) const CONTROL_BUDGET: Duration = Duration::from_secs(30);

/// A terminal rejection is distinct from losing the reply to a sent request.
/// A part's message is separate from the machine-readable refusal code.
#[derive(Debug)]
pub enum WireFailure {
    Refused(String),
    Reported { code: String, message: String },
    NotSent,
    NoReply,
}

/// The command's authenticated connection. Module methods use a management
/// route without a scope; each control request is sent at most once.
#[allow(async_fn_in_trait)]
pub trait Transport {
    async fn module(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
        budget: Duration,
    ) -> Result<Value, WireFailure>;

    async fn control(&mut self, body: Value, budget: Duration) -> Result<Value, WireFailure>;

    async fn restart(&mut self, module: &str) -> Result<(), WireFailure>;

    /// For the setup log: what stood in the way of `step`.
    fn note(&mut self, _step: &str, _found: &str) {}
}

pub(super) fn refusal(error: WireFailure, writes: bool) -> Refusal {
    match error {
        WireFailure::Refused(code) => Refusal::with_code(&code),
        WireFailure::Reported { code, message } => {
            Refusal::with_code(&code).with_reported_sentence(Some(&message))
        }
        WireFailure::NotSent => Refusal::with_code("connect_request_not_sent"),
        WireFailure::NoReply if writes => Refusal::unconfirmed(),
        WireFailure::NoReply => Refusal::with_code("connect_reply_missing"),
    }
}

pub(super) struct Parts<'a, T> {
    pub(super) wire: &'a mut T,
    service_environment: bool,
}

impl<'a, T: Transport> Parts<'a, T> {
    pub(super) fn new(wire: &'a mut T, service_environment: bool) -> Self {
        Self {
            wire,
            service_environment,
        }
    }

    pub(super) async fn look_in(wire: &'a mut T, terminal: bool) -> Self {
        let service_environment = super::preflight::service_environment(wire, terminal).await;
        Self::new(wire, service_environment)
    }

    pub(super) fn reborrow(&mut self) -> Parts<'_, T> {
        Parts::new(self.wire, self.service_environment)
    }
}

impl<T: Transport> OwnAppsParts for Parts<'_, T> {
    fn service_environment(&self) -> bool {
        self.service_environment
    }

    fn note_failure(&mut self, step: super::journal::Step, error: &Refusal) {
        if let Some((module, operation)) = &error.part {
            self.wire.note(
                &format!("step {} ({step:?}), {module} {operation}", step.number()),
                &error.code,
            );
        }
    }

    async fn call(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, Refusal> {
        let writes = matches!(
            method,
            "personal.ensure_profile"
                | "app_move.start"
                | "app_move.look_again"
                | "app_move.give_up"
                | "app_move.switched"
                | "models.download"
        );
        let reply = self
            .wire
            .module(module, method, params, timeout)
            .await
            .map_err(|error| refusal(error, writes).with_part(module, method))?;
        if let Some(error) = reply.get("error") {
            let error = Refusal::from_wire(error);
            let error = if error.code == "unreadable_reply" && writes {
                Refusal::unconfirmed()
            } else {
                error
            };
            return Err(error.with_part(module, method));
        }
        Ok(reply)
    }
}

pub(super) struct SettingsControl<'a, T, W, C> {
    pub(super) wire: &'a mut T,
    pub(super) manifest: &'a Path,
    pub(super) waiting: W,
    pub(super) changed: C,
}

impl<T, W, C> Control for SettingsControl<'_, T, W, C>
where
    T: Transport,
    W: FnMut(&str),
    C: FnMut(&Path),
{
    fn hold_files(&self) -> Result<Option<InstallHold>, Refusal> {
        install_hold(self.manifest).map(Some)
    }

    async fn request(&mut self, request: Request, budget: Duration) -> Result<Value, Refusal> {
        let writes = matches!(request, Request::Apply { .. } | Request::PlanDiscard { .. });
        let op = request.op();
        let body = serde_json::to_value(request)
            .map_err(|_| Refusal::with_code("connect_request_not_sent"))?;
        let reply = self
            .wire
            .control(body, budget)
            .await
            .map_err(|error| refusal(error, writes))?;
        if reply["op"] != op {
            return Err(refusal(WireFailure::NoReply, writes));
        }
        Ok(reply)
    }

    async fn restart(&mut self, module: &str) -> Result<(), Refusal> {
        let _hold = install_hold(self.manifest)?;
        self.wire
            .restart(module)
            .await
            .map_err(|error| refusal(error, true).with_part(module, "supervisor.restart"))
    }

    async fn wait_applied(&mut self, module: &str, generation: u64) -> Result<(), Refusal> {
        time::timeout(CONTROL_BUDGET, async {
            loop {
                let response = self.request(Request::Modules {}, CONTROL_BUDGET).await?;
                let Ok(ConfigControlResponse::Modules { modules, .. }) =
                    serde_json::from_value(response)
                else {
                    return Err(Refusal::with_code("unreadable_reply"));
                };
                if modules.iter().any(|row| {
                    row.module_id == module
                        && row.project_id.is_none()
                        && row.workspace_id.is_none()
                        && row.active_generation == Some(generation)
                        && row.approved_generation == Some(generation)
                        && row.declaration_pending.is_none()
                        && row.file_error.is_none()
                }) {
                    return Ok(());
                }
                time::sleep(Duration::from_secs(1)).await;
            }
        })
        .await
        .map_err(|_| {
            Refusal::with_code("settings_not_applied").with_part(module, "config.modules")
        })?
        .map_err(|error| error.with_part(module, "config.modules"))
    }

    fn approval_waiting(&mut self, message: &str) {
        (self.waiting)(message);
    }

    fn left_alone(&mut self, path: &Path) {
        (self.changed)(path);
    }
}

pub(super) fn install_hold(manifest: &Path) -> Result<InstallHold, Refusal> {
    InstallHold::take_now(manifest, "ck connect").map_err(|_| {
        Refusal::new(
            "install_busy",
            "Another command is changing this CortexKit installation.",
        )
    })
}
