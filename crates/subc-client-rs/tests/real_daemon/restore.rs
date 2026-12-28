use super::*;
use subc_control::restore::*;

struct RestoreService {
    daemon: LiveDaemon,
    root: ShortSocketRoot,
}

impl Drop for RestoreService {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.root.0.join("keep-worker"));
    }
}

impl RestoreService {
    async fn start(id: &str, reserved: bool) -> Self {
        Self::start_with_worker(id, reserved, false).await
    }

    async fn start_with_worker(id: &str, reserved: bool, use_worker: bool) -> Self {
        let workspace = workspace_root();
        let daemon = ensure_binary(
            &workspace,
            &[
                "build",
                "--locked",
                "-p",
                "subc-core",
                "--bin",
                "ck-subc",
                "--features",
                "test-support",
                "--message-format=json",
            ],
        );
        let fixture = ensure_binary(
            &workspace,
            &[
                "build",
                "--locked",
                "-p",
                "subc-client-rs",
                "--example",
                "restore-module-fixture",
                "--message-format=json",
            ],
        );
        let root = create_short_socket_root();
        let runtime_dir = root.0.join("run");
        let config_dir = root.0.join("conf");
        let data = root.0.join("data");
        let home = root.0.join("home");
        for dir in [&runtime_dir, &config_dir.join("cortexkit"), &data, &home] {
            fs::create_dir_all(dir).unwrap();
        }
        let mut modules = json!({id: {"program": fixture, "args": [], "enabled": true,
            "reserved": reserved, "env": {"RESTORE_MODULE_FIXTURE": root.0}}});
        if id == "engram" {
            fs::write(root.0.join("backup.json"), backup().to_string()).unwrap();
        } else if use_worker {
            let backup_root = root.0.join("backup-module");
            fs::create_dir(&backup_root).unwrap();
            fs::write(backup_root.join("backup.json"), backup().to_string()).unwrap();
            modules["engram"] = json!({"program": fixture, "args": [], "enabled": true,
                "reserved": true, "env": {"RESTORE_MODULE_FIXTURE": backup_root}});
        }
        fs::write(
            config_dir.join("cortexkit/subc.jsonc"),
            json!({"version": 1, "modules": modules}).to_string(),
        )
        .unwrap();
        let answer_script = root.0.join("answers");
        fs::write(&answer_script, "approve\n".repeat(16)).unwrap();
        let connection_file = runtime_dir.join("subc-connection.json");
        let daemon = cortexkit_test_support::ckdev_binary(&daemon);
        let daemon = if use_worker {
            let staged = root.0.join(daemon.file_name().unwrap());
            // The build fixtures are already separate copies. Link them into
            // one directory without leaving a writable fd across a concurrent fork.
            stage_executable(&daemon, &staged);
            let worker = root.0.join(format!("ck{}", std::env::consts::EXE_SUFFIX));
            stage_executable(&fixture, &worker);
            fs::write(root.0.join("keep-worker"), b"yes").unwrap();
            staged
        } else {
            daemon
        };
        let mut command = cortexkit_test_support::dev_command(daemon);
        command
            .arg("--config-store-root")
            .arg(root.0.join("store"))
            .env_remove(subc_protocol::SUBC_MODULE_ID_ENV)
            .env_remove(subc_protocol::SUBC_LAUNCH_NONCE_ENV)
            .env_remove(subc_client_rs::launch_nonce::LAUNCH_NONCE_FD_ENV)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("LOCALAPPDATA", &data)
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("XDG_CONFIG_HOME", &config_dir)
            .env("XDG_DATA_HOME", &data)
            .env("SUBC_CONNECTION_FILE", &connection_file)
            .env("SUBC_TEST_CONFIG_GATE", "1")
            .env("SUBC_TEST_OPERATOR_SCRIPT", &answer_script)
            .env("RESTORE_MODULE_FIXTURE", &root.0)
            .env("SUBC_PORT", "0")
            .env("SUBC_CGROUP_PLACEMENT", "disabled")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(root.0.join("daemon.log")).unwrap());
        let child = crate::spawn_when_free(&mut command);
        let daemon = LiveDaemon {
            child,
            runtime_dir,
            config_dir,
            connection_file,
        };
        wait_for_connection_file(&daemon.connection_file, START_TIMEOUT).await;
        Self { daemon, root }
    }

    async fn consumer(&self) -> SubcConsumer {
        SubcConsumer::connect_local(&self.daemon.connection_file, fast_consumer_options())
            .await
            .unwrap()
    }

    async fn begin(&self, consumer: &SubcConsumer) -> RestoreBeginReply {
        let machine = wait_for_file(&self.root.0.join("machine-id")).await;
        let backup_root = self.root.0.join("backup-module");
        if backup_root.is_dir() {
            wait_for_file(&backup_root.join("machine-id")).await;
        }
        let plan = plan::Plan::from_value(json!({
            "schema":"cortexkit.restore-plan/v1", "here":{"machine_id":machine},
            "backup":backup(),
            "modules":[], "future_plan_member":{"kept":true}
        }))
        .unwrap();
        let facts = consumer
            .restore_source(&RestoreSourceRequest::new(plan.backup.clone()))
            .await
            .unwrap();
        assert_eq!(facts, RestoreSourceReply::new(false, None, false));
        consumer
            .restore_begin(&RestoreBeginRequest::new(plan))
            .await
            .unwrap()
    }

    fn send(&self, request: Value) {
        fs::write(self.root.0.join("request.tmp"), request.to_string()).unwrap();
        fs::rename(
            self.root.0.join("request.tmp"),
            self.root.0.join("request.json"),
        )
        .unwrap();
    }

    async fn receive(&self, file: &str) -> Value {
        serde_json::from_str(&wait_for_file(&self.root.0.join(file)).await).unwrap()
    }
}

fn backup() -> Value {
    json!({"account_id":"01JTESTACCT00000000000000Q", "device":"0d".repeat(16),
        "manifest_id":"fixture-backup", "commit_hash":"a".repeat(64), "made_at_ms":1})
}

fn stage_executable(from: &Path, to: &Path) {
    if fs::hard_link(from, to).is_err() {
        fs::copy(from, to).unwrap();
    }
}

#[tokio::test]
async fn registered_restore_status() {
    let service = RestoreService::start("callosum", true).await;
    service.send(json!({"op":RESTORE_STATUS}));
    assert_eq!(service.receive("reply.json").await, json!({"recent":[]}));
}

#[tokio::test]
async fn registered_restore_todo() {
    let service = RestoreService::start_with_worker("callosum", true, true).await;
    let consumer = service.consumer().await;
    let run = service.begin(&consumer).await.run;
    wait_for_file(&service.root.0.join("todo-added")).await;
    service.send(json!({"op":RESTORE_TODO}));
    assert_eq!(
        service.receive("reply.json").await,
        json!({"op":RESTORE_TODO})
    );
    let status: RestoreStatus =
        serde_json::from_value(consumer.restore_status().await.unwrap()).unwrap();
    let rows = status.todo.unwrap().rows;
    assert_eq!(status.run.unwrap().run, run);
    assert!(rows
        .iter()
        .any(|row| row.id == "review-settings" && row.done));
    assert!(rows
        .iter()
        .any(|row| row.id == "review-other-settings" && !row.done));
}

#[tokio::test]
async fn registered_restore_watch() {
    let service = RestoreService::start("callosum", true).await;
    service.send(json!({"op":RESTORE_WATCH}));
    assert_eq!(
        service.receive("reply.json").await,
        json!({"status":{"recent":[]}})
    );
}

#[tokio::test]
async fn registered_restore_run_preserves_unknown_member() {
    let service = RestoreService::start("engram", true).await;
    let consumer = service.consumer().await;
    let confirmed = service.begin(&consumer).await;
    service.send(json!({"op":RESTORE_RUN,"run":confirmed.run}));
    let reply = service.receive("reply.json").await;
    assert_eq!(reply["op"], RESTORE_RUN);
    assert_eq!(reply["state"], "running");
    assert_eq!(reply["plan_sha256"], confirmed.plan_sha256);
    assert_eq!(reply["plan"]["future_plan_member"], json!({"kept":true}));
}

#[tokio::test]
async fn registered_restore_backup_ready() {
    let service = RestoreService::start("engram", true).await;
    let consumer = service.consumer().await;
    let run = service.begin(&consumer).await.run;
    service.send(json!({"op":RESTORE_BACKUP_READY,"run":run}));
    assert_eq!(service.receive("reply.json").await, Value::Null);
}

#[tokio::test]
async fn registered_restore_refusal_preserves_the_daemons_code_and_message() {
    let service = RestoreService::start("ordinary", false).await;
    service.send(json!({"op":RESTORE_STATUS}));
    assert_eq!(
        service.receive("reply.json").await,
        json!({
            "code":"restore_sender_not_allowed", "message":"This connection can't make that restore request.",
            "detail":null,
        })
    );
}
