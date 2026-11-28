use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use subc_client_rs::{HandlerOutcome, ModuleHandler, RequestCtx};
use subc_protocol::{session::HealthStatus, Principal};

use crate::{
    bootstrap::store::Store,
    credentials::Credentials,
    federation::{
        leaf::{handler::LeafHandler, hub::parse_hub_body, tests::test_area},
        test_support::KeyVault,
    },
    issuance::{
        handler::{IssuanceHandler, ReadyPlane, SpawnSnapshotGenerations},
        Issuance,
    },
    leaf_hub_source,
};

struct Healthy;

#[async_trait]
impl ModuleHandler for Healthy {
    async fn handle(&self, _ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
        unreachable!("the issuance handler should serve the request")
    }
}

async fn assert_hub_unavailable(row: &[u8], reason: &str) {
    let leaf = test_area();
    leaf.apply_hub(parse_hub_body(row));
    let dir = tempfile::tempdir().unwrap();
    let credentials = Arc::new(Credentials::new(Arc::new(KeyVault::default())));
    let (_ready, ready) = tokio::sync::watch::channel(None);
    let issuance = Arc::new(Issuance::new(
        credentials.clone(),
        dir.path(),
        Arc::new(SpawnSnapshotGenerations::new(
            dir.path().join("unused.json"),
        )),
        Arc::new(ReadyPlane::new(ready.clone())),
    ));
    issuance.set_hub_source(leaf_hub_source(
        &leaf,
        ready,
        String::new(),
        credentials,
        Store::new(dir.path().to_owned()),
    ));
    let handler = IssuanceHandler::new(Healthy, issuance);
    let principal = Principal::Reserved {
        module_id: "magic-context".into(),
    };
    let outcome = handler
        .answer(
            Some(&principal),
            br#"{"method":"ckbus.hub_credential","params":{}}"#,
        )
        .await;
    let Some(HandlerOutcome::ErrorWithDetail { code, detail, .. }) = outcome else {
        panic!("expected a detailed refusal, got {outcome:?}");
    };
    assert_eq!(code, "hub_unavailable");
    assert_eq!(detail, json!({ "reason": reason }));

    let health = LeafHandler::new(handler, leaf, "ckbus".into())
        .health()
        .await;
    assert_eq!(health.status, HealthStatus::Ok);
    assert_eq!(health.metrics.unwrap()["fed.hub_state"], reason);
}

#[tokio::test]
async fn no_hub_row_reports_not_set_up() {
    assert_hub_unavailable(br#"{"hub":null}"#, "not_set_up").await;
    assert_hub_unavailable(br#"{"hub":{"kind":"none"}}"#, "not_set_up").await;
}

#[tokio::test]
async fn chosen_hub_with_no_link_reports_unreachable() {
    assert_hub_unavailable(
        br#"{"hub":{"source":"self","fingerprint":"11111111111111111111111111111111"}}"#,
        "unreachable",
    )
    .await;
}
