//! The leaf area's production seams: callosum and the hub's ck-bus over ck-bus's own subc
//! client connection, and the local server through bootstrap's system-account plane.

use std::{path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;
use serde_json::{json, Value};
use subc_client_rs::consumer::{
    CallError, CallOptions, ConsumerOptions, SubcConsumer, SubscribeOptions,
};
use subc_control::HubUnreachableReason;
use subc_protocol::{BindIdentity, RouteTarget};
use tokio::sync::{mpsc, watch, OnceCell};

use super::seams::{BridgeRefusal, Callosum, FederationAccounts, LeafLinks, LocalHub, PeerIssuer};
use crate::{
    bootstrap::federation_account::ensure_federation_account,
    bootstrap::{plane::LeafLink, store::Store, Ready},
    credentials::{refusal::KeyFailure, Credentials},
    issuance::HubCredentials,
};

pub const CALLOSUM_MODULE_ID: &str = "callosum";

/// A callosum that provides this takes `resume_hub` in `callosum.hub_read` and
/// `callosum.hub_watch`. An older one refuses every parameter there.
const HUB_LEAVE_CAPABILITY: &str = "hub-leave/v1";

/// The module id callosum gives a paired computer's re-exported ck-bus ops.
pub fn peer_ckbus_module(hub_fingerprint: &str) -> String {
    format!("fed:{hub_fingerprint}:ckbus")
}

/// How long a call to callosum or through it may take. A bridge open can take about
/// 40 s on the bridging computer (a 30 s request lifetime, then up to 10 s for the hub
/// computer to answer `bridge_ready`), and an issue crosses to the hub and its vault.
const CALL_TIMEOUT: Duration = Duration::from_secs(45);

/// Callosum's ops and the hub's re-exported ck-bus ops, over one client connection
/// to the daemon that connects on first use.
pub struct SubcFederation {
    connection_file: PathBuf,
    pub(crate) bind: BindIdentity,
    consumer: OnceCell<SubcConsumer>,
}

impl SubcFederation {
    pub fn new(connection_file: PathBuf) -> Self {
        Self {
            connection_file,
            bind: BindIdentity::new("ck-bus", "federation"),
            consumer: OnceCell::new(),
        }
    }

    pub(crate) async fn consumer(&self) -> Result<&SubcConsumer, String> {
        self.consumer
            .get_or_try_init(|| async {
                SubcConsumer::connect(&self.connection_file, ConsumerOptions::default()).await
            })
            .await
            .map_err(|error| format!("cannot reach the daemon: {error}"))
    }

    pub(crate) async fn call(
        &self,
        module_id: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        self.request(module_id, method, params)
            .await
            .map_err(|failure| failure.message)
    }

    async fn request(
        &self,
        module_id: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, CallFailure> {
        let consumer = self.consumer().await?;
        let reply = consumer
            .call(
                RouteTarget::ManagementSurface {
                    module_id: module_id.to_string(),
                },
                self.bind.clone(),
                body(method, params),
                CallOptions {
                    timeout: CALL_TIMEOUT,
                    ..CallOptions::default()
                },
            )
            .await
            .map_err(|error| CallFailure::new(module_id, method, &error))?;
        let value: Value = serde_json::from_slice(&reply)
            .map_err(|error| format!("{method} reply is not JSON: {error}"))?;
        Ok(unwrap_result(value))
    }
}

/// A call that gave no reply.
struct CallFailure {
    message: String,
    /// What the module's refusal says beside its code and message.
    detail: Option<Value>,
}

impl CallFailure {
    fn new(module_id: &str, method: &str, error: &CallError) -> Self {
        Self {
            message: describe(module_id, method, error),
            detail: match error {
                CallError::Module(refusal) => refusal.detail.clone(),
                _ => None,
            },
        }
    }
}

impl From<String> for CallFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            detail: None,
        }
    }
}

impl From<CallFailure> for BridgeRefusal {
    fn from(failure: CallFailure) -> Self {
        Self {
            reason: HubUnreachableReason::read(failure.detail.as_ref()),
            message: failure.message,
        }
    }
}

pub(crate) fn body(method: &str, params: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({ "method": method, "params": params })).expect("a request encodes")
}

pub(crate) fn describe(module_id: &str, method: &str, error: &CallError) -> String {
    let code = error
        .route_open_refusal()
        .map(|refusal| refusal.code.clone())
        .or_else(|| error.code().map(str::to_string));
    match code {
        Some(code) => format!("{method} on {module_id}: {code}: {error}"),
        None => format!("{method} on {module_id}: {error}"),
    }
}

/// ck-bus answers inside `{"result": ...}`; callosum's local ops answer the body itself.
/// Either reads the same.
fn unwrap_result(value: Value) -> Value {
    match value {
        Value::Object(mut object) if object.len() == 1 && object.contains_key("result") => {
            object.remove("result").unwrap_or(Value::Null)
        }
        other => other,
    }
}

/// Says that this ck-bus understands `resume_hub_id`. Callosum leaves a row that waits for
/// this computer's own hub out for a reader that doesn't say so, because an older ck-bus
/// would take such a row for a finished choice.
fn hub_params(catalog: &[subc_control::CatalogEntry]) -> Value {
    let understood = catalog.iter().any(|module| {
        module.module_id == CALLOSUM_MODULE_ID
            && module.capabilities.as_ref().is_some_and(|declared| {
                declared
                    .provides
                    .iter()
                    .any(|name| name == HUB_LEAVE_CAPABILITY)
            })
    });
    if understood {
        json!({ "resume_hub": true })
    } else {
        json!({})
    }
}

impl SubcFederation {
    async fn hub_params(&self) -> Result<Value, String> {
        let catalog = self
            .consumer()
            .await?
            .catalog_list()
            .await
            .map_err(|error| format!("cannot read the daemon's catalog: {error}"))?;
        Ok(hub_params(&catalog.modules))
    }
}

#[async_trait]
impl Callosum for SubcFederation {
    async fn hub_watch(&self) -> Result<mpsc::Receiver<Vec<u8>>, String> {
        let params = self.hub_params().await?;
        let consumer = self.consumer().await?;
        let method = "callosum.hub_watch";
        let mut subscription = consumer
            .subscribe(
                RouteTarget::ManagementSurface {
                    module_id: CALLOSUM_MODULE_ID.to_string(),
                },
                self.bind.clone(),
                body(method, params),
                SubscribeOptions::default(),
            )
            .await
            .map_err(|error| describe(CALLOSUM_MODULE_ID, method, &error))?;
        let (notices, receiver) = mpsc::channel(16);
        tokio::spawn(async move {
            while let Some(notice) = subscription.events().recv().await {
                if notices.send(notice).await.is_err() {
                    return;
                }
            }
        });
        Ok(receiver)
    }

    async fn hub_read(&self) -> Result<Vec<u8>, String> {
        let params = self.hub_params().await?;
        let value = self
            .call(CALLOSUM_MODULE_ID, "callosum.hub_read", params)
            .await?;
        Ok(serde_json::to_vec(&value).expect("a JSON value encodes"))
    }

    async fn leaf_bridge_open(&self, fingerprint: &str) -> Result<u16, BridgeRefusal> {
        let value = self
            .request(
                CALLOSUM_MODULE_ID,
                "callosum.leaf_bridge_open",
                json!({ "fingerprint": fingerprint }),
            )
            .await?;
        value["port"]
            .as_u64()
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port != 0)
            .ok_or_else(|| format!("callosum.leaf_bridge_open answered no port: {value}").into())
    }
}

#[async_trait]
impl PeerIssuer for SubcFederation {
    async fn hub_leaf_issue(
        &self,
        hub_fingerprint: &str,
        leaf_nkey: &str,
    ) -> Result<String, String> {
        let value = self
            .call(
                &peer_ckbus_module(hub_fingerprint),
                "ckbus.hub_leaf_issue",
                json!({ "leaf_nkey": leaf_nkey }),
            )
            .await?;
        value["jwt"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| "ckbus.hub_leaf_issue answered no jwt".to_string())
    }

    async fn hub_leaf_grant_digest(&self, hub_fingerprint: &str) -> Result<Option<String>, String> {
        let value = self
            .call(
                &peer_ckbus_module(hub_fingerprint),
                "ckbus.hub_status",
                json!({}),
            )
            .await?;
        Ok(value["leaf_grant_digest"].as_str().map(str::to_string))
    }
}

fn ready(ready: &watch::Receiver<Option<Arc<Ready>>>) -> Result<Arc<Ready>, String> {
    ready
        .borrow()
        .clone()
        .ok_or_else(|| "bootstrap has not finished".to_string())
}

/// The leaf report and the kick through bootstrap's system-account connection.
pub struct SystemLeafLinks {
    pub ready: watch::Receiver<Option<Arc<Ready>>>,
}

#[async_trait]
impl LeafLinks for SystemLeafLinks {
    async fn leafs(&self, account: &str) -> Result<Vec<LeafLink>, String> {
        ready(&self.ready)?
            .system
            .leafz(account)
            .await
            .map_err(|error| error.message)
    }

    async fn kick(&self, link: &LeafLink) -> Result<(), String> {
        ready(&self.ready)?
            .system
            .kick(&link.server_id, link.id)
            .await
            .map_err(|error| error.message)
    }
}

/// The federation account, created through bootstrap's system-account connection once
/// bootstrap is ready.
pub struct ReadyFederationAccounts {
    pub ready: watch::Receiver<Option<Arc<Ready>>>,
    pub credentials: Arc<Credentials>,
    pub store: Store,
}

#[async_trait]
impl FederationAccounts for ReadyFederationAccounts {
    async fn ensure(&self) -> Result<String, KeyFailure> {
        let ready = ready(&self.ready)?;
        if let Some(account) = ready.fedout_account.get() {
            return Ok(account.clone());
        }
        ensure_federation_account(
            ready.system.as_ref(),
            &self.credentials,
            &self.store,
            &ready.account.machine_id,
        )
        .await
    }
}

/// Starts the leaf area with its production seams. Nothing is dialled until callosum
/// names a hub; bootstrap must be ready before the federation account or the leaf report
/// is touched. `local_hub` is this computer's own hub, for when it is the hub;
/// `hub_credentials` ends the modules' hub credentials when the hub changes.
pub fn start(
    federation: Arc<SubcFederation>,
    local_hub: Arc<dyn LocalHub>,
    hub_credentials: Arc<dyn HubCredentials>,
    credentials: Arc<Credentials>,
    store_root: &std::path::Path,
    ready: watch::Receiver<Option<Arc<Ready>>>,
) -> Arc<super::area::LeafArea> {
    let store = Store::new(store_root.to_path_buf());
    let area = super::area::LeafArea::new(
        super::area::LeafDeps {
            callosum: federation.clone(),
            issuer: federation,
            local_hub,
            hub_credentials,
            vault: credentials.vault.clone(),
            links: Arc::new(SystemLeafLinks {
                ready: ready.clone(),
            }),
            quiet: Arc::new(super::seams::AlwaysQuiet),
            accounts: Arc::new(ReadyFederationAccounts {
                ready,
                credentials,
                store: store.clone(),
            }),
            store,
        },
        super::area::Timing::default(),
    );
    area.spawn();
    area
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn either_reply_framing_reads_the_same() {
        assert_eq!(
            unwrap_result(json!({"result": {"port": 49152}})),
            json!({"port": 49152})
        );
        // `callosum/test-vectors/leaf-bridge-v1/ops.json`, the reply.
        assert_eq!(
            unwrap_result(json!({"port": 49152})),
            json!({"port": 49152})
        );
        assert_eq!(
            peer_ckbus_module("0123456789abcdef0123456789abcdef"),
            "fed:0123456789abcdef0123456789abcdef:ckbus"
        );
    }

    /// Only this capability of callosum itself counts: a callosum without it refuses the call
    /// when it has a parameter.
    #[test]
    fn asks_for_a_row_that_waits_only_where_callosum_knows_the_parameter() {
        let module = |id: &str, provides: &[&str]| -> subc_control::CatalogEntry {
            serde_json::from_value(json!({
                "module_id": id, "ready": true, "roles": [], "control_ops": [],
                "capabilities": { "provides": provides },
            }))
            .expect("a catalog entry")
        };
        let with = [
            module("entorhinal", &[]),
            module(CALLOSUM_MODULE_ID, &["fed/v1", "hub-leave/v1"]),
        ];
        assert_eq!(hub_params(&with), json!({"resume_hub": true}));
        for without in [
            vec![],
            vec![module(CALLOSUM_MODULE_ID, &["fed/v1"])],
            vec![module("entorhinal", &["hub-leave/v1"])],
        ] {
            assert_eq!(hub_params(&without), json!({}));
        }
    }

    /// The first two bodies are the ones callosum publishes for a computer that has no
    /// session with its hub computer. An older callosum sends the same code without a
    /// detail.
    #[test]
    fn a_refused_bridge_keeps_callosums_reason() {
        use HubUnreachableReason::{PeerAway, SignedOut};
        for (body, reason) in [
            (
                r#"{"code":"fed_bridge_unsupported","detail":{"reason":"signed_out"},"message":"this computer is not connected to the hub computer"}"#,
                SignedOut,
            ),
            (
                r#"{"code":"fed_bridge_unsupported","detail":{"reason":"peer_away"},"message":"this computer is not connected to the hub computer"}"#,
                PeerAway,
            ),
            (
                r#"{"code":"fed_bridge_unsupported","detail":{"reason":"a_later_word"},"message":"no"}"#,
                PeerAway,
            ),
            (
                r#"{"code":"fed_bridge_unsupported","message":"this computer is not connected to the hub computer"}"#,
                PeerAway,
            ),
        ] {
            let error = CallError::Module(serde_json::from_str(body).unwrap());
            let failure = CallFailure::new("callosum", "callosum.leaf_bridge_open", &error);
            let refusal = BridgeRefusal::from(failure);
            assert_eq!(refusal.reason, reason, "{body}");
            assert!(
                refusal.message.contains("fed_bridge_unsupported"),
                "{refusal:?}"
            );
        }
    }
}
