#![forbid(unsafe_code)]

use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process, thread,
    time::{Duration, Instant},
};

use cortexkit_doctor::{
    CheckOutput, Evidence, EvidenceValue, Finding, FindingId, Fix, FixOutput, LogSource, Manifest,
    ModuleId, PathCategory, Severity, Template, MAX_OUTPUT_BYTES,
};
use serde::Deserialize;
use subc_client_rs::{
    async_trait, HandlerOutcome, HealthReport, ModuleHandler, RequestCtx, ServeOptions,
};
use subc_protocol::manifest::{Concurrency, ModuleManifest, ProviderRole};

#[derive(Deserialize)]
#[serde(default)]
struct Scenario {
    check: String,
    full: Option<String>,
    full_retry: Option<String>,
    full_retry_finding: Option<String>,
    wait_stage: Option<String>,
    fix: String,
    fix_sentence: Option<String>,
    fix_progress: bool,
    manifest: String,
    needs_stop: bool,
    severity: Severity,
    finding: String,
    risky: bool,
    repository: String,
    check_sleep_ms: u64,
    fix_sleep_ms: u64,
    clean_after_fix: bool,
    repair_damage: bool,
    record_fix: bool,
    private_ref: Option<String>,
    private_path: Option<String>,
    cause_project: Option<String>,
    record_stages: bool,
    manifest_sleep_ms: u64,
    log_template: Option<String>,
}

impl Default for Scenario {
    fn default() -> Self {
        Self {
            check: "findings".into(),
            full: None,
            full_retry: None,
            full_retry_finding: None,
            wait_stage: None,
            fix: "fixed".into(),
            fix_sentence: None,
            fix_progress: false,
            manifest: "valid".into(),
            needs_stop: false,
            severity: Severity::Warning,
            finding: "module.failed".into(),
            risky: false,
            repository: "https://github.com/example/doctor-fixture".into(),
            check_sleep_ms: 0,
            fix_sleep_ms: 0,
            clean_after_fix: false,
            repair_damage: false,
            record_fix: false,
            private_ref: None,
            private_path: None,
            cause_project: None,
            record_stages: false,
            manifest_sleep_ms: 0,
            log_template: None,
        }
    }
}

fn main() {
    let executable = env::current_exe().unwrap();
    #[cfg(target_os = "linux")]
    if env::args().nth(1).as_deref() == Some("--hold-check-child") {
        thread::sleep(Duration::from_secs(60));
        return;
    }
    let name = executable.file_stem().unwrap().to_string_lossy();
    if name == "gh" {
        fake_gh();
        return;
    }
    if name == "ck-account" {
        fake_ck_account();
    }
    #[cfg(windows)]
    if name == "node" {
        fake_node(&executable);
        return;
    }
    #[cfg(windows)]
    if env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--redirect-doctor-cli")
    {
        redirect_doctor_cli();
        return;
    }
    let home = PathBuf::from(env::var_os("XDG_DATA_HOME").expect("data home"));
    let root = home.join("doctor-fixture");
    // A test can give the whole answer.
    if let Ok(answer) = fs::read(root.join(format!("{name}.answer"))) {
        io::stdout().write_all(&answer).unwrap();
        return;
    }
    let mut scenario: Scenario =
        serde_json::from_slice(&fs::read(root.join(format!("{name}.json"))).unwrap()).unwrap();
    let marker = root.join(format!("{name}.fixed"));
    let damage = scenario
        .repair_damage
        .then(|| root.join(format!("{name}.damaged")));
    if let Some(damage) = &damage {
        if env::var_os("SUBC_MODULE_ID").is_some() {
            return serve_module(damage);
        }
    }
    let args = env::args().skip(1).collect::<Vec<_>>();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    let fixed = damage
        .as_ref()
        .map_or_else(|| marker.exists(), |damage| !damage.exists());
    let stage_path = |stage: &str, event: &str| root.join(format!("{name}.{stage}.{event}"));
    let stage = match args.as_slice() {
        ["doctor", "check", "--json"] if fixed => "recheck",
        ["doctor", "check", "--json"] => "check",
        ["doctor", "check", "--full", "--json"] if scenario.full.is_some() => {
            if scenario.full_retry.is_some() && stage_path("full", "finished").exists() {
                "full-retry"
            } else {
                "full"
            }
        }
        ["doctor", "fix", _, "--digest", _, "--full"] => "fix-full",
        ["doctor", "fix", ..] => "fix",
        ["doctor", "manifest"] => "manifest",
        _ => process::exit(2),
    };
    let stage_identity = scenario.record_stages.then(|| {
        let pid = process::id();
        let start_time = subc_os::start_time(pid).expect("read fixture process start time");
        serde_json::json!({"pid": pid, "start_time": start_time, "image": executable}).to_string()
    });
    let record_stage = |event: &str| {
        if let Some(identity) = &stage_identity {
            fs::write(stage_path(stage, event), identity).unwrap();
        }
    };
    record_stage("started");
    if stage == "fix" && scenario.fix_progress {
        eprintln!(r#"{{"schema":"ck.doctor-fix-progress/v1","sentence":"Reading the fixture."}}"#);
        eprintln!(
            r#"{{"schema":"ck.doctor-fix-progress/v1","sentence":"Checking the fixture.","done":3,"of":5}}"#
        );
    }
    if scenario.wait_stage.as_deref() == Some(stage) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !stage_path(stage, "release").exists() {
            assert!(Instant::now() < deadline, "fixture stage was not released");
            thread::sleep(Duration::from_millis(10));
        }
    }
    match args.as_slice() {
        ["doctor", "check", "--json"] => check(&scenario, &scenario.check, fixed),
        ["doctor", "check", "--full", "--json"] => {
            let check_kind = if stage == "full-retry" {
                if let Some(finding) = scenario.full_retry_finding.take() {
                    scenario.finding = finding;
                }
                scenario.full_retry.as_deref().unwrap()
            } else {
                scenario.full.as_deref().unwrap()
            };
            #[cfg(target_os = "linux")]
            if check_kind == "sleep_with_child" {
                let mut child = process::Command::new(&executable)
                    .arg("--hold-check-child")
                    .spawn()
                    .unwrap();
                let pid = child.id();
                let start_time = subc_os::start_time(pid).expect("read child process start time");
                fs::write(
                    stage_path("check-child", "started"),
                    serde_json::json!({"pid":pid,"start_time":start_time,"image":executable})
                        .to_string(),
                )
                .unwrap();
                child.wait().unwrap();
                return;
            }
            check(&scenario, check_kind, fixed);
        }
        ["doctor", "fix", id, "--digest", digest]
        | ["doctor", "fix", id, "--digest", digest, "--full"] => {
            if scenario.record_fix || scenario.clean_after_fix {
                fs::write(&marker, b"fix called\n").unwrap();
            }
            fix(&scenario, id, digest, damage.as_deref());
        }
        ["doctor", "manifest"] => manifest(&scenario),
        _ => process::exit(2),
    }
    record_stage("finished");
}

fn emit(value: impl serde::Serialize) {
    serde_json::to_writer(io::stdout().lock(), &value).unwrap();
    println!();
}

fn finding(scenario: &Scenario) -> Finding {
    let id = FindingId::new(&scenario.finding).unwrap();
    let steps = vec![
        "Reset the fixture state.".into(),
        "Verify the fixture state.".into(),
    ];
    let fix = if scenario.risky {
        Fix::risky
    } else {
        Fix::safe
    };
    // The test observes the real supervisor before letting the repair remove
    // the damage marker.
    let timeout_ms = if scenario.repair_damage {
        15_000
    } else {
        4_000
    };
    let fix = fix(&id, scenario.needs_stop, steps, timeout_ms).unwrap();
    let mut evidence = vec![Evidence::new("attempts", EvidenceValue::Count(3)).unwrap()];
    if let Some(reference) = &scenario.private_ref {
        evidence.push(Evidence::new("reference", EvidenceValue::Ref(reference.clone())).unwrap());
    }
    if let Some(path) = &scenario.private_path {
        evidence.push(
            Evidence::new(
                "file",
                EvidenceValue::Path {
                    category: PathCategory::Data,
                    path: path.clone(),
                },
            )
            .unwrap(),
        );
    }
    let finding = Finding::new(
        id,
        scenario.severity,
        "The fixture state needs repair.",
        evidence,
        fix,
    )
    .unwrap();
    match &scenario.cause_project {
        Some(project)
            if env::var("CORTEXKIT_DOCTOR_READS")
                .is_ok_and(|reads| reads.split(',').any(|entry| entry == "causes/v1")) =>
        {
            use cortexkit_causes::{Cause, Group, Value};
            finding
                .with_causes(vec![
                    Cause::new("fixture_stale", Group::SETTINGS)
                        .with_value("project", Value::thing(project)),
                    Cause::new("store_locked", Group::WAIT).with_module("fixture-store"),
                ])
                .unwrap()
        }
        _ => finding,
    }
}

fn check(scenario: &Scenario, check_kind: &str, fixed: bool) {
    thread::sleep(Duration::from_millis(scenario.check_sleep_ms));
    match check_kind {
        "findings" if !(fixed && scenario.clean_after_fix) => {
            emit(CheckOutput::new(vec![finding(scenario)]).unwrap())
        }
        "findings" | "quick" | "clean" => emit(CheckOutput::new(vec![]).unwrap()),
        "unknown" => process::exit(2),
        "usage_exit_one" | "usage_exit_sixty_four" => {
            eprintln!("usage: fixture start");
            process::exit(if check_kind == "usage_exit_one" {
                1
            } else {
                64
            });
        }
        "usage_with_output" => {
            println!("check failed");
            process::exit(2);
        }
        "crash" => {
            println!("discarded fixture stdout");
            eprintln!("discarded fixture stderr");
            process::exit(41);
        }
        "panic" => panic!("the fixture check panicked"),
        "sleep" => thread::sleep(Duration::from_secs(60)),
        "invalid" => println!("discarded fixture non-JSON"),
        "oversize" => {
            let _ = io::stdout().write_all(&vec![b'X'; MAX_OUTPUT_BYTES + 1]);
        }
        other => panic!("unknown check scenario: {other}"),
    }
}

#[cfg(windows)]
fn fake_node(executable: &std::path::Path) {
    let args = env::args().skip(1).collect::<Vec<_>>();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    let version = || {
        fs::read_to_string(executable.with_extension("version"))
            .unwrap_or_else(|_| "v22.19.0".into())
    };
    match args.as_slice() {
        ["-p", _] => println!("{}\n{}", executable.display(), version()),
        ["--version"] => println!("{}", version()),
        [_, "--version"] => println!("v1.6.0"),
        [_, "auth", "check", "--provider", "anthropic", "--json"] => {
            println!(r#"{{"status":"ready","provider":"anthropic"}}"#);
        }
        [_, "--system-prompt", ..] => {
            fs::write("launch-argv", format!("{}\n", args.join("\n"))).unwrap();
            let environment = env::vars()
                .map(|(name, value)| format!("{name}={value}\n"))
                .collect::<String>();
            fs::write("launch-env", environment).unwrap();
            let cwd = env::current_dir().unwrap();
            fs::write("launch-cwd", format!("{}\n", cwd.display())).unwrap();
            process::exit(23);
        }
        _ => process::exit(99),
    }
}

fn fake_ck_account() -> ! {
    use io::Read as _;

    let dir = PathBuf::from(env::var_os("CK_ACCOUNT_FAKE_DIR").expect("CK_ACCOUNT_FAKE_DIR"));
    let args: Vec<String> = env::args().skip(1).collect();
    fs::write(dir.join("pid"), process::id().to_string()).unwrap();
    fs::write(dir.join("args"), format!("{}\n", args.join("\n"))).unwrap();
    fs::write(
        dir.join("confirm-env"),
        env::var("CORTEXKIT_TERMINAL_CONFIRM").unwrap_or_default(),
    )
    .unwrap();
    fs::write(
        dir.join("marker-env"),
        env::var("CK_ACCOUNT_MARKER").unwrap_or_default(),
    )
    .unwrap();

    // With closed (null) stdin this returns EOF at once. If a caller left an
    // open pipe attached to stdin, this blocks and doctor's deadline fires.
    let mut byte = [0u8; 1];
    let stdin_read = io::stdin().read(&mut byte);
    fs::write(
        dir.join("stdin"),
        match stdin_read {
            Ok(0) => "eof".to_owned(),
            Ok(_) => "data".to_owned(),
            Err(error) => format!("error: {error}"),
        },
    )
    .unwrap();

    let config: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("config.json")).unwrap()).unwrap();
    let sleep_ms = config["sleep_ms"].as_u64().unwrap_or(0);
    if sleep_ms > 0 {
        thread::sleep(Duration::from_millis(sleep_ms));
    }
    fs::write(dir.join("after-sleep"), b"reached").unwrap();

    if let Some(hex) = config["stdout_hex"].as_str() {
        let raw = hex.as_bytes();
        let mut bytes = Vec::with_capacity(raw.len() / 2);
        for pair in raw.chunks(2) {
            let text = std::str::from_utf8(pair).unwrap();
            bytes.push(u8::from_str_radix(text, 16).unwrap());
        }
        io::stdout().write_all(&bytes).unwrap();
        io::stdout().flush().unwrap();
    } else if let Some(text) = config["stdout"].as_str() {
        println!("{text}");
        io::stdout().flush().unwrap();
    }
    eprintln!(
        "{}",
        config["stderr"]
            .as_str()
            .unwrap_or("PRIVATE_ACCOUNT_STDERR_SENTINEL")
    );
    process::exit(config["exit"].as_i64().unwrap_or(0) as i32);
}

fn fake_gh() {
    let args = env::args().skip(1).collect::<Vec<_>>();
    let kind = &args[0];
    let host = env::var("GH_HOST").unwrap();
    assert_eq!(env::var("GH_PROMPT_DISABLED").unwrap(), "1");
    fs::write(
        format!("gh.{kind}"),
        format!("{host}\n{}\n", args.join("\n")),
    )
    .unwrap();
    let (auth, create, sleep_ms) =
        serde_json::from_slice::<(i32, i32, u64)>(&fs::read("gh.json").unwrap()).unwrap();
    let code = match kind.as_str() {
        "auth" if args.get(4).is_some_and(|arg| arg == "--json") => {
            assert_eq!(
                args,
                [
                    "auth",
                    "status",
                    "--hostname",
                    "github.com",
                    "--json",
                    "hosts"
                ]
            );
            thread::sleep(Duration::from_millis(sleep_ms));
            if let Ok(bytes) = fs::read("gh.preview") {
                io::stdout().write_all(&bytes).unwrap();
            }
            auth
        }
        "auth" => auth,
        "issue" => {
            let index = args.iter().position(|arg| arg == "--body-file").unwrap();
            let body = &args[index + 1];
            if body == "-" {
                let mut output = fs::File::create("body.sent").unwrap();
                io::copy(&mut io::stdin().lock(), &mut output).unwrap();
            } else {
                fs::copy(body, "body.sent").unwrap();
            }
            thread::sleep(Duration::from_millis(sleep_ms));
            let repo = args.iter().position(|arg| arg == "--repo").unwrap();
            println!("https://{}/issues/1", args[repo + 1]);
            create
        }
        _ => 99,
    };
    process::exit(code);
}

#[cfg(windows)]
#[tokio::main(flavor = "current_thread")]
async fn redirect_doctor_cli() {
    subc_jobobject::ensure_root_job().unwrap();
    subc_os::windows_console_test::restore_ctrl_c().expect("enable Ctrl-C in the test console");
    // Keep the launcher alive when the pseudoconsole sends a control event to
    // its console. ck receives the same event and owns cleanup and exit status.
    let _ctrl_c = tokio::signal::windows::ctrl_c().unwrap();
    let mut args = env::args_os().skip(2);
    let program = args.next().unwrap();
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .stdout(fs::File::create("stdout").unwrap())
        .kill_on_drop(true);
    if env::var_os("CK_TEST_REDIRECT_STDIN").is_some() {
        command.stdin(process::Stdio::piped());
    }
    let mut child = command.spawn().unwrap();
    if let Some(mut stdin) = child.stdin.take() {
        tokio::io::AsyncWriteExt::write_all(&mut stdin, b"yes\n")
            .await
            .unwrap();
    }
    process::exit(child.wait().await.unwrap().code().unwrap());
}

fn fix(scenario: &Scenario, id: &str, digest: &str, damage: Option<&Path>) {
    let offered = finding(scenario);
    if id != offered.id().as_str() || digest != offered.fix().plan().unwrap().digest() {
        emit(FixOutput::refused("plan_changed").unwrap());
        return;
    }
    thread::sleep(Duration::from_millis(scenario.fix_sleep_ms));
    let output = match scenario.fix.as_str() {
        "asks" => ask_in_the_terminal(),
        "fixed" => {
            if let Some(damage) = damage {
                let _lock = module_lock(damage);
                fs::remove_file(damage).unwrap();
            }
            FixOutput::fixed()
        }
        "sleep" => {
            thread::sleep(Duration::from_secs(3));
            FixOutput::fixed()
        }
        "invalid" => {
            println!("discarded fixture non-JSON fix");
            return;
        }
        "failed" => FixOutput::failed("repair_failed").unwrap(),
        "refused" | "module_running" => FixOutput::refused("module_running").unwrap(),
        "plan_changed" => FixOutput::refused("plan_changed").unwrap(),
        "no_presence_prompt" => FixOutput::refused("no_presence_prompt").unwrap(),
        other => panic!("unknown fix scenario: {other}"),
    };
    emit(if let Some(sentence) = &scenario.fix_sentence {
        output.with_sentence(sentence).unwrap()
    } else {
        output
    });
}

/// Asks as polkit does for a part: only the agent that is registered for this very
/// process can show the question. Without one, polkit says at once that nobody can be
/// asked. The stand-in for the agent keeps a folder for each process it serves.
fn ask_in_the_terminal() -> FixOutput {
    let pid = process::id();
    let start_time = subc_os::start_time(pid).expect("read fixture process start time");
    let served = PathBuf::from(env::var_os("XDG_DATA_HOME").expect("data home"))
        .join("agents")
        .join(format!("{pid},{start_time}"));
    if !served.exists() {
        return FixOutput::refused("no_presence_prompt").unwrap();
    }
    fs::write(served.join("question"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(typed) = fs::read_to_string(served.join("answer")) {
            return if typed == "the password\n" {
                FixOutput::fixed()
            } else {
                FixOutput::refused("not_confirmed").unwrap()
            };
        }
        assert!(Instant::now() < deadline, "the question was not answered");
        thread::sleep(Duration::from_millis(10));
    }
}

// The server owns the lock until it exits. The fix cannot clear the damage
// while a server is still using the same state, even before it registers.
fn module_lock(damage: &Path) -> fs::File {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(damage.with_extension("module-lock"))
        .unwrap();
    file.try_lock().expect("module and repair must not overlap");
    file
}

fn serve_module(damage: &Path) {
    let _lock = module_lock(damage);
    if damage.exists() {
        eprintln!("Fixture state is damaged");
        process::exit(42);
    }
    let manifest = ModuleManifest::builder("doctor-fixture", "1.0.0")
        .provides(vec![ProviderRole::ToolProvider {
            tools: vec![],
            identity_scope: vec![],
            concurrency: Concurrency::ModuleManaged,
            emits_push: false,
            sub_supervises: false,
        }])
        .build();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(ServeOptions::default().serve(manifest, RepairableModule))
        .unwrap();
}

struct RepairableModule;

#[async_trait]
impl ModuleHandler for RepairableModule {
    async fn handle(&self, _: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Response(body)
    }

    async fn health(&self) -> HealthReport {
        HealthReport::ok()
    }
}

fn manifest(scenario: &Scenario) {
    thread::sleep(Duration::from_millis(scenario.manifest_sleep_ms));
    let repository = if scenario.manifest == "invalid_repository" {
        "https://github.com/example/doctor-fixture"
    } else {
        &scenario.repository
    };
    let module = ModuleId::new("doctor-fixture").unwrap();
    let logs = if scenario.manifest == "stderr_log" {
        LogSource::run(&module)
    } else {
        LogSource::new("*.jsonl").unwrap()
    };
    let manifest = Manifest::new(
        module,
        repository,
        vec![logs],
        scenario
            .log_template
            .as_ref()
            .map(|text| Template::new("fixture", text, vec![]).unwrap())
            .into_iter()
            .collect(),
    )
    .unwrap();
    match scenario.manifest.as_str() {
        "valid" | "stderr_log" => io::stdout()
            .write_all(&manifest.to_canonical_bytes().unwrap())
            .unwrap(),
        "invalid_repository" => {
            let mut value = serde_json::to_value(manifest).unwrap();
            value["repository"] = "https://github.com/example/..".into();
            emit(value);
        }
        "sleep" | "hanging" => thread::sleep(Duration::from_secs(60)),
        other => panic!("unknown manifest scenario: {other}"),
    }
}
