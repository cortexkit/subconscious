use super::*;

#[tokio::test]
async fn config_os_poison_after_precheck_and_wire_cancel_refuses_publication() {
    let fixture = cancel_r3_tests::os_fixture().await;
    let (reached, observed) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    fixture.owner.set_prepublication_hook(move || {
        let _ = reached.send(());
        wait.recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
    });
    let apply = fixture.apply();
    tokio::time::timeout(std::time::Duration::from_secs(5), observed)
        .await
        .unwrap()
        .unwrap();
    fixture.owner.poison_approval_request_index_for_test();
    let replies = fixture
        .handler
        .handle_control_frame(
            &RouteCtx {
                connection_id: CALLER,
                egress: crate::FrameSink::new(mpsc::channel(1).0),
            },
            Frame::build(FrameType::Cancel, control_flags(), 0, 0, 881, vec![]).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(
        serde_json::from_slice::<subc_protocol::ErrorBody>(&replies[0].body)
            .unwrap()
            .code,
        "unknown_subscription"
    );
    release.send(()).unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), apply)
        .await
        .unwrap()
        .unwrap();
    let history = fixture
        .owner
        .on_blocking(|owner| owner.history())
        .await
        .unwrap()
        .0
        .len();
    fixture.stop().await;
    assert!(matches!(&result, Err(error) if error.code == "config_unavailable"), "a cancellation index poisoned immediately before the publication claim must refuse: {result:?}; history={history}");
    assert_eq!(history, 1);
}

async fn reply(socket: &mut tokio::io::DuplexStream) -> Frame {
    tokio::time::timeout(std::time::Duration::from_secs(5), crate::read_frame(socket))
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn config_connection_loop_duplicate_correlation_cannot_cancel_the_reserved_apply() {
    let fixture = cancel_r3_tests::os_fixture().await;
    let router = Arc::new(crate::Router::with_control_handler(fixture.handler.clone()));
    let (connection, mut socket, server) = crate::server::config_test_connection_loop(router);
    fixture.handler.observed_peers.lock().unwrap().insert(
        connection,
        subc_protocol::peer::ObservedPeer::observed_uid(subc_os::effective_uid()),
    );
    let (observed, release) = fixture.owner.pause_next_approval_claim_for_test();
    let apply = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        881,
        serde_json::to_vec(&ConfigControlRequest::Apply {
            digest: fixture.plan.digest.clone(),
        })
        .unwrap(),
    )
    .unwrap();
    crate::write_frame(&mut socket, &apply).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), observed)
        .await
        .unwrap()
        .unwrap();
    crate::write_frame(&mut socket, &apply).await.unwrap();
    // The first task owns the reader reservation but has not claimed it yet.
    // A duplicate must be refused, not ask the person with that task's token.
    let duplicate = reply(&mut socket).await;
    release.send(()).unwrap();
    let applied = reply(&mut socket).await;
    let history = fixture
        .owner
        .on_blocking(|owner| owner.history())
        .await
        .unwrap()
        .0
        .len();
    drop(socket);
    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    fixture.stop().await;
    assert_eq!(duplicate.header.corr, 881);
    assert_eq!(
        serde_json::from_slice::<subc_protocol::ErrorBody>(&duplicate.body)
            .unwrap()
            .code,
        "config_busy"
    );
    let answer = serde_json::from_slice::<ConfigControlResponse>(&applied.body);
    assert!(
        matches!(
            answer,
            Ok(ConfigControlResponse::Applied { generation: 2, .. })
        ),
        "a duplicate must not take the first request's token or cancel it: {:?}",
        String::from_utf8_lossy(&applied.body)
    );
    assert_eq!(history, 2);
}
