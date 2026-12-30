use std::{
    fs,
    sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
    thread,
};

use cortexkit_doctor::{CheckOutput, Finding, FindingId, Fix, Severity, Template};
use cortexkit_test_support::ScratchDir;
use serde_json::Value;
use subc_core::doctor::{LogFallbackRead, LogTail};

use super::*;
use presence::Confirmation;

#[test]
fn public_check_prefers_hybrid_tls_with_x25519_fallback() {
    use rustls::NamedGroup::{X25519, X25519MLKEM768};

    let agent = public_check_agent();
    let tls = agent.config().tls_config();
    assert_eq!(tls.provider(), ureq::tls::TlsProvider::Rustls);
    let groups = &tls
        .unversioned_rustls_crypto_provider()
        .as_ref()
        .expect("GitHub HTTPS check must select a rustls crypto provider")
        .kx_groups;
    assert_eq!(
        groups.first().map(|group| group.name()),
        Some(X25519MLKEM768)
    );
    assert!(groups.iter().any(|group| group.name() == X25519));
}

// The issue sample generator reuses the fixture module, manifest, logs and GitHub response.
mod vectors {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/doctor_stream_vectors/issue.rs"
    ));
}

const ALPHA_TAIL: &str = "Alpha connection recovered";
const BETA_TAIL: &str = "Beta index rebuilt";
const LATER_TAIL: &str = "The logs changed after preview";

struct Logs {
    changed: AtomicBool,
    reads: AtomicU32,
}

impl LogFallback for Logs {
    fn tail(&self, owner: &str) -> LogFallbackRead {
        self.reads.fetch_add(1, Relaxed);
        let (template, text) = if self.changed.load(Relaxed) {
            ("later", LATER_TAIL)
        } else if owner == "alpha" {
            ("fixture", ALPHA_TAIL)
        } else {
            ("fixture", BETA_TAIL)
        };
        LogFallbackRead {
            tail: Ok(Some(LogTail {
                module_id: owner.into(),
                entries: vec![format!(
                    "2026-09-05T10:00:01.000Z INFO  {owner}.{template}: {text}"
                )],
                truncated: false,
            })),
            run_folder_warning: None,
        }
    }
}

fn program(data: &Path, owner: &str) -> CheckedProgram {
    let path = data.join(owner);
    let file = File::create(&path).unwrap();
    let id = FindingId::new("fixture.degraded").unwrap();
    let fix = Fix::safe(&id, false, vec!["Reset the fixture.".into()], 4_000).unwrap();
    let finding = Finding::new(
        id,
        Severity::Warning,
        "The fixture is degraded.",
        vec![],
        fix,
    )
    .unwrap();
    CheckedProgram {
        module_id: owner.into(),
        path,
        identity: subc_os::retained_file_identity(&file).unwrap(),
        check: CheckOutput::new(vec![finding]).unwrap(),
        mode: cortexkit_doctor::Mode::Quick,
    }
}

#[test]
fn doctor_issue_causes_project_only_module_and_code() {
    use cortexkit_causes::{Cause, Group, Value as Fact};
    let scratch = ScratchDir::new("doctor-issue-cause-privacy");
    let data = scratch.path();
    let mut program = program(data, "alpha");
    let logs = Logs {
        changed: AtomicBool::new(false),
        reads: AtomicU32::new(0),
    };
    SAMPLE_REPORT.set(Some((Duration::from_secs(30), [7; 32])));
    let build = |program: &CheckedProgram| {
        prepare_preview(
            data,
            [(program, manifest_for("alpha", ALPHA_TAIL))],
            &logs,
            "",
            |_| true,
        )
        .unwrap()
    };
    let before = build(&program);
    let private = "Alder personal garden project";
    program.check = CheckOutput::new(vec![program.check.findings()[0]
        .clone()
        .with_causes(vec![
            Cause::new("fixture_stale", Group::SETTINGS).with_value("project", Fact::name(private)),
            Cause::new("store_locked", Group::WAIT).with_module("fixture-store"),
        ])
        .unwrap()])
    .unwrap();
    let snapshot = build(&program);
    let projected = |body: &[u8]| {
        serde_json::from_slice::<Value>(body).unwrap()["findings"][0]["causes"].clone()
    };
    let expected = json!([
        {"module":"alpha","code":"fixture_stale"},
        {"module":"fixture-store","code":"store_locked"},
    ]);
    let local = build_local_report(
        &report_context(data, Duration::ZERO).unwrap(),
        &ModuleId::new("alpha").unwrap(),
        &program.check,
    )
    .unwrap();
    assert_eq!(projected(&local), expected);
    assert!(!std::str::from_utf8(&local).unwrap().contains(private));
    assert_eq!(projected(snapshot.targets[0].text.as_bytes()), expected);
    assert_ne!(before.digest, snapshot.digest);
    let mut preview = Vec::new();
    write_preview(data, &snapshot, GhState::Unknown, &mut preview).unwrap();
    let preview = String::from_utf8(preview).unwrap();
    assert!(!preview.contains(private));
    assert_eq!(
        projected(
            load_snapshot(data, &snapshot.digest).unwrap().targets[0]
                .text
                .as_bytes()
        ),
        expected
    );
    SAMPLE_REPORT.set(None);
}

#[test]
fn doctor_issue_has_the_modules_detail_and_commands_once_and_unchanged() {
    let scratch = ScratchDir::new("doctor-issue-module-text");
    let data = scratch.path();
    let mut program = program(data, "alpha");
    let logs = Logs {
        changed: AtomicBool::new(false),
        reads: AtomicU32::new(0),
    };
    let detail = "The store can't be read.\nMove it aside to start again.";
    let commands = ["ck module stop alpha", "ck module start alpha"];
    let finding = program.check.findings()[0]
        .clone()
        .with_detail(detail)
        .unwrap()
        .with_commands(commands.map(String::from).to_vec())
        .unwrap();
    program.check = CheckOutput::new(vec![finding]).unwrap();
    let targets = [(&program, manifest_for("alpha", ALPHA_TAIL))];
    let public = prepare_preview(data, targets, &logs, "", |_| true).unwrap();
    let context = report_context(data, Duration::ZERO).unwrap();
    let id = ModuleId::new("alpha").unwrap();
    let local = build_local_report(&context, &id, &program.check).unwrap();
    for body in [public.targets[0].text.as_bytes(), &local] {
        let report: Value = serde_json::from_slice(body).unwrap();
        assert_eq!(report["findings"][0]["detail"], detail);
        assert_eq!(report["findings"][0]["commands"], json!(commands));
        let text = std::str::from_utf8(body).unwrap();
        for part in ["Move it aside", commands[0], commands[1]] {
            assert_eq!(text.matches(part).count(), 1, "{part}: {text}");
        }
    }
}

#[test]
fn the_title_names_the_worst_finding_and_never_an_info_one() {
    let data = ScratchDir::new("ck-issue-title");
    let title = |rows: &[(&str, Severity)]| {
        let mut program = program(&data, "alpha");
        let findings = rows
            .iter()
            .map(|(id, severity)| {
                let id = FindingId::new(*id).unwrap();
                let fix = Fix::safe(&id, false, vec!["Reset the fixture.".into()], 4_000).unwrap();
                Finding::new(id, *severity, "A fixture finding.", vec![], fix).unwrap()
            })
            .collect();
        program.check = CheckOutput::new(findings).unwrap();
        default_title(&program)
    };
    let in_use = ("store.in_use", Severity::Info);
    let stale = ("index.stale", Severity::Warning);
    let damaged = ("store.damaged", Severity::Error);
    assert_eq!(title(&[in_use, stale, damaged]), "alpha: store.damaged");
    assert_eq!(title(&[in_use, stale]), "alpha: index.stale");
    assert_eq!(title(&[in_use]), "alpha: problem report");
}

fn manifest_for(owner: &str, first_tail: &str) -> ManifestOutcome {
    ManifestOutcome::Valid(
        Manifest::new(
            ModuleId::new(owner).unwrap(),
            format!("https://github.com/example/{owner}"),
            vec![cortexkit_doctor::LogSource::new("*.jsonl").unwrap()],
            [("fixture", first_tail), ("later", LATER_TAIL)]
                .into_iter()
                .map(|(id, text)| Template::new(id, text, vec![]).unwrap())
                .collect(),
        )
        .unwrap(),
    )
}

fn lines(bytes: &[u8], expected_types: &[&str], code: i32) -> Vec<Value> {
    let frames: Vec<Value> = std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(frames.len(), expected_types.len());
    for (index, (frame, kind)) in frames.iter().zip(expected_types).enumerate() {
        assert_eq!(frame["schema"], "ck.doctor.event/v1");
        assert_eq!(frame["type"], *kind);
        assert_eq!(frame["seq"], index + 1);
    }
    assert_eq!(frames[0]["mode"], "issue");
    assert_eq!(frames.last().unwrap()["exit_code"], code);
    frames
}

fn repo(owner: &str) -> Option<String> {
    Some(format!("example/{owner}"))
}

fn example_snapshot() -> Snapshot {
    let targets = ["alpha", "beta"].map(|owner| Target {
        owner: owner.into(),
        public: true,
        repository: format!("https://github.com/example/{owner}"),
        text: format!("The report for {owner}\n"),
        title: format!("Issue for {owner}"),
    });
    Snapshot {
        schema: PREVIEW_SCHEMA.into(),
        digest: digest(&targets).unwrap(),
        targets: targets.into(),
        kept_local: vec![KeptLocal {
            owner: "gamma".into(),
            sentence: "The repository is not public.".into(),
        }],
    }
}

fn success(stdout: &str) -> Option<io::Result<Output>> {
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;
    #[cfg(windows)]
    use std::os::windows::process::ExitStatusExt;
    Some(Ok(Output {
        status: std::process::ExitStatus::from_raw(0),
        stdout: stdout.as_bytes().to_vec(),
        stderr: Vec::new(),
    }))
}

fn fake_gh_on_path(data: &Path) -> PathBuf {
    let bin = data.join("fake-bin");
    fs::create_dir(&bin).unwrap();
    let gh = bin.join(format!("gh{}", std::env::consts::EXE_SUFFIX));
    let fixture = cortexkit_test_support::cargo_profile_bin("doctor-module-fixture");
    fs::hard_link(&fixture, &gh)
        .or_else(|_| fs::copy(&fixture, &gh).map(|_| ()))
        .unwrap();
    bin
}

fn observe_fake_gh(data: &Path, path: &Path, limit: Duration) -> (GhState, Option<io::ErrorKind>) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let interrupt = Interrupt::default();
    let mut error = None;
    let exe = path.join(format!("gh{}", std::env::consts::EXE_SUFFIX));
    let command = if cfg!(windows) && !exe.exists() {
        // Windows also searches the parent's PATH. Test a known-missing
        // executable so a developer's real gh cannot handle this request.
        tokio::process::Command::new(exe)
    } else {
        gh()
    };
    let state = runtime.block_on(async {
        preview_gh(command, |command| {
            command.env("PATH", path).current_dir(data);
            let result = run_gh_until(
                &interrupt,
                "gh auth status",
                command,
                None,
                Instant::now() + limit,
            );
            error = result
                .as_ref()
                .and_then(|result| result.as_ref().err())
                .map(io::Error::kind);
            result
        })
    });
    (state, error)
}

#[test]
fn doctor_issue_gh_timeout_is_unknown() {
    let scratch = ScratchDir::new("doctor-issue-gh-timeout");
    let data = fs::canonicalize(scratch.path()).unwrap();
    let bin = fake_gh_on_path(&data);
    fs::write(data.join("gh.json"), "[0,0,5000]").unwrap();
    fs::write(data.join("gh.preview"), r#"{"hosts":{}}"#).unwrap();
    let (state, error) = observe_fake_gh(&data, &bin, Duration::from_secs(1));
    assert_eq!(error, Some(io::ErrorKind::TimedOut));
    assert!(matches!(state, GhState::Unknown));
}

#[test]
fn doctor_issue_gh_nonzero_exit_with_json_status_is_still_read() {
    let scratch = ScratchDir::new("doctor-issue-gh-nonzero");
    let data = fs::canonicalize(scratch.path()).unwrap();
    let bin = fake_gh_on_path(&data);
    fs::write(data.join("gh.json"), "[1,0,0]").unwrap();
    fs::write(data.join("gh.preview"), r#"{"hosts":{"github.com":[]}}"#).unwrap();
    let (state, error) = observe_fake_gh(&data, &bin, Duration::from_secs(10));
    assert_eq!(error, None);
    assert!(matches!(state, GhState::SignedOut));
}

#[test]
fn doctor_issue_preview_submits_each_owners_exact_frozen_text_with_real_clock() {
    let scratch = ScratchDir::new("doctor-issue-preview");
    let data = scratch.path();
    let alpha = program(data, "alpha");
    let beta = program(data, "beta");
    let gamma = program(data, "gamma");
    let logs = Logs {
        changed: AtomicBool::new(false),
        reads: AtomicU32::new(0),
    };
    let build = || {
        prepare_preview(
            data,
            [
                (&alpha, manifest_for("alpha", ALPHA_TAIL)),
                (&beta, manifest_for("beta", BETA_TAIL)),
                (&gamma, ManifestOutcome::Invalid),
            ],
            &logs,
            "",
            |_| true,
        )
        .unwrap()
    };
    let before = report_time().unwrap();
    let snapshot = build();
    let mut preview = Vec::new();
    write_preview(data, &snapshot, GhState::Unknown, &mut preview).unwrap();
    let saved = data
        .join("doctor/reports")
        .join(snapshot_name(&snapshot.digest).unwrap());
    assert_private(&saved);
    assert!(preview.ends_with(b"\n"));
    let document: Value = serde_json::from_slice(&preview).unwrap();
    let mut snapshot_document = document.clone();
    assert_eq!(
        snapshot_document.as_object_mut().unwrap().remove("gh"),
        Some(json!({"state":"unknown"})),
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&saved).unwrap()).unwrap(),
        snapshot_document,
    );
    assert_eq!(document["schema"], "ck.doctor.issue_preview/v1");
    assert_eq!(document["digest"], snapshot.digest);
    assert_eq!(document["kept_local"][0]["owner"], "gamma");
    for (index, (owner, own_tail, other_tail)) in [
        ("alpha", ALPHA_TAIL, BETA_TAIL),
        ("beta", BETA_TAIL, ALPHA_TAIL),
    ]
    .into_iter()
    .enumerate()
    {
        let target = &document["targets"][index];
        assert_eq!(target["owner"], owner);
        assert_eq!(target["public"], true);
        assert_eq!(
            target["repository"],
            format!("https://github.com/example/{owner}")
        );
        assert_eq!(target["title"], format!("{owner}: fixture.degraded"));
        let body = target["text"].as_str().unwrap();
        assert!(
            body.contains(own_tail) && !body.contains(other_tail),
            "{body}"
        );
    }

    // Neither a fresh timestamp nor a changed tail can reach the filed bodies.
    logs.changed.store(true, Relaxed);
    thread::sleep(Duration::from_millis(25));
    assert!(report_time().unwrap() > before);
    let fresh = build();
    assert!(fresh
        .targets
        .iter()
        .all(|target| target.text.contains(LATER_TAIL)));
    assert_ne!(fresh.digest, snapshot.digest);
    let reads = logs.reads.load(Relaxed);
    let reports = saved.parent().unwrap();
    let saved_count = fs::read_dir(reports).unwrap().count();
    let fake_gh = data.join(format!("gh{}", std::env::consts::EXE_SUFFIX));
    let fixture = cortexkit_test_support::cargo_profile_bin("doctor-module-fixture");
    fs::hard_link(&fixture, &fake_gh)
        .or_else(|_| fs::copy(&fixture, &fake_gh).map(|_| ()))
        .unwrap();
    fs::write(data.join("gh.json"), "[0,0,0]").unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut output = Vec::new();
    let mut filed = 0;
    let mut prompts = 0;
    let code = submit_snapshot(
        &mut stream::Events::new(&mut output),
        || Some(load_snapshot(data, &snapshot.digest).unwrap()),
        |targets| destinations_match(targets, repo, |_| true),
        |prompt| {
            assert_eq!(
                prompt,
                concat!(
                    "File CortexKit reports as public issues: ",
                    "github.com/example/alpha: \"alpha: fixture.degraded\", ",
                    "github.com/example/beta: \"beta: fixture.degraded\"?"
                )
            );
            prompts += 1;
            Confirmation::Approved
        },
        |target| {
            file_target(target, |operation, command, body| {
                if operation == "gh auth status" {
                    assert!(body.is_none());
                    return success("");
                }
                assert_eq!(operation, "gh issue create");
                let args: Vec<_> = command.as_std().get_args().collect();
                let expected = &document["targets"][filed];
                let repo = format!("github.com/example/{}", expected["owner"].as_str().unwrap());
                assert_eq!(
                    &args[..7],
                    &[
                        "issue",
                        "create",
                        "--repo",
                        &repo,
                        "--title",
                        expected["title"].as_str().unwrap(),
                        "--body-file",
                    ]
                    .map(OsStr::new)
                );
                assert_eq!(args[7], "-", "gh must read the approved report from stdin");
                let mut fake = tokio::process::Command::new(&fake_gh);
                fake.args(args).current_dir(data).kill_on_drop(true).envs(
                    command
                        .as_std()
                        .get_envs()
                        .filter_map(|(name, value)| value.map(|value| (name, value))),
                );
                let output = runtime.block_on(async {
                    tokio::time::timeout(Duration::from_secs(10), gh_output(&mut fake, body))
                        .await
                        .unwrap()
                        .unwrap()
                });
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(
                    fs::read(data.join("body.sent")).unwrap(),
                    expected["text"].as_str().unwrap().as_bytes()
                );
                filed += 1;
                Some(Ok(output))
            })
        },
    )
    .unwrap();
    assert_eq!(reads, logs.reads.load(Relaxed));
    assert_eq!((code, filed, prompts), (0, 2, 1));
    assert_eq!(fs::read_dir(reports).unwrap().count(), saved_count);
    let frames = lines(
        &output,
        &[
            "start",
            "confirm_wait",
            "confirm_result",
            "issue_result",
            "end",
        ],
        code,
    );
    assert_eq!(frames[3]["outcome"], "filed");
    assert_eq!(frames[3]["failed"], json!([]));
    assert_eq!(frames[3]["kept_local"], document["kept_local"]);
    assert_eq!(
        frames[3]["filed"],
        json!([
            {"owner":"alpha","url":"https://github.com/example/alpha/issues/1"},
            {"owner":"beta","url":"https://github.com/example/beta/issues/1"}
        ])
    );
}

fn assert_private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    #[cfg(windows)]
    {
        subc_os::windows_acl::verify_owner_only(&File::open(path).unwrap()).unwrap();
        subc_os::windows_acl::verify_private_dir(path.parent().unwrap()).unwrap();
    }
}

#[test]
fn doctor_issue_digest_hashes_only_canonical_targets() {
    let snapshot = example_snapshot();
    let canonical = br#"[{"owner":"alpha","public":true,"repository":"https://github.com/example/alpha","text":"The report for alpha\n","title":"Issue for alpha"},{"owner":"beta","public":true,"repository":"https://github.com/example/beta","text":"The report for beta\n","title":"Issue for beta"}]"#;
    assert_eq!(
        snapshot.digest,
        format!("sha256:{:x}", Sha256::digest(canonical))
    );
}

#[test]
fn doctor_issue_words_change_digest_and_mismatched_words_are_refused() {
    let scratch = ScratchDir::new("doctor-issue-words");
    let data = scratch.path();
    let alpha = program(data, "alpha");
    let logs = Logs {
        changed: AtomicBool::new(false),
        reads: AtomicU32::new(0),
    };
    SAMPLE_REPORT.set(Some((Duration::from_secs(100), [7; 32])));
    let build = |words| {
        let description = read_words(words).unwrap();
        prepare_preview(
            data,
            [(&alpha, manifest_for("alpha", ALPHA_TAIL))],
            &logs,
            &description,
            |_| true,
        )
        .unwrap()
    };
    let without_words = build(b"".as_slice());
    let scrubbed_empty = build(b" sk-this-is-a-fixture-token \n".as_slice());
    let with_words = build(b"It failed on restart. sk-this-is-a-fixture-token".as_slice());
    let changed_words = build(b"It failed on login.".as_slice());
    SAMPLE_REPORT.set(None);
    let report: Value = serde_json::from_str(&with_words.targets[0].text).unwrap();
    assert_eq!(
        report["description"],
        "In the person's own words:\nIt failed on restart. [redacted]"
    );
    assert!(!with_words.targets[0]
        .text
        .contains("sk-this-is-a-fixture-token"));
    assert_eq!(without_words.digest, scrubbed_empty.digest);
    assert_ne!(without_words.digest, with_words.digest);
    assert_ne!(with_words.digest, changed_words.digest);

    for (confirmed, replacement) in [(&without_words, &with_words), (&with_words, &without_words)] {
        let mut substituted = serde_json::to_value(replacement).unwrap();
        substituted["digest"] = json!(confirmed.digest);
        save_snapshot(
            data,
            &confirmed.digest,
            &serde_json::to_vec(&substituted).unwrap(),
        )
        .unwrap();
        let mut output = Vec::new();
        let code = submit_snapshot(
            &mut stream::Events::new(&mut output),
            || load_snapshot(data, &confirmed.digest).ok(),
            |_| panic!("a mismatch must be refused before destination checks"),
            |_| panic!("a mismatch must not prompt"),
            |_| panic!("a mismatch must not file"),
        )
        .unwrap();
        assert_eq!(code, 2);
        let frames = lines(&output, &["start", "error", "end"], code);
        assert_eq!(frames[1]["sentence"], CHANGED);
    }
}

#[test]
fn doctor_issue_words_limit_counts_unicode_code_points() {
    let at_limit = "😀".repeat(4_000);
    assert_eq!(
        read_words(at_limit.as_bytes()).unwrap(),
        format!("In the person's own words:\n{at_limit}")
    );
    for too_long in ["😀".repeat(4_001), "x".repeat(4_001)] {
        let error = read_words(too_long.as_bytes()).unwrap_err();
        assert!(error.to_string().starts_with("words_too_long:"));
    }
    let invalid_utf8 = read_words(b"\xff".as_slice()).unwrap_err();
    assert!(invalid_utf8.to_string().starts_with("words_input:"));
}

#[test]
fn doctor_issue_submit_refuses_missing_or_tampered_snapshot_without_prompting() {
    let scratch = ScratchDir::new("doctor-issue-missing");
    let data = scratch.path();
    let mut snapshot = example_snapshot();
    let request = snapshot.digest.clone();
    let send = || {
        let mut output = Vec::new();
        let code = submit_snapshot(
            &mut stream::Events::new(&mut output),
            || load_snapshot(data, &request).ok(),
            |_| panic!("no destination check"),
            |_| panic!("no presence prompt"),
            |_| panic!("no filing"),
        )
        .unwrap();
        assert_eq!(code, 2);
        let frames = lines(&output, &["start", "error", "end"], code);
        assert_eq!(frames[1]["sentence"], CHANGED);
    };
    send();
    snapshot.targets[1].text = "Tampered bytes\n".into();
    write_preview(data, &snapshot, GhState::Unknown, &mut io::sink()).unwrap();
    send();
}

#[test]
fn doctor_issue_submit_rechecks_entire_set_before_prompt_and_before_sending() {
    for (change_on, change_repo) in [(1, false), (2, false), (1, true), (2, true)] {
        let mut output = Vec::new();
        let mut passes = 0;
        let mut prompts = 0;
        let code = submit_snapshot(
            &mut stream::Events::new(&mut output),
            || Some(example_snapshot()),
            |targets| {
                passes += 1;
                let changed = passes == change_on;
                destinations_match(
                    targets,
                    |owner| {
                        if changed && change_repo && owner == "beta" {
                            repo("replacement")
                        } else {
                            repo(owner)
                        }
                    },
                    |slug| !changed || change_repo || slug != "example/beta",
                )
            },
            |_| {
                prompts += 1;
                Confirmation::Approved
            },
            |_| panic!("do not file even the first target if the second destination changed"),
        )
        .unwrap();
        assert_eq!(code, 2);
        assert_eq!((passes, prompts), (change_on, change_on - 1));
        let frames = if change_on == 1 {
            lines(&output, &["start", "error", "end"], code)
        } else {
            let frames = lines(
                &output,
                &["start", "confirm_wait", "confirm_result", "error", "end"],
                code,
            );
            assert_eq!(frames[2]["outcome"], "approved");
            frames
        };
        assert_eq!(frames[frames.len() - 2]["sentence"], CHANGED);
    }
}

#[test]
fn doctor_issue_submit_never_files_without_explicit_approval() {
    for (confirmation, description) in [
        (Confirmation::Declined, "declined"),
        (Confirmation::Cancelled, "cancelled"),
        (Confirmation::Unavailable, "unavailable"),
    ] {
        let mut output = Vec::new();
        let code = submit_snapshot(
            &mut stream::Events::new(&mut output),
            || Some(example_snapshot()),
            |_| true,
            |_| confirmation,
            |_| panic!("filing requires approval"),
        )
        .unwrap();
        assert_eq!(code, 2);
        let frames = lines(
            &output,
            &["start", "confirm_wait", "confirm_result", "end"],
            code,
        );
        assert_eq!(frames[2]["outcome"], description);
    }
}

#[test]
fn doctor_issue_submit_rejects_empty_send_set() {
    let mut output = Vec::new();
    let mut snapshot = example_snapshot();
    snapshot.targets.clear();
    let code = submit_snapshot(
        &mut stream::Events::new(&mut output),
        || Some(snapshot),
        |_| panic!("no destinations"),
        |_| panic!("no presence prompt"),
        |_| panic!("no filing"),
    )
    .unwrap();
    assert_eq!(code, 2);
    let frames = lines(&output, &["start", "error", "end"], code);
    assert_eq!(frames[1]["code"], "no_targets");
}

#[test]
fn doctor_issue_submit_reports_partial_and_total_filing_failures() {
    for (alpha_filed, outcome) in [(true, "partly_filed"), (false, "none_filed")] {
        let mut output = Vec::new();
        let code = submit_snapshot(
            &mut stream::Events::new(&mut output),
            || Some(example_snapshot()),
            |_| true,
            |_| Confirmation::Approved,
            |target| {
                if target.owner == "alpha" && alpha_filed {
                    Ok("https://github.com/example/alpha/issues/1".into())
                } else {
                    Err(FilingFailure {
                        sentence: "Could not file the issue.",
                        definition: ISSUE_NOT_CONFIRMED,
                    })
                }
            },
        )
        .unwrap();
        assert_eq!(code, 1);
        let frames = lines(
            &output,
            &[
                "start",
                "confirm_wait",
                "confirm_result",
                "issue_result",
                "end",
            ],
            code,
        );
        let result = &frames[3];
        assert_eq!(result["outcome"], outcome);
        let filed = result["filed"].as_array().unwrap();
        let failed = result["failed"].as_array().unwrap();
        assert_eq!(filed.len(), usize::from(alpha_filed));
        assert_eq!(failed.len(), 2 - filed.len());
        assert_eq!(
            failed.last().unwrap(),
            &json!({"owner":"beta","sentence":"Could not file the issue.", "causes":[
                {"code":"issue_not_confirmed","group":"provider","module":"ck"}
            ]})
        );
    }
}
