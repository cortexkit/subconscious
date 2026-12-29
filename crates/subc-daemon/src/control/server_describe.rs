use subc_control::operator_prompt::ServerDescribeReply;

use super::*;

pub(super) const CAP_MANIFEST_REGISTRATION: &str = "manifest_registration_v1";
pub(super) const CAP_CHANNEL_LIFECYCLE: &str = "channel_lifecycle_v1";
pub(super) const CAP_PING_PONG: &str = "ping_pong_v1";
pub(super) const CAP_SESSION_ATTACH: &str = "session_attach_v1";
pub(super) const CAP_ADMISSION_FACTS_RELAY: &str = "admission_facts_relay_v1";
/// Announced to clients only. `ck` and this daemon ship together in one core
/// release (`ck setup`, `ck upgrade` and placement cuts replace both), and that
/// release's `ck` has `ck hub status`, `ck hub move` and `ck hub join`. An app
/// that tells the person to run one of those commands checks this first,
/// because it can't ask the installed `ck` itself.
pub(super) const CAP_HUB_COMMANDS: &str = "hub-commands/v1";
/// Announced to clients only, for the same reason: that `ck` has
/// `ck setup operator-prompt --stream`, which an app starts from a button.
pub(super) const CAP_OPERATOR_PROMPT_SETUP: &str = "operator-prompt-setup/v1";
/// Announced to clients only. An app offers to turn Settings protection on only
/// where this stands: with an older service the modules could stay off after it.
pub(super) const CAP_SETTINGS_PROTECTION: &str = "settings-protection/v1";
/// A client can write safety-level settings that already match their defaults.
pub(super) const CAP_CONFIG_LEVEL_ALL: &str = "config-level-all/v1";

impl ControlHandler {
    pub(crate) fn with_disk_status(mut self, status: crate::disk_monitor::StatusReceiver) -> Self {
        self.disk_status = Some(status);
        self
    }

    /// The operations that this service lists to its clients.
    pub(super) fn client_ops(&self) -> Vec<String> {
        let mut ops = subc_ops();
        if self.offers_restores() {
            ops.extend(super::restore::CLIENT_OPS.iter().map(|op| (*op).to_owned()));
        }
        if self.config_runtime.is_some() {
            ops.extend(
                advertised_ops::APPROVER_CLIENT_OPS
                    .iter()
                    .map(|op| (*op).to_owned()),
            );
        }
        if self.supervisor.machine_copy.is_some() {
            ops.extend(
                advertised_ops::MACHINE_CLIENT_OPS
                    .iter()
                    .map(|op| (*op).to_owned()),
            );
        }
        if self.key_list_source.is_some() {
            ops.push(subc_protocol::session::TRUST_KEYS_GET_OP.to_owned());
        }
        ops
    }

    pub(super) fn handle_server_describe(&self, frame: Frame) -> Result<Vec<Frame>, RouterError> {
        self.refresh_capability_requirements();
        // A bare connection count is ambiguous between many clients holding a
        // route each and one client accumulating hundreds, so publish the
        // concentration alongside it. Route state is best-effort here: a
        // diagnostic endpoint must still answer if the forwarding lock is
        // contended.
        let mut counters = self.counters.snapshot();
        if let Some(obj) = counters.as_object_mut() {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                if let Some(report) = self.supervisor.resume_report() {
                    obj.insert("last_upgrade".into(), report);
                }
                if let Some(runtime) = &self.upgrade {
                    runtime.describe(obj);
                }
            }
            obj.insert(
                "control_usage".into(),
                self.control_usage
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .snapshot(),
            );
        }
        let losses = self.resource_tracker.loss_diagnostics();
        if losses.as_object().is_some_and(|losses| !losses.is_empty()) {
            if let Some(obj) = counters.as_object_mut() {
                obj.insert("agent_command_declaration_loss_by_module".into(), losses);
            }
        }
        if let (Some(ledger), Some(obj)) = (&self.activity, counters.as_object_mut()) {
            obj.insert(
                "activity_unparseable_lines".into(),
                ledger.read_errors().into(),
            );
            obj.insert(
                "activity_lifecycle_append_failures".into(),
                ledger.lifecycle_failures().into(),
            );
            obj.insert(
                "activity_started_digest_skips".into(),
                ledger.lifecycle_digest_skips().into(),
            );
        }
        if let (Ok((connections_with_routes, max)), Some(obj)) = (
            self.forwarding.client_route_concentration(),
            counters.as_object_mut(),
        ) {
            obj.insert(
                "client_connections_with_routes".into(),
                connections_with_routes.into(),
            );
            obj.insert("max_routes_on_one_connection".into(), max.into());
        }
        // A module that is being fast-refused and a module that is fine look
        // identical from a client that retries and succeeds, so name the open
        // breakers here. This rides the existing free-form counters object
        // rather than a new wire field, so no sibling that deserializes
        // `ServerDescribe` has to be rebuilt to keep reading it.
        if let (Some(open_breakers), Some(obj)) = (
            self.route_bind_breakers.open_snapshot(),
            counters.as_object_mut(),
        ) {
            obj.insert("route_bind_breakers_open".into(), open_breakers);
        }
        // A daemon whose local endpoint could not be bound keeps serving TCP,
        // and the connection file names no endpoint. Name the reason here, in
        // the free-form counters object, so an operator reading daemon facts
        // sees it without searching the log, and no wire field changes.
        if let (Some(reason), Some(obj)) = (
            self.local_endpoint_unavailable.clone(),
            counters.as_object_mut(),
        ) {
            obj.insert("local_endpoint_unavailable".into(), reason.into());
        }
        let response = ClientControlResponse::ServerDescribe {
            protocol_ver: PROTOCOL_VERSION,
            subc_ops: self.client_ops(),
            capabilities: self.describe_capabilities(),
            connected_clients: self.connected_clients.count(),
            counters: Some(counters),
            build_git_sha: Some(env!("SUBC_BUILD_GIT_SHA").to_string()),
            build_lock_digest: Some(env!("SUBC_BUILD_LOCK_DIGEST").to_string()),
            capability_requirements: self.capability_requirement_statuses(),
            machine_id: self.machine_id.as_ref().map(|id| id.as_str().to_owned()),
            config_path: self
                .rescan
                .as_ref()
                .and_then(|context| rescan_checked::reported_config_path(&context.config_path)),
            pid: Some(std::process::id()),
            uptime_ms: self
                .daemon_provenance
                .start_clock
                .map(crate::clock::StartClock::uptime_ms),
            disk: self
                .disk_status
                .as_ref()
                .and_then(|status| status.borrow().clone())
                .map(Box::new),
        };
        let readiness = self.forwarding.operator_confirms().readiness();
        let mut response = ServerDescribeReply::new(response, readiness.last());
        response.machine = self.machine_facts();
        Ok(vec![control_response_body_frame(
            &frame,
            &response,
            "ClientControlResponse::ServerDescribe",
        )?])
    }
}

pub(super) fn subc_ops() -> Vec<String> {
    SUBC_CONTROL_OPS
        .iter()
        .chain(super::advertised_ops::setup_advertisement())
        .map(|op| (*op).to_string())
        .collect()
}
