use super::super::{bootstrap::FileRecovery, files, Outcome, Recovery};
use super::*;
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;

fn live(identity: &str, build: &Build) -> Live {
    Live {
        identity: identity.into(),
        build: build.clone(),
    }
}

struct Runtime {
    live: Option<Live>,
    installed: Build,
    calls: Vec<&'static str>,
    fail_after_stop: bool,
    fail_start: bool,
}

impl Control for Runtime {
    fn live(&mut self, _: Option<&str>) -> Result<Option<Live>, String> {
        Ok(self.live.clone())
    }

    fn stop(&mut self, _: Option<&str>) -> Result<(), String> {
        self.calls.push("stop");
        self.live = None;
        if std::mem::take(&mut self.fail_after_stop) {
            return Err("interrupted after quiesce".into());
        }
        Ok(())
    }

    fn start(&mut self, _: Option<&str>) -> Result<(), String> {
        self.calls.push("start");
        if self.fail_start {
            return Err("the previous build cannot open the migrated store".into());
        }
        self.live = Some(live("new process", &self.installed));
        Ok(())
    }

    fn restart(&mut self, module: Option<&str>) -> Result<(), String> {
        self.stop(module)?;
        self.start(module)
    }
}

impl Recovery for Runtime {
    fn is_applied(&mut self, step: &Step) -> Result<bool, String> {
        if step.action.file().is_some() {
            FileRecovery.is_applied(step)
        } else {
            verify(step, self)
        }
    }
    fn can_replay(&mut self, id: &str, step: &Step) -> Result<bool, String> {
        if step.action.file().is_some() {
            FileRecovery.can_replay(id, step)
        } else {
            can_replay(step, self)
        }
    }
    fn replay(&mut self, id: &str, step: &Step) -> Result<(), String> {
        if step.action.file().is_some() {
            FileRecovery.replay(id, step)
        } else {
            replay(step, self)
        }
    }
    fn undo(&mut self, id: &str, phase: Undo, step: &Step) -> Result<(), String> {
        if step.action.file().is_some() {
            FileRecovery.undo(id, phase, step)
        } else {
            undo_with_store_fallback(step, phase, self)
        }
    }
    fn prepare_discard(
        &mut self,
        id: &str,
        step: &Step,
        outcome: Outcome,
    ) -> Result<Option<String>, String> {
        if step.action.file().is_some() {
            FileRecovery.prepare_discard(id, step, outcome)
        } else {
            Ok(None)
        }
    }
    fn discard(
        &mut self,
        id: &str,
        step: &Step,
        path: &Path,
        identity: &str,
    ) -> Result<Vec<PathBuf>, crate::setup::install_journal::CleanupRefusal> {
        FileRecovery.discard(id, step, path, identity)
    }
}

fn build(tag: &str) -> Build {
    Build::Image { sha256: tag.into() }
}

#[test]
fn undo_reenables_a_supervised_module_that_had_no_pid_without_waiting_for_a_build() {
    struct Backoff {
        enabled: bool,
        starts: usize,
    }
    impl Control for Backoff {
        fn live(&mut self, _: Option<&str>) -> Result<Option<Live>, String> {
            Ok(None)
        }
        fn stop(&mut self, _: Option<&str>) -> Result<(), String> {
            self.enabled = false;
            Ok(())
        }
        fn start(&mut self, _: Option<&str>) -> Result<(), String> {
            self.enabled = true;
            self.starts += 1;
            Ok(())
        }
        fn restart(&mut self, _: Option<&str>) -> Result<(), String> {
            unreachable!()
        }
        fn intent(&mut self, _: Option<&str>) -> Result<Option<Intent>, String> {
            Ok(Some(Intent::Module {
                enabled: self.enabled,
            }))
        }
    }
    let root = cortexkit_test_support::ScratchDir::new("activation-enabled-backoff");
    let manifest = root.join("manifest");
    let mut journal = Journal::create(&manifest).unwrap();
    let mut control = Backoff {
        enabled: true,
        starts: 0,
    };
    let index = prepare(
        &mut journal,
        &root.join("module"),
        Some("backoff"),
        Some(build("new")),
        &mut control,
    )
    .unwrap();
    drop(journal);
    let journal = Journal::open(&manifest).unwrap().unwrap();
    let step = journal.step(index);
    undo(step, Undo::Quiesce, &mut control).unwrap();
    assert!(!control.enabled);
    undo(step, Undo::Reactivate, &mut control).unwrap();
    assert!(control.enabled, "the enabled intent must survive rollback");
    assert_eq!(control.starts, 1);
    assert!(control.live(Some("backoff")).unwrap().is_none());
}

#[test]
fn undo_restores_a_stopped_daemons_registration_without_starting_it() {
    struct Stopped {
        registered: bool,
        restores: Vec<bool>,
    }
    impl Control for Stopped {
        fn live(&mut self, _: Option<&str>) -> Result<Option<Live>, String> {
            Ok(None)
        }
        fn stop(&mut self, _: Option<&str>) -> Result<(), String> {
            self.registered = false;
            Ok(())
        }
        fn start(&mut self, _: Option<&str>) -> Result<(), String> {
            panic!("undo must not start a daemon that was stopped")
        }
        fn restart(&mut self, _: Option<&str>) -> Result<(), String> {
            unreachable!()
        }
        fn intent(&mut self, _: Option<&str>) -> Result<Option<Intent>, String> {
            Ok(Some(Intent::Daemon {
                registered: self.registered,
            }))
        }
        fn restore_daemon_registration(&mut self, registered: bool) -> Result<(), String> {
            self.restores.push(registered);
            self.registered = registered;
            Ok(())
        }
    }
    for registered in [false, true] {
        let root = cortexkit_test_support::ScratchDir::new("activation-stopped-registration");
        let manifest = root.join("manifest");
        let mut journal = Journal::create(&manifest).unwrap();
        let mut control = Stopped {
            registered,
            restores: vec![],
        };
        let index = prepare(
            &mut journal,
            &root.join("daemon"),
            None,
            Some(build("new")),
            &mut control,
        )
        .unwrap();
        let step = journal.step(index);
        undo(step, Undo::Quiesce, &mut control).unwrap();
        assert!(!control.registered);
        undo(step, Undo::Reactivate, &mut control).unwrap();
        assert_eq!(control.restores, [registered]);
        assert_eq!(control.registered, registered);
    }
}

/// launchd starts the service as soon as its registration is back, and the
/// service needs a moment until it can be asked for its build.
#[test]
fn undo_waits_for_a_service_that_the_restored_registration_has_just_started() {
    struct Starting {
        build: Build,
        unanswered: usize,
    }
    impl Control for Starting {
        fn live(&mut self, _: Option<&str>) -> Result<Option<Live>, String> {
            if self.unanswered > 0 {
                self.unanswered -= 1;
                return Err("no usable connection file found".into());
            }
            Ok(Some(live("restored", &self.build)))
        }
        fn stop(&mut self, _: Option<&str>) -> Result<(), String> {
            unreachable!()
        }
        fn start(&mut self, _: Option<&str>) -> Result<(), String> {
            unreachable!()
        }
        fn restart(&mut self, _: Option<&str>) -> Result<(), String> {
            unreachable!()
        }
    }
    let old = build("old");
    let mut control = Starting {
        build: old.clone(),
        unanswered: 3,
    };
    let step = Step {
        target: "service".into(),
        action: Action::Activation {
            module: None,
            before: Some(live("original", &old)),
            after: Some(build("new")),
            before_intent: None,
        },
    };
    undo(&step, Undo::Reactivate, &mut control).unwrap();
    assert_eq!(control.unanswered, 0);
}

#[test]
fn undo_cancels_a_queued_candidate_before_restoring_files() {
    struct Starting {
        polls: usize,
        cancelled: bool,
        live: Option<Live>,
    }
    impl Control for Starting {
        fn live(&mut self, _: Option<&str>) -> Result<Option<Live>, String> {
            self.polls += 1;
            if self.polls >= 3 && !self.cancelled {
                self.live = Some(live("queued candidate", &build("new")));
            }
            Ok(self.live.clone())
        }
        fn stop(&mut self, _: Option<&str>) -> Result<(), String> {
            self.cancelled = true;
            self.live = None;
            Ok(())
        }
        fn start(&mut self, _: Option<&str>) -> Result<(), String> {
            self.live = Some(live("previous release restarted", &build("old")));
            Ok(())
        }
        fn restart(&mut self, _: Option<&str>) -> Result<(), String> {
            unreachable!()
        }
    }
    for module in [None, Some("fixture-module".to_string())] {
        let step = Step {
            target: PathBuf::from("fixture-daemon"),
            action: Action::Activation {
                module,
                before: Some(live("original", &build("old"))),
                after: Some(build("new")),
                before_intent: None,
            },
        };
        let mut control = Starting {
            polls: 0,
            cancelled: false,
            live: None,
        };
        undo(&step, Undo::Quiesce, &mut control).unwrap();
        undo(&step, Undo::Reactivate, &mut control).unwrap();
        assert!(
            control.cancelled,
            "quiesce must cancel the queued start even if no PID is visible"
        );
        assert_eq!(control.live.unwrap().build, build("old"));
    }
}

#[test]
fn replay_accepts_a_module_that_started_itself_with_the_expected_build_after_write_ahead() {
    // A rescan can spawn the module before setup records the step, and the
    // module registers between the write-ahead and the replay.
    let step = Step {
        target: PathBuf::from("fixture-module"),
        action: Action::Activation {
            module: Some("fixture-module".into()),
            before: None,
            after: Some(build("new")),
            before_intent: None,
        },
    };
    let mut runtime = Runtime {
        live: Some(live("started by rescan", &build("new"))),
        installed: build("new"),
        calls: vec![],
        fail_after_stop: false,
        fail_start: false,
    };
    replay(&step, &mut runtime).unwrap();
    assert!(runtime.calls.is_empty(), "{:?}", runtime.calls);

    runtime.live = Some(live("someone else's build", &build("other")));
    let error = replay(&step, &mut runtime).unwrap_err();
    assert!(
        error.contains("running process has changed since write-ahead"),
        "{error}"
    );
}

#[test]
fn reactivation_mismatch_names_the_module_and_its_stop_command() {
    let mut runtime = Runtime {
        live: Some(live("unexpected", &build("wrong"))),
        installed: build("previous"),
        calls: vec![],
        fail_after_stop: false,
        fail_start: false,
    };
    let step = Step {
        target: PathBuf::from("module-program"),
        action: Action::Activation {
            module: Some("fixture-module".into()),
            before: Some(live("old", &build("previous"))),
            after: Some(build("next")),
            before_intent: None,
        },
    };
    let error = undo(&step, Undo::Reactivate, &mut runtime).unwrap_err();
    assert!(error.contains("ck module stop fixture-module"), "{error}");
    assert!(error.contains("rerun the installer command"), "{error}");
}

#[test]
fn backed_rollback_can_close_the_installer_after_the_old_module_fails_to_start() {
    use crate::window::{update::UpdateMetadata, upgrade_recording, Windows};
    let scratch = cortexkit_test_support::ScratchDir::new("journal-deferred-reactivation");
    let root = scratch.path().canonicalize().unwrap();
    let manifest = root.join("installer-manifest.json");
    let module = root.join("module");
    let store = root.join("data/store.db");
    // An elevated Windows token can default to Administrators as owner, and
    // undo refuses a store whose folder the current user doesn't own.
    subc_os::create_private_directory_exclusive(store.parent().unwrap()).unwrap();
    std::fs::write(&module, b"old binary").unwrap();
    let create_store = |path: &Path, version| {
        // An elevated Windows token can default to Administrators as owner.
        // Close the private creation handle before SQLite reopens the file.
        drop(crate::setup::install_journal::open_journal(path, true).unwrap());
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .unwrap()
            .pragma_update(None, "user_version", version)
            .unwrap();
    };
    let store_version = |path: &Path| {
        rusqlite::Connection::open(path)
            .unwrap()
            .query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .unwrap()
    };
    create_store(&store, 2);
    let windows = Windows::at(&root, None).unwrap();
    let set = windows.lock_updates().unwrap();
    let mut staging = set
        .stage("Upgraded module".into(), 1_700_000_000_000)
        .unwrap();
    let copy = staging.directory().join("copy");
    create_store(&copy, 1);
    staging
        .snapshot("worker", store.clone(), &copy, 1_700_000_000_000)
        .unwrap();
    let prior = build("prior");
    let next = build("next");
    let mut runtime = Runtime {
        live: Some(live("prior process", &prior)),
        installed: prior,
        calls: Vec::new(),
        fail_after_stop: false,
        fail_start: true,
    };
    let (outcome, recording) = upgrade_recording::record_during(staging.publish().unwrap(), || {
        let mut journal = Journal::create(&manifest).unwrap();
        prepare(
            &mut journal,
            &module,
            Some("worker"),
            Some(next.clone()),
            &mut runtime,
        )
        .unwrap();
        upgrade_recording::record(|rec| rec.stores_in_use("worker")).unwrap();
        files::place(
            &mut journal,
            &module,
            files::Kind::File,
            files::Content::Bytes(b"new binary", 0o700),
        )
        .unwrap();
        runtime.live = Some(live("replacement process", &next));
        journal.recover(&mut runtime).unwrap()
    });
    assert_eq!(outcome, Outcome::Undone);
    assert!(!Journal::exists(&manifest).unwrap());
    assert!(runtime.live.is_none());
    assert_eq!(runtime.calls, ["stop", "start", "stop"]);
    assert_eq!(std::fs::read(&module).unwrap(), b"old binary");
    assert_eq!(store_version(&store), 2);
    assert!(set.finish(recording, 1_700_000_010_000).unwrap().is_some());
    let (snapshot, metadata) = set.open().unwrap().pop().unwrap();
    let directory = root.join("windows").join(snapshot.id);
    let metadata = metadata.unwrap();
    assert!(metadata.health["worker"].first_unhealthy_ms.is_some());
    assert!(metadata.health["worker"].failing);
    // The update changed its data and then failed, so an undo helps the module,
    // whether or not it worked before.
    assert_eq!(metadata.was_better("worker"), Some(true));
    assert_eq!(store_version(&directory.join("saved/1/snapshot")), 1);
    assert!(UpdateMetadata::read(&directory).unwrap().is_some());
    drop(set);
    let result = Windows::at(&root, None).unwrap().undo_with_test_stack();
    assert_eq!(result.exit(), 0, "{:?}", result.report.message);
    assert_eq!(store_version(&store), 1);
}

#[test]
fn an_unconfirmed_sealed_activation_commits_only_after_the_new_build_is_live() {
    for already_running in [false, true] {
        let scratch = cortexkit_test_support::ScratchDir::new("journal-late-activation");
        let root = std::fs::canonicalize(scratch.path()).unwrap();
        let manifest = root.join("installer-manifest.json");
        let old = build("old image");
        let new = build("new image");
        let mut runtime = Runtime {
            live: Some(live("old", &old)),
            installed: new.clone(),
            calls: vec![],
            fail_after_stop: false,
            fail_start: false,
        };
        let mut journal = Journal::create(&manifest).unwrap();
        prepare(
            &mut journal,
            &root.join("daemon"),
            None,
            Some(new.clone()),
            &mut runtime,
        )
        .unwrap();
        if already_running {
            runtime.live = Some(live("new", &new));
        }
        files::prepare(
            &mut journal,
            &manifest,
            files::Kind::Inventory,
            &files::Content::Bytes(b"new ownership", 0o600),
        )
        .unwrap();
        drop(journal);
        assert!(!manifest.exists());
        let outcome = Journal::open(&manifest)
            .unwrap()
            .unwrap()
            .recover(&mut runtime)
            .unwrap();
        assert_eq!(outcome, Outcome::Committed);
        assert_eq!(std::fs::read(manifest).unwrap(), b"new ownership");
        assert_eq!(runtime.live.unwrap().build, new);
        assert_eq!(
            runtime.calls,
            if already_running {
                vec![]
            } else {
                vec!["stop", "start"]
            }
        );
    }
}

#[test]
fn restart_needs_a_new_identity_even_when_the_expected_build_is_unchanged() {
    let scratch = cortexkit_test_support::ScratchDir::new("journal-restart-identity");
    let manifest = scratch.path().join("manifest");
    let image = build("matching-build");
    let mut runtime = Runtime {
        live: Some(live("original", &image)),
        installed: image.clone(),
        calls: vec![],
        fail_after_stop: false,
        fail_start: false,
    };
    let mut journal = Journal::create(&manifest).unwrap();
    let index = prepare(
        &mut journal,
        &PathBuf::from("service"),
        None,
        Some(image),
        &mut runtime,
    )
    .unwrap();
    let step = journal.step(index);
    assert!(!verify(step, &mut runtime).unwrap());
    replay(step, &mut runtime).unwrap();
    assert!(verify(step, &mut runtime).unwrap());
    assert_eq!(runtime.calls, ["stop", "start"]);
}

#[test]
fn interrupted_activation_undo_resumes_after_stopping_the_candidate() {
    let scratch = cortexkit_test_support::ScratchDir::new("journal-restart-recovery");
    let manifest = scratch.path().join("manifest");
    let old = build("old");
    let new = build("new");
    let mut runtime = Runtime {
        live: Some(live("original", &old)),
        installed: new.clone(),
        calls: vec![],
        fail_after_stop: false,
        fail_start: false,
    };
    let mut journal = Journal::create(&manifest).unwrap();
    let index = prepare(
        &mut journal,
        &PathBuf::from("module"),
        Some("example"),
        Some(new),
        &mut runtime,
    )
    .unwrap();
    replay(journal.step(index), &mut runtime).unwrap();
    runtime.calls.clear();
    runtime.fail_after_stop = true;
    assert_eq!(
        journal.recover(&mut runtime).unwrap_err(),
        "interrupted after quiesce"
    );
    assert!(runtime.live.is_none());
    runtime.installed = old.clone();
    let journal = Journal::open(&manifest).unwrap().unwrap();
    assert_eq!(journal.recover(&mut runtime).unwrap(), Outcome::Undone);
    assert_eq!(runtime.live.unwrap().build, old);
    assert_eq!(runtime.calls, ["stop", "stop", "start"]);
}

#[test]
fn authenticated_image_is_used_only_when_the_release_has_no_expected_declaration() {
    let response = serde_json::json!({
        "module_declared": {
            "build": { "build_git_sha": "a".repeat(40), "build_lock_digest": "b".repeat(64) }
        },
        "daemon_observed": { "running_image": { "status": "match" } }
    });
    let expected = Build::Declared {
        git_sha: "c".repeat(40),
        lock_digest: "b".repeat(64),
    };
    let error = module_build(
        Some(&expected),
        &response,
        Some("digest".into()),
        Path::new("/placed"),
    )
    .unwrap_err();
    assert!(error.contains("differs"), "{error}");
    assert_eq!(
        module_build(None, &response, Some("digest".into()), Path::new("/placed")).unwrap(),
        build("digest")
    );
    let declared = daemon_build(&response["module_declared"]["build"]).unwrap();
    assert_eq!(
        module_build(Some(&declared), &response, None, Path::new("/placed")).unwrap(),
        declared
    );
}

#[cfg(unix)]
#[test]
fn hidden_running_image_counts_only_for_a_process_spawned_from_the_placed_file_after_placement() {
    let scratch = cortexkit_test_support::ScratchDir::new("activation-hidden-image");
    let placed = scratch.path().join("ck-module");
    std::fs::write(&placed, b"new bytes").unwrap();
    let changed = changed_at_ms(&placed).unwrap();
    let observed = |spawned_from: &Path, spawned_at_ms: u64, reason: &str| {
        serde_json::json!({
            "module_declared": { "status": "reported" },
            "daemon_observed": {
                "pid": 41,
                "spawned_at_ms": spawned_at_ms,
                "spawned_from": spawned_from,
                "running_image": { "status": "unavailable", "reason": reason }
            }
        })
    };
    let hidden = "running_executable_permission_denied";
    let accepted = observed(&placed, changed + 1, hidden);
    assert_eq!(
        module_build(None, &accepted, Some("digest".into()), &placed).unwrap(),
        build("digest")
    );
    let refusals = [
        // Spawned before the new bytes reached the placed name: the old file.
        observed(&placed, changed - 1000, hidden),
        observed(&scratch.path().join("other"), changed + 1, hidden),
        // Any other reason leaves the process identity unconfirmed.
        observed(&placed, changed + 1, "process_identity_unconfirmed"),
    ];
    for response in refusals {
        let error = module_build(None, &response, Some("digest".into()), &placed).unwrap_err();
        assert!(
            error.contains("does not match the placed executable"),
            "{error}"
        );
    }
}

/// The wait itself takes a little over five seconds: a shorter drain isn't
/// explained, and the wait reads the real clock.
#[test]
fn waiting_for_a_module_that_finishes_its_work_puts_one_notice_in_the_stream() {
    use crate::setup::presentation::SetupStream;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Out(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Out {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Restarts at once, but its old process keeps draining until the
    /// seventh look at the module list.
    struct Working {
        looks: usize,
    }
    impl Control for Working {
        fn live(&mut self, _: Option<&str>) -> Result<Option<Live>, String> {
            Ok(Some(if self.looks < 7 {
                live("old process", &build("old"))
            } else {
                live("new process", &build("new"))
            }))
        }
        fn draining(&mut self, module: &str) -> Result<Option<Draining>, String> {
            assert_eq!(module, "broca");
            self.looks += 1;
            Ok(Draining::from_row(&serde_json::json!({
                "state": "draining", "accepting_drain": true, "drain_timeout_ms": 600_000,
            })))
        }
        fn stop(&mut self, _: Option<&str>) -> Result<(), String> {
            unreachable!()
        }
        fn start(&mut self, _: Option<&str>) -> Result<(), String> {
            unreachable!()
        }
        fn restart(&mut self, _: Option<&str>) -> Result<(), String> {
            Ok(())
        }
    }

    let step = Step {
        target: PathBuf::from("fixture-module"),
        action: Action::Activation {
            module: Some("broca".into()),
            before: Some(live("old process", &build("old"))),
            after: Some(build("new")),
            before_intent: None,
        },
    };
    let out = Out::default();
    let stream = SetupStream::new(out.clone(), None, false, false);
    stream.start(None);
    stream.with_test_events(|| replay(&step, &mut Working { looks: 0 }).unwrap());
    let written = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
    let notices: Vec<serde_json::Value> = written
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|event| event["type"] == "notice")
        .collect();
    assert_eq!(notices.len(), 1, "{written}");
    assert_eq!(
        notices[0]["text"],
        "Model Runner finishes the work it's doing before it restarts. This can take up to 10 minutes."
    );
}

/// Whether the update has to start a module again is on record before the module
/// can have stopped, and is taken back when somebody else has stopped it.
#[test]
fn a_stop_for_an_update_is_claimed_before_it_and_only_kept_if_it_is_the_updates() {
    struct Service {
        enabled: bool,
        answer: StopAnswer,
        asked: Rc<Cell<bool>>,
    }
    impl Control for Service {
        fn live(&mut self, _: Option<&str>) -> Result<Option<Live>, String> {
            Ok(None)
        }
        fn stop(&mut self, _: Option<&str>) -> Result<(), String> {
            unreachable!("an update never stops a module for good")
        }
        fn stop_for_update(&mut self, _: &str) -> Result<StopAnswer, String> {
            self.enabled = false;
            self.asked.set(true);
            Ok(self.answer)
        }
        fn start(&mut self, _: Option<&str>) -> Result<(), String> {
            unreachable!()
        }
        fn restart(&mut self, _: Option<&str>) -> Result<(), String> {
            unreachable!()
        }
        fn intent(&mut self, _: Option<&str>) -> Result<Option<Intent>, String> {
            Ok(Some(Intent::Module {
                enabled: self.enabled,
            }))
        }
    }
    for (enabled, answer, by_update) in [
        (true, StopAnswer::Stopped, true),
        (true, StopAnswer::WasOff, false),
        // The service took longer than the request. Such a module comes back.
        (true, StopAnswer::Unknown, true),
        // It still finishes its work, but the person had switched it off.
        (false, StopAnswer::Stopped, false),
    ] {
        let asked = Rc::new(Cell::new(false));
        let mut service = Service {
            enabled,
            answer,
            asked: asked.clone(),
        };
        let mut claims = Vec::new();
        let result = stop_for_update(
            &mut service,
            "aft",
            "old",
            std::time::Duration::from_secs(60),
            |claim| {
                claims.push((claim, asked.get()));
                Ok(())
            },
        );
        assert_eq!(result, Ok(by_update));
        let mut expected = Vec::new();
        if enabled {
            expected.push((true, false));
        }
        if !by_update {
            expected.push((false, enabled));
        }
        assert_eq!(claims, expected, "{enabled} {answer:?}");
        assert_eq!(asked.get(), enabled);
    }
}
