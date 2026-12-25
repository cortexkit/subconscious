//! Fleet settings on the control plane: `config.fleet_deliver` from the
//! fleet's key registry module, and the client-side fleet plan, status and
//! renewal.

use super::*;
use subc_control::config::ConfigEdit;
use subc_protocol::fleet_settings::FleetDeliverResponse;
use subc_protocol::session::ModuleControlRequestFromModule;

/// The reserved module that holds the fleet's device key registry. It is the
/// only caller of `config.fleet_deliver`.
pub(in crate::control) const FLEET_KEY_REGISTRY: &str = "callosum";

/// Whether a `config.plan` body selects the fleet layer. Such a plan is
/// answered with an unsigned record instead of a plan view.
pub(super) fn is_fleet_plan(edits: Option<&[ConfigEdit]>) -> bool {
    edits.is_some_and(|edits| {
        edits
            .iter()
            .any(|edit| edit.layer == crate::config_gate::fleet::FLEET_LAYER)
    })
}

impl ControlHandler {
    fn machine_id_text(&self) -> Option<String> {
        self.machine_id.as_ref().map(|id| id.as_str().to_owned())
    }

    /// Admit `config.fleet_deliver` only from the current supervised launch
    /// of the reserved key registry module, then verify and apply the records.
    pub(in crate::control) async fn handle_fleet_deliver(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        let result = self.execute_fleet_deliver(ctx, &frame).await;
        Ok(vec![match result {
            Ok(response) => control_response_body_frame(&frame, &response, "FleetDeliverResponse")?,
            Err(error) => config_error_frame(&frame, error)?,
        }])
    }

    async fn execute_fleet_deliver(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
    ) -> std::result::Result<FleetDeliverResponse, GateError> {
        let registration = self
            .registry
            .get_module_by_connection(ctx.connection_id)
            .map_err(|error| GateError::new("config_unavailable", error))?;
        let admitted = registration
            .as_ref()
            .is_some_and(|module| module.manifest.module_id == FLEET_KEY_REGISTRY)
            && self.reserved_module_launched(FLEET_KEY_REGISTRY, ctx.connection_id);
        if !admitted {
            return Err(GateError::new(
                "fleet_caller_not_permitted",
                "only the fleet key registry module may deliver fleet settings",
            ));
        }
        let request = match serde_json::from_slice(&frame.body) {
            Ok(ModuleControlRequestFromModule::FleetDeliver(request)) => request,
            _ => {
                return Err(GateError::new(
                    "invalid_control_body",
                    "malformed config.fleet_deliver request",
                ))
            }
        };
        let runtime = self
            .config_runtime
            .clone()
            .ok_or_else(|| GateError::new("config_gate_inactive", "no config store configured"))?;
        let machine_id = self.machine_id_text();
        config_work(runtime, ConfigWake::Delivery, move |owner| {
            owner.fleet_deliver(machine_id.as_deref(), request)
        })
        .await
    }

    pub(super) async fn execute_fleet_plan(
        &self,
        runtime: Arc<crate::config_gate::runtime::RuntimeOwner>,
        edits: Vec<ConfigEdit>,
    ) -> std::result::Result<ConfigControlResponse, GateError> {
        let machine_id = self.machine_id_text();
        config_work(runtime, ConfigWake::None, move |owner| {
            owner
                .fleet_plan(machine_id.as_deref(), edits)
                .map(ConfigControlResponse::FleetPlan)
        })
        .await
    }

    pub(super) async fn execute_fleet_status(
        &self,
        runtime: Arc<crate::config_gate::runtime::RuntimeOwner>,
        module_id: Option<String>,
    ) -> std::result::Result<ConfigControlResponse, GateError> {
        config_work(runtime, ConfigWake::None, move |owner| {
            owner
                .fleet_status(module_id)
                .map(|subjects| ConfigControlResponse::FleetStatus { subjects })
        })
        .await
    }

    pub(super) async fn execute_fleet_renew(
        &self,
        runtime: Arc<crate::config_gate::runtime::RuntimeOwner>,
        signer: String,
        after: Option<String>,
    ) -> std::result::Result<ConfigControlResponse, GateError> {
        config_work(runtime, ConfigWake::None, move |owner| {
            owner
                .fleet_renew(&signer, after.as_deref())
                .map(|(renewals, next)| ConfigControlResponse::FleetRenew { renewals, next })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn runtime(
        root: &cortexkit_test_support::ScratchDir,
    ) -> Arc<crate::config_gate::runtime::RuntimeOwner> {
        use crate::config_gate::capture::{ConfigCapturer, OfflineProjectRegistry};
        use crate::config_store::{ConfigStore, StoreRoot};

        let settings = root.join("subc.jsonc");
        std::fs::write(&settings, br#"{"version":1}"#).unwrap();
        std::fs::create_dir(root.join("store")).unwrap();
        Arc::new(crate::config_gate::runtime::RuntimeOwner::new(
            "fleet-deliver-caller-tests".into(),
            ConfigStore::open_digest_only_for_tests(
                StoreRoot::from_service_definition(root.join("store")).unwrap(),
            ),
            ConfigCapturer {
                fleet: Default::default(),
                daemon_path: settings,
                config_home: root.to_path_buf(),
                projects: Arc::new(OfflineProjectRegistry),
            },
        ))
    }

    fn context(
        handler: &ControlHandler,
        module: Option<&str>,
    ) -> (
        RouteCtx,
        tokio::sync::mpsc::Receiver<crate::router::OutboundFrame>,
    ) {
        let connection_id = ConnectionId::new(700);
        handler.record_local_connection(connection_id);
        #[cfg(unix)]
        let peer = ObservedPeer::observed_uid(subc_os::effective_uid());
        #[cfg(windows)]
        let peer =
            ObservedPeer::observed_sid(subc_os::named_pipe::current_user_sid_string().unwrap());
        #[cfg(not(any(unix, windows)))]
        let peer = ObservedPeer::unobserved();
        handler
            .observed_peers
            .lock()
            .unwrap()
            .insert(connection_id, peer);
        if let Some(module) = module {
            handler
                .registry
                .register_with_control_ops(
                    subc_protocol::manifest::ModuleManifest::builder(module, "1.0.0").build(),
                    PROTOCOL_VERSION,
                    connection_id,
                    vec![],
                )
                .unwrap();
        }
        let (send, recv) = tokio::sync::mpsc::channel(8);
        (
            RouteCtx {
                connection_id,
                egress: crate::FrameSink::new(send),
            },
            recv,
        )
    }

    #[tokio::test]
    async fn fleet_deliver_admits_only_a_verified_key_registry_launch() {
        let root = cortexkit_test_support::ScratchDir::new("fleet-deliver-callers");
        let runtime = runtime(&root);
        let body =
            json!({"op":"config.fleet_deliver","fleet_id":"fleet","devices":[],"records":[]});
        // A client, another module, and the registry's module id on a
        // connection that is not its verified reserved launch are all refused.
        for module in [None, Some("sample-module"), Some(FLEET_KEY_REGISTRY)] {
            let handler = ControlHandler::new(Arc::new(Registry::default()))
                .with_config_runtime(runtime.clone());
            let (ctx, _recv) = context(&handler, module);
            let request = Frame::build(
                FrameType::Request,
                control_flags(),
                0,
                0,
                1,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap();
            let replies = handler
                .handle_control_frame_ingress(&ctx, request, None, false)
                .await
                .unwrap();
            assert_eq!(replies[0].header.ty, FrameType::Error, "{module:?}");
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&replies[0].body).unwrap()["code"],
                "fleet_caller_not_permitted",
                "{module:?}"
            );
        }
        // Nothing was recorded: the fleet is still unknown to a planner.
        assert!(runtime.fleet_status(None).unwrap().is_empty());
    }

    #[tokio::test]
    async fn fleet_renew_admits_exactly_the_callers_of_fleet_status() {
        use crate::config_gate::fleet::test_support::{request, MACHINE};
        let root = cortexkit_test_support::ScratchDir::new("fleet-renew-callers");
        let runtime = runtime(&root);
        runtime
            .fleet_deliver(Some(MACHINE), request(vec![], vec![]))
            .unwrap();
        let ops = [
            json!({"op":"config.fleet_status"}),
            json!({"op":"config.fleet_renew","signer":"ab".repeat(32)}),
        ];
        let answer = |handler: ControlHandler, ctx: RouteCtx, body: serde_json::Value| async move {
            let body = serde_json::to_vec(&body).unwrap();
            let request = Frame::build(FrameType::Request, control_flags(), 0, 0, 1, body).unwrap();
            let replies = handler
                .handle_control_frame_ingress(&ctx, request, None, false)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&replies[0].body).unwrap()
        };
        for module in [None, Some("sample-module")] {
            let handler = ControlHandler::new(Arc::new(Registry::default()))
                .with_config_runtime(runtime.clone());
            let (ctx, _recv) = context(&handler, module);
            for body in &ops {
                let reply = answer(handler.clone(), ctx.clone(), body.clone()).await;
                assert_eq!(reply["op"], body["op"], "{module:?}: {reply}");
            }
            let wrong = json!({"op":"config.fleet_renew","signer":"ab"});
            let reply = answer(handler.clone(), ctx.clone(), wrong).await;
            assert_eq!(reply["code"], "invalid_params");
            // Another account on this computer gets neither.
            handler.observed_peers.lock().unwrap().clear();
            for body in &ops {
                let reply = answer(handler.clone(), ctx.clone(), body.clone()).await;
                assert_eq!(reply["code"], "owner_required", "{module:?}: {reply}");
            }
        }
    }
}
