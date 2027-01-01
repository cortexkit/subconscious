use super::*;
use crate::resource_totals::{ProcessCensus, Readings};
use sha2::{Digest, Sha256};
use subc_control::{
    ChildMemoryKind, ChildResourceReading, ChildResourceUsage, CpuLastHour, DaemonResources,
    ProcessGroup, SupervisorProcess, SupervisorProcessRole, TreeReading, TreeSource,
};

const AT: u64 = 1_793_600_000_000;
const SUMMARY: &str = "Sign in to use the vault. `ck auth login`";

#[derive(Default)]
struct Samples {
    rows: Vec<Value>,
    pids: BTreeMap<u64, u64>,
}

impl Samples {
    fn add(&mut self, tag: &str, request: &Frame, frame: Frame) {
        assert_eq!(frame.header.corr, request.header.corr);
        let frame_type = match frame.header.ty {
            FrameType::Response => "response",
            FrameType::StreamData => "stream_data",
            FrameType::Error => "error",
            other => panic!("unexpected frame in {tag}: {other:?}"),
        };
        let mut body = decoded(&frame);
        let mut request_body = decoded(request);
        if tag.starts_with("logs") {
            fix_cursor_mark(&mut request_body);
            fix_cursor_mark(&mut body);
        } else {
            self.normalize(&mut body);
        }
        self.rows.push(json!({
            "tag": tag, "request": request_body, "frame": frame_type,
            "channel": frame.header.channel, "corr": frame.header.corr, "body": body,
        }));
    }

    fn normalize(&mut self, node: &mut Value) {
        match node {
            Value::Object(fields) => {
                let module_row = fields.contains_key("restart_count");
                // It depends on how this computer is set up. The samples in
                // `server-describe-operator-prompt-v1` show it.
                fields.remove("operator_prompt");
                for (key, value) in fields {
                    match key.as_str() {
                        "pid" | "parent_pid" if value.as_u64().is_some_and(|pid| pid != 0) => {
                            let next = 4200 + self.pids.len() as u64;
                            *value =
                                json!(*self.pids.entry(value.as_u64().unwrap()).or_insert(next));
                        }
                        "at_ms"
                        | "started_at_ms"
                        | "spawned_at_ms"
                        | "start_time_ms"
                        | "measured_at_ms"
                        | "last_probe_ms"
                        | "daemon_started_at_ms"
                        | "last_exit_ms"
                        | "last_action_ms"
                            if value.is_number() =>
                        {
                            *value = json!(AT)
                        }
                        "control_usage" if value["elapsed_ms"].is_number() => {
                            value["elapsed_ms"] = json!(50);
                        }
                        "observed" if value["since_ms"].is_u64() => {
                            value["since_ms"] = json!(AT);
                        }
                        "spawned_from" if value.is_string() => {
                            *value = json!("/example/bin/reed-worker")
                        }
                        "build_git_sha" if value.is_string() => *value = json!("a".repeat(40)),
                        "build_lock_digest" if value.is_string() => *value = json!("b".repeat(64)),
                        "digest" if value.as_str().is_some_and(|digest| digest.len() == 64) => {
                            *value = json!("c".repeat(64));
                        }
                        "resources" if module_row && value["status"] == "measured" => {
                            // The live root counters vary with the scheduler.
                            for (name, fixed) in [
                                ("memory_bytes", 1_048_576),
                                ("swap_bytes", 0),
                                ("cpu_user_ms", 3),
                                ("cpu_system_ms", 1),
                            ] {
                                if value.get(name).is_some_and(Value::is_number) {
                                    value[name] = json!(fixed);
                                }
                            }
                        }
                        _ => self.normalize(value),
                    }
                }
            }
            Value::Array(values) => values.iter_mut().for_each(|value| self.normalize(value)),
            _ => (),
        }
    }

    fn check(self) {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/supervisor-reads-v1");
        let output = std::env::var_os("SUPERVISOR_READS_VECTOR_OUTPUT").map(PathBuf::from);
        let dir = output.as_deref().unwrap_or(&dir);
        let bytes: String = self
            .rows
            .into_iter()
            .map(|row| format!("{row}\n"))
            .collect();
        let sums = format!(
            "{:x}  samples.jsonl\n{:x}  versions.json\n",
            Sha256::digest(bytes.as_bytes()),
            Sha256::digest(include_bytes!("../../../../vectors/supervisor-reads-v1/versions.json")),
        );
        for (name, got) in [("samples.jsonl", bytes), ("SHA256SUMS", sums)] {
            let path = dir.join(name);
            if output.is_some() || std::env::var_os("UPDATE_GOLDEN").is_some() {
                fs::write(&path, &got).unwrap();
            }
            let expected = fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            for (index, (got, expected)) in got.lines().zip(expected.lines()).enumerate() {
                if got != expected {
                    eprintln!(
                        "{name}:{} differs:\n  actual:   {got}\n  expected: {expected}",
                        index + 1
                    );
                }
            }
            assert!(got.as_bytes() == expected.as_bytes(), "{name}: byte drift");
        }
    }
}

/// A log cursor names its file by the file system's number and creation time,
/// which differ on every run. The rest stays as the daemon wrote it: parsing and
/// writing it again could change the order of the fields.
fn fix_cursor_mark(body: &mut Value) {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

    const MARK: &str =
        r#"{"file":1,"created":{"secs_since_epoch":1793600000,"nanos_since_epoch":0}}"#;
    let Some(before) = body.get("before").and_then(Value::as_str) else {
        return;
    };
    let (version, content) = before.split_once('.').unwrap();
    let content = String::from_utf8(URL_SAFE_NO_PAD.decode(content).unwrap()).unwrap();
    // It is the last field.
    let (rest, _) = content.split_once(r#""mark":"#).unwrap();
    let content = format!(r#"{rest}"mark":{MARK}}}"#);
    body["before"] = json!(format!("{version}.{}", URL_SAFE_NO_PAD.encode(content)));
}

async fn sample(
    samples: &mut Samples,
    socket: &mut TcpStream,
    tag: &str,
    request: Frame,
    ty: FrameType,
) -> Value {
    let response = call(socket, request.clone(), ty).await;
    let value = decoded(&response);
    samples.add(tag, &request, response);
    value
}

fn seed_resources(rig: &Rig, pid: u32) {
    let tree = |kind, source| {
        TreeReading::new(700, 2_097_152, kind, 2, source)
            .with_measured_at_ms(Some(AT))
            .with_groups(vec![ProcessGroup::new("sleep", 1, 200, 1_048_576)])
    };
    let hour = CpuLastHour::new(600, 60_000);
    let modules = [
        (
            MODULE,
            ChildMemoryKind::ResidentSet,
            TreeSource::ProcessTree,
        ),
        (
            "reed-mac",
            ChildMemoryKind::PhysFootprint,
            TreeSource::ProcessTree,
        ),
        (
            "reed-win",
            ChildMemoryKind::WindowsWorkingSet,
            TreeSource::Job,
        ),
        (
            "reed-cgroup",
            ChildMemoryKind::Unknown("cgroup_memory".into()),
            TreeSource::Cgroup,
        ),
    ]
    .into_iter()
    .map(|(id, kind, source)| (id.into(), (Some(tree(kind, source)), Some(hour.clone()))))
    .chain([(OFF.into(), (None, None))])
    .collect();
    let process = |pid, parent_pid, name: &str, role, cpu_ms, memory_bytes| SupervisorProcess {
        pid,
        parent_pid,
        name: name.into(),
        role,
        start_time_ms: AT - 1000,
        cpu_ms,
        memory_bytes,
    };
    let process_rows = vec![
        process(
            pid,
            std::process::id(),
            "sh",
            SupervisorProcessRole::Root,
            500,
            1_048_576,
        ),
        process(
            4_000_000_001,
            pid,
            "sleep",
            SupervisorProcessRole::Child,
            200,
            1_048_576,
        ),
        process(
            4_000_000_002,
            pid,
            "reed-command",
            SupervisorProcessRole::AgentCommand,
            40,
            524_288,
        ),
    ];
    let census = ProcessCensus {
        measured_at_ms: AT,
        memory_kind: ChildMemoryKind::ResidentSet,
        processes: process_rows,
        truncated: false,
    };
    let daemon = DaemonResources::new(std::process::id(), AT - 2000, "fixture-version")
        .with_measured_at_ms(Some(AT))
        .with_resources(Some(ChildResourceUsage::Measured(
            ChildResourceReading::new(4_194_304, ChildMemoryKind::ResidentSet, 100, 25),
        )))
        .with_cpu_last_hour(Some(hour));
    rig.handler.resource_tracker.seed_committed_for_test(
        &rig.handle.list(),
        Readings {
            modules,
            daemon: Some(daemon),
            processes: BTreeMap::from([(MODULE.into(), Arc::new(census))]),
            ..Default::default()
        },
        crate::stderr_tail::unix_ms(std::time::SystemTime::now()),
    );
}

async fn health_samples(rig: &Rig, client: &mut TcpStream, samples: &mut Samples) {
    let id = "reed-vault";
    let module = rig.launch_protocol(id, "sleep 60 & wait", true, ModuleProtocol::Subc);
    let deadline = Instant::now() + Duration::from_secs(8);
    let nonce = loop {
        if let Some(nonce) = rig.handle.spawn_launch_nonce_for(id) {
            break nonce;
        }
        assert!(
            Instant::now() < deadline,
            "the supervised launch has no nonce"
        );
        sleep(Duration::from_millis(10)).await;
    };
    let mut provider = rig.connect().await;
    let hello = hello_frame_full(
        id,
        PROTOCOL_VERSION,
        1,
        Some(vec![MODULE_CONTROL_OP_HEALTH_CHECK.into()]),
        Some(nonce),
    );
    call(&mut provider, hello, FrameType::HelloAck).await;
    let reports = tokio::spawn(async move {
        while let Ok(Some(probe)) = crate::read_frame(&mut provider).await {
            assert_eq!(decoded(&probe)["op"], "health.check");
            let body = serde_json::to_vec(&ModuleControlResponse::HealthCheck {
                status: HealthStatus::Degraded,
                detail: Some("signin_pending".into()),
                metrics: Some(json!({"requests_pending":2})),
                summary: Some(SUMMARY.into()),
            })
            .unwrap();
            let reply = Frame::build(
                FrameType::Response,
                control_flags(),
                0,
                0,
                probe.header.corr,
                body,
            )
            .unwrap();
            send(&mut provider, &reply).await;
        }
    });
    let probe = sample(
        samples,
        client,
        "health_probe",
        request(ops::SUPERVISOR_HEALTH_PROBE, id, 11),
        FrameType::Response,
    )
    .await;
    assert_eq!(probe["summary"], SUMMARY);
    let request = body_frame(12, json!({"op":"supervisor.health"}));
    loop {
        let response = call(client, request.clone(), FrameType::Response).await;
        let body = decoded(&response);
        if let Some(row) = body["modules"].as_array().unwrap().iter().find(|row| {
            row["module_id"] == id && row["summary"] == SUMMARY && row["last_action"] == "report"
        }) {
            assert_eq!(row["status"], "degraded");
            samples.add("health_command_summary", &request, response);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no cached degraded health summary: {body}"
        );
        sleep(Duration::from_millis(10)).await;
    }
    module.stop().await.unwrap();
    reports.abort();
}

async fn terminal_sample(
    rig: &Rig,
    client: &mut TcpStream,
    samples: &mut Samples,
    id: &str,
    script: &str,
    corr: u64,
) -> Value {
    let module = rig.launch(id, script, true);
    let deadline = Instant::now() + Duration::from_secs(5);
    while module.terminal_history().entries.is_empty() {
        assert!(
            Instant::now() < deadline,
            "no observed terminal exit for {id}"
        );
        sleep(Duration::from_millis(10)).await;
    }
    let tag = if script == "exit 0" {
        "terminals_clean"
    } else {
        "terminals_signal"
    };
    sample(
        samples,
        client,
        tag,
        request(ops::SUPERVISOR_TERMINALS, id, corr),
        FrameType::Response,
    )
    .await
}

async fn log_samples(
    rig: &Rig,
    client: &mut TcpStream,
    samples: &mut Samples,
    module: &crate::supervise::SupervisedModule,
) {
    use std::io::Write as _;
    let path = write_logs(module);
    let mut query = json!({"op":"supervisor.logs","module_id":MODULE,"levels":["warn"],"text":"TIMEOUT","limit":1});
    let page = sample(
        samples,
        client,
        "logs_filtered_cut",
        body_frame(16, query.clone()),
        FrameType::Response,
    )
    .await;

    assert_eq!(page["lines"][0]["cut"], true);
    assert!(page["before"].is_string());
    query["before"] = page["before"].clone();
    let older = sample(
        samples,
        client,
        "logs_before",
        body_frame(17, query),
        FrameType::Response,
    )
    .await;
    assert_eq!(older["lines"][0]["text"], "timeout older");
    let subscribe = body_frame(
        18,
        json!({"op":"supervisor.logs_subscribe","module_id":MODULE,"levels":["warn"],"text":"TIMEOUT","limit":2}),
    );
    let snapshot = sample(
        samples,
        client,
        "logs_subscribe_snapshot",
        subscribe.clone(),
        FrameType::StreamData,
    )
    .await;
    assert_eq!(snapshot["event"], "snapshot");
    writeln!(
        fs::OpenOptions::new().append(true).open(path).unwrap(),
        "2026-11-02T00:00:04Z WARN reed-reader timeout live"
    )
    .unwrap();
    let line = receive(client).await;
    assert_eq!(decoded(&line)["line"]["text"], "timeout live");
    samples.add("logs_subscribe_line", &subscribe, line);
    assert!(rig.handle.retire(MODULE).is_some());
    let end = receive(client).await;
    assert_eq!(decoded(&end)["code"], "module_removed");
    samples.add("logs_subscribe_end", &subscribe, end);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervisor_reads_v1_vectors() {
    let Some(root) = child_root("vectors::supervisor_reads_v1_vectors") else {
        return;
    };
    let rig = Rig::start(&root).await;
    let mut client = rig.connect().await;
    let mut samples = Samples::default();
    let describe_request = body_frame(1, json!({"op":"server.describe"}));
    sample(
        &mut samples,
        &mut client,
        "describe",
        describe_request.clone(),
        FrameType::Response,
    )
    .await;

    activity_sample(&rig, &mut samples).await;
    let subscribe = body_frame(2, json!({"op":"supervisor.spawn_subscribe"}));
    let mut spawns = rig.connect().await;
    send(&mut spawns, &subscribe).await;
    // A reply on the same connection confirms the feed is installed.
    call(&mut spawns, describe_request, FrameType::Response).await;
    let module = rig.launch(MODULE, "sleep 60 & wait", true);
    let spawned = receive(&mut spawns).await;
    let spawned_body = decoded(&spawned);
    assert_eq!(spawned_body["kind"], "spawned");
    let pid = spawned_body["pid"].as_u64().unwrap() as u32;
    samples.add("spawn_subscribe_spawn", &subscribe, spawned);
    sample(
        &mut samples,
        &mut client,
        "spawn_snapshot",
        body_frame(3, json!({"op":"supervisor.spawn_snapshot"})),
        FrameType::Response,
    )
    .await;

    let others: Vec<_> = ["reed-cgroup", "reed-mac", "reed-win"]
        .into_iter()
        .map(|id| rig.launch(id, "sleep 60 & wait", true))
        .collect();
    let off = rig.launch(OFF, "exit 0", false);
    let deadline = Instant::now() + Duration::from_secs(8);
    for launched in std::iter::once(&module).chain(&others) {
        loop {
            let status = launched.status().unwrap();
            if status.state == crate::supervise::ModuleState::Running
                && status
                    .pid
                    .is_some_and(|pid| subc_os::resource_usage(pid).is_some())
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "fixture did not start: {status:?}"
            );
            sleep(Duration::from_millis(10)).await;
        }
    }
    seed_resources(&rig, pid);
    let list = sample(
        &mut samples,
        &mut client,
        "list",
        body_frame(5, json!({"op":"supervisor.list"})),
        FrameType::Response,
    )
    .await;
    let modules = list["modules"].as_array().unwrap();
    let running = modules
        .iter()
        .find(|row| row["module_id"] == MODULE)
        .unwrap();
    assert!(running["resources"].is_object());
    assert!(running["tree"]["groups"].is_array());
    assert!(running["cpu_last_hour"].is_object());
    assert!(list["daemon"].is_object());
    assert!(modules
        .iter()
        .any(|row| row["module_id"] == OFF && row["enabled"] == false));
    let processes = sample(
        &mut samples,
        &mut client,
        "processes_running",
        request(ops::SUPERVISOR_PROCESSES, MODULE, 6),
        FrameType::Response,
    )
    .await;
    assert_eq!(
        processes["processes"][2]["role"], "agent_command",
        "{processes}"
    );
    let stopped = sample(
        &mut samples,
        &mut client,
        "processes_off",
        request(ops::SUPERVISOR_PROCESSES, OFF, 7),
        FrameType::Response,
    )
    .await;
    assert_eq!(stopped["processes"], json!([]));
    sample(
        &mut samples,
        &mut client,
        "provenance",
        request(ops::SUPERVISOR_PROVENANCE, MODULE, 8),
        FrameType::Response,
    )
    .await;
    health_samples(&rig, &mut client, &mut samples).await;

    let clean = terminal_sample(&rig, &mut client, &mut samples, "reed-clean", "exit 0", 13).await;
    assert_eq!(clean["entries"][0]["exit_code"], 0);
    let crash = terminal_sample(
        &rig,
        &mut client,
        &mut samples,
        "reed-crash",
        "kill -TERM $$",
        14,
    )
    .await;
    assert_eq!(crash["entries"][0]["exit_signal"], 15);
    loop {
        let frame = receive(&mut spawns).await;
        let body = decoded(&frame);
        if body["kind"] == "exited" && body["module_id"] == "reed-crash" {
            samples.add("spawn_subscribe_exit", &subscribe, frame);
            break;
        }
    }
    drop(spawns);

    let mut ring = crate::terminal_ring::TerminalRing::new(
        crate::terminal_ring::TerminalRingConfig::new(1),
        AT,
    );
    for at_ms in [AT - 1000, AT] {
        ring.push(crate::terminal_ring::TerminalRecord {
            exit_code: Some(0),
            exit_signal: None,
            at_ms,
            disposition: subc_control::TerminalDisposition::Stopped,
            exit_kind: subc_control::TerminalExitKind::Clean,
            disposition_detail: None,
        });
    }
    off.seed_terminal_ring_for_test(ring);
    let dropped = sample(
        &mut samples,
        &mut client,
        "terminals_dropped",
        request(ops::SUPERVISOR_TERMINALS, OFF, 15),
        FrameType::Response,
    )
    .await;
    assert_eq!(dropped["dropped"], 1);

    log_samples(&rig, &mut client, &mut samples, &module).await;
    service_log_samples(&root, &mut client, &mut samples).await;
    module.stop().await.unwrap();
    for other in others {
        other.stop().await.unwrap();
    }
    samples.check();
}

async fn service_log_samples(root: &Path, client: &mut TcpStream, samples: &mut Samples) {
    let logs = root.join("logs");
    fs::create_dir(&logs).unwrap();
    fs::write(logs.join("subc.2026-11-02.log"), "2026-11-02T00:00:00Z INFO subc service is ready\n").unwrap();
    fs::write(root.join("subc.log"), "service manager redirected stderr\n").unwrap();
    sample(samples, client, "service_logs", request(ops::SUPERVISOR_LOGS, "subc", 21), FrameType::Response).await;
    sample(samples, client, "service_logs_subscribe_snapshot", request(ops::SUPERVISOR_LOGS_SUBSCRIBE, "subc", 22), FrameType::StreamData).await;
}

async fn activity_sample(rig: &Rig, samples: &mut Samples) {
    let mut socket = rig.connect().await;
    let request = body_frame(
        4,
        json!({"op":"activity.subscribe","since":{"daemon_incarnation":INCARNATION,"seq":0}}),
    );
    rig.handler
        .activity
        .as_ref()
        .unwrap()
        .record(
            "reed-ledger".into(),
            subc_control::ActivityRecordRequest {
                kind: "reed-ledger.read_finished".into(),
                summary: "Read the collection.".into(),
                subject: None,
                details: None,
                on: None,
            },
            subc_control::ActivityActor {
                principal: Principal::Reserved {
                    module_id: "reed-ledger".into(),
                },
                scope_owner: None,
                agent_id: None,
                run_id: None,
                flow_id: None,
                project_root: None,
                workdir: None,
                project_id: None,
            },
            AT,
        )
        .await
        .unwrap();
    sample(
        samples,
        &mut socket,
        "activity_subscribe",
        request,
        FrameType::StreamData,
    )
    .await;
}
