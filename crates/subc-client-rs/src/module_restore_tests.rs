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

#[tokio::test]
async fn an_answer_that_cannot_be_read_never_means_that_no_restore_runs() {
    let (handle, mut rx) = test_module_handle(&[]);
    for (reply, active) in [
        (json!({"op": "restore.active"}), Some(None)),
        (json!({"op": "restore.active", "run": "run-1"}), Some(Some("run-1"))),
        (json!({"op": "restore.active", "run": 7}), None),
        (json!({"op": "restore.active", "run": null}), None),
        (json!({"op": "restore.active", "run": ""}), None),
        (json!({"op": "restore.status"}), None),
        (json!({}), None),
        (json!(["restore.active"]), None),
    ] {
        let caller = handle.clone();
        let call = tokio::spawn(async move { caller.restore_active().await });
        let (request, _) = sent(&mut rx).await;
        answer(&handle, FrameType::Response, request.header.corr, reply.clone());
        match (call.await.unwrap(), active) {
            (Ok(run), Some(active)) => assert_eq!(run.as_deref(), active, "{reply}"),
            (Err(ScopeCallError::Protocol(_)), None) => (),
            (other, _) => panic!("{reply}: {other:?}"),
        }
    }
    let whole = json!({"op": "restore.active", "half_placed": ["example"]});
    for (reply, read) in [
        (whole.clone(), true),
        (json!({"op": "restore.active", "run": 7, "half_placed": []}), false),
    ] {
        let caller = handle.clone();
        let call = tokio::spawn(async move { caller.restore_active_reply().await });
        let (request, _) = sent(&mut rx).await;
        answer(&handle, FrameType::Response, request.header.corr, reply);
        match call.await.unwrap() {
            Ok(reply) => assert!(read && reply == whole, "{reply}"),
            Err(ScopeCallError::Protocol(_)) => assert!(!read),
            other => panic!("{other:?}"),
        }
    }
    let caller = handle.clone();
    let call = tokio::spawn(async move { caller.restore_own_todo("run-1", "look_through", true).await });
    let (request, _) = sent(&mut rx).await;
    answer(&handle, FrameType::Response, request.header.corr, json!({"op": "restore.status"}));
    assert!(matches!(call.await.unwrap(), Err(ScopeCallError::Protocol(_))));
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

#[tokio::test]
async fn module_computer_read_and_watch_keep_the_bare_snapshot() {
    let (handle, mut rx) = test_module_handle(&[]);
    let caller = handle.clone();
    let call = tokio::spawn(async move { caller.computer_read().await });
    let (request, body) = sent(&mut rx).await;
    assert_eq!(body, json!({"op":"computer.read"}));
    assert_eq!(request.header.channel, 0);
    let snapshot = json!({"schema":"ck.computer/v1", "parts":[], "extra_from_later":42});
    let mut reply = snapshot.clone();
    reply["op"] = "computer.read".into();
    answer(&handle, FrameType::Response, request.header.corr, reply);
    assert_eq!(call.await.unwrap(), Ok(snapshot.clone()));

    let mut watch = handle.computer_watch().await.unwrap();
    let (request, body) = sent(&mut rx).await;
    assert_eq!(body, json!({"op":"computer.watch"}));
    assert!(request.header.flags.is_subscription());
    answer(&handle, FrameType::StreamData, request.header.corr, json!({"kind":"future"}));
    answer(&handle, FrameType::StreamData, request.header.corr, json!({"kind":"status","status":snapshot}));
    answer(&handle, FrameType::Error, request.header.corr,
        json!({"code":"computer_watch_lagged","message":"Subscribe again."}));
    assert_eq!(watch.next().await, Ok(Some(snapshot)));
    assert_eq!(watch.next().await.unwrap_err().code(), Some("computer_watch_lagged"));
    assert_eq!(watch.next().await, Ok(None));
}

#[tokio::test]
async fn module_computer_notes_preserves_the_cached_row_members() {
    let (handle, mut rx) = test_module_handle(&[]);
    let caller = handle.clone();
    let call = tokio::spawn(async move { caller.computer_notes("example").await });
    let (request, body) = sent(&mut rx).await;
    assert_eq!(request.header.channel, 0);
    assert_eq!(body, json!({"op":"computer.notes", "part":"example"}));
    let mut notes = json!({"part":"example", "from":null, "to":"2.0.0", "changelog_in":"core"});
    let mut reply = notes.clone();
    reply["op"] = "computer.notes".into();
    answer(&handle, FrameType::Response, request.header.corr, reply);
    assert_eq!(call.await.unwrap(), Ok(notes.take()));
}

#[tokio::test]
async fn what_the_modules_have_seen_reaches_the_service() {
    use subc_control::restore::{RestoreSeenBackup, RestoreSeenComputer};

    let (handle, mut rx) = test_module_handle(&[]);
    let backup = json!({"account_id": "a", "device": "d", "manifest_id": "m", "commit_hash": "c",
        "made_at_ms": 7, "fingerprint": "f", "machine_id": "i"});
    let computers = json!([{"account_device": "k", "fingerprint": "f", "name": "Study"},
        {"account_device": "l", "fingerprint": "g", "this_computer": true}]);
    let seen: RestoreSeenBackup = serde_json::from_value(backup.clone()).unwrap();
    let listed: Vec<RestoreSeenComputer> = serde_json::from_value(computers.clone()).unwrap();
    let mut backup_seen = backup;
    backup_seen["op"] = json!("restore.backup_seen");

    let caller = handle.clone();
    let calls = tokio::spawn(async move {
        caller.restore_backup_seen(seen).await.unwrap();
        caller
            .restore_computers_seen(Some("a".into()), listed)
            .await
            .unwrap();
        caller.restore_computers_seen(None, Vec::new()).await
    });
    let listed = json!({"op": "restore.computers_seen", "account_id": "a", "computers": computers});
    let signed_out = json!({"op": "restore.computers_seen", "computers": []});
    for expected in [backup_seen, listed] {
        let (request, body) = sent(&mut rx).await;
        assert_eq!(body, expected);
        let reply = json!({"op": expected["op"]});
        answer(&handle, FrameType::Response, request.header.corr, reply);
    }
    let (request, body) = sent(&mut rx).await;
    assert_eq!(body, signed_out);
    let unknown = json!({"code": "unknown_control_op", "message": "An older service."});
    answer(&handle, FrameType::Error, request.header.corr, unknown);
    let refused = calls.await.unwrap().unwrap_err();
    assert_eq!(refused.code(), Some("unknown_control_op"));
}
