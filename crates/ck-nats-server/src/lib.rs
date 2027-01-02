mod bus;
mod engine;
mod ports;
mod wire;

use std::{
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::{Duration, SystemTime},
};

use serde_json::{json, Value};
use subc_client_rs::{
    async_trait, config::ConfigView, ConnectionEnd, HandlerOutcome, HealthReport, HealthStatus,
    ModuleHandler, RequestCtx, RouteCloseReason, ServeOptions,
};
use subc_protocol::{config::ConfigDeclareRequest, manifest::ModuleManifest};
use tokio::{sync::RwLock, time::Instant};

use engine::Engine;
use wire::{JetStream, Leaf, LeafState, Listener};

#[derive(Default)]
struct Snapshot {
    ready: bool,
    hub_listener_requested: bool,
    /// A port of the hub that another program holds, so the engine isn't started on it.
    taken_port: ports::TakenPort,
    status: Option<(JetStream, Vec<Leaf>, Option<Listener>)>,
    apply_failure: Option<(u64, String)>,
    /// When the engine last said that it reads its stored messages before it starts.
    checking: Option<Instant>,
}

/// The engine says once a second that it goes on. After this long without a word it is
/// no longer believed.
const CHECKING_FRESH: Duration = Duration::from_secs(10);

fn short(text: &str) -> String {
    text.chars().take(256).collect()
}

impl Snapshot {
    fn health(&self, hub: bool) -> HealthReport {
        if hub && !self.hub_listener_requested {
            return HealthReport {
                status: HealthStatus::Ok,
                detail: Some("Idle: this isn't the main computer.".into()),
                metrics: None,
                summary: None,
            };
        }
        if !self.ready
            && self
                .checking
                .is_some_and(|at| at.elapsed() < CHECKING_FRESH)
        {
            let server = if hub {
                "server for your other computers"
            } else {
                "server"
            };
            return HealthReport {
                status: HealthStatus::Degraded,
                detail: Some(format!(
                    "The message {server} checks its messages after an unexpected stop. \
                     This can take a few minutes."
                )),
                metrics: Some(json!({"ready": false, "checking_messages": true})),
                summary: None,
            };
        }
        let waiting = match self.taken_port.get() {
            Some(port) => format!(
                "Another program uses port {port}, which your other computers connect to. This computer moves to another port."
            ),
            None => "Waiting for engine ready and status.".into(),
        };
        let mut report = HealthReport {
            status: HealthStatus::Failing,
            detail: Some(waiting),
            metrics: None,
            summary: None,
        };
        let Some((jetstream, leafs, listener)) = &self.status else {
            return report;
        };
        let failing = !self.ready
            || (jetstream.enabled && !jetstream.ok)
            || (hub && !listener.as_ref().is_some_and(|l| l.bound));
        let degraded = self.apply_failure.is_some();
        // The server works without its link to another computer's message hub, and that
        // computer may just be switched off. Degraded would make every update wait for
        // the link and then end as unfinished. `ck-bus` tells the person about the hub.
        let unlinked = leafs
            .iter()
            .any(|l| !matches!(l.state, LeafState::Connected));
        report.status = if failing {
            HealthStatus::Failing
        } else if degraded {
            HealthStatus::Degraded
        } else {
            HealthStatus::Ok
        };
        report.detail = Some(
            if failing {
                "Engine is not ready, JetStream is unavailable, or the port for your other computers isn't open."
            } else if degraded {
                "Engine state was refused."
            } else if unlinked {
                "Engine is ready. This computer is not connected to your main computer."
            } else {
                "Engine is ready."
            }
            .into(),
        );
        let mut metrics = json!({
            "ready": self.ready,
            "jetstream": {"enabled":jetstream.enabled,"ok":jetstream.ok,"error":jetstream.error.as_deref().map(short)},
            "leafs": [],
            "leaf_count": leafs.len(),
            "listener": listener.as_ref().map(|l| json!({"port":l.port,"bound":l.bound,"error":l.error.as_deref().map(short)})),
            "apply_failed": self.apply_failure.as_ref().map(|(generation,error)| json!({"generation":generation,"error":short(error)})),
        });
        // The daemon's health metrics have a 16 KiB ceiling. Keep a bounded
        // summary even if the engine has many remotes or long error messages.
        let mut size = metrics.to_string().len();
        for leaf in leafs {
            let entry = json!({"remote":short(&leaf.remote),"state":leaf.state,"since_ms":leaf.since_ms,"error":leaf.error.as_deref().map(short)});
            size += entry.to_string().len() + 1;
            if size > 12_000 {
                break;
            }
            metrics["leafs"].as_array_mut().unwrap().push(entry);
        }
        report.metrics = Some(metrics);
        report
    }
}

struct Handler {
    engine: Arc<OnceLock<Engine>>,
    snapshot: Arc<RwLock<Snapshot>>,
    hub: bool,
    module_id: String,
}

#[async_trait]
impl ModuleHandler for Handler {
    async fn handle(&self, _ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Error {
            code: "unsupported_operation".into(),
            message: "This module provides no data routes.".into(),
        }
    }

    async fn health(&self) -> HealthReport {
        if self.engine.get().is_none() && !self.hub {
            return HealthReport {
                status: HealthStatus::Failing,
                detail: Some("Starting the engine.".into()),
                metrics: None,
                summary: None,
            };
        }
        self.snapshot.read().await.health(self.hub)
    }

    async fn on_draining(&self, _reason: RouteCloseReason, deadline: SystemTime) {
        let Some(engine) = self.engine.get() else {
            return;
        };
        engine
            .stop(
                deadline
                    .duration_since(SystemTime::now())
                    .unwrap_or_default(),
            )
            .await;
    }

    async fn on_connection_end(&self, _end: ConnectionEnd) {
        if let Some(engine) = self.engine.get() {
            engine.stop(std::time::Duration::from_secs(20)).await;
        }
    }

    fn config_declaration(&self) -> Option<ConfigDeclareRequest> {
        Some(settings_declaration(&self.module_id))
    }

    async fn config_apply(&self, _view: ConfigView) -> Result<(), Vec<String>> {
        Ok(())
    }
}

/// The plain name the apps show for this instance. One program runs both the
/// local message-bus server and the hub, so the name follows the module id the
/// daemon started it under; the names match the ones `ck` and setup show.
fn display_name(module_id: &str) -> &'static str {
    if module_id == "nats-hub" {
        "Message Bus Hub"
    } else {
        "Message Bus Server"
    }
}

/// The empty settings declaration served for both instances. The NATS config is
/// generated by setup and ck-bus, so there is nothing for a person to set;
/// declaring an empty schema keeps the desktop Settings page on "No settings"
/// instead of "Not managed here yet". The daemon requires the canonical
/// config-home path even for an empty schema. This file is normally absent,
/// and ck-nats-server never opens it.
fn settings_declaration(module_id: &str) -> ConfigDeclareRequest {
    let user_file = PathBuf::from(cortexkit_store_types::resolve_config_home())
        .join("cortexkit")
        .join(format!("{module_id}.jsonc"));
    ConfigDeclareRequest::new(
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "title": display_name(module_id),
            "type": "object",
            "properties": {},
            "unevaluatedProperties": false,
        }),
        user_file.to_string_lossy(),
        vec![],
    )
}

fn manifest(module_id: &str) -> ModuleManifest {
    ModuleManifest::builder(module_id, env!("CARGO_PKG_VERSION"))
        .capabilities(Some(subc_protocol::manifest::CapabilityDeclarations {
            provides: vec!["doctor/v1".into()],
            requires: vec![],
            must_never_reach: vec![],
        }))
        .registration_channel(true)
        .display_name(Some(display_name(module_id).to_string()))
        .expect("message bus display names are valid")
        .module_name(Some("ck-nats-server".into()))
        .expect("message bus server module name is valid")
        .icon(if module_id == "nats-hub" {
            "share-2"
        } else {
            "server"
        })
        .expect("message bus icon names are valid")
        // The only program it starts is the engine of the same CortexKit release.
        .hosts_third_party_code(false)
        .build()
}

pub async fn run(config: PathBuf, executable: PathBuf, connection: PathBuf) -> Result<(), String> {
    let module_id = std::env::var("SUBC_MODULE_ID").map_err(|_| "SUBC_MODULE_ID is required")?;
    let hub = module_id == "nats-hub";
    let manifest = manifest(&module_id);
    let snapshot = Arc::new(RwLock::new(Snapshot::default()));
    let bus = Arc::new(RwLock::new(None));
    let engine_slot = Arc::new(OnceLock::new());
    let handler = Handler {
        engine: engine_slot.clone(),
        snapshot: snapshot.clone(),
        hub,
        module_id: module_id.clone(),
    };
    // Adoption marks the daemon's registration descriptor close-on-exec before
    // any engine process can inherit the module's serving channel.
    //
    // An announced in-place daemon upgrade keeps the engine and its connections: the SDK
    // reconnects this wrapper, and `bus::follow` redials ck-bus by itself. The serve
    // future ends, and stops the engine below, for every other end of the connection and
    // for a reconnect that misses its deadline.
    let (_handle, serving) = ServeOptions::default()
        .with_live_upgrade(true)
        .serve_with_handle(&connection, manifest, handler)
        .await
        .map_err(|error| error.to_string())?
        .ok_or("the daemon connection ended before registration")?;
    let (engine, mut running) =
        Engine::spawn(&executable, &config, snapshot, bus.clone(), hub).await?;
    engine_slot
        .set(engine.clone())
        .map_err(|_| "engine already started")?;
    let relay = tokio::spawn(bus::follow(connection, bus, engine.clone(), hub));
    tokio::pin!(serving);
    let result = tokio::select! {
        result = &mut serving => {
            engine.stop(std::time::Duration::from_secs(20)).await;
            let _ = (&mut running).await;
            result.map_err(|e| e.to_string())
        }
        result = &mut running => {
            if engine.stopping() { serving.await.map_err(|e| e.to_string()) }
            else { Err(format!("engine terminated unexpectedly: {result:?}")) }
        }
    };
    relay.abort();
    let _ = relay.await;
    result
}

fn state_frame(generation: u64, remotes: Vec<Value>) -> Value {
    json!({"type":"state","generation":generation,"remotes":remotes})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_name_is_shared_while_display_name_and_icon_follow_the_module_id() {
        let hub = manifest("nats-hub");
        assert_eq!(hub.display_name.as_deref(), Some("Message Bus Hub"));
        assert_eq!(hub.module_name.as_deref(), Some("ck-nats-server"));
        assert_eq!(hub.icon.as_deref(), Some("share-2"));
        let server = manifest("nats-server");
        assert_eq!(server.display_name.as_deref(), Some("Message Bus Server"));
        assert_eq!(server.module_name.as_deref(), Some("ck-nats-server"));
        assert_eq!(server.icon.as_deref(), Some("server"));
        assert_eq!(hub.hosts_third_party_code, Some(false));
        assert_eq!(server.hosts_third_party_code, Some(false));
    }

    fn status() -> Snapshot {
        Snapshot {
            ready: true,
            hub_listener_requested: true,
            taken_port: Default::default(),
            status: Some((
                JetStream {
                    enabled: true,
                    ok: true,
                    error: None,
                },
                vec![],
                None,
            )),
            apply_failure: None,
            checking: None,
        }
    }

    fn handler_for(module_id: &str, hub: bool) -> Handler {
        Handler {
            engine: Arc::new(OnceLock::new()),
            snapshot: Arc::new(RwLock::new(status())),
            hub,
            module_id: module_id.to_string(),
        }
    }

    #[test]
    fn settings_declaration_uses_the_canonical_path_and_an_empty_schema() {
        for (module_id, title) in [
            ("nats-server", "Message Bus Server"),
            ("nats-hub", "Message Bus Hub"),
        ] {
            let handler = handler_for(module_id, module_id == "nats-hub");
            let declaration = handler
                .config_declaration()
                .expect("ck-nats-server declares that it has no settings");
            let expected = PathBuf::from(cortexkit_store_types::resolve_config_home())
                .join("cortexkit")
                .join(format!("{module_id}.jsonc"));
            assert_eq!(
                PathBuf::from(&declaration.user_file),
                expected,
                "the declaration must use the daemon's canonical config-home path"
            );
            assert!(declaration.project_dirs.is_empty());
            assert_eq!(declaration.schema["title"], title);
            assert_eq!(declaration.schema["type"], "object");
            assert_eq!(declaration.schema["properties"], json!({}));
            assert_eq!(declaration.schema["unevaluatedProperties"], json!(false));
            subc_client_rs::config::Schema::new(declaration.schema)
                .expect("the settings schema must be valid");
        }
    }

    #[tokio::test]
    async fn settings_apply_accepts_the_empty_view() {
        use subc_protocol::config::{ConfigStatus, ConfigView};
        let handler = handler_for("nats-server", false);
        handler
            .config_apply(ConfigView::new(
                0,
                json!({}),
                Default::default(),
                vec![],
                ConfigStatus::Active,
            ))
            .await
            .expect("applying the empty settings view succeeds");
    }

    #[tokio::test]
    async fn wrapper_before_engine_health_fails_and_shutdown_hooks_return() {
        let handler = handler_for("nats-server", false);
        let health = handler.health().await;
        assert_eq!(health.status, HealthStatus::Failing);
        assert_eq!(health.detail.as_deref(), Some("Starting the engine."));
        handler
            .on_draining(RouteCloseReason::Restart, SystemTime::now())
            .await;
        handler.on_connection_end(ConnectionEnd::Goodbye).await;
    }

    #[test]
    fn wrapper_hub_idle_health_does_not_require_ready_or_status() {
        let mut snapshot = Snapshot::default();
        let report = snapshot.health(true);
        assert_eq!(report.status, HealthStatus::Ok);
        assert_eq!(
            report.detail.as_deref(),
            Some("Idle: this isn't the main computer.")
        );
        snapshot.hub_listener_requested = true;
        assert_eq!(snapshot.health(true).status, HealthStatus::Failing);
        snapshot.taken_port.set(Some(17852));
        let report = snapshot.health(true);
        assert_eq!(report.status, HealthStatus::Failing);
        assert_eq!(
            report.detail.as_deref(),
            Some(
                "Another program uses port 17852, which your other computers connect to. This \
                 computer moves to another port."
            )
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_engine_that_checks_its_messages_is_not_failing_while_it_says_so() {
        let checking = |hub| {
            let snapshot = Snapshot {
                hub_listener_requested: true,
                checking: Some(Instant::now()),
                ..Snapshot::default()
            };
            snapshot.health(hub)
        };
        let report = checking(false);
        assert_eq!(report.status, HealthStatus::Degraded);
        assert_eq!(
            report.detail.as_deref(),
            Some(
                "The message server checks its messages after an unexpected stop. This can \
                 take a few minutes."
            )
        );
        let hub = checking(true).detail.unwrap();
        assert!(
            hub.starts_with("The message server for your other computers checks"),
            "{hub}"
        );

        // An engine that has gone silent, and one that is ready, are judged as always.
        let mut snapshot = Snapshot {
            checking: Some(Instant::now()),
            ..Snapshot::default()
        };
        tokio::time::advance(CHECKING_FRESH).await;
        assert_eq!(snapshot.health(false).status, HealthStatus::Failing);
        snapshot = status();
        snapshot.checking = Some(Instant::now());
        assert_eq!(snapshot.health(false).status, HealthStatus::Ok);
    }

    #[test]
    fn wrapper_health_requires_ready_status_and_reports_engine_failures() {
        assert_eq!(
            Snapshot::default().health(false).status,
            HealthStatus::Failing
        );
        let mut snapshot = status();
        snapshot.ready = false;
        assert_eq!(snapshot.health(false).status, HealthStatus::Failing);
        snapshot.ready = true;
        assert_eq!(snapshot.health(false).status, HealthStatus::Ok);
        assert_eq!(snapshot.health(true).status, HealthStatus::Failing);
        let (jetstream, _, listener) = snapshot.status.as_mut().unwrap();
        *listener = Some(Listener {
            port: 7422,
            bound: true,
            error: None,
        });
        jetstream.ok = false;
        assert_eq!(snapshot.health(false).status, HealthStatus::Failing);
        snapshot.status.as_mut().unwrap().0.enabled = false;
        assert_eq!(snapshot.health(true).status, HealthStatus::Ok);
        snapshot.status.as_mut().unwrap().1.push(Leaf {
            remote: "r".into(),
            state: LeafState::Connecting,
            url: None,
            since_ms: 1,
            error: None,
        });
        // A missing link is told and counts as no fault of this server.
        for state in [LeafState::Connecting, LeafState::Failed] {
            snapshot.status.as_mut().unwrap().1[0].state = state;
            let report = snapshot.health(false);
            assert_eq!(report.status, HealthStatus::Ok);
            assert!(report
                .detail
                .unwrap()
                .contains("is not connected to your main computer"));
        }
        snapshot.status.as_mut().unwrap().1[0].state = LeafState::Connected;
        let report = snapshot.health(false);
        assert_eq!(report.status, HealthStatus::Ok);
        assert_eq!(report.detail.as_deref(), Some("Engine is ready."));
        snapshot.apply_failure = Some((9, "reload refused".into()));
        let report = snapshot.health(false);
        assert_eq!(report.status, HealthStatus::Degraded);
        assert_eq!(
            report.metrics.unwrap()["apply_failed"],
            json!({"generation":9,"error":"reload refused"})
        );
    }

    #[test]
    fn wrapper_health_metrics_are_bounded_and_omit_leaf_urls() {
        let mut snapshot = status();
        snapshot.status.as_mut().unwrap().1 = (0..1000)
            .map(|n| Leaf {
                remote: format!("remote-{n}"),
                state: LeafState::Failed,
                url: Some("tls://private.invalid:7422".into()),
                since_ms: 123,
                error: Some("bad".repeat(1000)),
            })
            .collect();
        let metrics = snapshot.health(false).metrics.unwrap();
        assert!(metrics.to_string().len() < 16_384);
        assert_eq!(metrics["leaf_count"], 1000);
        assert!(metrics["leafs"].as_array().unwrap().len() < 1000);
        assert_eq!(metrics["leafs"][0]["remote"], "remote-0");
        assert!(metrics["leafs"][0].get("url").is_none());
        assert_eq!(metrics["leafs"][0]["error"].as_str().unwrap().len(), 256);
    }
}
