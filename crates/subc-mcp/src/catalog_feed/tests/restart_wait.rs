//! Tool calls of an app while the service restarts.

use super::*;
use crate::restart_wait::{NO_ANSWER_FOR_A_MINUTE_MESSAGE, SERVICE_WAIT};
use rmcp::model::{CallToolRequest, ClientRequest};

type Answer = JoinHandle<std::result::Result<CallToolResult, ServiceError>>;

fn call(session: &HostSession, tool: &'static str) -> Answer {
    let peer = session.client.peer().clone();
    tokio::spawn(async move { peer.call_tool(CallToolRequestParams::new(tool)).await })
}

fn error_of(answer: std::result::Result<CallToolResult, ServiceError>) -> ErrorData {
    match answer {
        Err(ServiceError::McpError(error)) => error,
        other => panic!("expected an MCP error, got {other:?}"),
    }
}

/// The call ended a minute after it `started`, and says that it wasn't sent.
fn assert_not_sent_within_a_minute(error: &ErrorData, started: time::Instant) {
    let waited = started.elapsed();
    assert!(
        (SERVICE_WAIT..SERVICE_WAIT + Duration::from_secs(1)).contains(&waited),
        "{waited:?}: {error:?}"
    );
    assert_eq!(error.message, NO_ANSWER_FOR_A_MINUTE_MESSAGE);
    assert_eq!(error.data.as_ref().unwrap()["send_outcome"], "not_sent");
}

#[tokio::test(start_paused = true)]
async fn a_call_waits_a_minute_and_then_says_that_nobody_answers() {
    let service = FakeService::with_tools(&[("notes", "read")]);
    let (subc, connection) = connect(&service);
    let session = HostSession::open(&subc, "{}").await;
    drop(connection);
    settle().await;

    let started = time::Instant::now();
    let error = error_of(call(&session, "notes_read").await.unwrap());
    let waited = started.elapsed();
    assert!(
        (SERVICE_WAIT..SERVICE_WAIT + Duration::from_secs(1)).contains(&waited),
        "{waited:?}"
    );
    assert_eq!(error.message, "CortexKit hasn't answered on this computer for a minute. This tool call was not sent. Try again once later; CortexKit may still be starting. If it still doesn't answer, ask the person using this computer to check it with `ck doctor`.");
    assert_eq!(error.message, NO_ANSWER_FOR_A_MINUTE_MESSAGE);
    assert_eq!(
        error.data.unwrap(),
        serde_json::json!({
            "subc_code": "subc_connection_unavailable",
            "send_outcome": "not_sent",
            "request_dispatched": false,
            "recovery": "user_action_required",
        })
    );
    assert!(service.state().calls.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_call_during_a_restart_goes_out_once_the_service_is_back() {
    let service = FakeService::with_tools(&[("notes", "read")]);
    let (subc, connection) = connect(&service);
    let session = HostSession::open(&subc, "{}").await;
    drop(connection);
    settle().await;

    let calls = [call(&session, "notes_read"), call(&session, "notes_read")];
    time::sleep(Duration::from_secs(50)).await;
    assert!(calls.iter().all(|call| !call.is_finished()));
    let _connection = reconnect(&subc, &service);
    for call in calls {
        call.await.unwrap().expect("the call is answered");
    }
    assert_eq!(service.state().calls.len(), 2, "each was sent once");
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_call_stops_waiting_and_is_never_sent() {
    let service = FakeService::with_tools(&[("notes", "read")]);
    let (subc, connection) = connect(&service);
    let session = HostSession::open(&subc, "{}").await;
    drop(connection);
    settle().await;

    let peer = session.client.peer();
    let call = peer
        .send_cancellable_request(
            ClientRequest::CallToolRequest(CallToolRequest::new(CallToolRequestParams::new(
                "notes_read",
            ))),
            PeerRequestOptions::no_options(),
        )
        .await
        .unwrap();
    settle().await;
    peer.notify_cancelled(CancelledNotificationParam::new(Some(call.id.clone()), None))
        .await
        .unwrap();
    settle().await;
    let _connection = reconnect(&subc, &service);
    time::sleep(SERVICE_WAIT).await;
    assert!(service.state().calls.is_empty());
}

/// The connection ends while the call waits for room to be written: it has
/// passed every check, but nothing of it has left.
#[tokio::test(start_paused = true)]
async fn a_call_that_was_about_to_be_sent_goes_out_on_the_next_connection() {
    let service = FakeService::with_tools(&[("notes", "read")]);
    let (subc, connection) = connect(&service);
    let session = HostSession::open(&subc, "{}").await;
    let old = subc.connection();
    let places = old.tx.reserve_many(old.tx.capacity()).await.unwrap();
    let call = call(&session, "notes_read");
    settle().await;
    assert!(!call.is_finished());

    drop(connection);
    settle().await;
    assert!(old.is_closed());
    let _connection = reconnect(&subc, &service);
    call.await.unwrap().expect("the call is answered");
    assert_eq!(service.state().calls.len(), 1);
    drop(places);
}

#[tokio::test(start_paused = true)]
async fn a_call_waits_for_a_tool_whose_module_is_still_starting() {
    let service = FakeService::with_tools(&[("notes", "read")]);
    let (subc, connection) = connect(&service);
    let session = HostSession::open(&subc, "{}").await;
    drop(connection);
    settle().await;

    // The service is back before its modules are.
    let waiting = call(&session, "notes_read");
    service.state().complete = Some(false);
    service.change(&[]);
    let _connection = reconnect(&subc, &service);
    time::sleep(Duration::from_secs(20)).await;
    assert!(!waiting.is_finished());
    service.state().complete = Some(true);
    service.change(&[("notes", "read")]);
    waiting.await.unwrap().expect("the call is answered");

    // Now everything is there, so a name that is wrong is refused at once.
    let started = time::Instant::now();
    let error = error_of(call(&session, "notes_write").await.unwrap());
    assert_eq!(error.message, "unknown tool 'notes_write'");
    assert!(started.elapsed() < Duration::from_secs(1));
}

async fn close_provider_route(service: &FakeService, subc: &SubcClient) -> RouteHandle {
    let handle = subc.route_handle(service.state().next_channel, 1);
    subc.relay().drop_route(handle).await;
    subc.events
        .send(SubcEvent::RouteGoodbye { handle })
        .unwrap();
    handle
}

#[tokio::test(start_paused = true)]
async fn a_known_tool_waits_for_its_restarting_owner_even_if_another_module_claims_the_name() {
    use subc_control::CatalogState;

    let service = FakeService::with_tools(&[("notes", "read")]);
    service.state().complete = Some(true);
    let (subc, _connection) = connect(&service);
    let session =
        HostSession::open(&subc, r#"{"providers":{"other":{"namespace":"notes"}}}"#).await;
    assert_eq!(session.tools().await, ["notes_read"]);
    time::sleep(HOUR).await;

    let old = close_provider_route(&service, &subc).await;
    service.change_with_offline(&[], Some(("notes", CatalogState::Restarting)));
    former_poll_interval().await;
    assert!(session.tools().await.is_empty());

    let waiting = call(&session, "notes_read");
    settle().await;
    assert!(
        !waiting.is_finished(),
        "the closed route belongs to a restarting module"
    );
    let unknown = error_of(call(&session, "notes_never_listed").await.unwrap());
    assert_eq!(unknown.message, "unknown tool 'notes_never_listed'");

    service.change_with_offline(
        &[("other", "read")],
        Some(("notes", CatalogState::Restarting)),
    );
    former_poll_interval().await;
    settle().await;
    assert_eq!(session.tools().await, ["notes_read"]);
    let colliding_channel = service.state().next_channel;
    assert_ne!(colliding_channel, old.channel);

    let after_collision = call(&session, "notes_read");
    former_poll_interval().await;
    assert!(!waiting.is_finished());
    assert!(!after_collision.is_finished());
    assert!(
        service.state().calls.is_empty(),
        "the other module must not get either call"
    );

    service.change(&[("notes", "read"), ("other", "read")]);
    waiting.await.unwrap().expect("the original owner is back");
    after_collision
        .await
        .unwrap()
        .expect("the original owner is back");
    call(&session, "notes_read")
        .await
        .unwrap()
        .expect("a new call also goes to the restored owner");
    let state = service.state();
    assert_eq!(state.calls.len(), 3);
    assert!(state
        .calls
        .iter()
        .all(|(channel, _)| *channel == state.next_channel));
    assert_ne!(state.next_channel, colliding_channel);
}

#[tokio::test(start_paused = true)]
async fn a_remembered_tool_stops_waiting_for_a_retired_owner() {
    use subc_control::CatalogState;

    for offline in [
        Some(CatalogState::Disabled),
        Some(CatalogState::Stopped),
        None,
        Some(CatalogState::Running),
    ] {
        let service = FakeService::with_tools(&[("notes", "read")]);
        service.state().complete = Some(true);
        let (subc, _connection) = connect(&service);
        let session = HostSession::open(&subc, "{}").await;
        time::sleep(HOUR).await;
        close_provider_route(&service, &subc).await;
        service.change_with_offline(&[], Some(("notes", CatalogState::Restarting)));
        former_poll_interval().await;
        let waiting = call(&session, "notes_read");
        settle().await;
        assert!(!waiting.is_finished());

        // A running module that no longer lists the old tool also retires the name.
        service.change_with_offline(&[], offline.map(|state| ("notes", state)));
        former_poll_interval().await;
        assert_eq!(
            error_of(waiting.await.unwrap()).message,
            "unknown tool 'notes_read'"
        );
        let fresh = error_of(call(&session, "notes_read").await.unwrap());
        assert_eq!(fresh.message, "unknown tool 'notes_read'");
        assert!(service.state().calls.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn the_connection_and_the_tool_share_one_minute() {
    let service = FakeService::with_tools(&[("notes", "read")]);
    let (subc, connection) = connect(&service);
    let session = HostSession::open(&subc, "{}").await;
    drop(connection);
    settle().await;

    let started = time::Instant::now();
    let call = call(&session, "notes_read");
    time::sleep(Duration::from_secs(55)).await;
    // The service is back, but never gets to listing all its modules.
    service.state().complete = Some(false);
    service.change(&[]);
    let _connection = reconnect(&subc, &service);
    let error = error_of(call.await.unwrap());
    assert_not_sent_within_a_minute(&error, started);
    assert!(service.state().calls.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_late_second_attempt_gets_no_minute_of_its_own() {
    let service = FakeService::with_tools(&[("notes", "read")]);
    let (subc, connection) = connect(&service);
    let session = HostSession::open(&subc, "{}").await;
    // The first attempt has its route and waits for room to be written.
    let old = subc.connection();
    let places = old.tx.reserve_many(old.tx.capacity()).await.unwrap();
    let started = time::Instant::now();
    let call = call(&session, "notes_read");
    time::sleep(Duration::from_secs(5)).await;
    drop(connection);
    settle().await;
    assert!(old.is_closed());

    time::sleep_until(started + Duration::from_secs(55)).await;
    assert!(!call.is_finished());
    service.state().complete = Some(false);
    service.change(&[]);
    let _connection = reconnect(&subc, &service);
    let error = error_of(call.await.unwrap());
    assert_not_sent_within_a_minute(&error, started);
    assert!(service.state().calls.is_empty());
    drop(places);
}

/// The service lists what it has quickly and then stays unfinished, so a call
/// that begins long after the restart can't know either whether its tool exists.
#[tokio::test(start_paused = true)]
async fn an_unfinished_list_never_makes_a_tool_unknown() {
    let service = FakeService::with_tools(&[("notes", "read")]);
    service.state().complete = Some(false);
    let (subc, _connection) = connect(&service);
    let session = HostSession::open(&subc, "{}").await;
    time::sleep(SERVICE_WAIT / 2).await;
    for _ in 0..2 {
        let started = time::Instant::now();
        let error = error_of(call(&session, "notes_write").await.unwrap());
        assert_not_sent_within_a_minute(&error, started);
    }
}

#[tokio::test(start_paused = true)]
async fn a_cancel_ends_the_search_for_a_tool_at_once() {
    let service = FakeService::with_tools(&[("notes", "read")]);
    service.state().complete = Some(false);
    let (subc, _connection) = connect(&service);
    let session = HostSession::open(&subc, "{}").await;
    let peer = session.client.peer();
    let request = CallToolRequest::new(CallToolRequestParams::new("notes_write"));
    let call = peer
        .send_cancellable_request(
            ClientRequest::CallToolRequest(request),
            PeerRequestOptions::no_options(),
        )
        .await
        .unwrap();
    time::sleep(Duration::from_secs(5)).await;
    let id = call.id.clone();
    peer.notify_cancelled(CancelledNotificationParam::new(Some(id), None))
        .await
        .unwrap();
    settle().await;
    // The tool comes just after the cancel. A call that still looks would go out.
    service.state().complete = Some(true);
    service.change(&[("notes", "write")]);
    time::sleep(SERVICE_WAIT).await;
    assert_eq!(session.tools().await, ["notes_write"]);
    assert!(service.state().calls.is_empty());
}
