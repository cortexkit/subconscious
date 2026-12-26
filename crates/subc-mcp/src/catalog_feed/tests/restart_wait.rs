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
