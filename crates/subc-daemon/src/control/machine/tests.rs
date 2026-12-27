use super::*;
use crate::{control::claims::tests::request, supervise::SupervisorHandle, ConnectionId};

/// A module must be able to tell "nobody has decided yet" from a service that
/// doesn't know the question.
#[test]
fn the_hello_answer_says_that_the_service_knows_copied_computers() {
    let says = |supervisor| {
        ControlHandler::default()
            .with_supervisor(supervisor)
            .module_hello_capabilities(false)
            .iter()
            .any(|name| name == subc_control::machine::CAPABILITY)
    };
    assert!(!says(SupervisorHandle::new()));
    let scratch = cortexkit_test_support::ScratchDir::new("machine-hello");
    let id = crate::machine_id::MachineId::parse("0123456789abcdef0123456789abcdef").unwrap();
    let mut supervisor = SupervisorHandle::new();
    supervisor.machine_copy = Some(Arc::new(MachineCopy::load(
        scratch.join("machine-id.system"),
        id,
        Ok(Some("here")),
    )));
    assert!(says(supervisor));
}

#[tokio::test]
async fn repeated_machine_replaced_retries_a_failed_module_stop() {
    let scratch = cortexkit_test_support::ScratchDir::new("machine-retry-stop");
    let id = crate::machine_id::MachineId::parse("0123456789abcdef0123456789abcdef").unwrap();
    let copy = Arc::new(MachineCopy::load(
        scratch.join("machine-id.system"),
        id,
        Ok(Some("here")),
    ));
    let mut supervisor = SupervisorHandle::new();
    supervisor.machine_copy = Some(copy.clone());
    let handler = ControlHandler::default().with_supervisor(supervisor);
    let responder = crate::supervise::supervisor_with_stop_that_fails_once(
        &handler.supervisor,
        handler.registry.clone(),
    );
    let connection_id = ConnectionId::new(1);
    let nonce = "launch-nonce";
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
        .record(connection_id, Some(nonce));
    let (tx, mut rx) = tokio::sync::mpsc::channel::<crate::router::OutboundFrame>(8);
    let ctx = RouteCtx {
        connection_id,
        egress: crate::FrameSink::new(tx),
    };
    let sink = tokio::spawn(async move {
        let mut frames = Vec::new();
        for _ in 0..2 {
            let mut outbound = rx.recv().await.unwrap();
            outbound.flushed.take().unwrap().send(()).unwrap();
            frames.push(outbound.frame);
        }
        frames
    });
    let request = || request(serde_json::json!({"op": REPLACED, "at_ms": 1, "same_key": true}));
    for attempt in 1..=2 {
        let immediate = handler
            .handle_machine(&ctx, request(), REPLACED)
            .await
            .unwrap();
        assert!(
            immediate.is_empty(),
            "notification {attempt} must wait for the drain: {:?}",
            immediate
                .first()
                .map(|frame| String::from_utf8_lossy(&frame.body))
        );
        assert_eq!(copy.status().state, MachineState::Replaced);
    }
    let frames = sink.await.unwrap();
    assert_eq!(frames[0].header.ty, FrameType::Error);
    assert_eq!(
        serde_json::from_slice::<ErrorBody>(&frames[0].body)
            .unwrap()
            .code,
        "machine_unavailable"
    );
    assert_eq!(frames[1].header.ty, FrameType::Response);
    responder.await.unwrap();
}
