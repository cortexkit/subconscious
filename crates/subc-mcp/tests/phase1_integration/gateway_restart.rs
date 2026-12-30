//! An app keeps its connection while the gateway's process is replaced.

use super::*;
use rmcp::model::{ServerNotification, SubscriptionFilter};

/// Kills the gateway, as a restart of the service can end it too.
async fn kill(module: &mut Child) {
    module.start_kill().unwrap();
    module.wait().await.unwrap();
}

/// Starts the gateway again, where the harness called `label` started it.
fn start_again(server: &TestServer, label: &str) -> Child {
    spawn_module(
        &server.daemon.connection_file_path,
        &server
            .daemon
            .temp_dir
            .join(format!("{label}-subc-mcp.json")),
        &server.daemon.temp_dir.join(format!("{label}-xdg-config")),
    )
}

#[tokio::test]
async fn mcp_gateway_restart_keeps_the_app_and_sends_its_waiting_call() {
    let label = "mcp-gateway-restart";
    let mut harness = McpHarness::start(label, &[]).await;
    let changes = harness.client_handler.tool_list_changed_count.clone();
    let before = changes.load(Ordering::SeqCst);

    kill(&mut harness.module).await;
    let peer = harness.client.peer().clone();
    let send = || {
        let peer = peer.clone();
        tokio::spawn(async move {
            let mut args = JsonObject::new();
            args.insert("value".to_owned(), json!("hello"));
            peer.call_tool(CallToolRequestParams::new("fake-aft_fake_read").with_arguments(args))
                .await
        })
    };
    let mut call = send();
    sleep(Duration::from_secs(1)).await;
    if call.is_finished() {
        // This call still went out on the old connection. The next one can't.
        let early = call.await.unwrap();
        assert!(early.is_err(), "{early:?}");
        call = send();
        sleep(Duration::from_secs(1)).await;
    }
    assert!(!call.is_finished(), "the call waits for the gateway");
    harness.module = start_again(&harness.server, label);
    let result = timeout(Duration::from_secs(60), call)
        .await
        .expect("the call ends within its minute")
        .unwrap()
        .expect("the call goes out on the new connection");
    assert_eq!(
        result_text(&result),
        "fake-aft tool fake_read called with {\"value\":\"hello\"}"
    );
    wait_for_atomic_at_least(&changes, before + 1, "tools/list_changed").await;
    assert!(harness.shim.child.try_wait().unwrap().is_none());

    harness.shutdown().await;
}

#[tokio::test]
async fn mcp_2026_gateway_restart_ends_the_open_call_and_keeps_the_subscription() {
    let label = "mcp-2026-gateway-restart";
    let mut harness = mcp_2026::start_2026(label, &[]).await;
    let peer = harness.client.as_ref().unwrap().peer().clone();
    let mut subscription = peer
        .listen(SubscriptionFilter::builder().tools_list_changed().build())
        .await
        .unwrap();
    let tool = harness.provider.exposed_tool_name();
    let call = |tool: &str| {
        let (peer, call) = (peer.clone(), CallToolRequestParams::new(tool.to_owned()));
        tokio::spawn(async move { peer.call_tool(call).await })
    };
    let open = call(&tool);
    harness.provider.wait_route_request().await;

    kill(&mut harness.module).await;
    let error = timeout(READ_TIMEOUT, open)
        .await
        .expect("the open call ends with the gateway")
        .unwrap()
        .unwrap_err();
    let ServiceError::McpError(error) = error else {
        panic!("expected an MCP error, got {error:?}");
    };
    assert!(error.message.contains("may have run"), "{error:?}");

    // The scripted module ends with its route, so it restarts, too.
    let daemon = &harness._server.daemon.connection_file_path;
    harness.provider = ScriptedProvider::start(daemon, "raw", "probe").await;
    harness.module = start_again(&harness._server, label);
    let change = timeout(Duration::from_secs(60), subscription.next())
        .await
        .expect("the subscription goes on")
        .unwrap()
        .expect("the stream stays open");
    assert!(
        matches!(change, ServerNotification::ToolListChangedNotification(_)),
        "{change:?}"
    );
    let next = call(&tool);
    let request = harness.provider.wait_route_request().await;
    let result = json!({ "content": [{ "type": "text", "text": "after" }], "isError": false });
    harness.provider.send_route_response(&request, result).await;
    assert_eq!(result_text(&next.await.unwrap().unwrap()), "after");

    drop(subscription);
    harness.shutdown().await;
}
