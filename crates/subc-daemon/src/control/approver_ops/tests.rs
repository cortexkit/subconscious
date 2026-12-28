use super::*;
use serde_json::{json, Value};

fn register(handler: &ControlHandler, module: &str, connection: ConnectionId) {
    handler
        .registry
        .register_with_control_ops(
            ModuleManifest::builder(module, "1.0.0").build(),
            subc_protocol::PROTOCOL_VERSION,
            connection,
            vec![],
        )
        .unwrap();
}

async fn call(
    handler: &ControlHandler,
    connection: ConnectionId,
    body: Value,
) -> Result<Value, String> {
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    let ctx = RouteCtx {
        connection_id: connection,
        egress: crate::FrameSink::new(tx),
    };
    let request = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        7,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    let frames = handler
        .handle_control_frame_ingress(&ctx, request, None, false)
        .await
        .unwrap();
    assert_eq!(frames.len(), 1);
    let body: Value = serde_json::from_slice(&frames[0].body).unwrap();
    if frames[0].header.ty == FrameType::Error {
        Err(body["code"].as_str().unwrap().to_owned())
    } else {
        assert_eq!(frames[0].header.ty, FrameType::Response);
        Ok(body)
    }
}

#[tokio::test]
async fn approver_ops_refuse_clients_other_modules_and_unlaunched_bridge() {
    let handler = ControlHandler::default();
    register(&handler, "another-module", ConnectionId::new(2));
    register(&handler, ACCOUNT_BRIDGE, ConnectionId::new(3));
    for connection in 1..=3 {
        for &op in advertised_ops::APPROVER_MODULE_OPS {
            assert_eq!(
                call(&handler, ConnectionId::new(connection), json!({"op":op})).await,
                Err(SENDER_NOT_ALLOWED.into())
            );
        }
    }
    for connection in 2..=3 {
        for (field, value) in [
            ("approver_key", json!("05".repeat(32))),
            ("approver_pairing", json!({"device_key": "05".repeat(32)})),
        ] {
            let mut request = json!({"op":"operator.confirm", "summary":"pair this device", "route_channel":7, "route_epoch":1});
            request[field] = value;
            assert_eq!(
                call(&handler, ConnectionId::new(connection), request).await,
                Err("invalid_control_body".into())
            );
        }
    }
}

#[test]
fn approver_own_key_confirmation_matches_only_that_key_until_expiry() {
    let keys = OwnKeys::default();
    let wanted = "01".repeat(32);
    let unrelated = "02".repeat(32);
    assert!(!keys.confirmed(&wanted));
    keys.remember(wanted.clone());
    assert!(keys.confirmed(&wanted));
    assert!(!keys.confirmed(&unrelated));
    keys.0
        .lock()
        .unwrap()
        .insert(wanted.clone(), StdInstant::now());
    assert!(!keys.confirmed(&wanted));
    keys.remember(unrelated.clone());
    assert!(!keys.0.lock().unwrap().contains_key(&wanted));
    assert!(keys.confirmed(&unrelated));
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn approver_take_over_reply_waits_for_the_disk_cut() {
    use crate::{
        config_gate::{
            capture::{ConfigCapturer, OfflineProjectRegistry},
            runtime::RuntimeOwner,
        },
        config_store::{testing::PausePoint, ConfigStore, StoreRoot, STORE_FILE},
    };
    use std::fs;
    let root = cortexkit_test_support::ScratchDir::new("approver-publication");
    let store_file = root.join(STORE_FILE);
    let cut = root.join("publication");
    let mut store = ConfigStore::open_digest_only_for_tests(
        StoreRoot::from_service_definition(root.to_path_buf()).unwrap(),
    );
    store.set_test_publication_pause(PausePoint::BeforeRename, cut.clone());
    let owner = Arc::new(RuntimeOwner::new(
        "approver-publication".into(),
        store,
        ConfigCapturer {
            fleet: Default::default(),
            daemon_path: root.join("subc.jsonc"),
            config_home: root.to_path_buf(),
            projects: Arc::new(OfflineProjectRegistry),
        },
    ));
    let handler = ControlHandler::default().with_explicit_config_store(owner);
    let connection = ConnectionId::new(1);
    let nonce = "approver-launch-nonce";
    register(&handler, ACCOUNT_BRIDGE, connection);
    handler
        .supervisor
        .set_spawn_nonce(ACCOUNT_BRIDGE, nonce.into());
    handler
        .supervisor
        .set_reserved_nonce(ACCOUNT_BRIDGE, nonce.into());
    handler
        .hello_launch_nonces
        .lock()
        .unwrap()
        .record(connection, Some(nonce));
    assert_eq!(
        call(
            &handler,
            connection,
            json!({"op":END_OP, "what":{"device_key":"02".repeat(32)}})
        )
        .await,
        Err(TAKE_OVER_FIRST.into())
    );
    let take_over = tokio::spawn({
        let handler = handler.clone();
        async move {
            call(
                &handler,
                connection,
                json!({"op": TAKE_OVER_OP, "computer": "01".repeat(32), "devices": []}),
            )
            .await
        }
    });
    let reached = tokio::time::timeout(Duration::from_secs(5), async {
        while !cut.with_extension("reached").exists() && !take_over.is_finished() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        cut.with_extension("reached").exists()
    })
    .await;
    let existed_before_rename = store_file.exists();
    let answered_before_rename = take_over.is_finished();
    fs::write(cut.with_extension("release"), b"release").unwrap();
    let reply = take_over.await.unwrap().unwrap();
    assert!(reached.unwrap(), "request did not reach publication");
    assert!(!existed_before_rename);
    assert!(!answered_before_rename);
    assert_eq!(reply["result"], "taken");
    let envelope: Value = serde_json::from_slice(&fs::read(store_file).unwrap()).unwrap();
    assert_eq!(envelope["body"]["approvers"]["computer"], "01".repeat(32));
}
