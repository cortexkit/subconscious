use super::*;
use serde_json::{json, Value};
use subc_control::computer::{ComputerSnapshot, CortexKit, SCHEMA};

mod limit;
mod notes;
mod project;
#[cfg(test)]
mod tests;
mod watch;
pub(super) use watch::Watches;

const TOO_LARGE: &str = "computer_snapshot_too_large";
const NOT_ALLOWED: (&str, &str) = (
    "computer_sender_not_allowed",
    "This connection can't read the computer's state.",
);

impl ControlHandler {
    pub(super) async fn handle_computer(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        op: &str,
    ) -> Result<Vec<Frame>, RouterError> {
        use crate::restore::seen::CONNECTED_DEVICES;

        let connection = ctx.connection_id;
        let module = self
            .forwarding
            .module_id_for_connection(connection)
            .map_err(RouterError::Forwarding)?;
        let direct = module.is_none()
            && self.supervisor.registration_spawn(connection).is_none()
            && self.claims.binding(connection).is_none();
        let connected_devices = module.as_deref() == Some(CONNECTED_DEVICES)
            && self.reserved_module_launched(CONNECTED_DEVICES, connection);
        if !direct && !connected_devices {
            return Ok(vec![control_error_frame(
                &frame,
                NOT_ALLOWED.0,
                NOT_ALLOWED.1,
            )?]);
        }
        if op == ops::COMPUTER_WATCH {
            return self.watch_computer(ctx, frame);
        }
        if op == ops::COMPUTER_NOTES {
            return self.computer_notes(frame);
        }
        let Some(snapshot) = self.computer_snapshot(frame.header.corr).await? else {
            return Ok(vec![control_error_frame(
                &frame,
                TOO_LARGE,
                "This computer's snapshot doesn't fit.",
            )?]);
        };
        Ok(vec![control_response_body_frame(
            &frame,
            &read_body(snapshot),
            ops::COMPUTER_READ,
        )?])
    }

    async fn computer_snapshot(&self, corr: u64) -> Result<Option<Value>, RouterError> {
        let publication = self
            .config_runtime
            .as_ref()
            .and_then(|owner| owner.observed_snapshot().ok());
        let modules = self.supervisor.list();
        let versions = self
            .module_versions
            .as_ref()
            .map(crate::module_versions::View::snapshot);
        let mut parts = Vec::with_capacity(modules.len());
        for module in &modules {
            let backend = |error: crate::supervise::SuperviseError| {
                RouterError::backend(0, corr, error.to_string())
            };
            let status = module.status_for_control("list").map_err(backend)?;
            let (spec, health_config) = module.configuration().map_err(backend)?;
            let retry = module.next_retry_at_ms().map_err(backend)?;
            let row = self.supervisor_base_entry(
                module,
                &status,
                &spec,
                publication.as_deref(),
                versions.as_deref(),
                retry,
            )?;
            let reported = stopped_reason::reported_health(&status);
            let registered = self
                .registry
                .get_module(&status.module_id)
                .map_err(|error| RouterError::backend(0, corr, error.to_string()))?;
            let does_not_report = if status.protocol == subc_control::ModuleProtocol::None {
                health_config.http.is_none()
            } else {
                registered.as_ref().is_some_and(|entry| {
                    !entry
                        .control_ops
                        .iter()
                        .any(|op| op == subc_protocol::session::MODULE_CONTROL_OP_HEALTH_CHECK)
                })
            };
            let name = crate::cortexkit_modules::display_name(&status.module_id)
                .unwrap_or(&status.module_id)
                .to_owned();
            let causes = status.health_causes.map_or_else(Vec::new, |causes| {
                causes
                    .into_vec()
                    .into_iter()
                    .map(|cause| cause.to_json_value())
                    .collect()
            });
            parts.push(project::part(row, name, reported, causes, does_not_report));
        }
        let readings = self.resource_tracker.list(modules.clone());
        let (measurements, updates) = tokio::join!(
            list_diagnostics::scope(list_diagnostics::two_at_once(
                modules,
                |module: crate::supervise::SupervisedModule| async move {
                    let id = module.module_id().to_owned();
                    (id, crate::subtree_resources::read_process(module).await)
                }
            )),
            self.updates.status_with_current_run(false),
        );
        let mut measurements: BTreeMap<_, _> = measurements.into_iter().collect();
        for part in &mut parts {
            part.resources = project::resources(measurements.remove(&part.module_id));
            part.cpu_last_hour = readings
                .modules
                .get(&part.module_id)
                .and_then(|(_, hour)| hour.clone());
        }
        let status = updates.status;
        let update_from_here = self.update_from_here(&status);
        let approvals = if update_from_here.possible {
            self.kept_updates(&status)
        } else {
            Vec::new()
        };
        let snapshot = ComputerSnapshot {
            schema: SCHEMA.into(),
            read_at_ms: crate::clock::wall_now_ms(),
            cortexkit: CortexKit {
                version: self.release.clone(),
                system: platform(),
                started_at_ms: self.daemon_provenance.started_at_ms.or_else(|| {
                    readings
                        .daemon
                        .as_ref()
                        .map(|reading| reading.start_time_ms)
                }),
                resources: readings
                    .daemon
                    .as_ref()
                    .and_then(|reading| project::resources(reading.resources.clone())),
                cpu_last_hour: readings.daemon.and_then(|reading| reading.cpu_last_hour),
            },
            parts,
            updates: project::updates(&status),
            update_from_here,
        };
        Ok(encode_snapshot(snapshot, approvals))
    }

    pub(super) fn update_from_here(
        &self,
        status: &subc_control::UpdatesStatus,
    ) -> subc_control::computer::UpdateFromHere {
        let settings = self
            .config_runtime
            .as_ref()
            .and_then(|owner| owner.settings_for_remote_update());
        project::update_from_here(status, !self.may_update_from_elsewhere(settings.as_ref()))
    }

    pub(super) fn may_update_from_elsewhere(&self, settings: Option<&Value>) -> bool {
        self.start_settings.get().privileged_operator_prompt != PrivilegedOperatorPrompt::Enforce
            && settings.is_some_and(|settings| {
                settings["confirm_module_control"].as_bool() == Some(false)
                    && matches!(
                        settings["routine_actions"].as_str(),
                        Some("no_prompt" | "app_only")
                    )
            })
    }
}

fn platform() -> String {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("{}-{arch}", std::env::consts::OS)
}

/// Keep the new rows on the wire without breaking users of the public struct literal.
fn encode_snapshot(snapshot: ComputerSnapshot, approvals: Vec<Value>) -> Option<Value> {
    let mut wire = serde_json::to_value(snapshot).ok()?;
    if !approvals.is_empty() {
        wire["update_from_here"]["approvals"] = Value::Array(approvals);
    }
    limit::fit(wire)
}

fn event(snapshot: &Value) -> Value {
    json!({"kind": "status", "status": snapshot})
}

fn read_body(mut snapshot: Value) -> Value {
    snapshot["op"] = ops::COMPUTER_READ.into();
    snapshot
}
