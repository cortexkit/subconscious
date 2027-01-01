use super::*;

fn request(op: &str, module_id: &str, corr: u64) -> Frame {
    body_frame(corr, json!({"op": op, "module_id": module_id}))
}

fn body_frame(corr: u64, body: Value) -> Frame {
    Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap()
}

async fn refuses_module_like_stderr_tail(op: &str) {
    let root = ScratchDir::new("service-log-reader-refusal");
    let handler = ControlHandler::default().with_service_log(root.path(), "test".into());
    let (ctx, mut sink) = route_ctx(ConnectionId::new(1));
    hello_via_sink(
        &handler,
        &ctx,
        &mut sink,
        hello_frame("read-fixture", PROTOCOL_VERSION, 1),
    )
    .await;
    let baseline = handler
        .handle_control_frame(
            &ctx,
            request(ops::SUPERVISOR_STDERR_TAIL, "read-fixture", 2),
        )
        .await
        .unwrap();
    assert_eq!(
        parse_error(&baseline[0])["code"],
        "unsupported_control_frame"
    );
    for (id, corr) in [("read-fixture", 3), ("subc", 4)] {
        let tested = handler
            .handle_control_frame(&ctx, request(op, id, corr))
            .await
            .unwrap();
        assert_eq!(tested[0].header.ty, FrameType::Error);
        assert_eq!(tested[0].body, baseline[0].body);
    }
}

#[tokio::test]
async fn supervisor_reads_processes_refuses_registered_module() {
    refuses_module_like_stderr_tail(ops::SUPERVISOR_PROCESSES).await;
}

#[tokio::test]
async fn supervisor_reads_logs_refuses_registered_module() {
    refuses_module_like_stderr_tail(ops::SUPERVISOR_LOGS).await;
}

#[tokio::test]
async fn supervisor_reads_logs_subscribe_refuses_registered_module() {
    refuses_module_like_stderr_tail(ops::SUPERVISOR_LOGS_SUBSCRIBE).await;
}

#[test]
fn supervisor_reads_service_id_is_reserved_in_hello() {
    let registry = Arc::new(Registry::default());
    let handler = ControlHandler::new(registry.clone());
    let refused = handler
        .handle_control(
            ConnectionId::new(1),
            hello_frame("subc", PROTOCOL_VERSION, 1),
        )
        .unwrap();
    assert_eq!(parse_error(&refused[0])["code"], "invalid_module_id");
    assert!(registry.get_module("subc").unwrap().is_none());
    let accepted = handler
        .handle_control(
            ConnectionId::new(2),
            hello_frame("subc-helper", PROTOCOL_VERSION, 2),
        )
        .unwrap();
    assert_eq!(accepted[0].header.ty, FrameType::HelloAck);
}

#[tokio::test]
async fn supervisor_reads_service_stream_never_logs_slow_writes() {
    let root = ScratchDir::new("service-log-slow-writer");
    let handler = ControlHandler::default().with_service_log(root.path(), "test".into());
    let (ctx, mut replies) = route_ctx(ConnectionId::new(1));
    assert!(handler
        .handle_control_frame(&ctx, request(ops::SUPERVISOR_LOGS_SUBSCRIBE, "subc", 1))
        .await
        .unwrap()
        .is_empty());
    let mut snapshot = tokio::time::timeout(Duration::from_secs(5), replies.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.frame.header.ty, FrameType::StreamData);
    assert!(handler.cancel_log_subscription(ctx.connection_id, 1));
    // A real stall isn't needed: the writer measures how long the frame was queued.
    snapshot.enqueued_at = std::time::Instant::now() - Duration::from_secs(2);
    let (tx, rx) = mpsc::channel(1);
    tx.send(snapshot).await.unwrap();
    drop(tx);
    let (logs, _capture) = crate::router::test_log::log_capture(tracing::Level::TRACE);
    let (writer, mut reader) = tokio::io::duplex(8192);
    crate::server::drain_writer(writer, rx).await.unwrap();
    let frame = crate::read_frame(&mut reader).await.unwrap().unwrap();
    assert_eq!(frame.header.corr, 1);
    let captured = crate::router::test_log::captured_logs(&logs);
    assert!(captured.is_empty(), "writing the log fed it: {captured}");
}

#[cfg(unix)]
mod live {
    use super::*;
    use std::{fs, net::SocketAddr, path::Path};
    use tokio::net::{TcpListener, TcpStream};

    const MODULE: &str = "reed-reader";
    const OFF: &str = "reed-off";
    const INCARNATION: &str = "reed-fixture-daemon";
    const CHILD_ROOT: &str = "SUBC_SUPERVISOR_READS_TEST_ROOT";

    fn child_root(test: &str) -> Option<PathBuf> {
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            let root = PathBuf::from(root);
            assert_eq!(
                PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()),
                root.join("data")
            );
            return Some(root);
        }
        let scratch = ScratchDir::new("supervisor-reads");
        let name = format!("control::tests::supervisor_reads_tests::live::{test}");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(CHILD_ROOT, scratch.path())
            .env("HOME", scratch.path())
            .env("XDG_DATA_HOME", scratch.join("data"))
            .env("XDG_CONFIG_HOME", scratch.join("config"))
            .env("XDG_RUNTIME_DIR", scratch.join("runtime"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{name}:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        None
    }

    struct Rig {
        address: SocketAddr,
        info: subc_transport::ConnectionInfo,
        server: tokio::task::JoinHandle<()>,
        #[cfg(target_os = "linux")]
        handler: Arc<ControlHandler>,
        supervisor: Supervisor,
        handle: SupervisorHandle,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    impl Rig {
        async fn start(root: &Path) -> Self {
            Self::with_incarnation(root, INCARNATION).await
        }

        async fn with_incarnation(root: &Path, incarnation: &str) -> Self {
            let registry = Arc::new(Registry::default());
            let forwarding = Arc::new(ForwardingTable::default());
            let handle = SupervisorHandle::new();
            let supervisor =
                Supervisor::new_for_test(registry.clone(), RestartPolicy::new(0, Duration::ZERO))
                    .with_handle(handle.clone())
                    .with_daemon_incarnation(INCARNATION.into())
                    .with_forwarding(forwarding.clone())
                    .with_health_config(crate::supervise::HealthConfig {
                        cadence: Duration::from_millis(100),
                        ..Default::default()
                    })
                    .with_capture_logs_dir(root.join("capture"))
                    .with_terminal_journal(root.join("terminals.jsonl"), INCARNATION.to_owned());
            let handler = Arc::new(
                ControlHandler::with_forwarding(registry, forwarding)
                    .with_daemon_version("fixture-version".into())
                    .with_supervisor(handle.clone())
                    .with_service_log(root, incarnation.to_owned())
                    .with_activity_ledger(root, INCARNATION.into()),
            );
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let info = subc_transport::ConnectionInfo {
                schema: subc_transport::SCHEMA_VERSION,
                wire_version: Some(PROTOCOL_VERSION),
                endpoints: vec![subc_transport::Endpoint {
                    host: address.ip().to_string(),
                    port: address.port(),
                }],
                key: subc_transport::generate_key().unwrap(),
                daemon_id: subc_transport::generate_daemon_id().unwrap(),
                pid: std::process::id(),
                daemon_ver: "fixture-version".into(),
            };
            let router = Arc::new(Router::with_control_handler(handler.clone()));
            let auth =
                crate::server::ServerAuth::new(info.key.clone(), info.daemon_id, &info.daemon_ver);
            let server = tokio::spawn(async move {
                crate::server::serve_listener(listener, router, auth)
                    .await
                    .unwrap();
            });
            Self {
                address,
                info,
                server,
                #[cfg(target_os = "linux")]
                handler,
                supervisor,
                handle,
            }
        }

        fn launch(
            &self,
            module_id: &str,
            script: &str,
            enabled: bool,
        ) -> crate::supervise::SupervisedModule {
            self.launch_protocol(module_id, script, enabled, ModuleProtocol::None)
        }

        fn launch_protocol(
            &self,
            module_id: &str,
            script: &str,
            enabled: bool,
            protocol: ModuleProtocol,
        ) -> crate::supervise::SupervisedModule {
            self.supervisor
                .supervise_configured(
                    ModuleSpec {
                        script: None,
                        carry_containment: false,
                        module_id: module_id.into(),
                        program: "/bin/sh".into(),
                        args: vec!["-c".into(), script.into()],
                        env: Vec::new(),
                        reserved: false,
                        reserved_prefixes: Vec::new(),
                        protocol,
                        overlap: Default::default(),
                    },
                    enabled,
                )
                .unwrap()
        }

        async fn connect(&self) -> TcpStream {
            let mut socket = TcpStream::connect(self.address).await.unwrap();
            subc_transport::authenticate_client(&mut socket, &self.info, Duration::from_secs(5))
                .await
                .unwrap();
            socket
        }
    }

    async fn receive(socket: &mut TcpStream) -> Frame {
        tokio::time::timeout(Duration::from_secs(10), crate::read_frame(socket))
            .await
            .expect("read reply timed out")
            .unwrap()
            .unwrap()
    }

    async fn send(socket: &mut TcpStream, frame: &Frame) {
        crate::write_frame(socket, frame).await.unwrap();
    }

    fn decoded(frame: &Frame) -> Value {
        serde_json::from_slice(&frame.body).unwrap()
    }

    async fn call(socket: &mut TcpStream, frame: Frame, ty: FrameType) -> Frame {
        send(socket, &frame).await;
        let reply = receive(socket).await;
        assert_eq!(reply.header.corr, frame.header.corr);
        assert_eq!(reply.header.ty, ty, "{}", decoded(&reply));
        reply
    }

    fn write_logs(module: &crate::supervise::SupervisedModule) -> PathBuf {
        let path = module.log_dirs().module_logs;
        assert!(path.starts_with(PathBuf::from(std::env::var_os(CHILD_ROOT).unwrap())));
        fs::create_dir_all(&path).unwrap();
        let path = path.join(format!("{}.2026-11-02.log", module.module_id()));
        fs::write(
            &path,
            format!(
                "2026-11-02T00:00:00Z WARN reed-reader timeout older\n\
             2026-11-02T00:00:01Z WARN reed-reader unrelated warning\n\
             2026-11-02T00:00:02Z INFO reed-reader timeout info\n\
             2026-11-02T00:00:03Z WARN reed-reader Timeout {}\n",
                "x".repeat(4096)
            ),
        )
        .unwrap();
        path
    }

    #[tokio::test]
    async fn supervisor_reads_service_logs_merge_and_page_until_service_replacement() {
        let Some(root) =
            child_root("supervisor_reads_service_logs_merge_and_page_until_service_replacement")
        else {
            return;
        };
        let logs = root.join("logs");
        fs::create_dir(&logs).unwrap();
        for (path, line) in [
            (logs.join("subc.log"), "2026-11-02T00:00:00Z WARN subc legacy warning\n"),
            (logs.join("subc.2026-11-02.log.1"), "2026-11-02T00:00:01Z WARN subc rolled warning\n"),
            (root.join("subc.log"), "2026-11-02T00:00:02Z WARN subc redirected warning\n"),
            (logs.join("subc.2026-11-02.log"), "2026-11-02T00:00:03Z WARN subc newest warning\n2026-11-02T00:00:04Z INFO subc not a warning level\n"),
            (logs.join("subc.stderr.log"), "2026-11-02T00:00:05Z WARN subc wrong file warning\n"),
        ] {
            fs::write(path, line).unwrap();
        }
        let rig = Rig::start(&root).await;
        let mut client = rig.connect().await;
        let mut query = json!({"op":"supervisor.logs","module_id":"subc","levels":["warn"],"text":"WARNING","limit":2});
        let page = decoded(
            &call(
                &mut client,
                body_frame(1, query.clone()),
                FrameType::Response,
            )
            .await,
        );
        assert_eq!(
            page["lines"],
            json!([
                {"at_ms":1793577602000u64,"level":"warn","source":"stderr","text":"redirected warning"},
                {"at_ms":1793577603000u64,"level":"warn","source":"log","text":"newest warning"}
            ])
        );
        query["before"] = page["before"].clone();
        assert!(query["before"].is_string());
        let older = decoded(
            &call(
                &mut client,
                body_frame(2, query.clone()),
                FrameType::Response,
            )
            .await,
        );
        assert_eq!(older["lines"][0]["text"], "legacy warning");
        assert_eq!(older["lines"][1]["text"], "rolled warning");
        assert!(older.get("before").is_none());
        drop(client);
        drop(rig);

        let replacement = Rig::with_incarnation(&root, "new-service").await;
        let mut client = replacement.connect().await;
        let stale = call(&mut client, body_frame(3, query), FrameType::Error).await;
        assert_eq!(decoded(&stale)["code"], "log_cursor_stale");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn supervisor_reads_service_log_subscription_stays_quiet_at_trace() {
        let Some(root) =
            child_root("supervisor_reads_service_log_subscription_stays_quiet_at_trace")
        else {
            return;
        };
        let logs = root.join("logs");
        fs::create_dir(&logs).unwrap();
        let path = logs.join("subc.2026-11-02.log");
        let file = fs::File::create(&path).unwrap();
        tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_max_level(tracing::Level::TRACE)
                .with_writer(std::sync::Mutex::new(file))
                .finish(),
        )
        .unwrap();
        let rig = Rig::start(&root).await;
        let mut client = rig.connect().await;
        let snapshot = call(
            &mut client,
            request(ops::SUPERVISOR_LOGS_SUBSCRIBE, "subc", 1),
            FrameType::StreamData,
        )
        .await;
        assert_eq!(decoded(&snapshot)["event"], "snapshot");

        // Make sure this is a working feed and the logging subscriber really writes to it.
        tracing::trace!("a new service log line");
        let line = decoded(&receive(&mut client).await);
        assert_eq!(line["event"], "line");
        assert!(line["line"]["text"]
            .as_str()
            .unwrap()
            .contains("a new service log line"));
        let quiet_at = fs::metadata(&path).unwrap().len();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), crate::read_frame(&mut client))
                .await
                .is_err(),
            "an idle stream sent another frame"
        );
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            quiet_at,
            "the open feed grew the service log"
        );
        fs::rename(&path, path.with_extension("log.1")).unwrap();
        fs::write(path, "2026-11-02T00:00:00Z INFO subc after rollover\n").unwrap();
        let next = decoded(&receive(&mut client).await);
        assert_eq!(next["line"]["text"], "after rollover");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn supervisor_reads_live_processes() {
        let Some(root) = child_root("supervisor_reads_live_processes") else {
            return;
        };
        let rig = Rig::start(&root).await;
        let module = rig.launch(MODULE, "sleep 60 & wait", true);
        let off = rig.launch(OFF, "exit 0", false);
        let mut client = rig.connect().await;
        let deadline = Instant::now() + Duration::from_secs(10);
        let body = loop {
            let frame = request(ops::SUPERVISOR_PROCESSES, MODULE, 1);
            send(&mut client, &frame).await;
            let reply = receive(&mut client).await;
            let body = decoded(&reply);
            // Between fork and exec the child still has the shell's name.
            if reply.header.ty == FrameType::Response
                && body["processes"].as_array().unwrap().len() >= 2
                && body["processes"][1]["name"] == "sleep"
            {
                break body;
            }
            if reply.header.ty == FrameType::Error {
                assert_eq!(body["code"], "resources_unavailable");
                assert_eq!(body["detail"]["retry_after_ms"], 2000);
            }
            assert!(
                Instant::now() < deadline,
                "no live process-tree census: {body}"
            );
            sleep(Duration::from_millis(100)).await;
        };
        let root_pid = body["processes"][0]["pid"].clone();
        assert_eq!(body["processes"][0]["role"], "root");
        assert!(body["processes"][0]["start_time_ms"].as_u64().unwrap() > 0);
        assert!(body["processes"][0]["name"]
            .as_str()
            .unwrap()
            .ends_with("sh"));
        assert_eq!(body["processes"][1]["role"], "child");
        assert_eq!(body["processes"][1]["parent_pid"], root_pid);
        assert!(body["memory_kind"].is_string());

        let reply = call(
            &mut client,
            request(ops::SUPERVISOR_PROCESSES, OFF, 2),
            FrameType::Response,
        )
        .await;
        let reply = decoded(&reply);
        assert_eq!(reply["processes"], json!([]));
        assert_eq!(reply["state"], off.state().unwrap().to_string());
        module.stop().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn supervisor_reads_live_logs() {
        let Some(root) = child_root("supervisor_reads_live_logs") else {
            return;
        };
        let rig = Rig::start(&root).await;
        let module = rig.launch(MODULE, "echo capture-line >&2; sleep 60 & wait", true);
        write_logs(&module);
        let capture = root.join("capture").join(format!("{MODULE}.stderr.log"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !fs::read_to_string(&capture)
            .unwrap_or_default()
            .contains("capture-line")
        {
            assert!(Instant::now() < deadline, "missing capture: {capture:?}");
            sleep(Duration::from_millis(10)).await;
        }
        let mut client = rig.connect().await;
        let reply = call(
            &mut client,
            request(ops::SUPERVISOR_LOGS, MODULE, 1),
            FrameType::Response,
        )
        .await;
        let reply = decoded(&reply);
        assert_eq!(reply["lines"].as_array().unwrap().len(), 5);
        let stderr = reply["lines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|line| line["source"] == "stderr")
            .unwrap();
        assert_eq!(stderr["text"], "capture-line");
        assert!(stderr["at_ms"].is_number());
        assert!(stderr.get("level").is_none());

        let mut body = json!({"op":"supervisor.logs","module_id":MODULE,"levels":["warn"],"text":"TIMEOUT","limit":1});
        let reply = decoded(
            &call(
                &mut client,
                body_frame(2, body.clone()),
                FrameType::Response,
            )
            .await,
        );
        assert_eq!(reply["lines"][0]["cut"], true);
        assert_eq!(reply["lines"][0]["text"].as_str().unwrap().len(), 4096);
        body["before"] = reply["before"].clone();
        let reply = decoded(&call(&mut client, body_frame(3, body), FrameType::Response).await);
        assert_eq!(reply["lines"][0]["text"], "timeout older");
        assert!(reply.get("before").is_none());
        module.stop().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn supervisor_reads_live_logs_subscribe() {
        let Some(root) = child_root("supervisor_reads_live_logs_subscribe") else {
            return;
        };
        let rig = Rig::start(&root).await;
        let module = rig.launch(MODULE, "sleep 60 & wait", true);
        let path = write_logs(&module);
        let mut client = rig.connect().await;
        let body = json!({"op":"supervisor.logs_subscribe","module_id":MODULE,"levels":["warn"],"text":"TIMEOUT","limit":1});
        for corr in 1..=24 {
            let frame = call(
                &mut client,
                body_frame(corr, body.clone()),
                FrameType::StreamData,
            )
            .await;
            assert_eq!(decoded(&frame)["event"], "snapshot");
        }
        let refused = call(&mut client, body_frame(25, body.clone()), FrameType::Error).await;
        assert_eq!(decoded(&refused)["code"], "log_watch_limit");
        for corr in 1..=24 {
            let cancel =
                Frame::build(FrameType::Cancel, control_flags(), 0, 0, corr, Vec::new()).unwrap();
            send(&mut client, &cancel).await;
        }
        let frame = call(&mut client, body_frame(26, body), FrameType::StreamData).await;
        assert_eq!(decoded(&frame)["event"], "snapshot");

        module.restart(Some(0)).await.unwrap();
        fs::rename(&path, path.with_extension("log.1")).unwrap();
        fs::write(
            &path,
            "2026-11-02T00:00:04Z WARN reed-reader timeout after restart\n",
        )
        .unwrap();
        let line = receive(&mut client).await;
        assert_eq!(line.header.corr, 26);
        assert_eq!(line.header.ty, FrameType::StreamData);
        assert_eq!(decoded(&line)["event"], "line");
        assert_eq!(decoded(&line)["line"]["text"], "timeout after restart");

        assert!(rig.handle.retire(MODULE).is_some());
        let end = receive(&mut client).await;
        assert_eq!(end.header.corr, 26);
        assert_eq!(end.header.ty, FrameType::Error);
        assert_eq!(decoded(&end)["code"], "module_removed");
        module.stop().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn supervisor_reads_live_logs_cursor_reveals_nothing_and_never_guesses() {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

        let Some(root) =
            child_root("supervisor_reads_live_logs_cursor_reveals_nothing_and_never_guesses")
        else {
            return;
        };
        let rig = Rig::start(&root).await;
        let module = rig.launch(MODULE, "sleep 60 & wait", true);
        let path = write_logs(&module);
        fs::write(
            &path,
            "marigold is a private word\n\
             2026-11-02T00:00:01Z WARN reed-reader timeout one\n\
             2026-11-02T00:00:02Z WARN reed-reader timeout two\n",
        )
        .unwrap();
        let mut client = rig.connect().await;
        let mut body =
            json!({"op":"supervisor.logs","module_id":MODULE,"levels":["warn"],"limit":1});
        let page = decoded(
            &call(
                &mut client,
                body_frame(1, body.clone()),
                FrameType::Response,
            )
            .await,
        );
        assert_eq!(page["lines"][0]["text"], "timeout two");

        let before = page["before"].as_str().unwrap();
        let (_, content) = before.split_once('.').unwrap();
        let cursor = String::from_utf8(URL_SAFE_NO_PAD.decode(content).unwrap()).unwrap();
        let as_numbers = serde_json::to_string(b"marigold".as_slice()).unwrap();
        assert!(!cursor.contains("marigold"), "{cursor}");
        assert!(
            !cursor.contains(as_numbers.trim_matches(['[', ']'])),
            "{cursor}"
        );
        let cursor: Value = serde_json::from_str(&cursor).unwrap();
        let mut facts: Vec<_> = cursor["mark"].as_object().unwrap().keys().collect();
        facts.sort();
        assert_eq!(facts, ["created", "file"], "facts of the file system only");

        body["before"] = json!(before);
        let older = decoded(
            &call(
                &mut client,
                body_frame(2, body.clone()),
                FrameType::Response,
            )
            .await,
        );
        assert_eq!(older["lines"][0]["text"], "timeout one");

        // Two names for one file: nothing says which of them the page ended in.
        let second = path.with_extension("log.1");
        fs::hard_link(&path, &second).unwrap();
        let refused =
            decoded(&call(&mut client, body_frame(3, body.clone()), FrameType::Error).await);
        assert_eq!(refused["code"], "log_cursor_stale", "{refused}");
        fs::remove_file(&second).unwrap();

        for (corr, cursor, code) in [
            (4, format!("1.{content}"), "log_cursor_stale"),
            (5, format!("2.{content}x"), "invalid_request"),
            (6, "no cursor".to_owned(), "invalid_request"),
        ] {
            body["before"] = json!(cursor);
            let refused = decoded(
                &call(
                    &mut client,
                    body_frame(corr, body.clone()),
                    FrameType::Error,
                )
                .await,
            );
            assert_eq!(refused["code"], code, "{cursor}: {refused}");
        }
        module.stop().await.unwrap();
    }

    /// A subscription leaves an unfinished last line to its next poll. A page
    /// that somebody asks for afterwards still begins with that line.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn supervisor_reads_live_logs_newest_line_after_a_subscription() {
        let Some(root) = child_root("supervisor_reads_live_logs_newest_line_after_a_subscription")
        else {
            return;
        };
        let rig = Rig::start(&root).await;
        let module = rig.launch(MODULE, "sleep 60 & wait", true);
        let active = write_logs(&module);
        let other = active.with_file_name(format!("{MODULE}.2026-11-01.log"));
        for (path, text) in [
            (
                active,
                "2026-11-02T00:00:00Z WARN reed-reader oldest\n\
                 2026-11-02T00:00:09Z WARN reed-reader newest",
            ),
            (
                other,
                "2026-11-02T00:00:01Z WARN reed-reader between\n\
                 2026-11-02T00:00:02Z WARN reed-reader between\n",
            ),
        ] {
            fs::write(&path, text).unwrap();
            // Only of a file that is at rest are the times remembered.
            let at_rest = std::time::SystemTime::now() - Duration::from_secs(60);
            let file = fs::File::options().write(true).open(path).unwrap();
            file.set_times(fs::FileTimes::new().set_modified(at_rest))
                .unwrap();
        }
        let mut client = rig.connect().await;
        let subscribe = json!({"op":"supervisor.logs_subscribe","module_id":MODULE,"limit":1});
        call(&mut client, body_frame(1, subscribe), FrameType::StreamData).await;
        let page = json!({"op":"supervisor.logs","module_id":MODULE,"limit":1});
        let page = decoded(&call(&mut client, body_frame(2, page), FrameType::Response).await);
        assert_eq!(page["lines"][0]["text"], "newest", "{page}");
        module.stop().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    mod vectors {
        include!("supervisor_reads_vectors.rs");
    }
}
