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

#[cfg(not(feature = "key-list"))]
#[tokio::test]
async fn a_default_build_neither_advertises_nor_answers_the_key_list_operation() {
    use super::super::tests::{hello_frame, hello_via_sink, route_ctx};
    use subc_protocol::{ModuleHelloAckBody, PROTOCOL_VERSION};

    const OP: &str = "trust.keys_get";
    let handler = ControlHandler::default();
    let (module, mut rx) = route_ctx(crate::ConnectionId::new(1));
    let ack = hello_via_sink(
        &handler,
        &module,
        &mut rx,
        hello_frame("fixture", PROTOCOL_VERSION, 1),
    )
    .await;
    let ack: ModuleHelloAckBody = serde_json::from_slice(&ack.body).unwrap();
    assert!(!ack.subc_ops.is_empty());
    assert!(!ack.subc_ops.iter().any(|op| op == OP));
    let body = serde_json::to_vec(&json!({ "op": OP })).unwrap();
    let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, 2, body).unwrap();
    let replies = handler.handle_control_frame(&module, frame).await.unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].header.ty, FrameType::Error);
    let error: ErrorBody = serde_json::from_slice(&replies[0].body).unwrap();
    assert_eq!(error.code, "unsupported_control_frame");

    let (client, _rx) = route_ctx(crate::ConnectionId::new(2));
    let ask = |op: &str| {
        let body = serde_json::to_vec(&json!({ "op": op })).unwrap();
        let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, 3, body).unwrap();
        let replies = handler.handle_control_frame(&client, frame);
        async move { serde_json::from_slice::<Value>(&replies.await.unwrap()[0].body).unwrap() }
    };
    let described = ask(ops::SERVER_DESCRIBE).await;
    let listed = described["subc_ops"].as_array().unwrap();
    assert!(!listed.is_empty() && !listed.contains(&json!(OP)));
    assert_eq!(ask(OP).await["code"], "unknown_control_op");
}

#[tokio::test]
async fn retired_policy_root_operations_are_not_advertised_or_served() {
    use super::super::tests::{hello_frame, hello_via_sink, route_ctx};
    use subc_protocol::{ModuleHelloAckBody, PROTOCOL_VERSION};

    const OPS: [&str; 4] = [
        "policy_root.get",
        "policy_root.set",
        "policy_root.rotate",
        "policy_root.recover",
    ];
    let handler = ControlHandler::default();
    let (module, mut module_rx) = route_ctx(crate::ConnectionId::new(1));
    let ack = hello_via_sink(
        &handler,
        &module,
        &mut module_rx,
        hello_frame("fixture", PROTOCOL_VERSION, 1),
    )
    .await;
    let ack: ModuleHelloAckBody = serde_json::from_slice(&ack.body).unwrap();
    assert!(!ack.subc_ops.is_empty());
    for op in OPS {
        assert!(!ack.subc_ops.iter().any(|listed| listed == op), "{op}");
    }

    let (client, _client_rx) = route_ctx(crate::ConnectionId::new(2));
    async fn call(
        ctx: &super::super::RouteCtx,
        op: &str,
        extra: Value,
        handler: &ControlHandler,
    ) -> (FrameType, Value) {
        let mut body = json!({ "op": op });
        if let (Some(map), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
            for (key, value) in extra {
                map.insert(key.clone(), value.clone());
            }
        }
        let body = serde_json::to_vec(&body).unwrap();
        let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, 3, body).unwrap();
        let replies = handler.handle_control_frame(ctx, frame).await.unwrap();
        assert_eq!(replies.len(), 1);
        (
            replies[0].header.ty,
            serde_json::from_slice::<Value>(&replies[0].body).unwrap(),
        )
    }

    let (ty, described) = call(&client, ops::SERVER_DESCRIBE, json!({}), &handler).await;
    assert_eq!(ty, FrameType::Response);
    let listed = described["subc_ops"].as_array().unwrap();
    for op in OPS {
        assert!(!listed.contains(&json!(op)), "{op}");
    }

    // A module-originated request that is not a module op gets the usual module refusal.
    for op in ["policy_root.get", "policy_root.rotate"] {
        let (ty, error) = call(&module, op, json!({}), &handler).await;
        assert_eq!(ty, FrameType::Error, "{op}");
        assert_eq!(error["code"], "unsupported_control_frame", "{op}");
    }
    // Clients get the usual answer for an operation the service does not serve.
    for (op, extra) in [
        ("policy_root.get", json!({})),
        (
            "policy_root.set",
            json!({"key_id":"0123456789abcdef","public_key_hex":"00"}),
        ),
        ("policy_root.recover", json!({"body_b64":"e30="})),
        ("policy_root.rotate", json!({})),
    ] {
        let (ty, error) = call(&client, op, extra, &handler).await;
        assert_eq!(ty, FrameType::Error, "{op}");
        assert_eq!(error["code"], "unknown_control_op", "{op}: {error}");
    }
}
