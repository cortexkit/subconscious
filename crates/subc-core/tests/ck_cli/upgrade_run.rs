//! An update as a process of its own: `ck upgrade --stream`, `--follow` and
//! `--last`, run as real programs.

use super::{
    upgrade_undo::{command, installation_with_app, release, release_with_app, COMPANION},
    *,
};
use std::{
    collections::BTreeSet,
    process::{Child, Stdio},
    time::Instant,
};
use subc_daemon::update_runs;

const BOUND: Duration = Duration::from_secs(120);

#[path = "upgrade_run/keeper.rs"]
pub(super) mod keeper;

pub(super) fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + BOUND;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub(super) fn lines(bytes: &[u8]) -> Vec<Value> {
    text(bytes)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {line}")))
        .collect()
}

pub(super) fn types(lines: &[Value]) -> Vec<&str> {
    lines
        .iter()
        .map(|line| line["type"].as_str().unwrap())
        .collect()
}

/// The phases in their order. A phase that reports progress has several lines.
pub(super) fn phases(lines: &[Value]) -> Vec<&str> {
    let mut phases: Vec<_> = lines
        .iter()
        .filter_map(|line| line["phase"].as_str())
        .collect();
    phases.dedup();
    phases
}

pub(super) fn error_codes(lines: &[Value]) -> Vec<&str> {
    lines
        .iter()
        .filter(|line| line["type"] == "error")
        .map(|line| line["code"].as_str().unwrap())
        .collect()
}

/// An installation with one program to add and an app that is open, or not.
pub(super) struct Install {
    pub(super) fixture: UpgradeFixture,
    pub(super) root: PathBuf,
    lock: PathBuf,
}

/// A Windows job object ends all its processes together, so an update leaves the
/// one of its starter. The job that a build server puts tests in can forbid
/// that. This process enters a new one that allows it, as the app's does.
fn allow_leaving_the_job() {
    #[cfg(windows)]
    subc_jobobject::ensure_root_job().unwrap();
}

impl Install {
    pub(super) fn new() -> Self {
        allow_leaving_the_job();
        let (fixture, root, _, lock) = installation_with_app();
        Self {
            fixture,
            root,
            lock,
        }
    }

    pub(super) fn command(&self, index: &SignedIndex, args: &[&str]) -> Command {
        let mut command = command(&self.fixture, index, args);
        command
            .env("APPDATA", self.fixture.home.join("roaming"))
            .env("XDG_STATE_HOME", self.fixture.home.join("state"))
            .stdin(Stdio::null());
        command
    }

    fn run(&self, index: &SignedIndex, args: &[&str]) -> Output {
        self.command(index, args).output().unwrap()
    }

    fn json(&self, index: &SignedIndex, args: &[&str]) -> Value {
        let output = self.run(index, args);
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| panic!("{error}: {output:?}"))
    }

    fn review(&self, index: &SignedIndex) -> Value {
        self.json(index, &["--json", "upgrade", "--dry-run"])
    }

    pub(super) fn digest(&self, index: &SignedIndex) -> String {
        let review = self.review(index);
        review["plan"]["digest"]
            .as_str()
            .unwrap_or_else(|| panic!("{review}"))
            .to_owned()
    }

    fn last(&self, index: &SignedIndex) -> Value {
        let last = self.json(index, &["--json", "upgrade", "--last"]);
        assert_eq!(last["schema"], "ck.upgrade.last/v1");
        last["run"].clone()
    }

    pub(super) fn stream(&self, index: &SignedIndex, digest: &str, backup: &str) -> Command {
        self.command(index, &["upgrade", "--stream", "--plan", digest, backup])
    }

    fn follower(&self, mut command: Command) -> Follower {
        let out = self
            .fixture
            ._root
            .path()
            .join(format!("out-{:?}", Instant::now()).replace([' ', '{', '}', ':'], ""));
        let file = fs::File::create(&out).unwrap();
        let child = command.stdout(file).stderr(Stdio::null()).spawn().unwrap();
        Follower { child, out }
    }

    fn companion(&self) -> PathBuf {
        self.root.join("bin").join(platform_binary(COMPANION))
    }

    /// The app is open until the result is dropped.
    fn open_app(&self) -> fs::File {
        let held = fs::File::create(&self.lock).unwrap();
        held.lock().unwrap();
        held
    }

    fn runs(&self) -> Vec<String> {
        update_runs::ids(&self.root).unwrap()
    }

    fn file(&self, id: &str) -> Vec<u8> {
        fs::read(update_runs::file(&self.root, id)).unwrap()
    }
}

/// A process whose output goes to a file, as the app's reader would take it.
struct Follower {
    child: Child,
    out: PathBuf,
}

impl Follower {
    fn said(&self) -> Vec<Value> {
        let bytes = fs::read(&self.out).unwrap();
        let end = bytes.iter().rposition(|byte| *byte == b'\n');
        lines(&bytes[..end.map_or(0, |end| end + 1)])
    }

    fn wait(mut self) -> (Option<i32>, Vec<u8>) {
        let status = self.child.wait().unwrap();
        (status.code(), fs::read(&self.out).unwrap())
    }
}

/// A release whose program can't be downloaded before the file `gate` exists, so
/// a test can look at an update that is still downloading.
fn gated_release(gate: &Path) -> SignedIndex {
    let gate = gate.to_owned();
    serve_signed_index_observed(
        Duration::ZERO,
        |base| (release(base, true, true), None),
        move |path| {
            if path == "/python.zip" {
                until("the download is let go", || gate.exists());
            }
        },
    )
}

pub(super) fn assert_texts_are_for_people(lines: &[Value]) {
    fn check(value: &Value) {
        match value {
            Value::Object(members) => {
                for (key, value) in members {
                    if let (true, Some(text)) = (
                        ["text", "sentence", "reason"].contains(&key.as_str()),
                        value.as_str(),
                    ) {
                        assert!(text.chars().count() <= 300, "{text}");
                        // Name the command in words when its update is still pending.
                        let without_command = text.replace("the ck command", "the command");
                        assert!(
                            !without_command.split(' ').any(|word| word == "ck"),
                            "{text}"
                        );
                        for forbidden in ["/", "\\", "`", "\n", "ck-", "--"] {
                            assert!(!text.contains(forbidden), "{forbidden:?} in {text}");
                        }
                    }
                    check(value);
                }
            }
            Value::Array(values) => values.iter().for_each(check),
            _ => {}
        }
    }
    lines.iter().for_each(check);
}

#[test]
fn a_plan_can_run_when_only_the_second_signature_proves_the_index() {
    let install = Install::new();
    let index = serve_index_with_signatures(
        Duration::ZERO,
        |base| (release(base, true, true), None),
        |_| {},
        None,
        true,
    );
    let report = install.json(&index, &["--json", "upgrade", "--check", "--report"]);
    let digest = install.digest(&index);
    assert_eq!(report["plan_digest"], digest.as_str());
    let output = install
        .stream(&index, &digest, "--backup")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert!(install.companion().is_file());
    let lists = install.root.join("release-index");
    let (_, pair) = cortexkit_release_index::kept::read_current_with_next(&lists).unwrap();
    assert_ne!(pair.primary.signature, index.signature);
    assert_eq!(
        pair.next_signature.as_deref(),
        Some(index.signature.as_str())
    );
}

#[test]
fn a_successful_upgrade_removes_the_download_cache_but_checks_leave_it_alone() {
    let install = Install::new();
    let index = release_with_app(true);
    let cache = install.root.join("release-archives");
    subc_os::create_private_directory_exclusive(&cache).unwrap();
    let earlier = cache.join("aa".repeat(32));
    fs::write(&earlier, b"a download left by a previous run").unwrap();

    assert_exit(&install.run(&index, &["upgrade", "--check"]), 0);
    let digest = install.digest(&index);
    assert!(
        earlier.is_file(),
        "an update check or dry run cleared the cache"
    );

    let _app = install.open_app();
    let output = install
        .stream(&index, &digest, "--backup")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert!(install.companion().is_file());
    assert!(!cache.exists());
}

#[test]
fn upgrade_run_does_what_the_review_said_and_everyone_can_read_it() {
    let install = Install::new();
    let index = release_with_app(true);
    let before = install.json(&index, &["--json", "upgrade", "--check", "--report"]);
    assert!(before.get("apply").is_none());
    assert_eq!(install.last(&index), Value::Null);

    let review = install.review(&index);
    let plan = &review["plan"];
    assert_eq!(plan["digest"], before["plan_digest"]);
    assert!(review.get("error").is_none());
    // The older members of that answer stay.
    assert_eq!(review["left_stopped"], json!([]));
    assert_eq!(review["backup_bytes"], plan["backup"]["bytes"]);
    let parts = plan["parts"].as_array().unwrap();
    let names: Vec<_> = parts
        .iter()
        .map(|part| {
            (
                part["component"].as_str().unwrap(),
                part["name"].as_str().unwrap(),
                part["finish"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(names[0], ("core", "CortexKit", "service_restart"));
    assert_eq!(
        *names.last().unwrap(),
        ("alfonso-desktop", "Alfonso", "app_restart")
    );
    let total: u64 = parts
        .iter()
        .map(|part| part["download_bytes"].as_u64().unwrap())
        .sum();
    assert!(total > 0);
    assert_eq!(plan["total_download_bytes"], total);
    assert_eq!(plan["asks"], false);
    assert_eq!(plan["asks_again"], false);
    assert_eq!(plan["backup"]["possible"], true);
    assert_eq!(plan["backup"]["free_bytes"], 10_u64 << 30);
    assert_texts_are_for_people(std::slice::from_ref(&review));

    let app = install.open_app();
    let digest = plan["digest"].as_str().unwrap();
    let output = install.stream(&index, digest, "--backup").output().unwrap();
    let said = lines(&output.stdout);
    assert_exit(&output, 0);
    assert!(install.companion().is_file());
    let id = said[0]["run_id"].as_str().unwrap().to_owned();
    assert_eq!(
        output.stdout,
        install.file(&id),
        "the follower changes nothing"
    );
    for (at, line) in said.iter().enumerate() {
        assert_eq!(line["seq"], at as u64 + 1);
        assert_eq!(line["schema"], "ck.setup.event/v1");
    }
    assert_eq!(said[0]["type"], "start");
    assert_eq!(said[0]["mode"], "upgrade");
    assert_eq!(said[0]["plan_digest"], digest);
    assert_eq!(said[0]["at_ms"], upgrade_undo::NOW);
    assert_eq!(said[1]["type"], "plan");
    assert_eq!(said[1]["parts"].as_array().unwrap().len(), parts.len());
    assert_eq!(phases(&said), ["download", "backup", "install", "check"]);
    assert!(!types(&said).contains(&"prompt"), "nothing asks here");
    let done: BTreeSet<_> = said
        .iter()
        .filter(|line| line["state"] == "done")
        .map(|line| line["component"].as_str().unwrap())
        .collect();
    assert_eq!(
        done,
        names.iter().map(|(component, ..)| *component).collect()
    );
    let end = said.last().unwrap();
    assert_eq!(end["exit_code"], 0);
    assert_eq!(end["upgrade"]["result"], "updated");
    assert_eq!(
        end["upgrade"]["app"],
        json!({"version": "1.3.0", "state": "waiting"})
    );
    let undo = &end["upgrade"]["undo"];
    assert_eq!(
        undo["available_until_ms"],
        upgrade_undo::NOW + 24 * 60 * 60 * 1000
    );
    let open = install.json(&index, &["--json", "upgrade", "--undo", "--list"]);
    assert_eq!(open["updates"][0]["id"], undo["update_id"]);
    assert_texts_are_for_people(&said);

    let last = install.last(&index);
    assert_eq!(last["run_id"], id.as_str());
    assert_eq!(last["state"], "succeeded");
    assert_eq!(last["result"], "updated");
    assert_eq!(last["error"], Value::Null);
    let after = install.json(&index, &["--json", "upgrade", "--check", "--report"]);
    assert_eq!(after["apply"], last);
    let again = install.run(&index, &["upgrade", "--follow", &id]);
    assert_exit(&again, 0);
    assert_eq!(again.stdout, output.stdout);

    // Nothing is left to do, and the review says so.
    let review = install.review(&index);
    assert_eq!(review["plan"]["parts"], json!([]));
    let digest = review["plan"]["digest"].as_str().unwrap();
    let idle = install
        .stream(&index, digest, "--no-backup")
        .output()
        .unwrap();
    let said = lines(&idle.stdout);
    assert_eq!(said.last().unwrap()["upgrade"]["result"], "nothing_changed");
    assert_eq!(install.last(&index)["reason"], "up_to_date");
    drop(app);
}

#[test]
fn upgrade_run_refuses_a_plan_that_is_not_the_newest_before_it_changes_anything() {
    let install = Install::new();
    let old = release_with_app(false);
    let digest = install.digest(&old);
    let new = release_with_app(true);
    let output = install
        .stream(&new, &digest, "--no-backup")
        .output()
        .unwrap();
    assert_exit(&output, 2);
    let said = lines(&output.stdout);
    assert_eq!(types(&said), ["start", "error", "summary", "end"]);
    assert_eq!(said[1]["code"], "plan_stale");
    assert_texts_are_for_people(&said);
    assert!(!install.companion().exists());
    // Only the list was read.
    assert!(new
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|path| path == "/index.json"));
    let last = install.last(&new);
    assert_eq!(last["state"], "failed");
    assert_eq!(last["error"]["code"], "plan_stale");
    assert!(last["error"].get("recovered").is_none());
    // The review right after that shows the new list, not the one it kept.
    let fresh = install.digest(&new);
    assert_ne!(fresh, digest);
    let output = install
        .stream(&new, &fresh, "--no-backup")
        .output()
        .unwrap();
    assert_exit(&output, 0);
}

#[test]
fn upgrade_run_refuses_a_backup_that_does_not_fit() {
    let install = Install::new();
    let index = release_with_app(false);
    let full = |mut command: Command| {
        command
            .env("CK_TEST_UPGRADE_FREE_BYTES", "1000")
            .output()
            .unwrap()
    };
    let review = full(install.command(&index, &["--json", "upgrade", "--dry-run"]));
    let review: Value = serde_json::from_slice(&review.stdout).unwrap();
    let backup = &review["plan"]["backup"];
    assert_eq!(backup["possible"], false);
    assert_texts_are_for_people(std::slice::from_ref(&review));
    let digest = review["plan"]["digest"].as_str().unwrap();
    let output = full(install.stream(&index, digest, "--backup"));
    assert_exit(&output, 2);
    let said = lines(&output.stdout);
    assert_eq!(error_codes(&said), ["backup_not_possible"]);
    assert_eq!(said[2]["sentence"], backup["reason"]);
    assert!(!install.companion().exists());
    let output = full(install.stream(&index, digest, "--no-backup"));
    assert_exit(&output, 0);
    assert!(install.companion().exists());
}

#[test]
fn upgrade_run_that_cannot_download_changes_nothing() {
    let install = Install::new();
    let index = serve_signed_index(|base| {
        let (document, mut assets) = release(base, true, true);
        assets.remove("/python.zip");
        (document, assets)
    });
    let digest = install.digest(&index);
    let output = install
        .stream(&index, &digest, "--backup")
        .output()
        .unwrap();
    assert_exit(&output, 1);
    let said = lines(&output.stdout);
    assert_eq!(phases(&said), ["download"]);
    assert_eq!(error_codes(&said), ["download_failed"]);
    assert_eq!(said.last().unwrap()["upgrade"]["result"], "failed");
    assert_eq!(said.last().unwrap()["upgrade"]["undo"], Value::Null);
    assert_texts_are_for_people(&said);
    assert!(!install.companion().exists());
    assert!(
        !install.root.join("windows").exists(),
        "no backup was begun"
    );
}

#[test]
fn upgrade_run_exists_once_however_often_it_is_started() {
    let install = Install::new();
    let gate = install.fixture._root.path().join("gate");
    let index = gated_release(&gate);
    let digest = install.digest(&index);
    let mut both: Vec<_> = (0..2)
        .map(|_| install.follower(install.stream(&index, &digest, "--no-backup")))
        .collect();
    until("both say what they found", || {
        both.iter()
            .all(|one| phases(&one.said()).contains(&"download"))
    });
    // One of them is told about the other's run.
    both.sort_by_key(|one| one.said()[0]["type"] == "error");
    let own = both[0].said();
    let other = both[1].said();
    assert_eq!(own[0]["type"], "start");
    assert_eq!(other[0]["code"], "upgrade_running");
    assert_eq!(other[0]["run_id"], own[0]["run_id"]);
    assert_eq!(other[0]["seq"], 0);
    assert_eq!(other[0]["schema"], "ck.setup.event/v1");
    assert_eq!(install.runs().len(), 1);
    assert_eq!(install.last(&index)["state"], "running");

    // A person at a terminal hears the same and isn't asked anything.
    let terminal = install.run(&index, &["upgrade"]);
    assert_exit(&terminal, 1);
    let id = own[0]["run_id"].as_str().unwrap();
    assert!(text(&terminal.stderr).contains("An update is already running."));
    assert!(text(&terminal.stderr).contains(id));
    let json = install.json(&index, &["--json", "upgrade"]);
    assert_eq!(json["error"]["code"], "upgrade_running");
    assert_eq!(json["error"]["run_id"], id);

    // The app reads it from the start after it was opened again.
    let late = install.follower(install.command(&index, &["upgrade", "--follow", id]));
    fs::write(&gate, b"").unwrap();
    let mut outs = Vec::new();
    for one in both.into_iter().chain([late]) {
        let (code, out) = one.wait();
        assert_eq!(code, Some(0), "{}", text(&out));
        outs.push(out);
    }
    let whole = install.file(id);
    assert_eq!(outs[0], whole);
    assert_eq!(outs[2], whole);
    assert!(
        outs[1].ends_with(&whole),
        "after the one line about the run"
    );
    assert_eq!(install.runs().len(), 1);
}

#[test]
fn upgrade_run_goes_on_when_its_follower_is_killed() {
    let install = Install::new();
    let gate = install.fixture._root.path().join("gate");
    let index = gated_release(&gate);
    let digest = install.digest(&index);
    let mut follower = install.follower(install.stream(&index, &digest, "--no-backup"));
    until("the download begins", || {
        phases(&follower.said()).contains(&"download")
    });
    let _ = follower.child.kill();
    follower.child.wait().unwrap();
    fs::write(&gate, b"").unwrap();
    let id = install.runs().remove(0);
    let (code, _) = install
        .follower(install.command(&index, &["upgrade", "--follow", &id]))
        .wait();
    assert_eq!(code, Some(0));
    assert!(install.companion().is_file());
    assert_eq!(install.last(&index)["result"], "updated");
}

#[test]
fn upgrade_run_stop_interrupts_an_in_flight_download() {
    let install = Install::new();
    let first_app = install.root.join("setup/first-app");
    fs::create_dir_all(&first_app).unwrap();
    let receipt = first_app.join("receipt");
    fs::write(&receipt, b"kept by Setup").unwrap();
    let gate = install.fixture._root.path().join("gate");
    let requested = install.fixture._root.path().join("requested");
    let index =
        serve_signed_index_observed(Duration::ZERO, |base| (release(base, true, true), None), {
            let (gate, requested) = (gate.clone(), requested.clone());
            move |path| {
                if path == "/python.zip" {
                    fs::write(&requested, b"").unwrap();
                    until("download gate is released", || gate.exists());
                }
            }
        });
    let digest = install.digest(&index);
    let follower = install.follower(install.stream(&index, &digest, "--backup"));
    until("the archive request is in flight", || requested.exists());
    let id = install.runs().remove(0);
    assert_eq!(install.last(&index)["can_stop"], true);
    let began = Instant::now();
    let stop = install.run(&index, &["upgrade", "--stop", &id, "--json"]);
    fs::write(gate, b"").unwrap();
    assert_exit(&stop, 0);
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "stop waited for the blocked download"
    );
    let answer: Value = serde_json::from_slice(&stop.stdout).unwrap();
    assert_eq!(answer, serde_json::json!({"stopped": true, "run_id": id}));
    let (code, out) = follower.wait();
    assert_eq!(code, Some(1));
    let said = lines(&out);
    assert!(!phases(&said).contains(&"install"));
    assert_eq!(said.last().unwrap()["upgrade"]["result"], "stopped");
    assert_eq!(install.last(&index)["result"], "stopped");
    assert_eq!(install.last(&index)["can_stop"], false);
    assert!(!install.companion().exists());
    assert!(!install.root.join("windows").exists());
    assert_eq!(fs::read(&receipt).unwrap(), b"kept by Setup");
    assert_eq!(
        install.json(&index, &["--json", "upgrade", "--stop", &id]),
        answer
    );
}

const STAND_IN: &str = "CK_TEST_UPDATE_STAND_IN";
const STAND_IN_NAME: &str = "upgrade_run::upgrade_run_outlives_the_app_that_started_it";

/// Play the app: start the update that the test named, let it print to this
/// process's output, and stay until the test ends this process.
fn stand_in(command: &str) {
    allow_leaving_the_job();
    let command: Vec<String> = serde_json::from_str(command).unwrap();
    println!();
    Command::new(&command[0])
        .args(&command[1..])
        .stdin(Stdio::null())
        .status()
        .unwrap();
    std::thread::sleep(BOUND);
}

/// Everything the app belongs to ends in the middle of the update: its whole
/// process group on Unix, its whole job on Windows. Its follower ends with it,
/// and the run goes on.
#[test]
fn upgrade_run_outlives_the_app_that_started_it() {
    if let Ok(command) = std::env::var(STAND_IN) {
        return stand_in(&command);
    }
    let install = Install::new();
    let gate = install.fixture._root.path().join("gate");
    let index = gated_release(&gate);
    let digest = install.digest(&index);
    let template = install.stream(&index, &digest, "--no-backup");
    let words: Vec<_> = std::iter::once(template.get_program())
        .chain(template.get_args())
        .map(|word| word.to_str().unwrap())
        .collect();
    let mut app = Command::new(std::env::current_exe().unwrap());
    app.args(["--exact", STAND_IN_NAME, "--nocapture"])
        .envs(
            template
                .get_envs()
                .filter_map(|(key, value)| Some((key, value?))),
        )
        .env(STAND_IN, serde_json::to_string(&words).unwrap())
        .stdin(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut app, 0);
    let mut app = install.follower(app);
    let seen = |app: &Follower| {
        let said = fs::read_to_string(&app.out).unwrap();
        said.contains("\"phase\":\"download\"")
    };
    until("the app shows the download", || seen(&app));
    #[cfg(unix)]
    {
        let group = rustix::process::Pid::from_raw(app.child.id() as i32).unwrap();
        rustix::process::kill_process_group(group, rustix::process::Signal::KILL).unwrap();
    }
    #[cfg(windows)]
    app.child.kill().unwrap();
    app.child.wait().unwrap();
    assert!(!install.companion().exists());
    assert_eq!(install.last(&index)["state"], "running");
    fs::write(&gate, b"").unwrap();
    let id = install.runs().remove(0);
    let (code, out) = install
        .follower(install.command(&index, &["upgrade", "--follow", &id]))
        .wait();
    assert_eq!(code, Some(0), "{}", text(&out));
    assert!(install.companion().is_file());
    assert_eq!(install.last(&index)["result"], "updated");
}

/// The update brings a new `ck`. The run and its follower were started from the
/// old file, and both work to the end although that is gone.
#[test]
fn upgrade_run_replaces_the_program_that_it_runs_from() {
    let install = Install::new();
    let (program, version) = if cfg!(windows) {
        // Windows ignores what follows the end of a program in its file.
        let mut image = fs::read(env!("CARGO_BIN_EXE_ck-under-test")).unwrap();
        image.extend_from_slice(b"\nck-test-release:new");
        (image, env!("CARGO_PKG_VERSION"))
    } else {
        (b"#!/bin/sh\necho 'ck 0.17.10'\n".to_vec(), "0.17.10")
    };
    let archive = stored_zip(&[(&platform_binary("ck"), &program)]);
    let index = serve_signed_index(|base| {
        let (mut document, mut assets) = release(base, true, true);
        document["components"]["core"]["version"] = json!(version);
        document["components"]["core"]["assets"][host_target()]["ck"] = fixture_asset(
            format!("{base}/ck.zip"),
            sha256_hex(&archive),
            archive.len() as u64,
            Some(version),
        );
        assets.insert("/ck.zip".into(), archive.clone());
        (document, assets)
    });
    let digest = install.digest(&index);
    let output = install
        .stream(&index, &digest, "--no-backup")
        .output()
        .unwrap();
    let said = lines(&output.stdout);
    assert_exit(&output, 0);
    let ck = install.root.join("bin").join(platform_binary("ck"));
    assert!(fs::read(&ck).unwrap() == program, "ck is the new one");
    assert!(install.companion().is_file());
    assert_eq!(said.last().unwrap()["upgrade"]["result"], "updated");
    let id = install.runs().remove(0);
    assert_eq!(output.stdout, install.file(&id));
}

/// The process of the run is killed after it has replaced a file. Its follower
/// ends, nobody is locked out, and the next update finishes the job.
#[test]
fn upgrade_run_that_was_killed_is_interrupted_and_blocks_nobody() {
    let install = Install::new();
    let index = release_with_app(false);
    let digest = install.digest(&index);
    let marker = install.fixture._root.path().join("cut-off");
    let mut command = install.stream(&index, &digest, "--backup");
    command
        .env("CK_TEST_NO_KEEPER", "1")
        .env("CK_TEST_INSTALL_CRASH_POINT", "file-act")
        .env("CK_TEST_INSTALL_CRASH_MARKER", &marker);
    let follower = install.follower(command);
    until("a file is replaced", || marker.exists());
    let id = install.runs().remove(0);
    assert_eq!(install.last(&index)["state"], "running");
    end_run(&install, &marker);
    let (code, out) = follower.wait();
    assert_eq!(code, Some(1));
    let said = lines(&out);
    let parts = said[1]["parts"].as_array().unwrap().len() as u64;
    let last = &said[said.len() - 2..];
    assert_eq!(last[0]["code"], "interrupted");
    assert_eq!(last[0]["retry"], true);
    assert_eq!(last[1]["upgrade"], Value::Null);
    assert_eq!(last[1]["seq"], said.len() as u64);
    assert!(out.starts_with(&install.file(&id)));
    let run = install.last(&index);
    assert_eq!(run["state"], "interrupted");
    assert_eq!(run["finished_at_ms"], Value::Null);
    assert_eq!(run["error"]["code"], "interrupted");

    // Whoever only looks changes nothing, and learns how to go on.
    let journal = fs::read(install.root.join("installer.journal")).unwrap();
    let review = install.run(&index, &["--json", "upgrade", "--dry-run"]);
    assert_exit(&review, 1);
    let review: Value = serde_json::from_slice(&review.stdout).unwrap();
    assert_eq!(review["plan"], Value::Null);
    assert_eq!(review["error"]["code"], "recovery_needed");
    assert_eq!(review["error"]["plan_digest"], digest.as_str());
    assert_eq!(review["error"]["installed"], 0);
    assert_eq!(review["error"]["of"], parts);
    assert_texts_are_for_people(std::slice::from_ref(&review));
    let report = install.json(&index, &["--json", "upgrade", "--check", "--report"]);
    assert_eq!(report["index"]["state"], "unavailable");
    let reason = &report["index"]["reason"];
    assert_eq!(reason["code"], "recovery_needed");
    assert_eq!(reason["plan_digest"], digest.as_str());
    assert_eq!(reason["of"], parts);
    assert_eq!(report["apply"], run);
    assert_eq!(
        fs::read(install.root.join("installer.journal")).unwrap(),
        journal
    );

    // The same digest finishes the update.
    let output = install
        .stream(&index, &digest, "--backup")
        .output()
        .unwrap();
    let said = lines(&output.stdout);
    assert_exit(&output, 0);
    assert_eq!(types(&said)[..3], ["start", "plan", "notice"]);
    assert_eq!(said[2]["text"], PUT_BACK);
    assert_texts_are_for_people(&said);
    assert_eq!(said.last().unwrap()["upgrade"]["result"], "updated");
    assert!(install.companion().is_file());
    assert!(!install.root.join("installer.journal").exists());
    assert_eq!(install.last(&index)["state"], "succeeded");
}

const PUT_BACK: &str = "The last update was cut off. The part at which it stopped has its old version again. The update goes on now.";

/// The person starts the command once.
#[test]
fn upgrade_run_at_a_terminal_goes_on_after_an_update_that_was_cut_off() {
    let install = Install::new();
    let index = release_with_app(false);
    cut_off(&install, &index);
    let output = install.run(&index, &["upgrade", "--no-backup"]);
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert_eq!(stdout.matches(PUT_BACK).count(), 1, "{stdout}");
    for unwanted in ["again to continue", "transaction"] {
        assert!(!stdout.contains(unwanted), "{stdout}");
    }
    assert!(install.companion().is_file());
    assert_eq!(install.last(&index)["result"], "updated");
}

/// A release that, after `release_with_app(false)`, has nothing new but `ck` itself.
fn new_ck(install: &Install) -> (SignedIndex, Vec<u8>) {
    let mut image = fs::read(install.root.join("bin").join(platform_binary("ck"))).unwrap();
    image.extend_from_slice(b"\nck-test-release:new-ck");
    let archive = stored_zip(&[(&platform_binary("ck"), &image)]);
    let index = serve_signed_index(|base| {
        let (mut document, mut assets) = release(base, true, true);
        document["components"]["core"]["assets"][host_target()]["ck"] = fixture_asset(
            format!("{base}/new-ck.zip"),
            sha256_hex(&archive),
            archive.len() as u64,
            None,
        );
        assets.insert("/new-ck.zip".into(), archive.clone());
        (document, assets)
    });
    (index, image)
}

/// The program that the person started is the one that the recovery takes away.
/// The one that it puts back does the update, and does it once.
#[test]
fn upgrade_run_that_puts_ck_itself_back_hands_over_to_it_once() {
    for handed_over in [false, true] {
        let install = Install::new();
        let ck = install.root.join("bin").join(platform_binary("ck"));
        let old = fs::read(&ck).unwrap();
        let first = install.run(&release_with_app(false), &["upgrade", "--no-backup"]);
        assert_exit(&first, 0);
        let (index, new) = new_ck(&install);
        // The review takes the list that the last check has read.
        assert_exit(&install.run(&index, &["upgrade", "--check"]), 0);
        cut_off(&install, &index);
        assert!(fs::read(&ck).unwrap() == new, "it was cut off at ck");
        let before = install.runs().len();

        let mut command = install.command(&index, &["upgrade", "--no-backup"]);
        if handed_over {
            command.env("CK_UPGRADE_HANDED_OVER", "1");
        }
        let output = command.output().unwrap();
        assert_exit(&output, 0);
        let stdout = text(&output.stdout);
        assert_eq!(stdout.matches(PUT_BACK).count(), 1, "{stdout}");
        assert!(fs::read(&ck).unwrap() == new && old != new);
        // Each program that worked on it wrote a file of its own.
        let runs = install.runs();
        assert_eq!(runs.len() - before, if handed_over { 1 } else { 2 });
        if !handed_over {
            let first = lines(&install.file(&runs[before]));
            assert_eq!(error_codes(&first), ["recovered"]);
        }
        assert_eq!(install.last(&index)["result"], "updated");
    }
}

/// Cut off an update after it has replaced a file, and give the digest of its
/// plan.
fn cut_off(install: &Install, index: &SignedIndex) -> String {
    let digest = install.digest(index);
    let marker = install.fixture._root.path().join("cut-off");
    let mut command = install.stream(index, &digest, "--no-backup");
    command
        .env("CK_TEST_NO_KEEPER", "1")
        .env("CK_TEST_INSTALL_CRASH_POINT", "file-act")
        .env("CK_TEST_INSTALL_CRASH_MARKER", &marker);
    let follower = install.follower(command);
    let deadline = Instant::now() + BOUND;
    while !marker.exists() {
        let said = follower.said();
        assert!(Instant::now() < deadline, "no file was replaced: {said:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
    end_run(install, &marker);
    assert_eq!(follower.wait().0, Some(1));
    digest
}

/// The list moved on since the update was cut off. The run cleans up and then
/// stops, and says that the clean-up worked.
#[test]
fn upgrade_run_that_recovers_into_another_plan_says_what_became_of_the_old_one() {
    let install = Install::new();
    let digest = cut_off(&install, &release_with_app(false));
    let newer = release_with_app(true);
    let output = install
        .stream(&newer, &digest, "--no-backup")
        .output()
        .unwrap();
    let said = lines(&output.stdout);
    assert_exit(&output, 2);
    assert_eq!(error_codes(&said), ["plan_stale"]);
    let error = said.iter().find(|line| line["type"] == "error").unwrap();
    let sentence = error["sentence"].as_str().unwrap();
    assert!(sentence.contains("has its old version again"), "{sentence}");
    assert_eq!(error["recovered"], "put_back");
    assert_eq!(install.last(&newer)["error"]["recovered"], "put_back");
    assert_texts_are_for_people(&said);
    assert!(!install.companion().exists());
    assert!(!install.root.join("installer.journal").exists());
    // The person can look at the new list now.
    assert_ne!(install.digest(&newer), digest);
}

/// Two parts that change the installation: a new program of CortexKit and a
/// repacked one of the vault.
fn two_parts() -> SignedIndex {
    serve_signed_index(|base| {
        let (mut document, mut assets) = release(base, true, true);
        add_new_auth(&mut document, &mut assets, base);
        (document, assets)
    })
}

/// Repack the vault's second program in a release.
pub(super) fn add_new_auth(
    document: &mut Value,
    assets: &mut BTreeMap<String, Vec<u8>>,
    base: &str,
) {
    let auth = if cfg!(unix) {
        let program = env!("CARGO_BIN_EXE_vault-cli-fixture");
        format!("#!/bin/sh\nexec '{program}' \"$@\"\n").into_bytes()
    } else {
        let mut image = fs::read(env!("CARGO_BIN_EXE_vault-cli-fixture")).unwrap();
        image.extend_from_slice(b"\nck-test-release:two-parts");
        image
    };
    let archive = stored_zip(&[(&platform_binary("ck-auth"), &auth)]);
    document["components"]["claustrum"]["assets"][host_target()]["ck-auth"] = fixture_asset(
        format!("{base}/new-auth.zip"),
        sha256_hex(&archive),
        archive.len() as u64,
        Some(VAULT_VERSION),
    );
    assets.insert("/new-auth.zip".into(), archive);
}

/// End the process of an update after a part is complete and before the next one
/// begins. No install journal is open then, so there is nothing to recover.
fn stop_between_parts(install: &Install, index: &SignedIndex, backup: &str) {
    let digest = install.digest(index);
    let marker = install.fixture._root.path().join("between");
    let mut command = install.stream(index, &digest, backup);
    command
        .env("CK_TEST_NO_KEEPER", "1")
        .env("CK_TEST_INSTALL_CRASH_POINT", "upgrade-part-committed")
        .env("CK_TEST_INSTALL_CRASH_MARKER", &marker);
    let follower = install.follower(command);
    until("a part is complete", || marker.exists());
    end_run(install, &marker);
    assert_eq!(follower.wait().0, Some(1));
    fs::remove_file(marker).unwrap();
    assert!(!install.root.join("installer.journal").exists());
}

fn records(install: &Install) -> BTreeMap<PathBuf, Vec<u8>> {
    setup_desktop_app::snapshot(&install.root.join("windows"))
}

#[test]
fn upgrade_run_that_was_killed_between_two_parts_can_be_started_again() {
    for (first, second) in [
        ("--backup", "--backup"),
        ("--backup", "--no-backup"),
        ("--no-backup", "--backup"),
    ] {
        let install = Install::new();
        let index = two_parts();
        stop_between_parts(&install, &index, first);
        let before = records(&install);
        let review = install.review(&index);
        let plan = &review["plan"];
        assert_eq!(plan["parts"].as_array().unwrap().len(), 1);
        assert_eq!(plan["backup"]["possible"], true, "{review}");
        assert_eq!(plan["note"].is_string(), first == "--backup", "{review}");
        assert_texts_are_for_people(std::slice::from_ref(&review));
        assert_eq!(records(&install), before, "a look changes nothing");

        let digest = plan["digest"].as_str().unwrap();
        let output = install.stream(&index, digest, second).output().unwrap();
        let said = lines(&output.stdout);
        assert!(output.status.success(), "{first} {second}: {said:#?}");
        let notices: Vec<_> = said
            .iter()
            .filter(|line| line["type"] == "notice")
            .collect();
        assert_eq!(notices.len(), usize::from(first == "--backup"));
        assert_texts_are_for_people(&said);
        assert_eq!(install.last(&index)["result"], "updated");
    }
}

/// At a terminal it is one sentence and no question.
#[test]
fn upgrade_run_at_a_terminal_completes_the_update_that_stopped_halfway() {
    let install = Install::new();
    let index = two_parts();
    stop_between_parts(&install, &index, "--backup");
    let output = install.run(&index, &["upgrade", "--backup"]);
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    let sentence = "The last update stopped halfway. Finishing it now; its undo copy is kept.\n";
    assert_eq!(stdout.matches(sentence).count(), 1, "{stdout}");
}

/// The process ends while it completes that record. The next start does it.
#[test]
fn upgrade_run_that_was_killed_while_it_completed_the_last_one_can_be_started_again() {
    let install = Install::new();
    let index = two_parts();
    stop_between_parts(&install, &index, "--backup");
    let digest = install.digest(&index);
    let marker = install.fixture._root.path().join("completing");
    let mut command = install.stream(&index, &digest, "--backup");
    command
        .env("CK_TEST_NO_KEEPER", "1")
        .env("CK_TEST_INSTALL_CRASH_POINT", "update-record-before-finish")
        .env("CK_TEST_INSTALL_CRASH_MARKER", &marker);
    let follower = install.follower(command);
    until("the record is being completed", || marker.exists());
    end_run(&install, &marker);
    assert_eq!(follower.wait().0, Some(1));
    let output = install
        .stream(&index, &digest, "--backup")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert!(text(&output.stdout).contains("stopped halfway"));
    assert_eq!(install.last(&index)["result"], "updated");
}

/// Undoing the second update and then the one that had stopped halfway leads
/// back to the start.
#[test]
fn upgrade_run_that_stopped_halfway_can_still_be_undone_on_its_own() {
    let install = Install::new();
    let index = two_parts();
    let auth = install.root.join("bin").join(platform_binary("ck-auth"));
    let old_auth = fs::read(&auth).unwrap();
    // The way `ck` writes it, so that undoing leads back to the same bytes.
    let manifest = install.root.join("installer-manifest.json");
    let record = format!("{}\n", fs::read_to_string(&manifest).unwrap().trim_end());
    fs::write(&manifest, record).unwrap();
    let mut start = installed(&install);
    stop_between_parts(&install, &index, "--backup");
    let digest = install.digest(&index);
    let at = |seconds: u64, mut command: Command| {
        let now = upgrade_undo::NOW + seconds * 1000;
        let output = command
            .env("CK_TEST_UPGRADE_NOW_MS", now.to_string())
            .output()
            .unwrap();
        assert_exit(&output, 0);
        output
    };
    at(1, install.stream(&index, &digest, "--backup"));
    upgrade_undo::expect_kept_history(&mut start, &install.root, &index);
    assert!(install.companion().exists());
    assert_ne!(fs::read(&auth).unwrap(), old_auth);

    let list = at(
        2,
        install.command(&index, &["--json", "upgrade", "--undo", "--list"]),
    );
    let list: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list["updates"].as_array().unwrap().len(), 2, "{list}");
    let undo = || install.command(&index, &["--json", "upgrade", "--undo"]);
    at(3, undo());
    assert_eq!(fs::read(&auth).unwrap(), old_auth);
    assert!(install.companion().exists(), "both were undone at once");
    at(4, undo());
    assert!(!install.companion().exists());
    let mut end = installed(&install);
    without_kept_menu_entry(&manifest, &mut end);
    upgrade_undo::assert_same_install(&start, &end);
}

/// An undo doesn't touch Alfonso, so the menu entry that the update refreshed
/// stays, together with its line in the install record. Check that they belong
/// together, and take the line out of `end`.
fn without_kept_menu_entry(manifest: &Path, end: &mut BTreeMap<PathBuf, upgrade_undo::Artifact>) {
    let mut record: Value = serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
    record["mutations"].as_array_mut().unwrap().retain(|row| {
        if row["kind"] != "desktop-launcher" {
            return true;
        }
        let entry = fs::read(row["path"].as_str().unwrap()).unwrap();
        assert_eq!(row["sha256"], sha256_hex(&entry), "{row}");
        false
    });
    let record = format!("{}\n", subc_jsonc::to_string_pretty_sorted(&record));
    *end.get_mut(manifest).unwrap() = upgrade_undo::Artifact::Bytes(record.into_bytes());
}

#[test]
#[cfg(target_os = "macos")]
fn upgrade_run_with_an_unavailable_mac_key_stops_before_downloading_or_replacing_parts() {
    let install = Install::new();
    let index = release_with_app(false);
    let digest = install.digest(&index);
    let before = installed(&install);
    let output = install
        .stream(&index, &digest, "--backup")
        .env(
            "CK_TEST_VAULT_KEY_STATUS",
            r#"{"key_source":"keychain","open":false}"#,
        )
        .env("CK_TEST_VAULT_REFUSE_GRANT", "1")
        .output()
        .unwrap();
    assert_exit(&output, 1);
    let said = lines(&output.stdout);
    assert_eq!(
        said.last().unwrap()["upgrade"]["result"],
        "failed",
        "{said:#?}"
    );
    assert!(!phases(&said).contains(&"download"), "{said:#?}");
    assert!(text(&output.stdout)
        .contains("Run the update in Terminal on this Mac, or start it in Alfonso."));
    upgrade_undo::assert_same_install(&before, &installed(&install));
}

#[test]
fn upgrade_run_that_only_finishes_grants_keeps_the_partly_completed_updates_undo() {
    for finish in [false, true] {
        let install = Install::new();
        let index = release_with_app(false);
        let digest = install.digest(&index);
        let partly = install
            .stream(&index, &digest, "--backup")
            .env("CK_TEST_VAULT_REFUSE_GRANT", "1")
            .output()
            .unwrap();
        assert_exit(&partly, 1);
        let said = lines(&partly.stdout);
        assert_eq!(
            said.last().unwrap()["upgrade"]["result"],
            "partly",
            "{said:#?}"
        );
        assert!(install.companion().exists());
        let undo = &said.last().unwrap()["upgrade"]["undo"];
        let open = install.json(&index, &["--json", "upgrade", "--undo", "--list"]);
        assert!(undo["update_id"].is_string(), "{said:#?}");
        assert_eq!(open["updates"][0]["id"], undo["update_id"]);

        if finish {
            let digest = install.digest(&index);
            let retry = install
                .stream(&index, &digest, "--backup")
                .output()
                .unwrap();
            assert_exit(&retry, 0);
            let said = lines(&retry.stdout);
            assert_eq!(
                &said.last().unwrap()["upgrade"]["undo"],
                undo,
                "the latest run lost the undo: {said:#?}"
            );
        }

        let undone = install.run(&index, &["--json", "upgrade", "--undo"]);
        assert_exit(&undone, 0);
        assert!(!install.companion().exists());
    }
}

/// Something stands in the way of the recovery. The run says that it failed, and
/// the next look says the same as before, until the person tries again.
#[test]
fn upgrade_run_that_cannot_recover_fails_and_can_be_tried_again() {
    let install = Install::new();
    let index = release_with_app(false);
    let digest = cut_off(&install, &index);
    let new = fs::read(install.companion()).unwrap();
    fs::write(install.companion(), b"somebody else's").unwrap();
    let output = install
        .stream(&index, &digest, "--no-backup")
        .output()
        .unwrap();
    let said = lines(&output.stdout);
    assert_exit(&output, 1);
    assert_eq!(error_codes(&said), ["update_failed"]);
    assert_eq!(said.last().unwrap()["upgrade"]["result"], "failed");
    assert_texts_are_for_people(&said);
    // It ended by itself, so no keeper tries once more and blocks this look.
    let waiting = fs::read_dir(&install.root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .find(|name| name.starts_with(".keeper-"));
    assert_eq!(waiting, None);
    let review = install.review(&index);
    assert_eq!(review["error"]["code"], "recovery_needed");
    assert_eq!(review["error"]["plan_digest"], digest.as_str());

    fs::write(install.companion(), new).unwrap();
    let output = install
        .stream(&index, &digest, "--no-backup")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert_eq!(install.last(&index)["result"], "updated");
}

/// The writer of the journal still lives: nothing is there to recover.
#[test]
fn upgrade_review_during_an_installation_is_busy() {
    let install = Install::new();
    let index = release_with_app(false);
    let digest = install.digest(&index);
    let marker = install.fixture._root.path().join("in-between");
    let mut command = install.stream(&index, &digest, "--no-backup");
    command
        .env("CK_TEST_NO_KEEPER", "1")
        .env("CK_TEST_INSTALL_CRASH_POINT", "file-act")
        .env("CK_TEST_INSTALL_CRASH_MARKER", &marker);
    let follower = install.follower(command);
    until("a file is replaced", || marker.exists());
    let review = install.review(&index);
    assert_eq!(review["error"]["code"], "busy");
    assert!(review["error"].get("plan_digest").is_none());
    end_run(&install, &marker);
    follower.wait();
    let review = install.review(&index);
    assert_eq!(review["error"]["code"], "recovery_needed");
}

/// The installation without the logs of the runs, which Windows keeps in it.
fn installed(install: &Install) -> BTreeMap<PathBuf, upgrade_undo::Artifact> {
    let mut files = upgrade_undo::installation(&install.fixture, &install.root, None);
    let logs = install.root.join("setup");
    files.retain(|path, _| {
        !(path.starts_with(&logs) && path.extension().is_some_and(|kind| kind == "log"))
    });
    files
}

/// End the process of the only run, which waits at `marker`. It is no child of
/// this test, so the note next to the install lock has to tell its number.
#[cfg(unix)]
fn end_run(install: &Install, _marker: &Path) {
    let holder = fs::read_to_string(install.root.join("installer.lock.holder")).unwrap();
    let pid: i32 = holder
        .strip_prefix("pid ")
        .and_then(|rest| rest.split(',').next())
        .and_then(|pid| pid.parse().ok())
        .unwrap_or_else(|| panic!("{holder}"));
    let pid = rustix::process::Pid::from_raw(pid).unwrap();
    // The run leads a session of its own.
    assert_eq!(rustix::process::getsid(Some(pid)).unwrap(), pid);
    rustix::process::kill_process(pid, rustix::process::Signal::KILL).unwrap();
}

/// End the process of the only run, which waits at `marker`. `ck` doesn't let
/// other processes end it on Windows, so it ends itself without any cleanup.
#[cfg(windows)]
fn end_run(install: &Install, marker: &Path) {
    fs::write(marker.with_extension("end"), b"").unwrap();
    until("the update has ended", || {
        let run = update_runs::newest(&install.root).unwrap().unwrap().run;
        run.state != subc_control::UpdateRunState::Running
    });
}

/// A plain `ck upgrade` prints text for a person and no JSON lines. It writes the
/// same kind of run file as a streamed update.
#[test]
fn upgrade_run_from_a_terminal_command_can_be_followed_too() {
    let install = Install::new();
    let index = release_with_app(false);
    let output = install.run(&index, &["upgrade", "--no-backup"]);
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(stdout.contains("Done.\n"), "{stdout}");
    assert!(!stdout.contains("undo"), "{stdout}");
    assert!(!stdout.contains("ck.setup.event"), "{stdout}");
    let id = install.runs().remove(0);
    let said = lines(&install.file(&id));
    assert_eq!(types(&said)[..2], ["start", "plan"]);
    assert!(said[0]["plan_digest"].is_string());
    assert_eq!(phases(&said), ["download", "install", "check"]);
    assert_eq!(said.last().unwrap()["upgrade"]["result"], "updated");
    assert_texts_are_for_people(&said);
    let last = install.last(&index);
    assert_eq!(last["run_id"], id);
    let started =
        chrono::DateTime::from_timestamp_millis(last["started_at_ms"].as_i64().unwrap()).unwrap();
    #[cfg(unix)]
    let started = started.with_timezone(&chrono::FixedOffset::west_opt(8 * 3600).unwrap());
    #[cfg(windows)]
    let started = started.with_timezone(&chrono::Local);
    let started = started.format("%Y-%m-%d %H:%M:%S %:z");
    let summary = |args: &[&str]| {
        let mut command = install.command(&index, args);
        // Check a local time that differs from UTC even on a runner set to UTC.
        #[cfg(unix)]
        command.env("TZ", "Etc/GMT+8");
        command.output().unwrap()
    };
    let human = summary(&["upgrade", "--last"]);
    assert_exit(&human, 0);
    assert_eq!(
        text(&human.stdout),
        format!("Last update: {started}. It succeeded.\n")
    );
    for args in [
        ["upgrade", "--last", "--verbose"],
        ["--verbose", "upgrade", "--last"],
    ] {
        let verbose = summary(&args);
        assert_exit(&verbose, 0);
        assert_eq!(
            text(&verbose.stdout),
            format!("Last update: {started}. It succeeded.\nRun ID: {id}\n")
        );
    }
}

#[test]
fn upgrade_stream_refusals_are_streams_as_well() {
    let install = Install::new();
    let index = release_with_app(false);
    let digest = "ab".repeat(32);
    for (args, code) in [
        (&["upgrade", "--stream", "--plan", &digest][..], "bad_args"),
        (&["upgrade", "--stream", "--backup"], "bad_args"),
        (
            &[
                "--json", "upgrade", "--stream", "--plan", &digest, "--backup",
            ],
            "bad_args",
        ),
        (&["upgrade", "--follow", "../../etc"], "bad_args"),
        (
            &["upgrade", "--follow", "20201222T160000Z-4f9a"],
            "run_not_found",
        ),
    ] {
        let output = install.run(&index, args);
        assert_exit(&output, 2);
        let said = lines(&output.stdout);
        assert_eq!(types(&said), ["start", "error", "end"], "{args:?}");
        assert_eq!(said[1]["code"], code, "{args:?}");
        assert_eq!(said[0]["run_id"], Value::Null);
        assert_texts_are_for_people(&said);
    }
    assert!(install.runs().is_empty());
}

#[test]
fn upgrade_review_answers_from_the_last_check_while_that_is_fresh() {
    let install = Install::new();
    let index = release_with_app(false);
    let count = || index.requests.lock().unwrap().len();
    install.json(&index, &["--json", "upgrade", "--check", "--report"]);
    assert_eq!(count(), 1);
    let at = |now: u64| {
        let output = install
            .command(&index, &["--json", "upgrade", "--dry-run"])
            .env("CK_TEST_UPGRADE_NOW_MS", now.to_string())
            .output()
            .unwrap();
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    // The list was made after the fixed time of these tests, which is fine.
    let soon = upgrade_undo::NOW + 9 * 60 * 1000;
    assert_eq!(at(soon)["plan"]["checked_at_ms"], upgrade_undo::NOW);
    assert_eq!(count(), 1, "no second download");

    let cache = install.fixture._root.path().join("release-list.json");
    let mut stored: Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
    let list = stored["list"].as_str().unwrap().replace("0.17.9", "9.9.9");
    stored["list"] = json!(list);
    fs::write(&cache, stored.to_string()).unwrap();
    // A list that somebody changed counts as none, and so does an old one.
    assert_eq!(at(soon)["plan"]["checked_at_ms"], soon);
    assert_eq!(count(), 2);
    let late = soon + 10 * 60 * 1000;
    assert_eq!(at(late)["plan"]["checked_at_ms"], late);
    assert_eq!(count(), 3);
}

/// `ck upgrade --check` names a new version, so the review right after it can't
/// show the plan of the list before.
#[test]
fn upgrade_review_shows_no_older_list_than_the_last_check() {
    let install = Install::new();
    let old = install.digest(&release_with_app(false));
    let (newer, _) = new_ck(&install);
    assert_eq!(install.digest(&newer), old, "the kept list is fresh");
    assert_exit(&install.run(&newer, &["upgrade", "--check"]), 0);
    assert_ne!(install.digest(&newer), old);
}

#[test]
fn upgrade_review_says_why_nothing_can_be_planned() {
    let install = Install::new();
    let index = serve_signed_index(|base| {
        let (mut document, assets) = release(base, true, true);
        document["generated_at_ms"] = json!(1);
        (document, assets)
    });
    let output = install.run(&index, &["--json", "upgrade", "--dry-run"]);
    assert_exit(&output, 1);
    let review: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(review["plan"], Value::Null);
    assert_eq!(review["error"]["code"], "index_stale");
    assert_texts_are_for_people(std::slice::from_ref(&review));
    let output = install
        .stream(&index, &"ab".repeat(32), "--no-backup")
        .output()
        .unwrap();
    assert_exit(&output, 2);
    assert_eq!(error_codes(&lines(&output.stdout)), ["index_stale"]);
}
