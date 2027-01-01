use super::*;

use sha2::{Digest, Sha256};
use subc_client_rs::{CallError, MachineDecision, MachineState, MachineStep};

async fn control(
    wire: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
    request: &Value,
) -> io::Result<(FrameType, Value)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    timeout(
        WAIT,
        control_with_corr(wire, request, NEXT.fetch_add(1, Ordering::Relaxed)),
    )
    .await
    .unwrap_or_else(|_| panic!("no channel-0 reply to {request}"))
}

pub(super) const MACHINE: &str = "0123456789abcdef0123456789abcdef";
pub(super) const HERE: &str = "fedcba9876543210fedcba9876543210";
const OLD: &str = "abcdef0123456789abcdef0123456789";
const SIGN_IN_PARTS: &[&str] = &["claustrum", "callosum"];
const PARTS: &[&str] = &[
    CARRY,
    "ckbus",
    "nats-hub",
    "callosum",
    "claustrum",
    "plain-exitless",
    "fixture-a",
    "fixture-b",
    "fixture-c",
    "fixture-d",
    "fixture-e",
];

pub(super) fn fingerprint(id: &str) -> String {
    format!(
        "{:x}",
        Sha256::digest(format!("cortexkit-system/v1\n{MACHINE}\n{id}"))
    )
}

pub(super) fn record(root: &Path) -> PathBuf {
    root.join("data/cortexkit/machine-id.system")
}

pub(super) fn mark_copy(root: &Path) {
    fs::write(
        record(root),
        json!({"v": 1, "system": fingerprint(OLD), "extra": true}).to_string(),
    )
    .unwrap();
}

pub(super) fn prepare_settings(root: &Path) {
    fs::create_dir_all(root.join("data/cortexkit")).unwrap();
    fs::write(root.join("data/cortexkit/machine-id"), MACHINE).unwrap();
}

pub(super) fn configure(
    root: &Path,
    copied: bool,
    module: impl Fn(&str, bool, bool) -> Value,
) -> Value {
    fs::create_dir_all(root.join("data/cortexkit")).unwrap();
    fs::write(root.join("data/cortexkit/machine-id"), MACHINE).unwrap();
    if copied {
        mark_copy(root);
    }
    let parts: serde_json::Map<String, Value> = PARTS
        .iter()
        .map(|&id| {
            let mut entry = module(if id == CARRY { "carry" } else { "plain" }, true, true);
            entry["env"]["CHANNEL_MODULE_MACHINE_RECORD"] = json!(record(root));
            if SIGN_IN_PARTS.contains(&id) {
                let program = root.join(format!("program-{id}"));
                fs::copy(entry["program"].as_str().unwrap(), &program).unwrap();
                entry["program"] = json!(program);
            }
            if id == "plain-exitless" {
                entry["program"] = json!("/bin/sh");
                entry["protocol"] = json!("none");
                entry["registration_channel"] = json!(false);
                entry["reserved"] = json!(false);
                entry["args"] = json!([
                    "-c",
                    "printf '%s\n' \"$$\" >> \"$1\"; exec sleep 300",
                    "sh",
                    root.join(format!("{id}.started"))
                ]);
            }
            (id.to_owned(), entry)
        })
        .collect();
    Value::Object(parts)
}

pub(super) fn command(command: &mut Command, root: &Path, port: u16) {
    command
        .env("SUBC_TEST_SYSTEM_ID", HERE)
        .env("SUBC_TEST_OPERATOR_EVENTS", root.join("operator-events"))
        .env("SUBC_TEST_OPERATOR_SCRIPT", root.join("approvals"))
        .env("SUBC_CGROUP_PLACEMENT", "disabled")
        .env("SUBC_PORT", port.to_string())
        .args(["--config-store-root"])
        .arg(root.join("authority"))
        .env("SUBC_TEST_CONFIG_GATE", "1");
}

impl Rig {
    pub(super) async fn machine_local(&self) -> SubcConsumer {
        SubcConsumer::connect_local(&self.connection, Default::default())
            .await
            .unwrap()
    }

    async fn machine_wire(&self) -> tokio::net::UnixStream {
        use subc_transport::connection_file::{read_for_client_with_local_endpoint, LocalEndpoint};
        let current = read_for_client_with_local_endpoint(&self.connection).unwrap();
        let Some(LocalEndpoint::Unix { path }) = current.local_endpoint else {
            panic!("expected a Unix socket")
        };
        let mut wire = tokio::net::UnixStream::connect(path).await.unwrap();
        subc_transport::authenticate_client(&mut wire, &current.info, WAIT)
            .await
            .unwrap();
        wire
    }

    pub(super) async fn restart_machine(&mut self, system: &str) {
        let port =
            subc_transport::connection_file::read_for_client_with_local_endpoint(&self.connection)
                .map(|connection| connection.info.endpoints[0].port)
                .unwrap_or(0);
        if self.process.try_wait().unwrap().is_none() {
            self.process.kill().await.unwrap();
        }
        match fs::remove_file(&self.connection) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => panic!("could not clear the old connection file: {error}"),
        }
        let log = fs::OpenOptions::new()
            .append(true)
            .open(self.root.join("launch.log"))
            .unwrap();
        let mut next = isolated(&self.executable, self.root.path());
        command(&mut next, self.root.path(), port);
        self.process = next
            .env("SUBC_TEST_SYSTEM_ID", system)
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        timeout(WAIT, async {
            while self.describe().await.is_err() {
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the machine daemon did not restart: {}", self.logs()));
    }

    pub(super) fn starts(&self, id: &str) -> Vec<String> {
        fs::read_to_string(self.root.join(format!("{id}.started")))
            .unwrap_or_default()
            // A part may still be writing its last line.
            .split_inclusive('\n')
            .filter_map(|line| line.strip_suffix('\n').map(str::to_owned))
            .collect()
    }

    async fn wait_for_starts(&self, count: usize) {
        self.wait_for_parts(PARTS, count).await;
    }

    async fn wait_for_parts(&self, parts: &[&str], count: usize) {
        timeout(WAIT, async {
            while parts.iter().any(|id| self.starts(id).len() < count) {
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "not every part started {count} time(s): {}",
                self.all_logs()
            )
        });
    }

    async fn no_starts(&self) {
        let described = self.describe().await.unwrap();
        assert!(described["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("machine-copy/v1")));
        // Check the children's own entry-point side effects, not the supervisor's
        // view of processes that may never have made it as far as registration.
        sleep(Duration::from_millis(250)).await;
        for id in PARTS {
            assert_eq!(
                self.starts(id),
                Vec::<String>::new(),
                "{id} ran while the computer was held"
            );
        }
    }

    async fn report_machine(&self, op: &str, at_ms: u64) -> String {
        self.report_machine_with_key(op, at_ms, false).await
    }

    async fn report_machine_with_key(&self, op: &str, at_ms: u64, same_key: bool) -> String {
        let answer = self.root.join("machine-account-result");
        let _ = fs::remove_file(&answer);
        let temp = self.root.join("machine-account-new-command");
        fs::write(
            &temp,
            json!({"op": op, "at_ms": at_ms, "same_key": same_key}).to_string(),
        )
        .unwrap();
        fs::rename(temp, self.root.join("machine-account-command")).unwrap();
        timeout(WAIT, async {
            loop {
                if let Ok(result) = fs::read_to_string(&answer) {
                    if !result.is_empty() {
                        break result;
                    }
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("account module did not answer: {}", self.all_logs()))
    }

    async fn first_acks_have(&self, system: &str, counts: u64, again: Option<u64>) {
        for &id in PARTS.iter().filter(|&&id| id != "plain-exitless") {
            let first = &self.wait_for_event(id, "machine-ack", 1).await[0];
            assert_eq!(first["system"], system, "{id}");
            assert_eq!(first["counts_since_ms"], counts, "{id}");
            assert_eq!(first["counts_again_ms"], json!(again), "{id}");
        }
    }

    fn machine_processes(&self) -> Vec<(u32, subc_os::process_identity::ProcessStart)> {
        self.processes_of(PARTS)
    }

    fn processes_of(&self, parts: &[&str]) -> Vec<(u32, subc_os::process_identity::ProcessStart)> {
        parts
            .iter()
            .map(|&id| {
                let starts = self.starts(id);
                let line = starts.last().unwrap();
                let pid = if id == "plain-exitless" {
                    line.parse::<u32>().unwrap()
                } else {
                    serde_json::from_str::<Value>(line).unwrap()["pid"]
                        .as_u64()
                        .unwrap() as u32
                };
                (pid, subc_os::process_identity::process_start(pid).unwrap())
            })
            .collect()
    }

    async fn sign_in_parts_only(&self, sign_in_starts: usize, other_starts: usize) {
        self.wait_for_parts(SIGN_IN_PARTS, sign_in_starts).await;
        // Check real child entry points as well as the supervisor's view.
        let (_, list) = control(
            &mut self.machine_wire().await,
            &json!({"op":"supervisor.list"}),
        )
        .await
        .unwrap();
        for id in PARTS {
            let module = list["modules"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["module_id"] == *id)
                .unwrap();
            if SIGN_IN_PARTS.contains(id) {
                assert_ne!(
                    module["stopped"]["code"], "computer_needs_sign_in",
                    "{module}"
                );
            } else {
                assert_eq!(
                    module["stopped"]["code"], "computer_needs_sign_in",
                    "{module}"
                );
                assert_eq!(
                    self.starts(id).len(),
                    other_starts,
                    "{id} ran before the account was told"
                );
            }
        }
    }
}

async fn stopped_processes(processes: Vec<(u32, subc_os::process_identity::ProcessStart)>) {
    use subc_os::process_identity::{liveness, Liveness};
    timeout(WAIT, async {
        while processes
            .iter()
            .any(|(pid, start)| liveness(*pid, Some(start)) != Liveness::Dead)
        {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("a child from before the computer hold is still running");
}

fn refusal(error: CallError) -> String {
    match error {
        CallError::Module(body) => body.code,
        error => panic!("unexpected call failure: {error:?}"),
    }
}

#[tokio::test]
async fn copied_computer_boot_has_no_child_entry_points() {
    let rig = Rig::start_with(UpgradeFixture::MachineCopy {
        copied: true,
        settings: false,
    })
    .await;
    rig.no_starts().await;
}

#[tokio::test]
async fn copied_computer_hold_blocks_process_entry_after_lifecycle_requests_and_exec() {
    let mut rig = Rig::start_with(UpgradeFixture::MachineCopy {
        copied: true,
        settings: false,
    })
    .await;
    let status = rig.machine_local().await.machine_status().await.unwrap();
    assert_eq!(status.state, MachineState::Copied);
    assert_eq!(status.machine.system, Some(fingerprint(OLD)));
    let mut wire = connect_authed_client(&rig.connection).await.unwrap();
    // `ck health` too: it must not send anybody to `ck module start`.
    for op in ["supervisor.list", "supervisor.health"] {
        let (_, reply) = control(&mut wire, &json!({"op": op})).await.unwrap();
        let entries = reply["modules"].as_array().unwrap();
        assert_eq!(entries.len(), PARTS.len());
        for entry in entries {
            let stopped = &entry["stopped"];
            assert_eq!(stopped["code"], "copied_computer", "{op}: {entry}");
        }
    }
    let (_, list) = control(&mut wire, &json!({"op":"catalog.list"}))
        .await
        .unwrap();
    for entry in list["modules"].as_array().unwrap() {
        assert_eq!(entry["state"], "stopped", "{entry}");
        assert_eq!(entry["ready"], false, "{entry}");
    }
    let (_, denied) = control(
        &mut wire,
        &json!({"op":"supervisor.set_enabled","module_id":"ckbus","enabled":true}),
    )
    .await
    .unwrap();
    assert_eq!(denied["code"], "copied_computer", "{denied}");
    let (kind, route) = control(&mut wire, &json!({"op":"route.open","target":{"kind":"tool_provider","module_id":"ckbus"},"identity":{"harness":"test","session":"copy"}})).await.unwrap();
    assert_eq!(kind, FrameType::Error, "{route}");
    assert_eq!(route["code"], "target_unavailable", "{route}");
    assert_eq!(route["detail"]["reason"], "copied_computer", "{route}");
    assert_eq!(route["detail"]["expected_back"], false, "{route}");
    assert_eq!(
        route["detail"]["causes"][0]["code"], "copied_computer",
        "{route}"
    );
    let (_, rescan) = control(&mut wire, &json!({"op":"supervisor.rescan"}))
        .await
        .unwrap();
    assert!(
        rescan.get("op").is_some() || rescan.get("code").is_some(),
        "{rescan}"
    );
    for request in [
        json!({"op":"supervisor.reload","module_id":"nats-hub"}),
        json!({"op":"supervisor.restart","module_id":"plain-exitless"}),
        json!({"op":"supervisor.swap","module_id":"carried-stub"}),
    ] {
        let (kind, body) = control(&mut wire, &request).await.unwrap();
        assert_eq!(kind, FrameType::Error, "{request}: {body}");
        assert_eq!(body["code"], "copied_computer", "{request}: {body}");
    }
    rig.no_starts().await;
    drop(wire);
    fs::write(rig.root.join("approvals"), "approve\n".repeat(12)).unwrap();
    rig.restart_machine(HERE).await;
    rig.no_starts().await;
    let pid = rig.process.id().unwrap();
    rig.stage().await;
    let upgraded = report(rig.upgrade_when_idle().await, 0);
    assert_eq!(upgraded["daemon_pid"], pid);
    rig.no_starts().await;
    assert_eq!(
        rig.machine_local()
            .await
            .machine_status()
            .await
            .unwrap()
            .state,
        MachineState::Copied
    );
}

#[tokio::test]
async fn copied_computer_finish_publishes_before_any_process_runs_and_resumes_after_each_write() {
    let mut rig = Rig::start_with(UpgradeFixture::MachineCopy {
        copied: true,
        settings: false,
    })
    .await;
    let mut local = rig.machine_local().await;
    assert_eq!(
        refusal(local.machine_finish().await.unwrap_err()),
        "machine_state_changed"
    );
    assert_eq!(
        refusal(
            local
                .machine_begin(MachineDecision::ReplacesOld)
                .await
                .unwrap_err()
        ),
        "operator_declined"
    );
    assert!(local.machine_status().await.unwrap().pending.is_none());
    let pending = local
        .machine_begin(MachineDecision::ReplacesOld)
        .await
        .unwrap()
        .pending
        .unwrap();
    assert_eq!(pending.step, MachineStep::Vault);
    assert_eq!(
        local
            .machine_begin(MachineDecision::ReplacesOld)
            .await
            .unwrap()
            .pending,
        Some(pending)
    );
    assert_eq!(
        refusal(
            local
                .machine_begin(MachineDecision::KeepBoth)
                .await
                .unwrap_err()
        ),
        "machine_state_changed"
    );
    let events = fs::read_to_string(rig.root.join("operator-events")).unwrap();
    assert_eq!(
        parse_events(&events)
            .iter()
            .filter(|event| event["event"] == "prompt_shown")
            .count(),
        2
    );
    rig.no_starts().await;
    drop(local);
    fs::write(rig.root.join("approvals"), "approve\n".repeat(12)).unwrap();
    rig.restart_machine(HERE).await;
    local = rig.machine_local().await;
    assert_eq!(local.machine_status().await.unwrap().pending, Some(pending));
    local.machine_drop().await.unwrap();
    local.machine_drop().await.unwrap();
    assert!(local.machine_status().await.unwrap().pending.is_none());
    rig.no_starts().await;
    rig.restart_machine(HERE).await;
    local = rig.machine_local().await;
    assert!(local.machine_status().await.unwrap().pending.is_none());
    assert!(local
        .machine_begin(MachineDecision::KeepBoth)
        .await
        .unwrap()
        .pending
        .is_none());
    // An update of a waiting computer stops the parts that it changes, and can't start them
    // again. The choice has to.
    let mut wire = rig.machine_wire().await;
    for request in [
        json!({"op":"supervisor.set_enabled","module_id":"fixture-a","enabled":false}),
        json!({"op":"supervisor.stop_for_update","module_id":"fixture-b"}),
    ] {
        let (kind, body) = control(&mut wire, &request).await.unwrap();
        assert_eq!(kind, FrameType::Response, "{request}: {body}");
    }
    assert!(local
        .machine_begin(MachineDecision::ReplacesOld)
        .await
        .unwrap()
        .pending
        .is_some());

    local.machine_finish().await.unwrap();
    let status = local.machine_status().await.unwrap();
    assert_eq!(status.state, MachineState::Ok);
    assert_eq!(status.machine.counts_again_ms, None);
    let counts = status.machine.counts_since_ms.unwrap();
    rig.wait_for_starts(1).await;
    for &id in PARTS.iter().filter(|&&id| id != "plain-exitless") {
        let child_entry: Value = serde_json::from_str(&rig.starts(id)[0]).unwrap();
        assert_eq!(child_entry["record"]["system"], fingerprint(HERE), "{id}");
        assert_eq!(child_entry["record"]["pending"]["step"], "account", "{id}");
        assert_eq!(child_entry["record"]["counts_since_ms"], counts, "{id}");
        assert!(
            child_entry["record"].get("counts_again_ms").is_none(),
            "{id}"
        );
    }
    rig.first_acks_have(&fingerprint(HERE), counts, None).await;
    drop(local);
    rig.restart_machine(HERE).await;
    local = rig.machine_local().await;
    assert_eq!(
        local.machine_status().await.unwrap().pending.unwrap().step,
        MachineStep::Account
    );
    assert_eq!(
        rig.report_machine("machine.account_told", counts - 1).await,
        "machine_state_changed"
    );
    assert_eq!(
        rig.report_machine("machine.account_told", counts).await,
        "ok"
    );
    drop(local);
    rig.restart_machine(HERE).await;
    assert!(rig
        .machine_local()
        .await
        .machine_status()
        .await
        .unwrap()
        .pending
        .is_none());
}

#[tokio::test]
async fn machine_copy_admission_rejects_carried_processes_before_the_updated_daemon_serves() {
    let rig = Rig::start_with(UpgradeFixture::MachineCopy {
        copied: false,
        settings: false,
    })
    .await;
    rig.wait_for_starts(1).await;
    rig.wait_for_event(CARRY, "machine-ack", 1).await;
    let processes = rig.machine_processes();
    let pid = rig.process.id().unwrap();
    mark_copy(rig.root.path());
    rig.stage().await;
    let upgraded = report(rig.upgrade_when_idle().await, 0);
    assert_eq!(upgraded["daemon_pid"], pid);
    assert_eq!(
        rig.machine_local()
            .await
            .machine_status()
            .await
            .unwrap()
            .state,
        MachineState::Copied
    );
    stopped_processes(processes).await;
    for id in PARTS {
        assert_eq!(rig.starts(id).len(), 1, "{id} ran again during upgrade");
    }
    assert_eq!(
        rig.events(CARRY)
            .iter()
            .filter(|event| event["event"] == "machine-ack")
            .count(),
        1
    );
}

#[tokio::test]
async fn machine_copy_sign_in_hold_survives_an_in_place_upgrade() {
    let rig = Rig::start_with(UpgradeFixture::MachineCopy {
        copied: false,
        settings: false,
    })
    .await;
    rig.wait_for_starts(1).await;
    let all = rig.machine_processes();
    assert_eq!(
        rig.report_machine_with_key("machine.replaced", 1, true)
            .await,
        "ok"
    );
    stopped_processes(all).await;
    let local = rig.machine_local().await;
    local
        .machine_begin(MachineDecision::ReplacesOld)
        .await
        .unwrap();
    local.machine_finish().await.unwrap();
    let pending = local.machine_status().await.unwrap();
    assert!(pending.state.needs_sign_in());
    rig.sign_in_parts_only(2, 1).await;
    let before = rig.processes_of(SIGN_IN_PARTS);
    // Stage new executable files while both children still use the old ones.
    for id in SIGN_IN_PARTS {
        use std::io::Write as _;
        let program = rig.root.join(format!("program-{id}"));
        let candidate = program.with_extension("candidate");
        fs::copy(&program, &candidate).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&candidate)
            .unwrap()
            .write_all(b"updated fixture\n")
            .unwrap();
        fs::rename(candidate, program).unwrap();
    }
    rig.stage().await;
    let upgraded = report(rig.upgrade_when_idle().await, 0);
    assert_eq!(upgraded["daemon_pid"], rig.process.id().unwrap());
    assert_eq!(
        rig.machine_local().await.machine_status().await.unwrap(),
        pending
    );
    stopped_processes(before).await;
    rig.sign_in_parts_only(3, 1).await;
    #[cfg(target_os = "linux")]
    for (id, (pid, _)) in SIGN_IN_PARTS.iter().zip(rig.processes_of(SIGN_IN_PARTS)) {
        use std::os::unix::fs::MetadataExt as _;
        let running = fs::metadata(format!("/proc/{pid}/exe")).unwrap();
        let staged = fs::metadata(rig.root.join(format!("program-{id}"))).unwrap();
        assert_eq!(
            (running.dev(), running.ino()),
            (staged.dev(), staged.ino()),
            "{id} did not run its new program"
        );
    }
}

#[tokio::test]
async fn machine_copy_replacement_drains_the_running_modules_and_stays_held_on_restart() {
    let mut rig = Rig::start_with(UpgradeFixture::MachineCopy {
        copied: false,
        settings: false,
    })
    .await;
    rig.wait_for_starts(1).await;
    let mut local = rig.machine_local().await;
    let ordinary = local.machine_status().await.unwrap();
    assert_eq!(ordinary.state, MachineState::Ok);
    assert_eq!(
        (
            ordinary.machine.counts_since_ms,
            ordinary.machine.counts_again_ms
        ),
        (None, None)
    );
    assert_eq!(
        refusal(
            local
                .machine_begin(MachineDecision::ReplacesOld)
                .await
                .unwrap_err()
        ),
        "machine_not_copied"
    );
    let mut tcp = connect_authed_client(&rig.connection).await.unwrap();
    for request in [
        json!({"op":"machine.begin","decision":"replaces_old"}),
        json!({"op":"machine.finish"}),
        json!({"op":"machine.drop"}),
        json!({"op":"machine.account_told","counts_since_ms":1}),
        json!({"op":"machine.replaced","at_ms":1,"same_key":false}),
    ] {
        let (ty, response) = control(&mut tcp, &request).await.unwrap();
        assert_eq!(ty, FrameType::Error, "{request}");
        assert_eq!(
            response["code"], "machine_sender_not_allowed",
            "{request}: {response}"
        );
    }
    let processes = rig.machine_processes();
    assert_eq!(
        rig.report_machine_with_key("machine.replaced", 1, true)
            .await,
        "ok"
    );
    stopped_processes(processes).await;
    assert_eq!(
        local.machine_status().await.unwrap().state,
        MachineState::Replaced
    );
    drop(local);
    rig.restart_machine(HERE).await;
    local = rig.machine_local().await;
    assert_eq!(
        local.machine_status().await.unwrap().state,
        MachineState::Replaced
    );
    for id in PARTS {
        assert_eq!(rig.starts(id).len(), 1, "{id} did not stay held");
    }
    for &id in PARTS.iter().filter(|&&id| id != "plain-exitless") {
        fs::remove_file(rig.root.join(format!("{id}.events"))).unwrap();
    }
    local
        .machine_begin(MachineDecision::ReplacesOld)
        .await
        .unwrap();
    local.machine_finish().await.unwrap();
    let status = local.machine_status().await.unwrap();
    let counts = status.machine.counts_since_ms.unwrap();
    assert!(counts > 1);
    assert_eq!(status.machine.counts_again_ms, Some(counts));
    assert!(status.state.needs_sign_in());
    rig.sign_in_parts_only(2, 1).await;
    assert_eq!(
        refusal(
            local
                .machine_begin(MachineDecision::ReplacesOld)
                .await
                .unwrap_err()
        ),
        "machine_not_copied"
    );
    drop(local);
    rig.restart_machine(HERE).await;
    local = rig.machine_local().await;
    assert_eq!(local.machine_status().await.unwrap(), status);
    rig.sign_in_parts_only(3, 1).await;
    for (op, at) in [
        ("machine.account_told", counts - 1),
        ("machine.replaced", counts - 1),
        ("machine.replaced", counts),
    ] {
        assert_eq!(rig.report_machine(op, at).await, "machine_state_changed");
    }
    assert_eq!(local.machine_status().await.unwrap(), status);
    assert!(rig.processes_of(SIGN_IN_PARTS).iter().all(|(pid, start)| {
        subc_os::process_identity::liveness(*pid, Some(start))
            == subc_os::process_identity::Liveness::Alive
    }));
    assert_eq!(
        rig.report_machine("machine.account_told", counts).await,
        "ok"
    );
    assert_eq!(
        rig.report_machine("machine.account_told", counts).await,
        "ok"
    );
    rig.wait_for_starts(2).await;
    rig.first_acks_have(&fingerprint(HERE), counts, Some(counts))
        .await;
    assert_eq!(
        local.machine_status().await.unwrap().state,
        MachineState::Ok
    );
}

#[tokio::test]
async fn machine_copy_works_without_the_approved_settings_key_and_leaves_settings_untouched() {
    let mut rig = Rig::start_with(UpgradeFixture::MachineCopy {
        copied: false,
        settings: true,
    })
    .await;
    let mut wire = rig.machine_wire().await;
    let (_, plan) = control(&mut wire, &json!({"op":"config.stamp"}))
        .await
        .unwrap();
    let digest = plan["view"]["digest"]
        .as_str()
        .unwrap_or_else(|| panic!("{plan}"));
    let (_, stamped) = control(&mut wire, &json!({"op":"config.apply", "digest":digest}))
        .await
        .expect("needs --features subc-daemon/dev-desktop-approval, which answers the question");
    assert!(stamped["generation"].is_u64(), "{stamped}");
    let dir = rig.root.join("authority");
    let key = dir.join("test-key");
    assert!(key.is_file());
    // The test key backend opens its path lazily. A directory cannot be read
    // as a key even when the test happens to have elevated permissions.
    rig.process.kill().await.unwrap();
    fs::remove_file(&key).unwrap();
    fs::create_dir(&key).unwrap();
    let before = settings_files(&dir);
    mark_copy(rig.root.path());
    let marker = rig.root.join("plain-exitless.started");
    fs::write(
        rig.root.join("config/cortexkit/subc.jsonc"),
        json!({
            "version":1, "modules":{"plain-exitless":{
                "program":"/bin/sh", "protocol":"none", "enabled":true,
                "args":["-c", "printf 'ran\\n' > \"$1\"; exec sleep 300", "sh", marker],
            }}
        })
        .to_string(),
    )
    .unwrap();
    rig.restart_machine(HERE).await;
    let local = rig.machine_local().await;
    assert_eq!(
        local.machine_status().await.unwrap().state,
        MachineState::Copied
    );
    local
        .machine_begin(MachineDecision::ReplacesOld)
        .await
        .unwrap();
    local.machine_finish().await.unwrap();
    assert_eq!(
        local.machine_status().await.unwrap().state,
        MachineState::Ok
    );
    rig.no_starts().await;
    assert_eq!(settings_files(&dir), before);
}

fn settings_files(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut files = std::collections::BTreeMap::new();
    let mut directories = vec![root.to_path_buf()];
    while let Some(dir) = directories.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                directories.push(entry.path());
            } else {
                files.insert(entry.path(), fs::read(entry.path()).unwrap());
            }
        }
    }
    files
}

#[tokio::test]
async fn machine_copy_finish_restores_a_manual_enable_after_the_replacement_drain() {
    let rig = Rig::start_with(UpgradeFixture::MachineCopyWithManualStart).await;
    let mut local = rig.machine_wire().await;
    assert!(rig.starts("fixture-e").is_empty());
    let (kind, body) = control(
        &mut local,
        &json!({"op":"supervisor.set_enabled","module_id":"fixture-e","enabled":true}),
    )
    .await
    .unwrap();
    assert_eq!(kind, FrameType::Response, "{body}");
    rig.wait_for_starts(1).await;
    // Its first life has to reach its acknowledgement, or the second one counts as the first.
    rig.wait_for_event("fixture-e", "machine-ack", 1).await;
    let processes = rig.machine_processes();
    assert_eq!(
        rig.report_machine_with_key("machine.replaced", 1, true)
            .await,
        "ok"
    );
    stopped_processes(processes).await;
    let local = rig.machine_local().await;
    local
        .machine_begin(MachineDecision::ReplacesOld)
        .await
        .unwrap();
    local.machine_finish().await.unwrap();
    let status = local.machine_status().await.unwrap();
    assert!(status.state.needs_sign_in());
    assert_eq!(rig.starts("fixture-e").len(), 1);
    let (kind, body) = control(
        &mut rig.machine_wire().await,
        &json!({"op":"supervisor.set_enabled","module_id":"fixture-d","enabled":false}),
    )
    .await
    .unwrap();
    assert_eq!(kind, FrameType::Response, "{body}");
    assert_eq!(
        rig.report_machine(
            "machine.account_told",
            status.machine.counts_since_ms.unwrap()
        )
        .await,
        "ok"
    );
    rig.wait_for_event("fixture-e", "machine-ack", 2).await;
    assert_eq!(
        rig.report_machine(
            "machine.account_told",
            status.machine.counts_since_ms.unwrap()
        )
        .await,
        "ok"
    );
    assert_eq!(rig.starts("fixture-e").len(), 2);
    assert_eq!(rig.starts("fixture-d").len(), 1);
}

#[tokio::test]
async fn machine_copy_cancel_or_new_replacement_stops_both_sign_in_parts() {
    let rig = Rig::start_with(UpgradeFixture::MachineCopy {
        copied: false,
        settings: false,
    })
    .await;
    rig.wait_for_starts(1).await;
    let all = rig.machine_processes();
    assert_eq!(
        rig.report_machine_with_key("machine.replaced", 1, true)
            .await,
        "ok"
    );
    stopped_processes(all).await;
    let local = rig.machine_local().await;
    let mut previous = 1;
    for (starts, replace_again) in [(2, true), (3, false)] {
        local
            .machine_begin(MachineDecision::ReplacesOld)
            .await
            .unwrap();
        local.machine_finish().await.unwrap();
        let status = local.machine_status().await.unwrap();
        assert!(status.state.needs_sign_in());
        let counts = status.machine.counts_since_ms.unwrap();
        assert!(counts > previous);
        rig.sign_in_parts_only(starts, 1).await;
        let sign_in = rig.processes_of(SIGN_IN_PARTS);
        if replace_again {
            previous = counts + 1;
            assert_eq!(
                rig.report_machine_with_key("machine.replaced", previous, true)
                    .await,
                "ok"
            );
        } else {
            local.machine_drop().await.unwrap();
        }
        stopped_processes(sign_in).await;
        let status = local.machine_status().await.unwrap();
        assert_eq!(status.state, MachineState::Replaced);
        assert_eq!(status.machine.counts_since_ms, Some(counts));
        assert_eq!(status.replaced.unwrap().at_ms, previous);
        assert_eq!(status.pending, None);
    }
}

#[tokio::test]
async fn machine_copy_finish_with_a_different_key_starts_all_parts() {
    let rig = Rig::start_with(UpgradeFixture::MachineCopy {
        copied: false,
        settings: false,
    })
    .await;
    rig.wait_for_starts(1).await;
    let all = rig.machine_processes();
    assert_eq!(rig.report_machine("machine.replaced", 1).await, "ok");
    stopped_processes(all).await;
    let local = rig.machine_local().await;
    local
        .machine_begin(MachineDecision::ReplacesOld)
        .await
        .unwrap();
    local.machine_finish().await.unwrap();
    assert_eq!(
        local.machine_status().await.unwrap().state,
        MachineState::Ok
    );
    rig.wait_for_starts(2).await;
}

#[tokio::test]
async fn machine_copy_control_samples_from_daemon() {
    let mut rig = Rig::start_with(UpgradeFixture::MachineCopy {
        copied: true,
        settings: false,
    })
    .await;
    let mut local = rig.machine_wire().await;
    let mut samples = serde_json::Map::new();
    for (name, request) in [
        ("copied", json!({"op":"machine.status"})),
        ("invalid-control-body", json!({"op":"machine.begin"})),
        ("finish-without-begin", json!({"op":"machine.finish"})),
        (
            "begin-no",
            json!({"op":"machine.begin","decision":"replaces_old"}),
        ),
        (
            "begin-yes",
            json!({"op":"machine.begin","decision":"replaces_old"}),
        ),
        (
            "begin-again",
            json!({"op":"machine.begin","decision":"replaces_old"}),
        ),
        (
            "competing-decision",
            json!({"op":"machine.begin","decision":"keep_both"}),
        ),
        ("drop", json!({"op":"machine.drop"})),
        (
            "keep-both",
            json!({"op":"machine.begin","decision":"keep_both"}),
        ),
        (
            "vault-step",
            json!({"op":"machine.begin","decision":"replaces_old"}),
        ),
        ("finish", json!({"op":"machine.finish"})),
        ("ok", json!({"op":"machine.status"})),
        (
            "not-copied",
            json!({"op":"machine.begin","decision":"replaces_old"}),
        ),
    ] {
        if name == "begin-yes" {
            // The local verification provider can fail to ask at all. Give
            // it one unavailable answer before the successful confirmation.
            fs::write(
                rig.root.join("approvals"),
                format!("unavailable\n{}", "approve\n".repeat(12)),
            )
            .unwrap();
            drop(local);
            rig.restart_machine(HERE).await;
            local = rig.machine_wire().await;
            let no_answer = rpc_example(&mut local, request.clone()).await;
            assert!(no_answer["error"]["code"].is_string(), "{no_answer}");
            samples.insert("begin-no-answer".into(), no_answer);
        }
        if name == "finish" {
            let file = record(rig.root.path());
            let saved = fs::read(&file).unwrap();
            fs::remove_file(&file).unwrap();
            fs::create_dir(&file).unwrap();
            let unavailable = rpc_example(&mut local, request.clone()).await;
            assert_eq!(
                unavailable["error"]["code"], "machine_unavailable",
                "{unavailable}"
            );
            rig.no_starts().await;
            fs::remove_dir(&file).unwrap();
            fs::write(&file, saved).unwrap();
            samples.insert("finish-unavailable".into(), unavailable);
        }
        samples.insert(name.into(), rpc_example(&mut local, request).await);
    }
    let epoch = samples["ok"]["response"]["counts_since_ms"]
        .as_u64()
        .unwrap();
    let mut tcp = connect_authed_client(&rig.connection).await.unwrap();
    samples.insert(
        "sender-not-allowed".into(),
        rpc_example(&mut tcp, json!({"op":"machine.drop"})).await,
    );
    for (name, op, at_ms, expected) in [
        (
            "account-stale",
            "machine.account_told",
            epoch - 1,
            "machine_state_changed",
        ),
        ("account-told", "machine.account_told", epoch, "ok"),
        (
            "replacement-stale",
            "machine.replaced",
            epoch - 1,
            "machine_state_changed",
        ),
        ("replacement", "machine.replaced", epoch, "ok"),
    ] {
        let same_key = name == "replacement";
        assert_eq!(
            rig.report_machine_with_key(op, at_ms, same_key).await,
            expected
        );
        let response: Value =
            serde_json::from_slice(&fs::read(rig.root.join("machine-account-wire")).unwrap())
                .unwrap();
        let request = if op == "machine.replaced" {
            json!({"op":op,"at_ms":at_ms,"same_key":same_key})
        } else {
            json!({"op":op,"counts_since_ms":at_ms})
        };
        samples.insert(name.into(), example(request, response));
    }
    samples.insert(
        "replaced".into(),
        rpc_example(&mut local, json!({"op":"machine.status"})).await,
    );
    samples.insert(
        "take-its-place-back".into(),
        rpc_example(
            &mut local,
            json!({"op":"machine.begin","decision":"replaces_old"}),
        )
        .await,
    );
    samples.insert(
        "finish-replaced".into(),
        rpc_example(&mut local, json!({"op":"machine.finish"})).await,
    );
    let needs_sign_in = rpc_example(&mut local, json!({"op":"machine.status"})).await;
    assert_eq!(needs_sign_in["response"]["state"], "needs_sign_in");
    let since = needs_sign_in["response"]["counts_since_ms"]
        .as_u64()
        .unwrap();
    samples.insert("needs-sign-in".into(), needs_sign_in);
    assert_eq!(
        rig.report_machine("machine.account_told", since).await,
        "ok"
    );
    samples.insert(
        "sign-in-account-told".into(),
        example(
            json!({"op":"machine.account_told", "counts_since_ms":since}),
            serde_json::from_slice(&fs::read(rig.root.join("machine-account-wire")).unwrap())
                .unwrap(),
        ),
    );
    samples.insert(
        "after-sign-in".into(),
        rpc_example(&mut local, json!({"op":"machine.status"})).await,
    );
    let description = rig.describe().await.unwrap();
    let relevant = [
        "op",
        "machine_id",
        "system",
        "counts_since_ms",
        "counts_again_ms",
    ]
    .into_iter()
    .map(|name| (name.to_owned(), description[name].clone()))
    .collect();
    samples.insert(
        "server-describe".into(),
        example(json!({"op":"server.describe"}), Value::Object(relevant)),
    );
    drop(local);
    rig.restart_machine("").await;
    samples.insert(
        "unknown".into(),
        rpc_example(
            &mut rig.machine_wire().await,
            json!({"op":"machine.status"}),
        )
        .await,
    );
    for (name, sample) in &mut samples {
        normalize_sample_times(
            sample,
            epoch,
            matches!(
                name.as_str(),
                "take-its-place-back" | "needs-sign-in" | "unknown"
            ),
        );
    }
    let body = Value::Object(samples);
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/machine-copy-v1/control.json");
    let formatted = serde_json::to_string_pretty(&sorted(body)).unwrap() + "\n";
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        fs::write(path, formatted).unwrap();
    } else {
        assert_eq!(fs::read_to_string(path).unwrap(), formatted);
    }
}

async fn rpc_example(
    wire: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
    request: Value,
) -> Value {
    let (_, body) = control(wire, &request).await.unwrap();
    example(request, body)
}

fn example(request: Value, body: Value) -> Value {
    if body.get("code").is_some() {
        json!({"request":request,"error":body})
    } else {
        json!({"request":request,"response":body})
    }
}

fn normalize_sample_times(value: &mut Value, epoch: u64, later_question: bool) {
    const SAMPLE: u64 = 1798391000000;
    if let Some(fields) = value.as_object_mut() {
        for (name, value) in fields {
            if matches!(
                name.as_str(),
                "at_ms" | "counts_since_ms" | "counts_again_ms"
            ) {
                if let Some(actual) = value.as_u64() {
                    *value = json!(match actual.cmp(&epoch) {
                        std::cmp::Ordering::Less => SAMPLE - 1,
                        std::cmp::Ordering::Equal => SAMPLE,
                        std::cmp::Ordering::Greater => SAMPLE + 1,
                    });
                }
            } else if name == "pending" {
                if value["at_ms"].is_u64() {
                    value["at_ms"] = json!(if later_question {
                        SAMPLE + 1
                    } else {
                        SAMPLE - 1
                    });
                }
            } else {
                normalize_sample_times(value, epoch, later_question);
            }
        }
    }
}

/// The samples have their keys in order, also in a build where another crate turns on
/// serde_json's `preserve_order`.
pub(super) fn sorted(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let map: std::collections::BTreeMap<_, _> = map
                .into_iter()
                .map(|(key, value)| (key, sorted(value)))
                .collect();
            Value::Object(map.into_iter().collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}
