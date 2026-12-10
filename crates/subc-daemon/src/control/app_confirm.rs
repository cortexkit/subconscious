use super::{
    control_error_frame, control_response_body_frame, ControlHandler, RouteCtx, RouterError,
};
use crate::{operator_apps::COMPILED_APP, operator_confirm::DeclineKey};
use subc_control::{ops, AppConfirmAction, AppConfirmReply, AppConfirmRequest};
use subc_protocol::{error_codes, Frame};

impl ControlHandler {
    pub(super) async fn handle_app_confirm(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        let refusal = || {
            control_error_frame(
                &frame,
                error_codes::OPERATOR_CARRIER_REQUIRED,
                "Only a trusted Alfonso Desktop connection can request app confirmation.",
            )
        };
        if !self.has_app_confirm_mark(ctx)
            || self
                .forwarding
                .module_endpoint_for_connection(ctx.connection_id)
                .map_err(RouterError::Forwarding)?
                .is_some()
        {
            return Ok(vec![refusal()?]);
        }
        let text = match serde_json::from_slice::<AppConfirmRequest>(&frame.body) {
            Ok(request) => match request.action {
                AppConfirmAction::DeleteAccount => {
                    "delete your CortexKit account.\nRequested by: Alfonso Desktop"
                }
                _ => return Ok(vec![invalid_action(&frame)?]),
            },
            Err(_) => return Ok(vec![invalid_action(&frame)?]),
        };
        let caller = self.resolve_caller(ctx.connection_id).await;
        // A build can be untrusted while caller identity is being resolved.
        if !self.has_app_confirm_mark(ctx) {
            return Ok(vec![refusal()?]);
        }
        let outcome = self
            .forwarding
            .operator_confirms()
            .approve_app_confirm(
                ctx,
                &frame,
                text.into(),
                caller.description(),
                DeclineKey::for_caller(&caller, ctx.connection_id),
            )
            .await;
        if outcome.code != "confirmed" {
            return Ok(vec![outcome.frame(&frame)]);
        }
        Ok(vec![control_response_body_frame(
            &frame,
            &AppConfirmReply::confirmed(),
            ops::APP_CONFIRM,
        )?])
    }

    fn has_app_confirm_mark(&self, ctx: &RouteCtx) -> bool {
        let stamps = self.operator_apps.lock().unwrap_or_else(|p| p.into_inner());
        self.connection_operator_app(stamps.get(&ctx.connection_id))
            .is_some_and(|mark| COMPILED_APP.id == Some(mark.app.as_str()))
    }
}

fn invalid_action(frame: &Frame) -> Result<Frame, RouterError> {
    control_error_frame(
        frame,
        "invalid_control_body",
        "app.confirm requires a supported action.",
    )
}
