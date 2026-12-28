use serde_json::{json, Value};

async fn sent(rx: &mut mpsc::Receiver<Frame>) -> (Frame, Value) {
    let frame = timeout(Duration::from_secs(1), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let body = serde_json::from_slice(&frame.body).unwrap();
    (frame, body)
}

fn answer(handle: &ModuleHandle, ty: FrameType, corr: u64, body: Value) {
    let reply = control_reply(ty, corr, serde_json::to_vec(&body).unwrap());
    assert!(handle.handle_control_reply(reply));
}

#[tokio::test]
async fn a_restore_question_gets_one_answer_with_every_member() {
    let (handle, mut rx) = test_module_handle(&[]);
    let caller = handle.clone();
    let call = tokio::spawn(async move { caller.restore_status().await });
    let (request, body) = sent(&mut rx).await;
    assert_eq!(body, json!({"op": "restore.status"}));
    assert!(!request.header.flags.is_subscription());
    let status = json!({"op": "restore.status", "recent": [], "from_later": {"a": 1}});
    answer(&handle, FrameType::Response, request.header.corr, status);
    let shown = json!({"recent": [], "from_later": {"a": 1}});
    assert_eq!(call.await.unwrap(), Ok(shown));

    for (reply, stands) in [
        (json!({"op": "restore.todo"}), true),
        (json!({"code": "run_unknown", "message": "It is gone."}), false),
    ] {
        let caller = handle.clone();
        let call = tokio::spawn(async move { caller.restore_own_todo("run-1", "look_through", true).await });
        let (request, body) = sent(&mut rx).await;
        assert_eq!(
            body,
            json!({"op": "restore.todo", "run": "run-1", "code": "look_through", "done": true})
        );
        let kind = if stands {
            FrameType::Response
        } else {
            FrameType::Error
        };
        answer(&handle, kind, request.header.corr, reply);
        assert_eq!(call.await.unwrap(), Ok(stands));
    }

    let caller = handle.clone();
    let call = tokio::spawn(async move { caller.restore_todo("row-1", true).await });
    let (request, body) = sent(&mut rx).await;
    assert_eq!(body, json!({"op": "restore.todo", "id": "row-1", "done": true}));
    let detail = json!({"causes": [{"code": "gone", "group": "not_found"}]});
    answer(
        &handle,
        FrameType::Error,
        request.header.corr,
        json!({"code": "todo_unknown", "message": "No such row.", "detail": detail}),
    );
    let refused = call.await.unwrap().unwrap_err();
    assert_eq!(refused.code(), Some("todo_unknown"));
    assert_eq!(refused.detail(), Some(&detail));
    // Answered calls leave nothing behind and aren't cancelled.
    assert!(handle.shared().lock_inner().pending_control_streams.is_empty());
    assert!(rx.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn a_restore_question_without_an_answer_times_out_and_is_cancelled() {
    let (handle, mut rx) = test_module_handle(&[]);
    assert_eq!(handle.restore_status().await, Err(ScopeCallError::Timeout));
    let (request, _) = sent(&mut rx).await;
    let cancel = timeout(Duration::from_secs(1), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cancel.header.ty, FrameType::Cancel);
    assert_eq!(cancel.header.corr, request.header.corr);
}

#[tokio::test]
async fn a_restore_watch_gives_each_status_and_ends_with_the_connection() {
    let (handle, mut rx) = test_module_handle(&[]);
    let mut watch = handle.restore_watch().await.unwrap();
    let (request, body) = sent(&mut rx).await;
    assert_eq!(body, json!({"op": "restore.watch"}));
    assert!(request.header.flags.is_subscription());
    let corr = request.header.corr;
    let status = |state: &str| json!({"run": {"state": state}, "recent": []});
    answer(&handle, FrameType::StreamData, corr, json!({"kind": "status", "status": status("running")}));
    answer(&handle, FrameType::StreamData, corr, json!({"kind": "from_later"}));
    answer(&handle, FrameType::StreamData, corr, json!({"kind": "status", "status": status("done")}));
    assert_eq!(watch.next().await, Ok(Some(status("running"))));
    assert_eq!(watch.next().await, Ok(Some(status("done"))));

    drop(watch);
    let cancel = timeout(Duration::from_secs(1), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((cancel.header.ty, cancel.header.corr), (FrameType::Cancel, corr));

    let mut watch = handle.restore_watch().await.unwrap();
    handle.shared().lock_inner().pending_control_streams.clear();
    assert_eq!(watch.next().await, Err(ScopeCallError::ConnectionClosed));
    assert_eq!(watch.next().await, Ok(None));
}
