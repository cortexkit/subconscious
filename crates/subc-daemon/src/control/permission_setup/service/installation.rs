use std::collections::HashMap;

use subc_control::{
    PermissionSetupInstallId, PermissionSetupInventoryModule, PermissionSetupInventoryReply,
    PermissionSetupInventoryRequest, PermissionSetupInventoryRow, PermissionSetupProgram,
    PermissionSetupResolveReply, PermissionSetupResolveRequest, PermissionSetupRow,
    PERMISSION_SETUP_MACOS_ROWS,
};

use super::{
    control_response_body_frame, desktop::Desktop, setup_error, writer_marker, CallLease, Code,
    ControlHandler, Frame, RouteCtx, Service, SetupOp, SetupRegistration, SetupWatchEnd, BUSY,
    DENIED, INVALID,
};

#[cfg(all(feature = "dev-placement", any(target_os = "macos", all(test, unix))))]
#[path = "installation/native/development.rs"]
mod development;
#[cfg(any(test, target_os = "macos"))]
mod facts;
#[cfg(target_os = "macos")]
mod native;
#[cfg(any(all(test, feature = "test-support"), target_os = "macos"))]
mod release;
#[cfg(any(test, target_os = "macos"))]
mod signing;

const CHANGED: Code = "target_changed";
const UNVERIFIED: Code = "installation_unverified";

enum ReadPlan {
    Inventory(Option<SetupRegistration>),
    Resolve(
        SetupRegistration,
        PermissionSetupRow,
        PermissionSetupInstallId,
    ),
}

enum VerifiedRead {
    Inventory(Option<(SetupRegistration, Vec<PermissionSetupInventoryRow>)>),
    Resolve(SetupRegistration, Result<PermissionSetupResolveReply, Code>),
}

impl ControlHandler {
    pub(super) async fn run_setup_read(
        &self,
        call: &CallLease,
        ctx: &RouteCtx,
        frame: &Frame,
        admitted: Desktop,
        op: SetupOp,
    ) -> Result<(), Code> {
        let (plan, epoch, permit) = self.with_current_desktop(call, ctx, &admitted, |state| {
            let plan = self.plan_setup_read(frame, op)?;
            let permit = call
                .service
                .verification
                .clone()
                .try_acquire_owned()
                .map_err(|_| BUSY)?;
            Ok((plan, state.epoch_nonce, permit))
        })?;
        let service = call.service.clone();
        let work = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            plan.verify(&service, epoch)
        });
        let result = tokio::select! {
            biased;
            end = call.ended() => return end_read(end),
            result = work => result.map_err(|_| UNVERIFIED),
        };
        let turn = tokio::select! {
            biased;
            end = call.ended() => return end_read(end),
            turn = ctx.egress.reserve_writer_turn(writer_marker(frame)) => turn,
        };
        let Some(turn) = turn else {
            self.setup_writer_lost(ctx);
            return Ok(());
        };
        let desktop = tokio::select! {
            biased;
            end = call.ended() => return end_read(end),
            desktop = self.revalidate_setup_desktop(ctx, &admitted.stamp) => desktop,
        }
        .filter(|desktop| desktop.revision == admitted.revision)
        .ok_or(DENIED)?;
        let finished = self.with_current_desktop(call, ctx, &desktop, |state| {
            let reply = match result {
                Ok(verified) => self.setup_read_reply(frame, verified),
                Err(code) => setup_error(frame, code),
            }
            .map_err(|_| UNVERIFIED)?;
            let finished = turn.publish(reply);
            if finished.is_some() {
                call.current(state)
                    .expect("current setup read call")
                    .terminal_claimed = true;
            }
            Ok(finished)
        })?;
        if finished.is_none() {
            self.setup_writer_lost(ctx);
        }
        Ok(())
    }

    fn plan_setup_read(&self, frame: &Frame, op: SetupOp) -> Result<ReadPlan, Code> {
        if frame.header.flags.is_subscription() {
            return Err(INVALID);
        }
        match op {
            SetupOp::Inventory => {
                serde_json::from_slice::<PermissionSetupInventoryRequest>(&frame.body)
                    .map_err(|_| INVALID)?;
                Ok(ReadPlan::Inventory(self.setup_registration()))
            }
            SetupOp::Resolve => {
                let request = serde_json::from_slice::<PermissionSetupResolveRequest>(&frame.body)
                    .map_err(|_| INVALID)?;
                let row = PERMISSION_SETUP_MACOS_ROWS
                    .into_iter()
                    .find(|row| {
                        row.module_id == request.module_id
                            && row.feature == request.feature
                            && row.permission == request.permission
                    })
                    .ok_or(INVALID)?;
                let registration = self
                    .setup_registration()
                    .filter(|reg| reg.issuer.target == request.target)
                    .ok_or(CHANGED)?;
                if !registration.declares(row.feature) {
                    return Err(INVALID);
                }
                Ok(ReadPlan::Resolve(registration, row, request.install_id))
            }
            _ => unreachable!("non-read setup operation"),
        }
    }

    fn setup_read_reply(
        &self,
        frame: &Frame,
        verified: VerifiedRead,
    ) -> Result<Frame, super::RouterError> {
        let current = self.setup_registration();
        let is_current = |registration: &SetupRegistration| {
            current.as_ref().is_some_and(|current| {
                current.issuer == registration.issuer
                    && std::sync::Arc::ptr_eq(&current.record, &registration.record)
                    && current.provides == registration.provides
            })
        };
        match verified {
            VerifiedRead::Inventory(module) => {
                let modules = module
                    .into_iter()
                    .filter(|(registration, _)| is_current(registration))
                    .map(|(reg, rows)| {
                        PermissionSetupInventoryModule::new(
                            reg.issuer.module,
                            reg.issuer.target,
                            rows,
                        )
                    })
                    .collect();
                control_response_body_frame(
                    frame,
                    &PermissionSetupInventoryReply::new(modules),
                    subc_control::ops::PERMISSION_SETUP_INVENTORY,
                )
            }
            VerifiedRead::Resolve(registration, result) => {
                if !is_current(&registration) {
                    return setup_error(frame, CHANGED);
                }
                match result {
                    Ok(reply) => control_response_body_frame(
                        frame,
                        &reply,
                        subc_control::ops::PERMISSION_SETUP_RESOLVE,
                    ),
                    Err(code) => setup_error(frame, code),
                }
            }
        }
    }
}

impl ReadPlan {
    fn verify(self, service: &Service, epoch_nonce: u128) -> VerifiedRead {
        match self {
            Self::Inventory(registration) => {
                VerifiedRead::Inventory(registration.and_then(|registration| {
                    let rows: Vec<_> = PERMISSION_SETUP_MACOS_ROWS
                        .into_iter()
                        .filter(|row| {
                            row.module_id == registration.issuer.module
                                && registration.declares(row.feature)
                        })
                        .collect();
                    let programs = verify_installations(
                        service,
                        &registration,
                        rows.iter().map(|row| row.program),
                        epoch_nonce,
                    );
                    let rows: Vec<_> = rows
                        .into_iter()
                        .map(|row| {
                            let id = programs
                                .get(&row.program)
                                .map(|facts| facts.install_id.clone());
                            PermissionSetupInventoryRow::new(row, id)
                        })
                        .collect();
                    (!rows.is_empty()).then_some((registration, rows))
                }))
            }
            Self::Resolve(registration, row, requested_id) => {
                let result =
                    verify_installations(service, &registration, [row.program], epoch_nonce)
                        .remove(&row.program)
                        .ok_or(UNVERIFIED)
                        .and_then(|facts| {
                            if facts.install_id == requested_id {
                                Ok(facts)
                            } else {
                                Err(CHANGED)
                            }
                        });
                VerifiedRead::Resolve(registration, result)
            }
        }
    }
}

fn end_read(end: SetupWatchEnd) -> Result<(), Code> {
    if end == SetupWatchEnd::Revoked {
        Err(DENIED)
    } else {
        Ok(())
    }
}

/// Verify each closed-table program once per read on the bounded blocking lane.
fn verify_installations(
    _service: &Service,
    _registration: &SetupRegistration,
    programs: impl IntoIterator<Item = PermissionSetupProgram>,
    _epoch_nonce: u128,
) -> HashMap<PermissionSetupProgram, PermissionSetupResolveReply> {
    let mut unique = Vec::new();
    for program in programs {
        if !unique.contains(&program) {
            unique.push(program);
        }
    }
    #[cfg(test)]
    if let Some(test) = &_service.test {
        return unique
            .into_iter()
            .filter_map(|program| test.verify(program).map(|reply| (program, reply)))
            .collect();
    }
    #[cfg(target_os = "macos")]
    return native::verify(_registration, &unique, _epoch_nonce);
    #[cfg(not(target_os = "macos"))]
    HashMap::new()
}
