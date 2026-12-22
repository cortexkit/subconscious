use super::super::{control_flags, ControlHandler, ErrorBody, Frame, FrameType};
use super::MODULE_TO_SUBC_CONTROL_OPS;
use crate::{read_frame, server::config_test_connection_loop, write_frame, Router};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use subc_control::{
    ops,
    upgrade_in_place::{UPGRADE_IN_PLACE_UNSUPPORTED, UPGRADE_NOT_PREPARED},
};
use tokio::{io::DuplexStream, time::timeout};

const PAIR: [&str; 2] = [ops::DAEMON_PREPARE_UPGRADE, ops::DAEMON_COMMIT_UPGRADE];
const SUPPORTED: bool = cfg!(any(target_os = "linux", target_os = "macos"));
const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ATTEMPT: &str = "11111111111111111111111111111111";

async fn request(client: &mut DuplexStream, corr: u64, body: Value, ty: FrameType) -> Frame {
    let frame = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    timeout(Duration::from_secs(10), async {
        write_frame(client, &frame).await.unwrap();
        let reply = read_frame(client).await.unwrap().unwrap();
        assert_eq!(
            (reply.header.channel, reply.header.corr, reply.header.ty),
            (0, corr, ty)
        );
        reply
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn staged_upgrade_capabilities_follow_the_platform_not_the_runtime() {
    let handler = Arc::new(ControlHandler::default());
    let router = Arc::new(Router::with_control_handler(handler));
    let (_, mut client, reader) = config_test_connection_loop(router);
    let reply = request(
        &mut client,
        1,
        json!({"op": "server.describe"}),
        FrameType::Response,
    )
    .await;
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    let staged_ops: Vec<_> = body["subc_ops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|op| op.as_str().unwrap())
        .filter(|op| PAIR.contains(op))
        .collect();
    let expected = if SUPPORTED { PAIR.as_slice() } else { &[] };
    assert_eq!(staged_ops, expected);
    assert!(PAIR
        .iter()
        .all(|op| !MODULE_TO_SUBC_CONTROL_OPS.contains(op)));

    for corr in [2, 3] {
        let reply = request(
            &mut client,
            corr,
            json!({"op": PAIR[0], "executable_sha256": DIGEST}),
            FrameType::Error,
        )
        .await;
        let error: ErrorBody = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(error.code, UPGRADE_IN_PLACE_UNSUPPORTED);
    }
    let reply = request(
        &mut client,
        4,
        json!({"op": PAIR[1], "attempt_id": ATTEMPT, "executable_sha256": DIGEST}),
        FrameType::Error,
    )
    .await;
    let error: ErrorBody = serde_json::from_slice(&reply.body).unwrap();
    let expected_code = if SUPPORTED {
        UPGRADE_NOT_PREPARED
    } else {
        UPGRADE_IN_PLACE_UNSUPPORTED
    };
    assert_eq!(error.code, expected_code);
    assert_eq!(error.detail, Some(json!({"attempt_id": ATTEMPT})));

    drop(client);
    timeout(Duration::from_secs(10), reader)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
