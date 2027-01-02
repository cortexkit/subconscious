//! Registration operations for daemon-mediated Windows app launches.

use super::{control_error_frame, ConnectionId, ControlHandler, Frame, RouterError};
use subc_protocol::session::{APP_LAUNCH_SETTLED_OP, APP_LAUNCH_SUSPENDED_OP};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::PendingLaunches;

pub(super) fn is_op(op: &str) -> bool {
    matches!(op, APP_LAUNCH_SUSPENDED_OP | APP_LAUNCH_SETTLED_OP)
}

#[cfg(any(windows, test))]
pub(crate) const APP_LAUNCH_MODULE: &str = "cerebellum";

impl ControlHandler {
    pub(super) fn audit_app_launch_refusal(
        &self,
        connection: ConnectionId,
        frame: &Frame,
        code: &str,
        reason: &str,
    ) {
        #[derive(serde::Deserialize)]
        struct ImageOnly {
            image: String,
        }
        let image = serde_json::from_slice::<ImageOnly>(&frame.body)
            .ok()
            .map(|body| body.image);
        let requester = self
            .registry
            .module_id_for_connection(connection)
            .ok()
            .flatten();
        tracing::warn!(
            requester = requester.as_deref().unwrap_or("unregistered"),
            connection_id = connection.get(), image = ?image.as_deref(), reason_code = code,
            reason, "module app launch refused"
        );
    }

    pub(super) fn audit_app_launch_guard_refusal(
        &self,
        connection: ConnectionId,
        request: &Frame,
        reply: &Frame,
    ) {
        let error = serde_json::from_slice::<subc_protocol::ErrorBody>(&reply.body).ok();
        let code = error
            .as_ref()
            .map_or("control_refused", |body| body.code.as_str());
        self.audit_app_launch_refusal(connection, request, code, "control admission refused");
    }

    pub(super) fn module_hello_capabilities(&self, advertise_app_launch: bool) -> Vec<String> {
        let mut capabilities = self.capabilities_with_settings();
        if self.offers_restores() {
            capabilities.push(subc_protocol::restore::RESTORE_RUN_CAPABILITY.into());
        }
        if self.supervisor.machine_copy.is_some() {
            capabilities.push(subc_control::machine::CAPABILITY.into());
        }
        if self.config_runtime.is_some() {
            capabilities.push(subc_protocol::approver::LIST_START_ANEW_V1.to_owned());
            capabilities.push(subc_protocol::approver::LIST_PLACE_ADDER_V1.to_owned());
        }
        if self.supports_update_consent() {
            capabilities.push(subc_protocol::update_consent::CONSENT_V1.to_owned());
        }
        // Only a module can send this request, so clients aren't told about it.
        capabilities.push(subc_protocol::session::OPERATOR_CONFIRM_ANSWER_AT_CAPABILITY.to_owned());
        capabilities.push(subc_protocol::session::OPERATOR_CONFIRM_WORDS_CAPABILITY.to_owned());
        if cfg!(windows) && advertise_app_launch {
            capabilities.push(subc_protocol::session::APP_LAUNCH_SUSPENDED_CAPABILITY.to_owned());
        }
        capabilities
    }

    pub(super) async fn handle_module_app_launch(
        &self,
        connection: ConnectionId,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        #[cfg(windows)]
        return self.windows_module_app_launch(connection, frame).await;
        #[cfg(not(windows))]
        {
            self.audit_app_launch_refusal(
                connection,
                &frame,
                "unsupported_platform",
                "daemon-mediated app launch requires Windows",
            );
            Ok(vec![control_error_frame(
                &frame,
                "unsupported_platform",
                "daemon-mediated app launch is only supported on Windows",
            )?])
        }
    }
}

#[cfg(test)]
mod tests;
