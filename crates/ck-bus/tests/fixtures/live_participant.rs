//! A module that relays one call at a time to ck-bus as itself, and that an in-place
//! daemon upgrade carries. The daemon recognises a carried process by its executable, so
//! this is a program of its own rather than a test started through a shell.

use std::{path::PathBuf, time::Duration};

use async_trait::async_trait;
use serde_json::{json, Value};
use subc_client_rs::{
    consumer::{CallError, CallOptions, ConsumerOptions, SubcConsumer},
    HandlerOutcome, ModuleHandler, RequestCtx, ServeOptions,
};
use subc_protocol::{
    manifest::{
        Concurrency, ManagementOperation, ManagementOperationKind, ModuleManifest, ProviderRole,
    },
    BindIdentity, RouteTarget, SUBC_MODULE_ID_ENV,
};
use tokio::sync::OnceCell;

struct Relay {
    connection_file: PathBuf,
    consumer: OnceCell<SubcConsumer>,
}

impl Relay {
    async fn call(&self, body: &Value) -> Result<Value, String> {
        let consumer = self
            .consumer
            .get_or_try_init(|| {
                SubcConsumer::connect(&self.connection_file, ConsumerOptions::default())
            })
            .await
            .map_err(|error| error.to_string())?;
        let reply = consumer
            .call(
                RouteTarget::ManagementSurface {
                    module_id: "ckbus".into(),
                },
                BindIdentity::new("live-participant", "relay"),
                serde_json::to_vec(body).unwrap(),
                CallOptions {
                    timeout: Duration::from_secs(15),
                    ..CallOptions::default()
                },
            )
            .await
            .map_err(|error| match error {
                CallError::Module(body) => body.code,
                error => error.to_string(),
            })?;
        serde_json::from_slice(&reply).map_err(|error| error.to_string())
    }
}

#[async_trait]
impl ModuleHandler for Relay {
    async fn handle(&self, _ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        let request: Value = serde_json::from_slice(&body).unwrap();
        let answer = match self.call(&request["params"]).await {
            Ok(answer) => json!({ "ok": answer["result"] }),
            Err(error) => json!({ "error": error }),
        };
        HandlerOutcome::Response(serde_json::to_vec(&answer).unwrap())
    }
}

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip_while(|arg| arg != "--subc");
    let connection_file = PathBuf::from(args.nth(1).expect("the daemon passes --subc"));
    let module_id = std::env::var(SUBC_MODULE_ID_ENV).unwrap();
    let manifest = ModuleManifest::builder(&module_id, "0.0.0-live-upgrade")
        .provides(vec![ProviderRole::ManagementSurface {
            operations: vec![ManagementOperation {
                name: "participant.relay".into(),
                kind: ManagementOperationKind::Mutate,
                description: None,
            }],
            config_schema: json!({}),
            observability: vec![],
            identity_scope: vec![],
            concurrency: Concurrency::ModuleManaged,
        }])
        .build();
    let relay = Relay {
        connection_file: connection_file.clone(),
        consumer: OnceCell::new(),
    };
    ServeOptions::default()
        .with_live_upgrade(true)
        .serve_with(&connection_file, manifest, relay)
        .await
        .unwrap();
}
