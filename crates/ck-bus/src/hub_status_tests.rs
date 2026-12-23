use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use subc_client_rs::{HandlerOutcome, ModuleHandler, RequestCtx};
use subc_protocol::{session::HealthStatus, Principal};

use crate::{
    activity_mirror::tests::ready_without_fedout,
    bootstrap::{federation_account::SHARING_NOT_SET_UP, store::Store},
    credentials::Credentials,
    federation::{
        leaf::{
            handler::LeafHandler,
            hub::parse_hub_body,
            tests::{test_area, test_area_linked_before},
        },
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

async fn assert_hub_unavailable(rows: &[&[u8]], reason: &str) {
    assert_hub_unavailable_after(None, rows, reason).await;
}

/// `linked_before` names a hub this computer's store records as linked earlier.
async fn assert_hub_unavailable_after(linked_before: Option<&str>, rows: &[&[u8]], reason: &str) {
    let (leaf, _store_dir) = match linked_before {
        Some(fingerprint) => test_area_linked_before(fingerprint),
        None => test_area(),
    };
    for row in rows {
        leaf.apply_hub(parse_hub_body(row));
    }
    let dir = tempfile::tempdir().unwrap();
    let credentials = Arc::new(Credentials::new(Arc::new(KeyVault::default())));
    let (_ready, ready) = tokio::sync::watch::channel(Some(ready_without_fedout()));
    let issuance = Arc::new(Issuance::new(
        credentials.clone(),
        dir.path(),
        Arc::new(SpawnSnapshotGenerations::new(
            dir.path().join("unused.json"),
            Default::default(),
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
    for request in [
        br#"{"method":"ckbus.hub_credential","params":{}}"#.as_slice(),
        br#"{"method":"ckbus.hub_credential_renew","params":{"credential_public":"current"}}"#,
    ] {
        let outcome = handler.answer(Some(&principal), request).await;
        let Some(HandlerOutcome::ErrorWithDetail {
            code,
            detail,
            message,
        }) = outcome
        else {
            panic!("expected a detailed refusal, got {outcome:?}");
        };
        assert_eq!(code, "hub_unavailable");
        assert_eq!(detail, json!({ "reason": reason }));
        if reason == "not_set_up" {
            assert_eq!(message, "this computer's hub is not set up yet");
        }
    }

    let health = LeafHandler::new(handler, leaf, "ckbus".into())
        .health()
        .await;
    assert_eq!(health.status, HealthStatus::Ok);
    let metrics = health.metrics.unwrap();
    assert_eq!(metrics["fed.hub_state"], reason);
    // A computer without a hub is an ordinary one, so its health names no waiting key.
    if reason == "not_set_up" {
        assert_eq!(metrics["fed.fedout"], SHARING_NOT_SET_UP);
    } else {
        assert_ne!(metrics["fed.fedout"], SHARING_NOT_SET_UP);
    }
}

#[tokio::test]
async fn no_hub_row_reports_not_set_up() {
    assert_hub_unavailable(&[br#"{"hub":null}"#], "not_set_up").await;
    assert_hub_unavailable(&[br#"{"hub":{"kind":"none"}}"#], "not_set_up").await;
}

#[tokio::test]
async fn chosen_hub_with_no_previous_link_reports_not_set_up() {
    assert_hub_unavailable(
        &[br#"{"hub":{"source":"self","fingerprint":"11111111111111111111111111111111"}}"#],
        "not_set_up",
    )
    .await;
}

/// During a first install Callosum may not answer yet; a computer that never linked
/// to a hub is still being set up, which keeps its modules' health quiet.
#[tokio::test]
async fn unknown_hub_on_a_computer_that_never_linked_reports_not_set_up() {
    assert_hub_unavailable(&[], "not_set_up").await;
}

#[tokio::test]
async fn unknown_hub_after_an_earlier_link_reports_unreachable() {
    assert_hub_unavailable_after(Some("11111111111111111111111111111111"), &[], "unreachable")
        .await;
}

#[tokio::test(start_paused = true)]
async fn changed_hub_with_no_link_reports_moving() {
    assert_hub_unavailable(
        &[
            br#"{"hub":{"source":"self","fingerprint":"11111111111111111111111111111111"}}"#,
            br#"{"hub":{"source":"peer","fingerprint":"22222222222222222222222222222222","spki_sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#,
        ],
        "moving",
    )
    .await;
}
