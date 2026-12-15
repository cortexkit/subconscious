use super::*;
use crate::control::{control_flags, Registry};
use std::sync::Arc;
use subc_protocol::manifest::ModuleManifest;
use subc_protocol::session::APP_LAUNCH_SUSPENDED_CAPABILITY;
use subc_protocol::{FrameType, ModuleHelloAckBody, ModuleHelloBody, PROTOCOL_VERSION};

pub(super) fn hello(
    handler: &ControlHandler,
    connection: ConnectionId,
    id: &str,
) -> ModuleHelloAckBody {
    let reply = handler
        .handle_hello(connection, None, hello_frame(id, None))
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::HelloAck);
    serde_json::from_slice(&reply[0].body).unwrap()
}

pub(super) fn hello_frame(id: &str, nonce: Option<&str>) -> Frame {
    let hello = ModuleHelloBody {
        protocol_ver: PROTOCOL_VERSION,
        manifest: ModuleManifest::builder(id, "0.1.0").build(),
        launch_nonce: nonce.map(str::to_owned),
        control_ops: None,
        module_capabilities: None,
        resume_token: None,
    };
    Frame::build(
        FrameType::Hello,
        control_flags(),
        0,
        0,
        1,
        serde_json::to_vec(&hello).unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn module_app_launch_hello_with_no_manager_does_not_advertise_the_capability() {
    let handler = ControlHandler::new(Arc::new(Registry::default()));
    let ack = hello(&handler, ConnectionId::new(1), APP_LAUNCH_MODULE);
    assert!(!ack
        .subc_capabilities
        .iter()
        .any(|token| token == APP_LAUNCH_SUSPENDED_CAPABILITY));
    for op in [APP_LAUNCH_SUSPENDED_OP, APP_LAUNCH_SETTLED_OP] {
        assert_eq!(ack.subc_ops.iter().any(|name| name == op), cfg!(windows));
    }
}

#[tokio::test]
async fn module_app_launch_refuses_another_module_or_unverified_registration() {
    let handler = ControlHandler::new(Arc::new(Registry::default()));
    for (number, module) in [(1, "probe"), (2, APP_LAUNCH_MODULE)] {
        let connection = ConnectionId::new(number);
        hello(&handler, connection, module);
        for request in [
            serde_json::json!({"op": APP_LAUNCH_SUSPENDED_OP, "image": "test", "arguments": [], "working_directory": "test"}),
            serde_json::json!({"op": APP_LAUNCH_SETTLED_OP, "launch_id": "test", "outcome": "resumed"}),
        ] {
            let frame = Frame::build(
                FrameType::Request,
                control_flags(),
                0,
                0,
                2,
                serde_json::to_vec(&request).unwrap(),
            )
            .unwrap();
            let reply = handler
                .handle_module_app_launch(connection, frame)
                .await
                .unwrap();
            assert_eq!(reply[0].header.ty, FrameType::Error);
            let body: subc_protocol::ErrorBody = serde_json::from_slice(&reply[0].body).unwrap();
            assert_eq!(
                body.code,
                if cfg!(windows) {
                    "app_launch_not_allowed"
                } else {
                    "unsupported_platform"
                }
            );
        }
    }
}
