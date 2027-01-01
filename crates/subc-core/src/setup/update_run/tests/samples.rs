//! The recorded samples in `vectors/ck-upgrade-run-v1`: what the app reads, for
//! every state of an update. The real writers make them from a made-up update.

use super::super::{recorder::Failure, *};
use crate::setup::{
    comeback::StillDown,
    interrupted::{CutOff, Unfinished},
    model::{Component, UpgradeOperation, UpgradeTarget},
    needs_approval::{self, When},
    upgrade_executor::KEEP_APP_STAGE,
    upgrade_preview::{
        answer, plan_error,
        sample::{preview, DIGEST},
        BackupReview, OffModules, ServiceStep, UpgradePreview,
    },
    UpgradePlan,
};
use ck_ui::upgrade::{StageEvent, StageStatus, UpgradeEvent};
use cortexkit_test_support::ScratchDir;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

const RUN: &str = "20261222T160000Z-4f9a";
const NOW: u64 = 1_797_955_200_000;
const APP: &str = "alfonso-desktop";

/// One made-up run and everything that is needed to write it.
struct Rig {
    root: ScratchDir,
    run: UpdateRun,
    recorder: Recorder,
    preview: UpgradePreview,
}

fn target(component: Component, binary: &'static str) -> UpgradeTarget {
    UpgradeTarget {
        component,
        binary,
        module_id: component.module_id(),
    }
}

impl Rig {
    fn new() -> Self {
        Self::with_stop(true)
    }

    fn with_stop(stoppable: bool) -> Self {
        Self::with_core_programs(stoppable, false)
    }

    fn with_core_programs(stoppable: bool, all_core: bool) -> Self {
        let root = ScratchDir::new("update-run-samples");
        let begun = if stoppable {
            UpdateRun::begin_stoppable(&root)
        } else {
            UpdateRun::begin(&root)
        };
        let Begin::Started(run) = begun.unwrap() else {
            panic!("nothing else runs here");
        };
        let preview = if all_core {
            crate::setup::upgrade_preview::sample::preview_with_core_programs()
        } else {
            preview()
        };
        let mut plan = UpgradePlan {
            operations: [
                (Component::Core, "ck-subc"),
                (Component::Mc, "ck-mc"),
                (Component::Claustrum, "ck-claustrum"),
            ]
            .map(|(component, binary)| UpgradeOperation::PostVerify {
                target: target(component, binary),
            })
            .to_vec(),
            outcomes: Vec::new(),
        };
        if all_core {
            plan.operations.insert(
                0,
                UpgradeOperation::PostVerify {
                    target: target(Component::Core, "ck-nats-server"),
                },
            );
            plan.operations.push(UpgradeOperation::PostVerify {
                target: target(Component::Core, "ck"),
            });
        }
        let recorder = Recorder::new(run.clone(), &plan, &preview);
        Self {
            root,
            run,
            recorder,
            preview,
        }
    }

    fn planned() -> Self {
        let rig = Self::new();
        rig.run.start(Some(DIGEST), rig.preview.version.as_deref());
        rig.run.plan(&rig.preview);
        rig
    }

    fn ask(&self, again: bool, answer: PromptEvent) {
        let watcher = self.run.prompt_watcher();
        watcher(PromptEvent::Asking { again }, None);
        watcher(answer, None);
    }

    /// Everything until the first change.
    fn approved() -> Self {
        let mut rig = Self::planned();
        rig.ask(false, PromptEvent::Approved);
        rig.run.phase(Phase::Download(rig.preview.parts.len()));
        let sizes: Vec<_> = rig.preview.parts.iter().map(|p| p.download_bytes).collect();
        for (at, size) in sizes.into_iter().enumerate() {
            for done in [0, size / 2, size] {
                rig.recorder.downloading(at, done, size);
            }
        }
        rig.recorder.downloaded_before();
        rig
    }

    fn stage(&mut self, target: &str, stage: &str, status: StageStatus) {
        self.recorder.event(&UpgradeEvent::Stage(StageEvent {
            target: target.into(),
            stage: stage.into(),
            status,
        }));
    }

    fn started(&mut self, target: &str, stage: &str) {
        if stage == "rollback-copy" {
            // These fixtures preserve their existing event sequence. Mark the
            // simulated first change without inserting a transition line.
            self.run.state().can_stop = false;
        }
        self.stage(target, stage, StageStatus::Started);
    }

    fn ok(&mut self, target: &str, stage: &str) {
        self.stage(target, stage, StageStatus::Ok("done".into()));
    }

    /// The service is replaced and runs again.
    fn service(&mut self) {
        self.started("ck-subc", "rollback-copy");
        self.started("ck-subc", "service-manager-restart");
        self.started("ck-subc", "post-verification");
        self.ok("ck-subc", "post-verification");
    }

    fn module(&mut self, target: &str) {
        self.started(target, "rollback-copy");
        self.started(target, "restart-initiation");
        self.started(target, "post-verification");
        self.ok(target, "post-verification");
    }

    fn all_parts(&mut self) {
        self.service();
        self.module("ck-mc");
        self.module("ck-claustrum");
        self.ok(APP, KEEP_APP_STAGE);
    }

    fn succeed(&mut self, app: &'static str, failed: bool, backup: bool) {
        let app = (!failed).then(|| AppState {
            version: "0.2.0".into(),
            state: app,
        });
        let result = self.recorder.succeeded(app.as_ref(), failed.then_some(""));
        self.end(result, app, backup);
    }

    fn fail(&mut self, target: &str, failure: Failure, detail: &str) {
        let result = self.recorder.failed(target, failure, detail);
        self.end(result, None, failure != Failure::Download);
    }

    fn end(&self, result: UpdateRunResult, app: Option<AppState>, backup: bool) {
        self.run.end(&self.outcome(result, app, backup));
    }

    fn outcome(&self, result: UpdateRunResult, app: Option<AppState>, backup: bool) -> Outcome {
        let code = i32::from(!matches!(
            result,
            UpdateRunResult::Updated | UpdateRunResult::NothingChanged
        ));
        let id = backup.then(|| "20261222-160000-1a2b".to_owned());
        let mut outcome = Outcome::new(code, result).with_undo(id, Some(NOW));
        outcome.app = app;
        outcome.needs_approval = self.recorder.left_out.clone();
        outcome.not_running = self.recorder.not_running.clone();
        if matches!(
            outcome.result,
            UpdateRunResult::Updated | UpdateRunResult::Partly
        ) {
            outcome.worse = Some(Vec::new());
        }
        outcome
    }

    /// The file of the run, without what differs from one computer to another.
    fn stream(&self) -> String {
        fixed(&fs::read(records::file(&self.root, self.run.id())).unwrap())
    }

    /// The run as `apply` and `--last` show it.
    fn last(&self) -> String {
        last(&self.root)
    }

    /// The process of the run ends, and somebody follows it.
    fn cut_off(self) -> (ScratchDir, String) {
        let Self {
            root,
            run,
            recorder,
            ..
        } = self;
        let id = run.id().to_owned();
        drop((run, recorder));
        let mut out = Vec::new();
        assert_eq!(follow(&root, &id, &mut out).unwrap(), Some(1));
        let stream = fixed(&out);
        (root, stream)
    }
}

#[test]
fn the_waiting_part_has_no_part_line_until_its_wait_ends() {
    use crate::setup::restart_wait::WaitStream;

    let mut rig = Rig::planned();
    let run = rig.run.clone();
    let target = "ck-mc";
    let module = "magic-context";
    let part = Component::Mc.label();
    UpdateRun::with_log(Some(&run), || {
        rig.started(target, "restart-initiation");
        rig.started(target, "restart-completion");
        let mut wait = WaitStream::new(part, module);
        wait.observe(
            std::time::Instant::now(),
            &subc_control::SupervisorDrain::new(0, 60_000),
        );
        rig.stage(
            target,
            "restart-completion",
            StageStatus::Draining {
                line: "Magic Context is finishing its work.".into(),
                action: None,
            },
        );
        wait.end();
        rig.stage(target, "restart-completion", StageStatus::DrainOver);
        rig.ok(target, "restart-completion");
        rig.ok(target, "post-verification");
    });
    let events: Vec<Value> = rig
        .stream()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let part_events: Vec<_> = events
        .iter()
        .filter_map(|event| match event["type"].as_str() {
            Some("waiting") if event["part"] == part => Some("waiting"),
            Some("waiting_over") if event["module_id"] == module => Some("waiting over"),
            Some("part") if event["component"] == part => event["state"].as_str(),
            _ => None,
        })
        .collect();
    assert_eq!(part_events, ["working", "waiting", "waiting over", "done"]);
}

fn last(root: &Path) -> String {
    let run = records::newest_value(root).unwrap();
    document(last_answer(run, None))
}

/// Paths, times and the random part of an id, made the same everywhere.
fn fix(value: &mut Value) {
    if let Value::Object(members) = value {
        for (key, value) in members {
            match key.as_str() {
                "run_id" if value.is_string() => *value = json!(RUN),
                "at_ms" | "started_at_ms" => *value = json!(NOW),
                "finished_at_ms" if value.is_number() => *value = json!(NOW),
                "log_path" if value.is_string() => {
                    *value = json!("/example/state/cortexkit/setup/setup.log");
                }
                "settings_path" => *value = json!("/example/config/cortexkit/subc.jsonc"),
                _ => fix(value),
            }
        }
    }
}

fn fixed(stream: &[u8]) -> String {
    let mut text = String::new();
    for bytes in stream.split_inclusive(|byte| *byte == b'\n') {
        let mut value: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(bytes, line(value.clone()), "every line has sorted keys");
        assert_plain(&value);
        fix(&mut value);
        text += &String::from_utf8(line(value)).unwrap();
    }
    text
}

fn document(mut value: Value) -> String {
    assert_plain(&value);
    fix(&mut value);
    String::from_utf8(line(value)).unwrap()
}

/// People read these in the app, who may never have opened a terminal. One
/// sentence names a command, because nothing in the app helps then.
fn assert_plain(value: &Value) {
    let Value::Object(members) = value else {
        if let Value::Array(values) = value {
            values.iter().for_each(assert_plain);
        }
        return;
    };
    for (key, value) in members {
        let person = ["text", "sentence", "reason", "message"].contains(&key.as_str());
        if let (true, Some(text)) = (person, value.as_str()) {
            assert!(text.chars().count() <= 300, "{text}");
            assert!(!text.chars().any(char::is_control), "{text}");
            let text = text.replace("Run ck upgrade in a terminal", "");
            for unwanted in ["`", "/", "\\", "--", "ck-", ".app", ".exe"] {
                assert!(!text.contains(unwanted), "{unwanted:?} in {text:?}");
            }
            for component in Component::ALL {
                for id in [Some(component.label()), component.module_id()] {
                    let named = |id| text.split(' ').any(|word| word == id);
                    assert!(!id.is_some_and(named), "{id:?} in {text:?}");
                }
            }
        }
        assert_plain(value);
    }
}

fn streams() -> BTreeMap<&'static str, String> {
    let mut samples = BTreeMap::new();

    let mut rig = Rig::approved();
    for (done_bytes, component, elapsed_ms) in [
        (0, Some(Component::Core), None),
        (64_000_000, Some(Component::Claustrum), None),
        (120_000_000, None, Some(4300)),
    ] {
        if elapsed_ms.is_some() {
            rig.run.before_change().unwrap();
        }
        rig.run.backup_progress(crate::setup::BackupProgress {
            component,
            done_bytes,
            total_bytes: 120_000_000,
            elapsed_ms,
        });
    }
    rig.all_parts();
    rig.succeed("waiting", false, true);
    samples.insert("updated", rig.stream());

    let mut rig = Rig::planned();
    rig.run.phase(Phase::Download(4));
    rig.recorder.downloaded_before();
    rig.all_parts();
    rig.run.phase(Phase::Sharing);
    rig.succeed("placed", false, false);
    samples.insert("updated-app-placed", rig.stream());

    let mut rig = Rig::new();
    rig.preview
        .still_to_do
        .push(crate::setup::upgrade_chrome::StillToDo::chrome(
            "The next update also gives the extension for your own Chrome its new version.",
        ));
    rig.run.start(Some(DIGEST), rig.preview.version.as_deref());
    rig.run.plan(&rig.preview);
    rig.all_parts();
    let app = AppState {
        version: "0.2.0".into(),
        state: "waiting",
    };
    let result = rig.recorder.succeeded(Some(&app), None);
    assert_eq!(result, UpdateRunResult::Updated);
    let mut outcome = rig.outcome(result, Some(app), true);
    outcome.still_to_do.push(crate::setup::upgrade_chrome::StillToDo::chrome(
        "A Fonso can't use your own Chrome yet: open Google Chrome once. CortexKit does the rest by itself after that.",
    ));
    rig.run.end(&outcome);
    samples.insert("updated-chrome-extension-pending", rig.stream());

    let mut rig = Rig::approved();
    rig.recorder.stays_off(["claustrum"]);
    rig.all_parts();
    rig.succeed("waiting", true, true);
    samples.insert("partly-app-download-failed", rig.stream());

    let refused = Rig::new();
    refused.run.start(Some(DIGEST), None);
    refused.run.stop_unplanned(
        crate::setup::upgrade_service::UNMANAGED_SERVICE,
        "installed service: service build does not report build_git_sha",
    );
    samples.insert("service-not-installed-by-setup", refused.stream());

    let mut rig = Rig::with_core_programs(true, true);
    rig.run.start(Some(DIGEST), rig.preview.version.as_deref());
    rig.run.plan(&rig.preview);
    rig.ok("ck-nats-server", "post-verification");
    let result = rig.recorder.failed(
        "ck-subc",
        Failure::Untouched,
        "the service could not be replaced",
    );
    rig.end(result, None, false);
    samples.insert("failed-service-replacement", rig.stream());

    let mut rig = Rig::with_core_programs(true, true);
    rig.run.start(Some(DIGEST), rig.preview.version.as_deref());
    rig.run.plan(&rig.preview);
    rig.service();
    let result = rig.recorder.failed(
        "ck-mc",
        Failure::NotApproved,
        "the person did not approve the restart",
    );
    rig.end(result, None, false);
    samples.insert("partly-service-only", rig.stream());

    let mut rig = Rig::approved();
    rig.all_parts();
    rig.recorder.app_refused = Some(crate::setup::app_glibc::Unmet::sample().stays("0.2.0"));
    let result = rig.recorder.succeeded(None, None);
    assert_eq!(result, UpdateRunResult::Updated);
    rig.end(result, None, true);
    samples.insert("updated-app-needs-newer-system", rig.stream());

    let waiting = |module, component, binary, when| {
        vec![needs_approval::sample(
            module,
            target(component, binary),
            when,
        )]
    };
    // The release list can't tell yet that the service won't start one of the
    // new files, so the plan doesn't name it.
    let mut rig = Rig::approved();
    rig.run.phase(Phase::Backup);
    rig.service();
    rig.module("ck-claustrum");
    rig.ok(APP, KEEP_APP_STAGE);
    rig.recorder.left_out = waiting("magic-context", Component::Mc, "ck-mc", When::Done);
    rig.succeed("waiting", false, true);
    samples.insert("updated-one-protected", rig.stream());

    // One module didn't run before the update either.
    let mut rig = Rig::approved();
    rig.run.phase(Phase::Backup);
    rig.service();
    rig.module("ck-claustrum");
    let down = StillDown::new("magic-context", false);
    rig.started("ck-mc", "rollback-copy");
    rig.started("ck-mc", "restart-initiation");
    rig.started("ck-mc", "post-verification");
    rig.stage(
        "ck-mc",
        "post-verification",
        StageStatus::Ok(format!("verified; module {}", down.as_before())),
    );
    rig.ok(APP, KEEP_APP_STAGE);
    rig.recorder.not_running = vec![down];
    rig.succeed("waiting", false, true);
    samples.insert("updated-one-not-running", rig.stream());

    let mut rig = Rig::approved();
    rig.all_parts();
    let result = rig.recorder.succeeded(None, None);
    let mut outcome = rig.outcome(result, None, true);
    outcome.worse = Some(vec!["broca".into()]);
    rig.run.end(&outcome);
    samples.insert("updated-one-worse", rig.stream());

    let mut rig = Rig::new();
    let only = UpgradePreview {
        parts: vec![preview().parts.remove(1)],
        ..preview()
    }
    .with_needs_approval(waiting(
        "magic-context",
        Component::Mc,
        "ck-mc",
        When::Review,
    ));
    let plan = UpgradePlan {
        operations: vec![UpgradeOperation::PostVerify {
            target: target(Component::Mc, "ck-mc"),
        }],
        outcomes: Vec::new(),
    };
    rig.recorder = Recorder::new(rig.run.clone(), &plan, &only);
    rig.run.start(Some(DIGEST), only.version.as_deref());
    rig.run.plan(&only);
    rig.run.phase(Phase::Download(1));
    rig.recorder.left_out = waiting("magic-context", Component::Mc, "ck-mc", When::Done);
    let result = rig.recorder.unchanged();
    rig.end(result, None, false);
    samples.insert("protected-module", rig.stream());

    // A standard installation that nobody has protected yet.
    let mut rig = Rig::approved();
    rig.all_parts();
    rig.run.turned_protection_on();
    rig.succeed("waiting", false, true);
    samples.insert("updated-protection-on", rig.stream());

    // On a computer that asks before a part stops, the approval ends with the
    // old service.
    for (name, answer) in [
        ("locked-two-prompts", PromptEvent::Approved),
        ("locked-second-no", PromptEvent::NotApproved),
    ] {
        let mut rig = Rig::approved();
        rig.run.phase(Phase::Backup);
        rig.service();
        rig.started("ck-mc", "rollback-copy");
        rig.ask(true, answer);
        if answer == PromptEvent::Approved {
            rig.module("ck-mc");
            rig.module("ck-claustrum");
            rig.ok(APP, KEEP_APP_STAGE);
            rig.succeed("waiting", false, true);
        } else {
            rig.fail("ck-mc", Failure::NotApproved, "operator_declined");
        }
        samples.insert(name, rig.stream());
    }

    for (name, failure) in [
        ("part-put-back", Failure::PutBack),
        (
            "part-kept-data-updated",
            Failure::KeptNew { data_updated: true },
        ),
        (
            "part-kept-unproved",
            Failure::KeptNew {
                data_updated: false,
            },
        ),
    ] {
        let mut rig = Rig::approved();
        rig.run.phase(Phase::Backup);
        rig.service();
        rig.started("ck-mc", "rollback-copy");
        rig.started("ck-mc", "restart-initiation");
        rig.fail("ck-mc", failure, "ck-mc: no healthy answer in 180 seconds");
        samples.insert(name, rig.stream());
    }

    let mut rig = Rig::planned();
    rig.run.phase(Phase::Download(4));
    rig.recorder.downloading(0, 0, 40 * 1024 * 1024);
    let detail = "could not download https://example.test/ck-subc.zip: connection reset";
    rig.fail("ck-subc", Failure::Download, detail);
    samples.insert("download-failed", rig.stream());

    let rig = Rig::new();
    let nothing = UpgradePreview {
        parts: Vec::new(),
        ..preview()
    };
    rig.run.start(Some(DIGEST), nothing.version.as_deref());
    rig.run.plan(&nothing);
    rig.run.up_to_date(None);
    samples.insert("up-to-date", rig.stream());

    for (name, answer) in [
        ("not-approved", PromptEvent::NotApproved),
        ("cannot-verify", PromptEvent::CouldNotAsk),
    ] {
        let rig = Rig::planned();
        rig.ask(false, answer);
        rig.run
            .stop_unfinished(Some("module control was not authorized"));
        samples.insert(name, rig.stream());
    }

    for (name, recovered) in [
        ("plan-stale", None),
        ("plan-stale-finished", Some(Recovered::Finished)),
        ("plan-stale-put-back", Some(Recovered::PutBack)),
    ] {
        let rig = Rig::with_stop(recovered.is_none());
        rig.run.start(Some(DIGEST), None);
        rig.run.stop_stale(recovered);
        samples.insert(name, rig.stream());
    }

    // This run first undid what an earlier one had left, and then went on. Its
    // plan could only be made after that.
    let mut rig = Rig::with_stop(false);
    rig.run.start(Some(DIGEST), None);
    rig.ask(false, PromptEvent::Approved);
    rig.run.plan(&rig.preview);
    rig.run.phase(Phase::Download(4));
    rig.recorder.downloaded_before();
    rig.all_parts();
    rig.succeed("waiting", false, false);
    samples.insert("recovered-and-updated", rig.stream());

    // The same from a later `ck`, which says what it did.
    let mut rig = Rig::with_stop(false);
    rig.run.start(Some(DIGEST), None);
    rig.ask(false, PromptEvent::Approved);
    rig.run.plan(&rig.preview);
    rig.run.notice(&Recovered::PutBack.sentence(true));
    rig.run.phase(Phase::Download(4));
    rig.recorder.downloaded_before();
    rig.all_parts();
    rig.succeed("waiting", false, false);
    samples.insert("put-back-and-updated", rig.stream());

    // The update before it stopped between two parts, with a backup.
    let mut rig = Rig::with_stop(false);
    rig.run.start(Some(DIGEST), rig.preview.version.as_deref());
    rig.run.plan(&rig.preview);
    rig.run.notice(FINISHING_LAST);
    rig.run.phase(Phase::Download(4));
    rig.recorder.downloaded_before();
    rig.run.phase(Phase::Backup);
    rig.all_parts();
    rig.succeed("waiting", false, true);
    samples.insert("finished-last-and-updated", rig.stream());

    let rig = Rig::with_stop(false);
    rig.run.start(Some(DIGEST), None);
    rig.run.set_recovering(true);
    rig.run
        .stop_unfinished(Some("refusal: an unexpected file is in the way"));
    samples.insert("recovery-failed", rig.stream());

    let rig = Rig::planned();
    let review = no_space();
    let (sentence, detail) = review.refusal.as_ref().unwrap();
    rig.run.stop(
        "backup_not_possible",
        sentence,
        false,
        Some(detail),
        no_space().refusal_cause().with_started("no"),
    );
    samples.insert("backup-not-possible", rig.stream());

    let rig = Rig::planned();
    rig.run
        .stop_unfinished(Some("refusal: another installer has the lock"));
    samples.insert("busy", rig.stream());

    let rig = Rig::new();
    rig.run.start(Some(DIGEST), None);
    rig.run
        .stop_unplanned("offline", "the release list could not be reached");
    samples.insert("no-list-offline", rig.stream());

    // A second start prints one line of its own, and then the other run.
    let mut rig = Rig::approved();
    rig.service();
    let seen = records::read(&rig.root, rig.run.id()).unwrap().unwrap();
    let running = worker::running_line(rig.run.id(), seen.phase, seen.component, seen.run.can_stop);
    rig.module("ck-mc");
    rig.module("ck-claustrum");
    rig.ok(APP, KEEP_APP_STAGE);
    rig.succeed("waiting", false, false);
    samples.insert("second-start", fixed(&running) + &rig.stream());

    let mut rig = Rig::approved();
    rig.run.phase(Phase::Backup);
    rig.service();
    rig.started("ck-mc", "rollback-copy");
    samples.insert("interrupted", rig.cut_off().1);

    for (name, refusal, detail) in [
        ("refused-bad-args", Refusal::BadArgs, None),
        ("refused-ckni", Refusal::Ckni, None),
        ("refused-not-installed", Refusal::NotInstalled, None),
        (
            "refused-macos-too-old",
            Refusal::MacosTooOld(macos_too_old()),
            None,
        ),
        ("refused-run-not-found", Refusal::RunNotFound, None),
        (
            "refused-not-started",
            Refusal::NotStarted,
            Some("could not start the update: permission denied"),
        ),
    ] {
        let mut out = Vec::new();
        assert_eq!(refuse(&mut out, None, refusal, detail), 2);
        samples.insert(name, fixed(&out));
    }
    samples
}

fn macos_too_old() -> crate::setup::MacosTooOld {
    crate::setup::macos_version::with("14.7", crate::setup::macos_too_old).unwrap()
}

fn no_space() -> BackupReview {
    BackupReview {
        bytes: 2 << 30,
        free_bytes: Some(1 << 30),
        refusal: Some((
            crate::setup::upgrade_preview::no_space_sentence(2 << 30),
            "the backup does not fit".into(),
        )),
        no_space: Some(2 << 30),
        finishes_last: false,
    }
}

fn reviews() -> BTreeMap<&'static str, String> {
    let checked_at_ms = NOW - 120_000;
    let fits = BackupReview {
        bytes: 2 << 30,
        free_bytes: Some(450 << 30),
        refusal: None,
        no_space: None,
        finishes_last: false,
    };
    let finishes_last = BackupReview {
        finishes_last: true,
        ..fits.clone()
    };
    let none = OffModules::default();
    let off = OffModules {
        stay_off: ["motor".to_owned()].into(),
        start_again: ["broca".to_owned()].into(),
    };
    let nothing = UpgradePreview {
        parts: Vec::new(),
        ..preview()
    };
    let error = |code: &str| Err(plan_error(code, ""));
    let left = |what: Unfinished| Err(what.error());
    let update = |progress| {
        Unfinished::CutOff(CutOff::Update {
            plan_digest: DIGEST.into(),
            progress,
            end: None,
        })
    };
    let mut samples = BTreeMap::new();
    for (name, bytes, stay_off, review) in [
        (
            "review",
            fits.bytes,
            &off,
            Ok(preview().plan(checked_at_ms, &fits, &off, ServiceStep::default())),
        ),
        (
            "review-protected-module",
            fits.bytes,
            &none,
            Ok(preview()
                .with_needs_approval(vec![needs_approval::sample(
                    "magic-context",
                    target(Component::Mc, "ck-mc"),
                    When::Review,
                )])
                .plan(checked_at_ms, &fits, &none, ServiceStep::default())),
        ),
        (
            "review-asks",
            fits.bytes,
            &none,
            Ok(preview().plan(
                checked_at_ms,
                &fits,
                &none,
                ServiceStep {
                    asks: true,
                    ..Default::default()
                },
            )),
        ),
        (
            "review-asks-again",
            fits.bytes,
            &none,
            Ok(preview().plan(
                checked_at_ms,
                &fits,
                &none,
                ServiceStep {
                    asks: true,
                    asks_again: true,
                    in_place: false,
                },
            )),
        ),
        (
            "review-in-place",
            fits.bytes,
            &none,
            Ok(preview().plan(
                checked_at_ms,
                &fits,
                &none,
                ServiceStep {
                    in_place: true,
                    ..Default::default()
                },
            )),
        ),
        (
            "review-no-backup",
            fits.bytes,
            &none,
            Ok(preview().plan(checked_at_ms, &no_space(), &none, ServiceStep::default())),
        ),
        (
            "review-up-to-date",
            0,
            &none,
            Ok(nothing.plan(
                checked_at_ms,
                &BackupReview {
                    free_bytes: fits.free_bytes,
                    ..Default::default()
                },
                &none,
                ServiceStep::default(),
            )),
        ),
        (
            "review-finishes-last",
            fits.bytes,
            &none,
            Ok(preview().plan(checked_at_ms, &finishes_last, &none, ServiceStep::default())),
        ),
        ("review-offline", 0, &none, error("offline")),
        ("review-refused", 0, &none, error("check_refused")),
        (
            "review-macos-too-old",
            0,
            &none,
            Err(macos_too_old().update_error()),
        ),
        ("review-busy", 0, &none, left(Unfinished::Busy)),
        (
            "review-recovery-needed",
            0,
            &none,
            left(update(Some((1, 4)))),
        ),
        (
            "review-recovery-needed-no-progress",
            0,
            &none,
            left(update(None)),
        ),
        (
            "review-recovery-needed-unknown-plan",
            0,
            &none,
            left(Unfinished::CutOff(CutOff::UnknownUpdate)),
        ),
        (
            "review-recovery-needed-setup",
            0,
            &none,
            left(Unfinished::CutOff(CutOff::Setup)),
        ),
    ] {
        let review = answer(false, bytes, &stay_off.stay_off, &[], Some(review), None);
        samples.insert(name, document(review));
    }
    samples.insert(
        "running",
        document(answer(
            false,
            0,
            &Default::default(),
            &[],
            None,
            Some((RUN, true)),
        )),
    );

    // The check report with a cut-off update. `updates.status` repeats it.
    let mut report: subc_control::UpgradeCheckReport = serde_json::from_value(json!({
        "schema": "ck.upgrade.check/v1", "checked_at_ms": NOW,
        "index": {"state": "ok", "signed_at_ms": null, "reason": null},
        "plan_digest": null, "updates": [], "held": [], "unmanaged": [],
        "app": {"installed": "0.1.0", "staged": null, "restart_needed": false},
    }))
    .unwrap();
    report = crate::setup::upgrade_check_report::unfinished_report(report, &update(Some((1, 4))));
    let mut rig = Rig::approved();
    rig.service();
    let (root, _) = rig.cut_off();
    report.set_apply(records::newest_value(&root).unwrap());
    samples.insert(
        "check-recovery-needed",
        document(serde_json::to_value(report).unwrap()),
    );
    samples
}

fn stopped_runs() -> BTreeMap<String, String> {
    let download = Rig::planned();
    download
        .run
        .phase(Phase::Download(download.preview.parts.len()));
    let mut download = download;
    download
        .recorder
        .downloading(0, 100, download.preview.parts[0].download_bytes);
    assert_eq!(
        stopping::request(&download.root, download.run.id()).unwrap(),
        Ok(())
    );
    download.run.stop_unfinished(None);

    let question = Rig::planned();
    let watcher = question.run.prompt_watcher();
    watcher(PromptEvent::Asking { again: false }, None);
    assert_eq!(
        stopping::request(&question.root, question.run.id()).unwrap(),
        Ok(())
    );
    watcher(PromptEvent::NotApproved, None);
    question.run.stop_unfinished(None);

    let mut samples = BTreeMap::from([
        ("stopped-download.jsonl".into(), download.stream()),
        ("stopped-question.jsonl".into(), question.stream()),
        ("last-stopped.json".into(), download.last()),
    ]);
    let rig = Rig::approved();
    rig.run.before_change().unwrap();
    for (name, code) in [
        ("too_late.json", "too_late"),
        ("already_ended.json", "already_ended"),
    ] {
        let mut out = Vec::new();
        assert_eq!(
            stop_run(Some(&rig.root), rig.run.id(), true, &mut out).unwrap(),
            2
        );
        let answer: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(answer["code"], code);
        samples.insert(name.into(), document(answer));
        rig.run.up_to_date(None);
    }
    samples
}

fn last_runs() -> BTreeMap<&'static str, String> {
    let mut samples = BTreeMap::new();
    samples.insert(
        "last-none",
        last(&ScratchDir::new("update-run-samples-none")),
    );

    let mut rig = Rig::approved();
    samples.insert("last-running", rig.last());
    rig.all_parts();
    rig.succeed("waiting", false, true);
    samples.insert("last-updated", rig.last());

    let mut rig = Rig::approved();
    rig.service();
    rig.fail("ck-mc", Failure::PutBack, "no healthy answer");
    samples.insert("last-partly", rig.last());

    let rig = Rig::planned();
    rig.run.up_to_date(None);
    samples.insert("last-up-to-date", rig.last());

    let rig = Rig::planned();
    rig.ask(false, PromptEvent::NotApproved);
    rig.run.stop_unfinished(None);
    samples.insert("last-not-approved", rig.last());

    let rig = Rig::planned();
    rig.run.stop_stale(Some(Recovered::Finished));
    samples.insert("last-plan-stale-finished", rig.last());

    let (root, _) = Rig::approved().cut_off();
    samples.insert("last-interrupted", last(&root));
    samples
}

/// The sentence about permissions follows the one about the part, and comes once.
#[test]
fn the_result_of_a_run_that_went_back_says_what_happens_to_permissions() {
    const SAID: &str = "The data of Context and Memory Manager is again as it was before the update. Permissions you removed since then may count again, and new ones may be gone. Look at Permissions.";
    for service_updated in [true, false] {
        let mut rig = Rig::approved();
        if service_updated {
            rig.service();
        }
        rig.recorder.permissions = Some(SAID.into());
        rig.fail("ck-mc", Failure::PutBack, "no healthy answer");
        let last: Value = serde_json::from_str(&rig.last()).unwrap();
        let sentence = last["run"]["error"]["sentence"].as_str().unwrap();
        assert!(
            sentence.contains(&format!("has its old version again. {SAID} ")),
            "{sentence}"
        );
        assert_eq!(sentence.matches(SAID).count(), 1, "{sentence}");
    }
}

/// Written by a `ck` that called settings protection "settings approval". Its
/// words have changed since, and a released sample never does.
const AS_RELEASED: [&str; 3] = [
    "needs-approval.jsonl",
    "updated-one-needs-approval.jsonl",
    "review-needs-approval.json",
];

#[test]
fn update_run_samples_match_what_ck_writes() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/ck-upgrade-run-v1");
    let directory = std::env::var_os("UPDATE_RUN_GOLDEN_DIR").map_or(directory, PathBuf::from);
    let mut samples: BTreeMap<String, String> = streams()
        .into_iter()
        .map(|(name, body)| (format!("{name}.jsonl"), body))
        .chain(
            reviews()
                .into_iter()
                .chain(last_runs())
                .map(|(name, body)| (format!("{name}.json"), body)),
        )
        .chain(stopped_runs())
        .collect();
    for (name, body) in &samples {
        for (at, line) in body.lines().enumerate().filter(|_| name.ends_with("jsonl")) {
            let line: Value = serde_json::from_str(line).unwrap();
            // The line of a second start comes before the run's own first one.
            let first = u64::from(name != "second-start.jsonl");
            assert_eq!(line["seq"], at as u64 + first, "{name}");
        }
    }
    for name in AS_RELEASED {
        let body = fs::read_to_string(directory.join(name)).unwrap();
        samples.insert(name.into(), body);
    }
    let sums = samples
        .iter()
        .map(|(name, body)| format!("{:x}  {name}\n", Sha256::digest(body)))
        .collect::<String>();
    samples.insert("SHA256SUMS".into(), sums);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        fs::create_dir_all(&directory).unwrap();
        for (name, body) in &samples {
            let path = directory.join(name);
            if fs::read_to_string(&path).ok().as_ref() != Some(body) {
                fs::write(path, body).unwrap();
            }
        }
    }
    let mut files = fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "README.md")
        .collect::<Vec<_>>();
    files.sort();
    assert_eq!(files, samples.keys().cloned().collect::<Vec<_>>());
    for (name, body) in samples {
        assert_eq!(
            fs::read_to_string(directory.join(&name)).unwrap(),
            body,
            "{name}"
        );
    }
}

/// The app shows the line and reads the cause. Its text names no command.
#[test]
fn a_failed_update_names_the_parts_that_are_off_after_it() {
    for off in [true, false] {
        let mut rig = Rig::approved();
        rig.service();
        rig.recorder.parts_off = crate::setup::PartsOff::new(
            off.then(|| ("ckbus".to_owned(), true))
                .into_iter()
                .collect(),
        );
        let detail = "refusal: ck-bus restart-completion failed: completion did not become healthy within 180 seconds";
        let result = rig.recorder.failed("ck-mc", Failure::PutBack, detail);
        rig.end(result, None, false);
        let stream = rig.stream();
        let lines: Vec<serde_json::Value> = stream
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let notice = lines.iter().find(|line| line["type"] == "notice");
        let error = lines.iter().find(|line| line["type"] == "error").unwrap();
        let causes = error["causes"].as_array().unwrap();
        let named = causes
            .iter()
            .find(|cause| cause["code"] == "part_not_running");
        if !off {
            assert_eq!((notice, named), (None, None));
            continue;
        }
        let notice = notice.expect("a line for the part that is off");
        assert_eq!(
            notice["text"],
            "Message Bus is still off. Restart CortexKit to start it again; your Fonsos pause for about a minute."
        );
        for cause in [&notice["causes"][0], named.unwrap()] {
            assert_eq!(cause["code"], "part_not_running");
            assert_eq!(
                cause["values"]["module"],
                json!({"id": "ckbus", "name": "Message Bus"})
            );
        }
    }
}
