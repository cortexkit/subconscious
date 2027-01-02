#![forbid(unsafe_code)]

//! Every program that a restore in `tests/restore_run.rs` deals with, except the
//! service and `ck` themselves. The name of its file says which one it is:
//!
//! - `copier`, `keeper`, `bystander`: `ck` copies their files. They only take
//!   the restored data over at their start.
//! - `mover`: its own program exchanges the store while the module is stopped.
//!   The running module answers `restore.here` and `restore.here_since`, and its
//!   manifest says so.
//! - `talker`: its own program adds the data while the module runs. Only the
//!   program can say what is here.
//! - `engram`: stands in for Backup and Restore. It answers what `ck` asks and
//!   tells the service that the backup and each folder are ready.
//! - `callosum`: reports changes to the account's list of computers.
//!
//! For the real parts of `restore_run/real_parts.rs`, `engram` hands over what
//! lies in `<root>/fixture/prepared/<module>`.
//!
//! `<root>/fixture` steers it, where `<root>` is the folder above
//! `XDG_DATA_HOME`: a file `refuse-<phase>-<module>` makes that phase refuse,
//! `slow-<phase>-<module>` makes it take longer, and `backup` holds what the
//! backup has. `lost-in-account` keeps the lost computer in the account, and with
//! `wrong-key-engram` a real vault hears that the typed recovery key is wrong.
//! `earlier-key-claustrum` makes the vault's own step ask for an earlier recovery key;
//! it holds the name of the recorded refusal. The step then leaves `vault-asks`, which
//! stands for what the vault remembers until it restarts, so a test that deletes the file
//! restarts the vault. With `forgetful-vault` it never remembers.
//! Everything it does is appended to `log`, so the test can see whether two
//! programs ever wrote at once.

use std::{
    ffi::OsString,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use cortexkit_restore::{
    answer::{Answer, AnswerResult, HereNow},
    call::Call,
    folder::{restore_json_sha256, Computer, FolderEntry, Handoff, Refusal, Restored, Undone},
};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use subc_client_rs::{
    async_trait, CallOptions, ConsumerOptions, HandlerOutcome, HealthReport, ModuleHandle,
    ModuleHandler, RequestCtx, ServeOptions, SubcConsumer,
};
use subc_control::restore::{
    RestoreBackupReadyRequest, RestorePreparedRequest, RestoreRunReply, RestoreSeenBackup,
    RestoreSeenComputer,
};
use subc_protocol::{
    manifest::{
        Concurrency, ManagementOperation, ManagementOperationKind, ModuleManifest, ProviderRole,
    },
    BindIdentity, RouteTarget,
};

fn root() -> PathBuf {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("XDG_DATA_HOME"));
    data.parent().unwrap().to_owned()
}

fn flag(kind: &str, phase: &str, module: &str) -> Option<String> {
    fs::read_to_string(
        root()
            .join("fixture")
            .join(format!("{kind}-{phase}-{module}")),
    )
    .ok()
}

fn log(module: &str, what: &str, at: &str) {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let line =
        json!({"module": module, "what": what, "at": at, "pid": std::process::id(), "ms": ms});
    // One short write to a file opened for appending can't mix with another's.
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root().join("fixture/log"))
        .unwrap()
        .write_all(format!("{line}\n").as_bytes())
        .unwrap();
}

fn data(module: &str) -> PathBuf {
    root().join("data/cortexkit").join(module)
}

fn main() {
    let program = std::env::current_exe().unwrap();
    let name = program.file_stem().unwrap().to_str().unwrap();
    let name = if name == "ck-claustrum" {
        "claustrum"
    } else {
        name
    };
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    match args.first().and_then(|word| word.to_str()) {
        Some("restore") => std::process::exit(runtime.block_on(restore(name, &args[1..]))),
        Some("restore-key") => std::process::exit(restore_key(&args)),
        Some("--version") => println!("{name} 1.0.0"),
        _ if flag("dead", "program", name).is_some() => std::process::exit(1),
        _ => runtime.block_on(serve(name)),
    }
}

/// What the real vault's command printed in this case, and its exit code.
fn recorded(name: &str) -> (String, i32) {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("restore-key-earlier-v1/cases.json")).unwrap();
    let case = cases.iter().find(|case| case["case"] == name).unwrap();
    (
        case["stdout"].as_str().unwrap().to_owned(),
        case["exit"].as_i64().unwrap() as i32,
    )
}

/// The words of an earlier key for this run, or, without words, to go on without it.
fn earlier_key(run: &str, words: Option<&str>) -> i32 {
    let fixture = root().join("fixture");
    let what = if words.is_some() {
        "earlier_key"
    } else {
        "earlier_skip"
    };
    let asked = fs::read_to_string(fixture.join("vault-asks"));
    if asked.ok().as_deref() != Some(run) {
        log("vault", what, "forgot");
        println!(r#"{{"result":"refused","code":"recovery_unavailable"}}"#);
        return 1;
    }
    let names_the_key = flag("earlier", "key", "claustrum").as_deref() == Some("earlier_with_id");
    let right = words == Some(include_str!("restore-words.txt"));
    let case = match words {
        Some(words) if words.contains("incorrect") => {
            log("vault", what, "wrong");
            println!(r#"{{"result":"refused","code":"recovery_key_wrong"}}"#);
            return 1;
        }
        Some(_) if !right && names_the_key => {
            log("vault", what, "other");
            "wrong_second_key"
        }
        Some(_) => {
            fs::write(
                fixture.join("earlier-given"),
                if right { "right" } else { "other" },
            )
            .unwrap();
            log("vault", what, "accepted");
            "accepted_second_key"
        }
        None => {
            fs::write(fixture.join("earlier-given"), "skipped").unwrap();
            log("vault", what, "accepted");
            "skip"
        }
    };
    let (stdout, exit) = recorded(case);
    print!("{stdout}");
    exit
}

/// The vault's own step in a backup that opens with an earlier key.
fn earlier_step(refusal: &str, phase: &str, run: &str) -> Answer {
    let fixture = root().join("fixture");
    let given = fs::read_to_string(fixture.join("earlier-given")).unwrap_or_default();
    let case = match given.as_str() {
        "right" => {
            log("claustrum", phase, "has_key");
            return if phase == "check" {
                Answer::new(AnswerResult::WouldPlace, "It would work.")
            } else {
                Answer::new(AnswerResult::Placed, "The sign-ins and keys are back.")
            };
        }
        "skipped" => {
            log("claustrum", phase, "skipped");
            "nothing_after_skip"
        }
        _ => {
            // Words that the backup didn't open with are forgotten.
            let _ = fs::remove_file(fixture.join("earlier-given"));
            if !fixture.join("forgetful-vault").exists() {
                fs::write(fixture.join("vault-asks"), run).unwrap();
            }
            log("claustrum", phase, "needs_key");
            refusal
        }
    };
    serde_json::from_str(&recorded(case).0).unwrap()
}

fn restore_key(args: &[OsString]) -> i32 {
    use std::io::Read as _;

    if let Ok(case) = fs::read_to_string(root().join("fixture/app-key-case")) {
        return app_key(args, &case);
    }
    const WORDS: &str = include_str!("restore-words.txt");
    let args: Vec<_> = args.iter().map(|arg| arg.to_str().unwrap()).collect();
    if !matches!(
        *args,
        ["restore-key", "--stdin"] | ["restore-key", "--stdin" | "--skip", "--run", _]
    ) || std::env::var("FIXTURE_VAULT_ENV").as_deref() != Ok("from the service settings")
        || std::env::vars_os().any(|(name, value)| {
            [name, value]
                .iter()
                .any(|text| text.to_string_lossy().contains("beech cedar clover"))
        })
    {
        return 2;
    }
    if let ["restore-key", "--skip", _, run] = *args {
        return earlier_key(run, None);
    }
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).unwrap();
    if let ["restore-key", "--stdin", _, run] = *args {
        eprintln!("fixture vault output must not reach the terminal");
        return earlier_key(run, Some(&input));
    }
    let accepted = input == WORDS;
    log(
        "vault",
        "recovery_key",
        if accepted { "accepted" } else { "wrong" },
    );
    eprintln!("fixture vault output must not reach the terminal");
    if accepted {
        fs::write(root().join("fixture/key-accepted"), "").unwrap();
        println!(r#"{{"result":"accepted"}}"#);
        0
    } else {
        println!(r#"{{"result":"refused","code":"recovery_key_wrong"}}"#);
        1
    }
}

fn app_key(args: &[OsString], name: &str) -> i32 {
    use std::io::Read as _;

    let vectors: Value = serde_json::from_str(include_str!(
        "../../../../vectors/ck-restore-key-v1/answers.json"
    ))
    .unwrap();
    let case = vectors["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["case"] == name)
        .unwrap();
    let mut calls = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root().join("fixture/app-key-calls"))
        .unwrap();
    writeln!(calls, "{name}").unwrap();
    let words = vectors["words"].as_str().unwrap();
    let helper = &case["helper"];
    let expected = helper["args"].as_array().unwrap();
    if !args
        .iter()
        .map(|arg| arg.to_str())
        .eq(expected.iter().map(Value::as_str))
        || std::env::var("FIXTURE_VAULT_ENV").as_deref() != Ok("from the service settings")
        || std::env::var_os("SUBC_CONNECTION_FILE").map(PathBuf::from)
            != Some(root().join("run/subc-connection.json"))
        || std::env::vars_os().any(|(name, value)| {
            [name, value]
                .iter()
                .any(|text| text.to_string_lossy().contains("blornik"))
        })
    {
        return 2;
    }
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).unwrap();
    let expected_input = if expected[1] == "--skip" {
        String::new()
    } else {
        format!("{words}\n")
    };
    if input != expected_input {
        return 2;
    }
    eprint!("stand-in diagnostic: {input}");
    match helper["reply"].as_str() {
        Some("echo") => print!("{input}"),
        Some("echo_id") => println!(
            "{}",
            json!({
                "result": "refused", "code": "recovery_other_key", "needs_key_id": input,
            })
        ),
        _ => println!("{}", helper["reply"]),
    }
    helper["exit"].as_i64().unwrap() as i32
}

/// What a module's own program does when `ck` calls it.
async fn restore(module: &str, args: &[OsString]) -> i32 {
    let Ok(call) = Call::parse(args) else {
        return 2;
    };
    let words: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
    let phase = match words[0].as_ref() {
        "--here" => "here",
        "--undo" => "undo",
        _ if words.iter().any(|word| word == "--check") => "check",
        _ => "place",
    };
    let run = words
        .iter()
        .position(|word| word == "--run")
        .map(|at| words[at + 1].to_string());
    #[cfg(unix)]
    let mut stop =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
    #[cfg(windows)]
    let mut stop = tokio::signal::windows::ctrl_break().unwrap();
    log(module, phase, "begin");
    let answer = tokio::select! {
        value = answer(module, phase, run.as_deref(), Path::new(&args[0]), args) => value,
        Some(()) = stop.recv() => Answer::refused("stopped", "The restore was asked to stop."),
    };
    log(module, phase, "end");
    let _ = call;
    answer.write_to(&mut std::io::stdout()).unwrap()
}

async fn answer(
    module: &str,
    phase: &str,
    run: Option<&str>,
    folder: &Path,
    args: &[OsString],
) -> Answer {
    let unknown = |why: &str| {
        log(module, "restore.run", why);
        Answer::refused("run_unknown", "The service doesn't know this restore.")
    };
    // Only the modules that restore while running are told which service is theirs.
    if std::env::var_os("SUBC_CONNECTION_FILE").is_some()
        != matches!(module, "talker" | "claustrum")
    {
        return Answer::refused("run_unknown", "The wrong program knows the service.");
    }
    if let Some(run) = run {
        // As a real one does: the service says which step it is and which
        // folders count, not the caller.
        let service = match SubcConsumer::connect_default_local(ConsumerOptions::default()).await {
            Ok(service) => service,
            Err(error) => return unknown(&format!("could not connect: {error}")),
        };
        let reply = match service.restore_run(run, Duration::from_secs(10)).await {
            Ok(reply) => reply,
            Err(error) => return unknown(&format!("could not read the run: {error}")),
        };
        let reply: RestoreRunReply = serde_json::from_value(reply).unwrap();
        let Some(step) = reply.step.filter(|_| reply.plan.is_some()) else {
            return unknown("the reply had no plan or open step");
        };
        let named = match phase {
            "undo" => step.undo.as_deref() == Some(Path::new(&args[1])),
            "here" => true,
            _ => step.folder.as_deref() == Some(folder),
        };
        if step.module != module || step.phase.as_str() != phase || !named {
            return unknown(&format!("the reply named a different step: {step:?}"));
        }
        // A real part looks at the disk that the undo folder is on before it prepares anything.
        if phase == "prepare" {
            let undo = step.undo.as_deref().map(fs::read_dir);
            if !undo.is_some_and(|undo| undo.is_ok_and(|mut undo| undo.next().is_none())) {
                return Answer::refused(
                    "folder_unreadable",
                    "The undo folder isn't there or isn't empty.",
                );
            }
        }
        if matches!(phase, "check" | "place") {
            let plan = reply.plan.unwrap();
            if module == "claustrum" {
                let row = plan
                    .modules
                    .iter()
                    .find(|row| row.module == module)
                    .unwrap();
                if let Some(code) = row
                    .extra
                    .get("warning")
                    .and_then(|warning| warning["code"].as_str())
                {
                    log(module, "confirmed_warning", code);
                }
            }
            let handoff = Handoff::open(folder, module);
            // Real parts resolve both paths, so the folder has to be there at the check, too.
            let undo = |path: Option<PathBuf>| path.and_then(|path| path.canonicalize().ok());
            let written = handoff.as_ref().ok();
            let written = written.and_then(|handoff| handoff.undo.clone());
            let written = undo(written.map(PathBuf::from));
            if written.is_none() || written != undo(step.undo.clone()) {
                return Answer::refused(
                    "folder_unreadable",
                    "The undo folder does not match the confirmed restore step.",
                );
            }
            if !handoff.is_ok_and(|handoff| {
                let expected = plan.lost.as_ref().map(|lost| lost.machine_id.as_str());
                let named = handoff
                    .computer
                    .as_ref()
                    .and_then(|computer| computer.machine_id.as_deref());
                handoff.this_computer == plan.this_computer
                    && (plan.this_computer || named == expected)
            }) {
                return Answer::refused(
                    "folder_unreadable",
                    "The computer in the backup does not match the restore plan.",
                );
            }
        }
    }
    let data = data(module);
    let here_now = flag("here", "now", module).map_or_else(Vec::new, |rows| {
        serde_json::from_str::<Vec<HereNow>>(&rows).unwrap()
    });
    if let Some(ms) = flag("slow", phase, module) {
        tokio::time::sleep(Duration::from_millis(ms.trim().parse().unwrap())).await;
    }
    if run.is_some() && flag("park", phase, module).is_some() {
        let parked = root()
            .join("fixture")
            .join(format!("parked-{phase}-{module}"));
        fs::write(parked, b"ready").unwrap();
        while flag("park", phase, module).is_some() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    // Without a run it's the question before the plan, where a refusal means that
    // there is no restore at all.
    let phase_or_plan = if run.is_some() { phase } else { "plan" };
    if let Some(sentence) = flag("sentence", phase_or_plan, module) {
        return Answer::refused("connect_first", sentence);
    }
    if flag("refuse", phase_or_plan, module).is_some() {
        return Answer::refused("fixture_refused", "The test asked for this refusal.");
    }
    if flag("needs-key", phase_or_plan, module).is_some()
        && !root().join("fixture/key-accepted").exists()
    {
        log(module, phase, "needs_key");
        return Answer::refused("needs_recovery_key", "This needs your recovery key.");
    }
    if matches!(phase, "check" | "place") {
        if let Some(refusal) = flag("earlier", "key", module) {
            return earlier_step(&refusal, phase, run.unwrap());
        }
    }
    match phase {
        "here" => {
            let mut answer = Answer::new(AnswerResult::Nothing, "Nothing changes.");
            answer.here_now = here_now;
            answer
        }
        "check" | "place"
            if module == "claustrum"
                && !Handoff::open(folder, module)
                    .unwrap()
                    .entries
                    .iter()
                    .any(|entry| entry.id == "claustrum/recovery") =>
        {
            log(module, phase, "nothing");
            let mut answer = Answer::new(
                AnswerResult::Nothing,
                "The sign-ins and keys in this backup can't come back. The computer it is from had no recovery key.",
            );
            if phase == "place" && flag("todo", phase, module).is_some() {
                answer.todo = vec![serde_json::from_value(
                    json!({"code":"needs_sign_in", "group":"sign_in"}),
                )
                .unwrap()];
            }
            answer
        }
        // A second restore of the same backup: as the vault does, it finds that all is here.
        "check" if module == "talker" && missing_keys(folder, &data).is_empty() => {
            Answer::new(AnswerResult::Nothing, "Everything is here already.")
        }
        "check" => Answer::new(AnswerResult::WouldPlace, "It would work."),
        "undo" => {
            take_back(module, &data, Path::new(&args[1]));
            if flag("block", "cleanup", module).is_some() {
                let taken = Path::new(&args[1]).join("taken-back");
                fs::write(data.join("restored-progress.json"), "last attempt").unwrap();
                fs::write(taken.join("restored-progress.json"), "occupied").unwrap();
            }
            // The contract lets a program name where it put what it took back.
            let mut answer = Answer::new(AnswerResult::Undone, "What was here is back.");
            answer.undo = Some(Path::new(&args[1]).join("taken-back"));
            answer
        }
        _ => {
            let handoff = Handoff::open(folder, module).unwrap();
            handoff.verify().unwrap();
            if module == "mover" {
                exchange(&handoff, folder, &data);
            } else {
                // A module that runs keeps what it has and adds what is missing.
                let missing = missing_keys(folder, &data);
                if missing.is_empty() {
                    return Answer::new(AnswerResult::Nothing, "Everything is here already.");
                }
                fs::create_dir_all(data.join("keys")).unwrap();
                for (from, key) in missing {
                    fs::copy(from, key).unwrap();
                }
            }
            let mut answer = Answer::new(AnswerResult::Placed, "The data came back.");
            answer.todo = vec![serde_json::from_value(
                json!({"code": "switch_on", "group": "settings", "values": {"count": 3}}),
            )
            .unwrap()];
            answer
        }
    }
}

/// The keys in the backup that this computer doesn't have, each with its place here.
fn missing_keys(folder: &Path, data: &Path) -> Vec<(PathBuf, PathBuf)> {
    let handoff = Handoff::open(folder, "talker").unwrap();
    let pairs = handoff.entries.iter().map(|entry| {
        let from = handoff.entry(&entry.id).unwrap().join("source");
        (from, data.join("keys").join(entry.id.replace('/', "-")))
    });
    pairs
        .filter(|(from, key)| fs::read(from).ok() != fs::read(key).ok())
        .collect()
}

fn exchange(handoff: &Handoff, folder: &Path, data: &Path) {
    let undo = PathBuf::from(handoff.undo.as_deref().unwrap());
    assert_eq!(
        fs::read_dir(&undo).unwrap().count(),
        0,
        "every try to place starts with an empty undo folder"
    );
    if data.join("store.db").exists() {
        fs::rename(data.join("store.db"), undo.join("store.db")).unwrap();
    }
    let source = handoff
        .entry(&handoff.entries[0].id)
        .unwrap()
        .join("source");
    let bytes = fs::read(source).unwrap();
    // Half of it first: whoever is cut off here has a store that nobody can use.
    fs::write(data.join("store.db"), &bytes[..bytes.len() / 2]).unwrap();
    std::thread::sleep(Duration::from_millis(30));
    fs::write(data.join("store.db"), bytes).unwrap();
    // The module itself takes the store over, at its first start.
    let document = fs::read(folder.join("restore.json")).unwrap();
    let mut document: Value = serde_json::from_slice(&document).unwrap();
    document["restored_at_ms"] = 1.into();
    fs::write(data.join("restored.json"), document.to_string()).unwrap();
}

fn take_back(module: &str, data: &Path, undo: &Path) {
    assert_eq!(module, "mover", "only a stopped module is taken back");
    let old = undo.join("store.db");
    if !old.exists() {
        return;
    }
    let taken = undo.join("taken-back");
    if data.join("store.db").exists() {
        fs::create_dir_all(&taken).unwrap();
        fs::rename(data.join("store.db"), taken.join("store.db")).unwrap();
    }
    std::thread::sleep(Duration::from_millis(30));
    fs::rename(old, data.join("store.db")).unwrap();
}

struct Module {
    name: String,
    service: OnceLock<ModuleHandle>,
}

#[async_trait]
impl ModuleHandler for Module {
    async fn handle(&self, _: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        let request: Value = serde_json::from_slice(&body).unwrap_or_default();
        if self.name == "mover"
            && matches!(
                request["method"].as_str(),
                Some("restore.here" | "restore.here_since")
            )
        {
            let detail = json!({"causes":[{"module":"mover", "code":"connect_first", "group":"connection"}]});
            if let Some(sentence) = flag("sentence", "here", "reply-mover") {
                let error =
                    json!({"error":{"code":"connect_first", "sentence":sentence, "detail":detail}});
                return HandlerOutcome::Response(error.to_string().into_bytes());
            }
            if let Some(message) = flag("sentence", "here", "route-mover") {
                return HandlerOutcome::ErrorWithDetail {
                    code: "connect_first".into(),
                    message,
                    detail,
                };
            }
        }
        let reply = match self.name.as_str() {
            "engram" => self.backup(&request).await,
            "mover" if request["method"] == "restore.here" => Some(json!({"here_now": []})),
            "mover" if request["method"] == "restore.here_since" => {
                let since = &request["params"]["since_ms"];
                Some(
                    json!({"here_now": [{"what": "chats", "count": 1, "ids": ["chat-1"],
                    "names": [format!("Begun after {since}")]}]}),
                )
            }
            "callosum" if request["method"] == "callosum.devices_read" => {
                flag("sign", "in", "callosum")
                    .map(|state| json!({"result": {"self": {"rendezvous": state.trim()}}}))
            }
            _ => None,
        };
        match reply {
            Some(reply) => HandlerOutcome::Response(reply.to_string().into_bytes()),
            None => HandlerOutcome::Error {
                code: "unknown_operation".into(),
                message: "unknown operation".into(),
            },
        }
    }

    async fn health(&self) -> HealthReport {
        HealthReport::ok()
    }
}

impl Module {
    async fn report_computers(&self) {
        let service = self.service.get().unwrap();
        let mut previous = Vec::new();
        loop {
            if !root().join("fixture/wait-computers").exists() {
                let mut computers = vec![RestoreSeenComputer {
                    account_device: "1".repeat(64),
                    fingerprint: "1".repeat(32),
                    name: Some("Here".into()),
                    this_computer: true,
                }];
                if flag("lost", "in", "account").is_some() {
                    computers.push(RestoreSeenComputer {
                        account_device: "2".repeat(64),
                        fingerprint: "2".repeat(32),
                        name: Some("Study".into()),
                        this_computer: false,
                    });
                }
                if computers != previous {
                    service
                        .restore_computers_seen(
                            Some("01JTESTACCT00000000000000N".into()),
                            computers.clone(),
                        )
                        .await
                        .unwrap();
                    log(
                        "callosum",
                        "computers",
                        if computers.len() == 1 { "one" } else { "two" },
                    );
                    previous = computers;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn backup(&self, request: &Value) -> Option<Value> {
        let service = self.service.get()?;
        let backup: Value =
            serde_json::from_slice(&fs::read(root().join("fixture/backup")).unwrap()).unwrap();
        let params = &request["params"];
        let run = params["restore_run"].as_str().unwrap_or_default();
        let op = request["method"].as_str()?;
        let phase = op.strip_prefix("engram.restore_")?;
        if phase == "key_try" {
            return Some(self.try_key(service, params["try"].as_str()?).await);
        }
        if let Some(style) = flag("needs-key", phase, "engram") {
            if !root().join("fixture/key-accepted").exists() || style == "always" {
                log("engram", phase, "needs_key");
                return Some(if style == "outdated" {
                    json!({"error":{"code":"fixture_refused","detail":{"causes":[
                        {"module":"engram","code":"needs_recovery_key","group":"permission"},
                        {"module":"ck","code":"loss_changed","group":"other"}
                    ]}}})
                } else if style == "nested" {
                    json!({"error":{"code":"fixture_refused","detail":{"causes":[
                        {"module":"engram","code":"recovery_key_wrong","group":"permission"}
                    ]}}})
                } else {
                    json!({"error":{"code":"needs_recovery_key"}})
                });
            }
            log("engram", phase, "has_key");
        }
        if phase == "prepare" && params["check_only"] == true {
            let module = params["module"].as_str()?;
            log("engram", "check_only", module);
            if flag("omit", "prepared-bytes", module).is_some() {
                return Some(json!({"phase":"preparing"}));
            }
            return Some(json!({"phase":"preparing", "prepared_bytes":0}));
        }
        if flag(
            "refuse",
            phase,
            params["module"].as_str().unwrap_or("engram"),
        )
        .is_some()
        {
            return Some(
                json!({"error": {"code": "fixture_refused", "detail": {"causes": [
                {"module": "engram", "code": "fixture_refused", "group": "connection"}]}}}),
            );
        }
        if matches!(phase, "sources" | "inventory") {
            let mut seen: RestoreSeenBackup =
                serde_json::from_value(backup["inventory"]["backup"].clone()).unwrap();
            seen.fingerprint = Some(
                backup["fingerprint"]
                    .as_str()
                    .unwrap_or(&"2".repeat(32))
                    .into(),
            );
            seen.machine_id = backup["machine_id"].as_str().map(str::to_owned);
            service.restore_backup_seen(seen).await.unwrap();
            log("engram", phase, "seen");
        }
        Some(match phase {
            "sources" => json!({"computers": [backup["source"]], "more": false}),
            "inventory" => {
                let mut reply = backup["inventory"].clone();
                reply["more"] = false.into();
                reply
            }
            "ready" => {
                let id = &backup["source"]["newest"];
                service
                    .restore_backup_ready(&RestoreBackupReadyRequest::new(
                        run.into(),
                        id["manifest_id"].as_str()?.into(),
                        id["commit_hash"].as_str()?.into(),
                    ))
                    .await
                    .unwrap();
                json!({"ready": true})
            }
            "prepare" => self.prepare(service, run, params["module"].as_str()?).await,
            "finish" => json!({"released": true}),
            _ => return None,
        })
    }

    /// A real vault gives the typed recovery key only to Backup and Restore, and only
    /// for this one try. Whether it opens a backup is what the test says.
    async fn try_key(&self, service: &ModuleHandle, id: &str) -> Value {
        let path = subc_transport::connection_file::discover(None)
            .unwrap()
            .path;
        let vault = service.consumer(&path, ConsumerOptions::default());
        let ask = json!({"method": "recovery.restore_key",
            "params": {"purpose": "engram/recovery-copy/v1", "try": id}});
        let reply = vault
            .await
            .unwrap()
            .call(
                RouteTarget::ManagementSurface {
                    module_id: "claustrum".into(),
                },
                BindIdentity::new("restore", "engram"),
                ask.to_string().into_bytes(),
                CallOptions::default(),
            )
            .await;
        let got = reply.is_ok_and(|reply| {
            serde_json::from_slice::<Value>(&reply).is_ok_and(|reply| reply["result"].is_object())
        });
        log("engram", "key_try", if got { "got" } else { "nothing" });
        if !got {
            return json!({"error": {"code": "recovery_unavailable"}});
        }
        let wrong = flag("wrong", "key", "engram").is_some();
        json!({"result": {"state": if wrong { "other_key" } else { "opens" }}})
    }

    async fn prepare(&self, service: &ModuleHandle, run: &str, module: &str) -> Value {
        log("engram", "prepare", module);
        if flag("stuck", "prepare", module).is_some() {
            return json!({"phase": "preparing", "bytes_done": 1, "bytes_total": 9});
        }
        if let Some(ms) = flag("slow", "prepare", module) {
            tokio::time::sleep(Duration::from_millis(ms.trim().parse().unwrap())).await;
        }
        let reply = service.restore_run(run).await.unwrap();
        let step = &reply["step"];
        assert_eq!(
            (step["module"].as_str(), step["phase"].as_str()),
            (Some(module), Some("prepare"))
        );
        let folder = PathBuf::from(step["folder"].as_str().unwrap());
        if !folder.exists() {
            let making = folder.with_file_name(format!(".making-{module}"));
            let _ = fs::remove_dir_all(&making);
            let own = reply["plan"]["this_computer"] == true;
            hand_over(&making, module, run, step["undo"].as_str().unwrap(), own);
            fs::rename(making, &folder).unwrap();
        }
        let digest = restore_json_sha256(&folder).unwrap();
        service
            .restore_prepared(&RestorePreparedRequest::new(
                run.into(),
                module.into(),
                folder,
                digest.clone(),
            ))
            .await
            .unwrap();
        json!({"phase": "prepared", "bytes_done": 3, "bytes_total": 3, "document_sha256": digest})
    }
}

/// What the owner of a real part made for `real_parts`, with what only this
/// restore knows filled in.
fn hand_over_ready(ready: &Path, folder: &Path, run: &str, undo: &str) {
    copy_private(ready, folder);
    let document = folder.join("restore.json");
    let here = fs::read_to_string(root().join("fixture/machine-id")).unwrap();
    let text = fs::read_to_string(&document).unwrap();
    let mut value: Value =
        serde_json::from_str(&text.replace("HERE_MACHINE_ID", here.trim())).unwrap();
    value["run"] = "2".repeat(32).into();
    value["restore_run"] = run.into();
    value["undo"] = undo.into();
    for entry in value["entries"].as_array_mut().unwrap() {
        if entry["digest"].is_null() {
            let mut lines = Vec::new();
            let start = folder.join(entry["path"].as_str().unwrap());
            files(&start, &start, &mut lines);
            lines.sort();
            let lines: String = lines
                .into_iter()
                .map(|(path, sha256)| format!("{sha256}  {path}\n"))
                .collect();
            entry["digest"] = format!("{:x}", Sha256::digest(lines)).into();
        }
    }
    fs::write(document, value.to_string()).unwrap();
}

fn files(start: &Path, folder: &Path, lines: &mut Vec<(String, String)>) {
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files(start, &path, lines);
        } else {
            let name = path.strip_prefix(start).unwrap().to_str().unwrap();
            let sha256 = format!("{:x}", Sha256::digest(fs::read(&path).unwrap()));
            lines.push((name.replace('\\', "/"), sha256));
        }
    }
}

fn copy_private(from: &Path, to: &Path) {
    private(to);
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_private(&entry.path(), &to);
        } else {
            // The copy keeps the mode, which is the owner's alone already.
            fs::copy(entry.path(), to).unwrap();
        }
    }
}

/// Every entry's folder holds one file, `source`, or for a folder entry two.
fn hand_over(folder: &Path, module: &str, run: &str, undo: &str, own: bool) {
    let ready = root().join("fixture/prepared").join(module);
    if ready.is_dir() {
        return hand_over_ready(&ready, folder, run, undo);
    }
    private(folder);
    let mut entries = vec![entry(folder, module, "store", "file", &["source"])];
    if module == "keeper" {
        entries.push(entry(folder, module, "notes", "folder", &["one", "two"]));
    }
    if flag("bare", "digest", module).is_some() {
        entries[0].digest = None;
    }
    let mut handoff = Handoff::new(module, entries)
        .with_run("2".repeat(32))
        .with_restore_run(run)
        .with_undo(undo);
    handoff.this_computer = own;
    let backup: Value =
        serde_json::from_slice(&fs::read(root().join("fixture/backup")).unwrap()).unwrap();
    let wrong = flag("wrong", "source", module).map(|_| "01JTESTACCT00000000000000M");
    if let Some(id) = wrong.or(backup["machine_id"].as_str()) {
        let computer: Computer = serde_json::from_value(json!({"machine_id": id})).unwrap();
        handoff = handoff.with_computer(computer);
    }
    handoff.write(folder).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(
            folder.join("restore.json"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
}

fn entry(folder: &Path, module: &str, name: &str, to_is: &str, files: &[&str]) -> FolderEntry {
    private(&folder.join(name));
    let mut lines = String::new();
    for file in files {
        let bytes = format!("{module} {name} {file} from the backup");
        fs::write(folder.join(name).join(file), &bytes).unwrap();
        lines.push_str(&format!("{:x}  {file}\n", Sha256::digest(&bytes)));
    }
    let mut entry = FolderEntry::new(format!("{module}/{name}"), name);
    entry.to = Some(if to_is == "file" { "store.db" } else { name }.into());
    entry.to_is = Some(to_is.into());
    if to_is == "file" {
        entry.formats.insert("store.db".into(), 2);
    }
    entry.digest = Some(format!("{:x}", Sha256::digest(lines)));
    entry
}

fn private(folder: &Path) {
    subc_os::create_private_directory_exclusive(folder).unwrap();
}

fn operation(name: &str, kind: ManagementOperationKind) -> ManagementOperation {
    ManagementOperation {
        name: name.into(),
        kind,
        description: None,
    }
}

async fn serve(name: &str) {
    let id = std::env::var("SUBC_MODULE_ID").unwrap();
    assert_eq!(id, name);
    log(name, "run", "begin");
    let version = fs::read_to_string(root().join("fixture").join(format!("version-{name}")))
        .unwrap_or_else(|_| "1.0.0".into());
    let manifest = ModuleManifest::builder(&id, version.trim())
        .hosts_third_party_code(false)
        // As the real ones: a call on any other role wouldn't reach them.
        .provides(vec![ProviderRole::ManagementSurface {
            operations: match name {
                "mover" => ["restore.here", "restore.here_since"]
                    .map(|name| operation(name, ManagementOperationKind::Query))
                    .into(),
                "engram" => vec![operation(
                    "engram.restore_key_try",
                    ManagementOperationKind::Mutate,
                )],
                _ => vec![],
            },
            config_schema: json!({}),
            observability: vec![],
            identity_scope: vec![],
            concurrency: Concurrency::ModuleManaged,
        }])
        .build();
    // The handler answers on the connection that serving opens.
    let module = std::sync::Arc::new(Module {
        name: name.into(),
        service: OnceLock::new(),
    });
    let (handle, serving) = ServeOptions::default()
        .serve_from_env_with_handle(manifest, Shared(module.clone()))
        .await
        .unwrap()
        .expect("started by the service");
    let _ = module.service.set(handle);
    let serving = tokio::spawn(serving);
    take_over(name).await;
    if name == "callosum" {
        tokio::select! { _ = serving => (), () = module.report_computers() => () }
    } else {
        let _ = serving.await;
    }
}

struct Shared(std::sync::Arc<Module>);

#[async_trait]
impl ModuleHandler for Shared {
    async fn handle(&self, ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        self.0.handle(ctx, body).await
    }

    async fn health(&self) -> HealthReport {
        let mut report = HealthReport::ok();
        if self.0.name == "claustrum" {
            if let Some(reason) = flag("locked", "health", "claustrum") {
                report.status = subc_protocol::session::HealthStatus::Degraded;
                report.summary = Some("The login keyring isn't open yet.".into());
                report.metrics = Some(json!({"locked": reason.trim()}));
            }
        }
        report
    }
}

async fn take_over(module: &str) {
    if let Some(undone) = Undone::take(data(module)).unwrap() {
        assert!(undone.restored_at_ms <= undone.undone_at_ms);
        log(module, "undone", &undone.restore_run);
        undone.done().unwrap();
    }
    let Ok(Some(restored)) = Restored::take(data(module)) else {
        return;
    };
    if flag("park", "start", module).is_some() {
        log(module, "start", "parked");
        while flag("park", "start", module).is_some() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let refused = data(module).join(cortexkit_restore::folder::REFUSED_NAME);
    if refused.exists() || flag("stuck", "start", module).is_some() {
        return;
    }
    if flag("locked", "health", "claustrum").is_some() {
        restored
            .refuse_with(&Refusal::new("module_start_failed"))
            .unwrap();
        log(module, "start", "vault-locked");
        return;
    }
    if flag("refuse", "start", module).is_some() {
        let more = json!([
            {"code": "fixture_refused", "group": "other", "values": {"needs_bytes": 4096}},
            {"module": "claustrum", "code": "vault_locked", "group": "sign_in"},
        ]);
        let refusal = Refusal::new("fixture_refused")
            .with_value("needs_bytes", 4096)
            .with_causes(&serde_json::from_value(more).unwrap());
        restored.refuse_with(&refusal).unwrap();
        return;
    }
    if let Some(ms) = flag("slow", "start", module) {
        std::thread::sleep(Duration::from_millis(ms.trim().parse().unwrap()));
    }
    // Real parts ask on a connection of their own which data here the person gave up.
    if let Some(run) = restored.handoff.restore_run.as_deref() {
        let service = SubcConsumer::connect_default_local(ConsumerOptions::default());
        let service = service.await.unwrap();
        let answer = service.restore_run(run, Duration::from_secs(10)).await;
        let answer = answer.map_or_else(
            |error| error.to_string(),
            |reply| reply["step"]["phase"].as_str().unwrap_or("").to_owned(),
        );
        log(module, "asked", &answer);
    }
    // Real parts keep some of what was here before, and look for it like this.
    let before = PathBuf::from(restored.handoff.undo.as_deref().unwrap());
    let old = fs::read_to_string(before.join("store.db"));
    log(module, "before", old.as_deref().unwrap_or("nothing"));
    restored.done().unwrap();
    log(module, "taken-over", "end");
}
