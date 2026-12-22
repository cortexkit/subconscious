use super::*;
use crate::permission_setup::{advertisement_test_hook, tests::example};
use serde_json::{json, Value};

const OPS: &[&str] = &[
    PermissionSetupInventoryRequest::OP,
    PermissionSetupResolveRequest::OP,
    PermissionSetupWatchRequest::OP,
];
const WAIT: Duration = Duration::from_secs(2);

fn consumer() -> (Arc<SubcConsumer>, mpsc::Receiver<WriteCommand>) {
    let shared = Arc::new(Shared::new(PathBuf::new(), ConsumerOptions::default()));
    let (writer, rx) = mpsc::channel(16);
    shared.lock_inner().writer = Some(writer);
    (Arc::new(SubcConsumer { shared }), rx)
}

async fn request(consumer: &SubcConsumer, wire: &mut mpsc::Receiver<WriteCommand>) -> Frame {
    let cmd = tokio::time::timeout(WAIT, wire.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(consumer.shared.mark_pending_accepted(cmd.pending.unwrap()));
    assert_eq!(
        (
            cmd.frame.header.ty,
            cmd.frame.header.channel,
            cmd.frame.header.epoch
        ),
        (FrameType::Request, 0, 0)
    );
    cmd.frame
}

async fn deliver(consumer: &SubcConsumer, generation: u64, corr: u64, ty: FrameType, body: &str) {
    let frame = Frame::build(
        ty,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        corr,
        body.as_bytes().to_vec(),
    )
    .unwrap();
    assert!(dispatch_frame(&consumer.shared, generation, frame).await);
}

async fn describe(
    consumer: &SubcConsumer,
    wire: &mut mpsc::Receiver<WriteCommand>,
    generation: u64,
    ops: &[&str],
) {
    let req = request(consumer, wire).await;
    assert_eq!(req.body, br#"{"op":"server.describe"}"#);
    assert!(!req.header.flags.is_subscription());
    let body = json!({"op":"server.describe", "subc_ops":ops});
    deliver(
        consumer,
        generation,
        req.header.corr,
        FrameType::Response,
        &body.to_string(),
    )
    .await;
}

async fn open_watch(
    consumer: &Arc<SubcConsumer>,
    wire: &mut mpsc::Receiver<WriteCommand>,
) -> (PermissionSetupSubscription, u64) {
    let caller = Arc::clone(consumer);
    let call = tokio::spawn(async move { caller.setup_watch().await });
    describe(consumer, wire, 1, OPS).await;
    let req = request(consumer, wire).await;
    assert!(req.header.flags.is_subscription());
    assert_eq!(req.body, example(5).as_bytes());
    (call.await.unwrap().unwrap(), req.header.corr)
}

async fn resolve(
    consumer: &SubcConsumer,
) -> Result<PermissionSetupResolveReply, PermissionSetupError> {
    consumer
        .setup_resolve(serde_json::from_str(example(9)).unwrap())
        .await
}

async fn consumer_reconnect_race<T>(
    op: &'static str,
    call: impl AsyncFn(&SubcConsumer) -> Result<T, PermissionSetupError>,
) {
    let (consumer, mut old_wire) = consumer();
    let (mut watch, corr) = open_watch(&consumer, &mut old_wire).await;
    deliver(&consumer, 1, corr, FrameType::Push, example(6)).await;
    assert_eq!(watch.next().await.unwrap().requests.len(), 1);
    // Leave a valid update buffered at the point the connection drops.
    deliver(&consumer, 1, corr, FrameType::Push, example(6)).await;

    let (writer, mut new_wire) = mpsc::channel(16);
    let shared = Arc::clone(&consumer.shared);
    advertisement_test_hook::set(op, move || {
        // Stand in for a reconnect already in progress, so disconnect does not
        // start a real dial. The normal drop path still settles the old watch.
        shared.lock_inner().reconnect = ReconnectState::Inline { generation: 1 };
        shared.handle_generation_drop(1, "setup fixture disconnected".into());
        let mut inner = shared.lock_inner();
        inner.generation = 2;
        inner.epoch = 2;
        inner.next_corr = Some(1);
        inner.writer = Some(writer);
        inner.reconnect = ReconnectState::Idle;
    });
    let result = tokio::time::timeout(WAIT, call(&consumer)).await.unwrap();
    assert!(matches!(result, Err(PermissionSetupError::NotSent)));
    assert!(old_wire.try_recv().is_err());
    assert!(matches!(
        new_wire.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(consumer.shared.lock_inner().pending.is_empty());
    assert_eq!(
        watch.next().await,
        Err(PermissionSetupError::OutcomeUnknown)
    );
    drop(watch);
    assert!(matches!(
        new_wire.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    // Only an explicit second call may query the replacement advertisement.
    // Its response omits the op even though the old connection advertised it.
    let (result, ()) = tokio::join!(
        tokio::time::timeout(WAIT, call(&consumer)),
        describe(&consumer, &mut new_wire, 2, &[]),
    );
    assert!(matches!(
        result.unwrap(),
        Err(PermissionSetupError::Unsupported)
    ));
    assert!(matches!(
        new_wire.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn permission_setup_inventory_does_not_send_after_reconnect() {
    consumer_reconnect_race(
        PermissionSetupInventoryRequest::OP,
        SubcConsumer::setup_inventory,
    )
    .await;
}

#[tokio::test]
async fn permission_setup_resolve_does_not_send_after_reconnect() {
    consumer_reconnect_race(PermissionSetupResolveRequest::OP, resolve).await;
}

#[tokio::test]
async fn permission_setup_watch_does_not_send_after_reconnect() {
    consumer_reconnect_race(PermissionSetupWatchRequest::OP, SubcConsumer::setup_watch).await;
}

#[tokio::test]
async fn permission_setup_consumer_round_trips_inventory_resolve_and_watch_vectors() {
    let (consumer, mut wire) = consumer();
    let (mut watch, corr) = open_watch(&consumer, &mut wire).await;
    deliver(
        &consumer,
        1,
        corr,
        FrameType::Push,
        r#"{"op":"permission.setup_watch","requests":[]}"#,
    )
    .await;
    assert!(watch.next().await.unwrap().requests.is_empty());
    deliver(&consumer, 1, corr, FrameType::Push, example(6)).await;
    let snapshot = watch.next().await.unwrap();
    assert_eq!(snapshot.requests[0].remaining_ms, 298000);
    assert_eq!(serde_json::to_string(&snapshot).unwrap(), example(6));

    let caller = Arc::clone(&consumer);
    let read = tokio::spawn(async move { caller.setup_inventory().await });
    let req = request(&consumer, &mut wire).await;
    assert_eq!(req.body, example(7).as_bytes());
    deliver(
        &consumer,
        1,
        req.header.corr,
        FrameType::Response,
        example(8),
    )
    .await;
    let inventory = read.await.unwrap().unwrap();
    assert!(inventory.modules[0].rows[0].install_id.is_none());
    assert_eq!(serde_json::to_string(&inventory).unwrap(), example(8));

    let caller = Arc::clone(&consumer);
    let read = tokio::spawn(async move { resolve(&caller).await });
    let req = request(&consumer, &mut wire).await;
    assert_eq!(req.body, example(9).as_bytes());
    deliver(
        &consumer,
        1,
        req.header.corr,
        FrameType::Response,
        example(10),
    )
    .await;
    let evidence = read.await.unwrap().unwrap();
    // File identity fields are flattened on the wire, so compare values here.
    assert_eq!(
        serde_json::to_value(evidence).unwrap(),
        serde_json::from_str::<Value>(example(10)).unwrap()
    );

    watch.unsubscribe().unwrap();
    let cancel = tokio::time::timeout(WAIT, wire.recv())
        .await
        .unwrap()
        .unwrap()
        .frame;
    assert_eq!(
        (cancel.header.ty, cancel.header.channel, cancel.header.corr),
        (FrameType::Cancel, 0, corr)
    );
    assert!(cancel.body.is_empty());
    assert!(matches!(
        wire.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn permission_setup_watch_errors_are_terminal_and_keep_daemon_codes() {
    let (consumer, mut wire) = consumer();
    let (mut original, original_corr) = open_watch(&consumer, &mut wire).await;
    let mut second = consumer.setup_watch().await.unwrap();
    let second_req = request(&consumer, &mut wire).await;
    assert_ne!(original_corr, second_req.header.corr);
    deliver(
        &consumer,
        1,
        second_req.header.corr,
        FrameType::Error,
        r#"{"code":"busy","message":"untrusted detail"}"#,
    )
    .await;
    assert_eq!(second.next().await.unwrap_err().code(), Some("busy"));

    deliver(&consumer, 1, original_corr, FrameType::Push, example(6)).await;
    assert_eq!(original.next().await.unwrap().requests.len(), 1);
    deliver(&consumer, 1, original_corr, FrameType::Push, example(6)).await;
    deliver(
        &consumer,
        1,
        original_corr,
        FrameType::Error,
        r#"{"code":"not_authorized","message":"/sensitive/path","detail":{"private":true}}"#,
    )
    .await;
    let err = original.next().await.unwrap_err();
    assert_eq!(err.code(), Some("not_authorized"));
    assert_eq!(original.next().await, Err(err.clone()));
    assert!(!format!("{err:?} {err}").contains("sensitive"));
    assert!(matches!(
        wire.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn permission_setup_watch_malformed_snapshot_or_eof_is_not_empty_state() {
    let (consumer, mut wire) = consumer();
    let (mut watch, corr) = open_watch(&consumer, &mut wire).await;
    deliver(
        &consumer,
        1,
        corr,
        FrameType::Push,
        r#"{"op":"permission.setup_watch","requests":[],"private":"/sensitive/path"}"#,
    )
    .await;
    assert_eq!(watch.next().await, Err(PermissionSetupError::Protocol));
    let cancel = tokio::time::timeout(WAIT, wire.recv())
        .await
        .unwrap()
        .unwrap()
        .frame;
    assert_eq!(
        (cancel.header.ty, cancel.header.corr),
        (FrameType::Cancel, corr)
    );

    let mut watch = consumer.setup_watch().await.unwrap();
    let req = request(&consumer, &mut wire).await;
    deliver(&consumer, 1, req.header.corr, FrameType::Response, "{}").await;
    assert_eq!(watch.next().await, Err(PermissionSetupError::Protocol));
}

#[tokio::test]
async fn permission_setup_resolve_keeps_daemon_codes() {
    let (consumer, mut wire) = consumer();
    for (index, code) in [
        "busy",
        "invalid_params",
        "installation_unverified",
        "target_changed",
        "not_authorized",
    ]
    .into_iter()
    .enumerate()
    {
        let caller = Arc::clone(&consumer);
        let call = tokio::spawn(async move { resolve(&caller).await });
        if index == 0 {
            describe(&consumer, &mut wire, 1, OPS).await;
        }
        let req = request(&consumer, &mut wire).await;
        assert_eq!(req.body, example(9).as_bytes());
        let error = json!({"code": code, "message":"/sensitive/path", "detail":{"private": true}});
        deliver(
            &consumer,
            1,
            req.header.corr,
            FrameType::Error,
            &error.to_string(),
        )
        .await;
        let error = call.await.unwrap().unwrap_err();
        assert_eq!(error.code(), Some(code));
        assert!(!format!("{error:?} {error}").contains("sensitive"));
        assert!(!format!("{error:?} {error}").contains("private"));
    }
}
