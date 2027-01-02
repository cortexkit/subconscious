use super::*;
use crate::{
    supervise::{
        HealthConfig, ModuleSpec, RestartPolicy, SupervisedModule, Supervisor, SupervisorHandle,
    },
    update_runs, ForwardingTable, Registry,
};
use std::{fs, path::Path, sync::atomic::AtomicBool};
use subc_control::{ModuleProtocol, SupervisorHealthStatus as Health};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

static NOW: AtomicU64 = AtomicU64::new(0);

fn service(root: &Path) -> Arc<crate::updates::Updates> {
    let updates = crate::updates::Updates::new(None, None, || NOW.load(Ordering::Relaxed));
    updates.read_app_records_in(root.to_path_buf());
    updates
}

fn finished_run(root: &Path, id: &str, ended: u64, baseline: Option<&[&str]>) {
    let start = json!({"type":"start", "at_ms":ended - 1000, "plan_digest":"12".repeat(32)});
    let mut end = json!({"type":"end", "at_ms":ended, "upgrade":{"result":"updated", "worse":[]}});
    if let Some(baseline) = baseline {
        end["upgrade"]["well_before"] = json!(baseline);
    }
    fs::write(update_runs::file(root, id), format!("{start}\n{end}\n")).unwrap();
}

async fn probe(
    supervisor: &Supervisor,
    id: &str,
    failing: bool,
) -> (
    SupervisedModule,
    Arc<AtomicBool>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/health", listener.local_addr().unwrap());
    let failing = Arc::new(AtomicBool::new(failing));
    let current = Arc::clone(&failing);
    let server = tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let mut request = vec![0; 1024];
            let _ = client.read(&mut request).await;
            let code = if current.load(Ordering::Relaxed) {
                "503 Unavailable"
            } else {
                "200 OK"
            };
            let _ = client
                .write_all(format!("HTTP/1.1 {code}\r\nContent-Length: 0\r\n\r\n").as_bytes())
                .await;
        }
    });
    let module = supervisor
        .supervise_configured_with_health(
            ModuleSpec {
                script: None,
                module_id: id.into(),
                program: "/bin/sleep".into(),
                args: vec!["120".into()],
                env: vec![],
                reserved: false,
                reserved_prefixes: vec![],
                protocol: ModuleProtocol::None,
                overlap: Default::default(),
                carry_containment: false,
            },
            true,
            HealthConfig {
                http: Some(url),
                cadence: Duration::from_millis(50),
                ..Default::default()
            },
            Some(0),
            RestartPolicy::default(),
        )
        .unwrap();
    (module, failing, server)
}

async fn wait_for_health(module: &SupervisedModule, expected: Health) {
    time::timeout(Duration::from_secs(5), async {
        while module.status().unwrap().health.status != expected {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{} did not reach {expected:?}", module.module_id()));
}

fn assert_worse(status: &Value, ids: &[&str]) {
    for apply in [&status["apply"], &status["report"]["apply"]] {
        assert_eq!(apply["worse"], json!(ids));
        assert!(apply.get("well_before").is_none());
    }
}

async fn read(handler: &ControlHandler, ctx: &RouteCtx, op: &str) -> Value {
    let responses = request(handler, ctx, 4, json!({"op":op})).await;
    assert_eq!(responses[0].header.ty, FrameType::Response);
    serde_json::from_slice(&responses[0].body).unwrap()
}

#[tokio::test]
async fn updates_and_computer_follow_late_failures_and_recovery_only_inside_the_window() {
    let root = ScratchDir::new("updates-worse");
    fs::create_dir(update_runs::folder(&root)).unwrap();
    let registry = Arc::new(Registry::default());
    let forwarding = Arc::new(ForwardingTable::default());
    let handle = SupervisorHandle::new();
    let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::default())
        .with_handle(handle.clone());
    let (module, failing, probe_task) = probe(&supervisor, "example", false).await;
    let (old, _, old_task) = probe(&supervisor, "already-ill", true).await;
    let (stopped, _, stop_task) = probe(&supervisor, "person-stopped", false).await;
    wait_for_health(&module, Health::Ok).await;
    wait_for_health(&old, Health::Failing).await;
    wait_for_health(&stopped, Health::Ok).await;

    let updates = service(&root);
    let report = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../vectors/updates-v1/ck-mixed.json"
    )))
    .unwrap();
    updates.set_test_report(report).await;
    let handler = Arc::new(
        ControlHandler::with_forwarding(registry.clone(), forwarding)
            .with_supervisor(handle.clone())
            .with_updates(updates.clone()),
    );
    let monitor = handler.spawn_observed_health_monitor();
    let ended = crate::clock::wall_now_ms();
    let id = update_runs::next_id(None, chrono::Utc::now()).unwrap();
    NOW.store(ended, Ordering::Relaxed);
    finished_run(&root, &id, ended, Some(&["example", "person-stopped"]));
    let (ctx, mut rx) = connection(1, 8);
    assert_worse(&read(&handler, &ctx, "updates.status").await, &[]);
    watch(&handler, &ctx, 8).await;
    assert_worse(&event(&mut rx, 8).await, &[]);

    stopped.stop().await.unwrap();
    NOW.store(ended + 3 * 60_000, Ordering::Relaxed);
    failing.store(true, Ordering::Relaxed);
    wait_for_health(&module, Health::Failing).await;
    // Nothing reads the run while the waiting update watcher learns of the failure.
    time::pause();
    time::advance(crate::supervise::observed_health::PERIOD).await;
    assert_worse(&event(&mut rx, 8).await, &["example"]);
    time::resume();
    updates.refresh_followed_health().await;
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert_worse(&read(&handler, &ctx, "updates.status").await, &["example"]);
    assert_worse(
        &read(&handler, &ctx, "computer.read").await["updates"],
        &["example"],
    );

    let (computer, mut computer_rx) = connection(2, 8);
    assert!(
        request(&handler, &computer, 9, json!({"op":"computer.watch"}))
            .await
            .is_empty()
    );
    assert_worse(&event(&mut computer_rx, 9).await["updates"], &["example"]);
    NOW.store(ended + 4 * 60_000, Ordering::Relaxed);
    failing.store(false, Ordering::Relaxed);
    wait_for_health(&module, Health::Ok).await;
    time::pause();
    time::advance(Duration::from_secs(2)).await;
    assert_worse(&event(&mut computer_rx, 9).await["updates"], &[]);
    time::resume();
    assert_worse(&event(&mut rx, 8).await, &[]);
    assert_worse(&read(&handler, &ctx, "updates.status").await, &[]);
    NOW.store(ended + 10 * 60_000, Ordering::Relaxed);
    failing.store(true, Ordering::Relaxed);
    wait_for_health(&module, Health::Failing).await;
    assert_worse(&read(&handler, &ctx, "updates.status").await, &["example"]);
    assert_worse(&event(&mut rx, 8).await, &["example"]);
    time::pause();
    time::advance(Duration::from_secs(2)).await;
    assert_worse(&event(&mut computer_rx, 9).await["updates"], &["example"]);
    time::resume();
    assert!(handler.cancel_updates_subscription(computer.connection_id, 9));
    NOW.store(ended + 10 * 60_000 + 1, Ordering::Relaxed);
    failing.store(false, Ordering::Relaxed);
    wait_for_health(&module, Health::Ok).await;
    updates.refresh_followed_health().await;
    assert_worse(&read(&handler, &ctx, "updates.status").await, &["example"]);
    assert_worse(
        &read(&handler, &ctx, "computer.read").await["updates"],
        &["example"],
    );
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    let restarted = ControlHandler::new(registry).with_updates(service(&root));
    restarted.updates.follow_supervised_health(handle);
    assert_eq!(
        read(&restarted, &ctx, "updates.status").await["apply"]["worse"],
        json!([])
    );
    let newer = update_runs::next_id(Some(&id), chrono::Utc::now()).unwrap();
    let now = NOW.load(Ordering::Relaxed);
    let end =
        json!({"type":"end", "at_ms":now, "upgrade":{"result":"updated", "worse":["already-ill"]}});
    fs::write(update_runs::file(&root, &newer), format!("{end}\n")).unwrap();
    assert_worse(
        &read(&handler, &ctx, "updates.status").await,
        &["already-ill"],
    );
    assert_worse(&event(&mut rx, 8).await, &["already-ill"]);
    assert!(handler.cancel_updates_subscription(ctx.connection_id, 8));
    monitor.abort();
    module.stop().await.unwrap();
    old.stop().await.unwrap();
    for task in [probe_task, old_task, stop_task] {
        task.abort();
    }
}
