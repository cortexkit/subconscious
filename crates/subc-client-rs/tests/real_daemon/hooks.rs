use super::*;
use subc_client_rs::{HookEntry, ModuleHooks};

struct SilentHandler;

#[async_trait]
impl ModuleHandler for SilentHandler {
    async fn handle(&self, _ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Response(body)
    }
}

/// A module declares its part in chats with the SDK, and another program reads
/// it with the SDK from the running daemon.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hooks_declared_by_a_module_are_read_from_the_catalog() {
    let harness = binary_replies::BinaryHarness::start().await;
    let hooks = ModuleHooks::new(vec![
        HookEntry::pre_user(&["replace"])
            .and_then(|entry| entry.with_on_unavailable("pass"))
            .unwrap(),
        HookEntry::pre_tool("validate")
            .and_then(|entry| entry.with_tools(&["write", "bash"]))
            .unwrap(),
    ])
    .unwrap();
    let mut serving = Vec::new();
    for (module_id, hooks) in [
        ("subc-client-rs-hooks", Some(hooks.clone())),
        ("subc-client-rs-no-hooks", None),
    ] {
        let (_, task) = spawn_inline_module_with_handler(
            &harness.daemon.connection_file,
            ModuleManifest::builder(module_id, "1.0.0")
                .hooks(hooks)
                .build(),
            SilentHandler,
        )
        .await;
        serving.push(task);
        wait_for_catalog_module(&harness.daemon.connection_file, module_id, START_TIMEOUT).await;
    }
    let consumer = harness.consumer().await;
    let catalog = consumer.catalog_list().await.unwrap();
    let read = |module_id: &str| {
        let entry = catalog
            .modules
            .iter()
            .find(|entry| entry.module_id == module_id);
        entry.unwrap().hooks.clone()
    };
    assert_eq!(read("subc-client-rs-hooks"), Some(hooks));
    assert_eq!(read("subc-client-rs-no-hooks"), None);
    consumer.close().await;
    harness.stop().await;
    for task in serving {
        assert!(task.await.unwrap().is_ok());
    }
}
