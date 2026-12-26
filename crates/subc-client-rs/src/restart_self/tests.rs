use std::time::Duration;

use super::*;
use crate::{CancellationToken, ModuleHelloAckBody, PROTOCOL_VERSION};
use tokio::sync::mpsc;

fn module(ops: &[&str]) -> (ModuleHandle, mpsc::Receiver<Frame>) {
    let (writer, wire) = mpsc::channel(4);
    let ack = ModuleHelloAckBody {
        resume_token: None,
        negotiated_ver: PROTOCOL_VERSION,
        subc_ops: ops.iter().map(|op| (*op).into()).collect(),
        subc_capabilities: Vec::new(),
        storage: None,
        machine_id: None,
    };
    let handle = ModuleHandle::new(
        &ack,
        writer,
        1,
        CancellationToken::new(),
        tokio::runtime::Handle::current(),
    );
    (handle, wire)
}

async fn answered(reason: &str, ty: FrameType, body: &str) -> Result<bool, RestartSelfError> {
    let (handle, mut wire) = module(&[MODULE_RESTART_SELF_OP]);
    let (result, ()) = tokio::join!(handle.restart_self(reason), async {
        let request = timeout(Duration::from_secs(2), wire.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (request.header.ty, request.header.channel),
            (FrameType::Request, 0)
        );
        assert_eq!(
            request.body,
            format!(r#"{{"op":"module.restart_self","reason":"{reason}"}}"#).as_bytes()
        );
        let reply = Frame::build(
            ty,
            crate::control_flags(),
            0,
            0,
            request.header.corr,
            body.as_bytes().to_vec(),
        );
        assert!(handle.handle_control_reply(reply.unwrap()));
    });
    assert!(handle.shared().lock_inner().pending_restart_self.is_empty());
    result
}

#[tokio::test]
async fn an_older_service_is_a_plain_false_and_gets_no_request() {
    let (handle, mut wire) = module(&["module.drain_ready"]);
    assert!(!handle.restart_self("declaration_changed").await.unwrap());
    assert!(wire.try_recv().is_err());
}

#[tokio::test]
async fn an_accepted_request_is_true_also_with_a_state_from_later() {
    for state in ["scheduled", "later"] {
        let body = format!(r#"{{"op":"module.restart_self","state":"{state}","at_ms":1}}"#);
        assert!(
            answered(RESTART_SELF_DECLARATION_CHANGED, FrameType::Response, &body)
                .await
                .unwrap()
        );
    }
}

#[tokio::test]
async fn a_granted_permission_can_schedule_a_restart() {
    let body = r#"{"op":"module.restart_self","state":"scheduled"}"#;
    assert!(answered(
        crate::RESTART_SELF_OS_PERMISSION_GRANTED,
        FrameType::Response,
        body
    )
    .await
    .unwrap());
}

#[tokio::test]
async fn a_refusal_keeps_its_code() {
    let body = r#"{"code":"restart_self_refused","message":"no","detail":{"reason":"candidate"}}"#;
    let error = answered(RESTART_SELF_DECLARATION_CHANGED, FrameType::Error, body)
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some("restart_self_refused"));
    let error = answered(RESTART_SELF_DECLARATION_CHANGED, FrameType::Response, "{}")
        .await
        .unwrap_err();
    assert!(matches!(error, RestartSelfError::Protocol(_)));
}
