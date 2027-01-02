use std::sync::mpsc as blocking;

use super::*;
use crate::operator_confirm::{
    OperatorLimits, OperatorProvider, OperatorWithdraw, ProviderAnswer, ProviderResult,
};

const MODULE: &str = "example";
const CONFIRMED_AT: u64 = 1_735_689_600_000;

struct Prompt(mpsc::UnboundedSender<(String, blocking::Sender<ProviderResult>)>);

struct Withdraw(blocking::Sender<ProviderResult>);

impl OperatorWithdraw for Withdraw {
    fn withdraw(&self, _: &str) {
        let _ = self.0.send(ProviderResult::Unavailable);
    }
}

impl OperatorProvider for Prompt {
    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        panic!("a restore approval must use the presence prompt");
    }

    fn ask(
        &self,
        text: &str,
        _: Option<&crate::operator_confirm::LocalProgram>,
        gate: bool,
        publish: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderAnswer {
        assert!(gate);
        let (send, receive) = blocking::channel();
        publish(Arc::new(Withdraw(send.clone())));
        self.0.send((text.into(), send)).unwrap();
        ProviderAnswer {
            result: receive
                .recv_timeout(Duration::from_secs(8))
                .unwrap_or(ProviderResult::Unavailable),
            interactive: true,
        }
    }
}

pub(super) type Prompts = mpsc::UnboundedReceiver<(String, blocking::Sender<ProviderResult>)>;

pub(super) fn prompts(handler: &ControlHandler) -> Prompts {
    let (send, receive) = mpsc::unbounded_channel();
    handler
        .forwarding
        .operator_confirms()
        .configure(Arc::new(Prompt(send)), OperatorLimits::default());
    receive
}

pub(super) async fn asked(prompts: &mut Prompts) -> (String, blocking::Sender<ProviderResult>) {
    tokio::time::timeout(Duration::from_secs(4), prompts.recv())
        .await
        .unwrap()
        .unwrap()
}

fn placement_plan() -> Plan {
    Plan::from_value(json!({
        "schema":"cortexkit.restore-plan/v1", "here":{"machine_id":"sample-machine"},
        "lost":{"machine_id":"sample-lost", "name":"Fern Study"},
        "backup":{"account_id":"01JTESTACCT00000000000000Q", "device":"0d".repeat(16),
            "manifest_id":"sample-backup", "commit_hash":"a".repeat(64), "made_at_ms": CONFIRMED_AT - 1},
        "modules":[{"module":MODULE, "how":"copy", "version":"1.0.0", "bytes":0, "entries":["example/store"]}],
    })).unwrap()
}

/// A restore of one module, up to its placement, and then stopped.
fn placed_and_stopped(f: &Fixture) {
    restore::begin_folder(f.root.path()).unwrap();
    let root = f.root.to_path_buf();
    f.owner
        .edit_restore(|records| {
            records.confirm(&placement_plan(), RUN.into(), CONFIRMED_AT, CONFIRMED_AT)?;
            records.drive(RUN, 0)?;
            loop {
                let step = match records.next(RUN, &root, |_| None, CONFIRMED_AT)? {
                    restore::Next::Hold => {
                        let enabled = BTreeSet::from([MODULE.into()]);
                        records.hold(RUN, &super::installed(MODULE), &enabled)?;
                        continue;
                    }
                    restore::Next::Stop(_) => {
                        records.modules_stopped(RUN, true)?;
                        continue;
                    }
                    restore::Next::RetryStart(_) => unreachable!("this start has no prior answer"),
                    restore::Next::Ready(opening) => {
                        records.backup_ready(RUN, "sample-backup", &"a".repeat(64))?;
                        opening
                    }
                    restore::Next::Step { step, .. } if step.step.phase == Phase::Start => {
                        records.stop(RUN, false, CONFIRMED_AT)?;
                        return Ok(());
                    }
                    restore::Next::Step { step, .. } => {
                        if step.step.phase == Phase::Prepare {
                            let folder = step.step.folder.unwrap();
                            records.prepared(RUN, MODULE, &folder, "c".repeat(64))?;
                        }
                        step.opening
                    }
                    restore::Next::End(..) => unreachable!("the module has to start first"),
                };
                let done = RestoreDoneRequest::new(RUN.into(), step, RestoreDoneResult::Done);
                records.done(done, CONFIRMED_AT)?;
            }
        })
        .unwrap();
}

#[cfg(unix)]
fn live_module(f: &Fixture) -> crate::supervise::SupervisedModule {
    use crate::supervise::{ModuleSpec, RestartPolicy, Supervisor};

    Supervisor::new_for_test(
        f.handler.registry.clone(),
        RestartPolicy::new(0, Duration::ZERO),
    )
    .with_handle(f.handler.supervisor.clone())
    .supervise_configured(
        ModuleSpec {
            script: None,
            carry_containment: false,
            module_id: MODULE.into(),
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "sleep 60 & wait".into()],
            env: Vec::new(),
            reserved: false,
            reserved_prefixes: Vec::new(),
            protocol: subc_control::ModuleProtocol::None,
            overlap: Default::default(),
        },
        true,
    )
    .unwrap()
}

fn status(f: &Fixture) -> RestoreStatusNow {
    let live = f.owner.restore.live();
    f.owner
        .read_restore(|records| records.status(&live))
        .unwrap()
}

#[tokio::test]
async fn taking_a_restore_back_asks_before_any_module_stops() {
    let f = Fixture::new();
    #[cfg(unix)]
    let module = live_module(&f);
    placed_and_stopped(&f);
    let request = json!(RestoreUndoRequest::new(RUN.into()));
    let before = status(&f);
    let (direct, _rx) = f.connection(1, None, false);
    let (other, _other_rx) = f.connection(2, None, false);
    let mut prompts = prompts(&f.handler);
    let (no, text) = tokio::join!(f.restore(&direct, request.clone()), async {
        let (text, answer) = asked(&mut prompts).await;
        assert!(!f.owner.restore.running());
        for request in [
            request.clone(),
            json!(RestoreBeginRequest::new(placement_plan())),
        ] {
            code(f.restore(&other, request).await, "restore_open");
        }
        answer.send(ProviderResult::Declined).unwrap();
        text
    });
    // The rest of the text depends on this computer's time zone.
    assert!(text.starts_with("Take back the restore of “Fern Study” from "));
    assert!(text.ends_with("? What you've done with the restored data on this computer since then is taken back, too. CortexKit keeps it for 30 days"), "{text}");
    let declined = serde_json::from_slice::<Value>(&no[0].body).unwrap();
    code(no, "operator_declined");
    assert_eq!(status(&f), before);

    let (yes, ()) = tokio::join!(f.restore(&direct, request.clone()), async {
        let (_, answer) = asked(&mut prompts).await;
        answer.send(ProviderResult::Approved).unwrap();
    });
    assert_eq!(yes[0].header.ty, FrameType::Response);
    assert!(f.owner.restore.held(MODULE));
    assert!(f.owner.restore.worker_wanted());

    // The yes outlasts a restart of the service: nobody is asked twice.
    let (handler, owner) = Fixture::open(&f.root);
    let restarted = Fixture {
        root: f.root,
        handler,
        owner,
    };
    let run = status(&restarted).status.run.unwrap();
    assert!(run.undoing && run.step.is_none());
    let mut after_restart = self::prompts(&restarted.handler);
    let (connection, _rx) = restarted.connection(1, None, false);
    let again = restarted.restore(&connection, request.clone()).await;
    assert_eq!(again[0].body, yes[0].body);
    assert!(after_restart.try_recv().is_err());

    // Only the driver gets the step, after everything has stopped.
    let next = json!(RestoreNextRequest::new(RUN.into()));
    code(
        restarted.restore(&connection, next.clone()).await,
        "not_the_driver",
    );
    restarted
        .owner
        .restore
        .new_worker(RUN.into(), SECRET.into());
    let drive = json!(RestoreDriveRequest::new(RUN.into()).with_worker(SECRET.into(), 0));
    let reply = restarted.restore(&connection, drive).await;
    let reply: RestoreDriveAnswer = serde_json::from_slice(&reply[0].body).unwrap();
    let reply = reply.drive;
    assert!(reply.undoing && !reply.installed_check);
    assert_eq!(reply.plan.canonical_digest().unwrap(), reply.plan_sha256);
    let step = loop {
        let reply = restarted.restore(&connection, next.clone()).await;
        match serde_json::from_slice(&reply[0].body).unwrap() {
            RestoreNext::Wait { ms, .. } => tokio::time::sleep(Duration::from_millis(ms)).await,
            RestoreNext::Step { step } => break step,
            other => panic!("expected the undo, not {other:?}"),
        }
    };
    assert_eq!(step.step.phase, Phase::Undo);
    #[cfg(unix)]
    drop(module);
    let response: Value = serde_json::from_slice(&yes[0].body).unwrap();
    record_sample(&json!({"request":request, "question":{"title":UNDO_TITLE},
        "yes":{"response":response}, "no":{"error":declined}}));
}

#[tokio::test]
async fn one_connection_drives_a_restore_until_it_ends() {
    let f = Fixture::new();
    f.confirm();
    let (first, _rx) = f.connection(1, None, false);
    let (second, _rx) = f.connection(2, None, false);
    let (module, _rx) = f.connection(3, Some("another-module"), true);
    f.owner.restore.new_worker(RUN.into(), SECRET.into());
    let drive = json!(RestoreDriveRequest::new(RUN.into()).with_worker(SECRET.into(), 0));
    code(
        f.restore(&module, drive.clone()).await,
        "restore_sender_not_allowed",
    );
    for _ in 0..2 {
        let reply = f.restore(&first, drive.clone()).await;
        assert_eq!(reply[0].header.ty, FrameType::Response);
    }
    assert!(status(&f).status.run.unwrap().alive);
    code(f.restore(&second, drive.clone()).await, "restore_running");
    for request in [
        json!(RestoreNextRequest::new(RUN.into())),
        json!(RestoreProgressRequest::new(RUN.into(), 1, None, None, None)),
        json!(RestoreDoneRequest::new(
            RUN.into(),
            1,
            RestoreDoneResult::Done
        )),
        json!(RestoreTodoAddRequest::new(RUN.into(), Vec::new())),
    ] {
        code(f.restore(&second, request).await, "not_the_driver");
    }
    f.owner.restore.connection_closed(first.connection_id);
    assert!(!status(&f).status.run.unwrap().alive);
    let reply = f.restore(&second, drive).await;
    assert_eq!(reply[0].header.ty, FrameType::Response);
    // A stop reaches the driver. Without one the service stops the run itself.
    let stop = json!(RestoreStopRequest::new(RUN.into()));
    f.restore(&first, stop.clone()).await;
    assert!(f.owner.restore.running());
    f.owner.restore.connection_closed(second.connection_id);
    f.owner.restore.worker_ended();
    f.restore(&first, stop).await;
    assert_eq!(
        status(&f).status.run.unwrap().state,
        RestoreStatusState::Stopped
    );
}

#[tokio::test]
async fn only_the_current_child_secret_can_bind_or_rebind_a_restore() {
    let f = Fixture::new();
    f.confirm();
    let (stray, _stray_rx) = f.connection(1, None, false);
    let (worker, _worker_rx) = f.connection(2, None, false);
    let request = json!(RestoreDriveRequest::new(RUN.into()).with_worker(SECRET.into(), 0));
    code(
        f.restore(&stray, request.clone()).await,
        "restore_sender_not_allowed",
    );
    f.owner.restore.new_worker(RUN.into(), SECRET.into());
    code(
        f.restore(
            &stray,
            json!({"op":RESTORE_DRIVE, "run":RUN, "journal_rows":0}),
        )
        .await,
        "restore_sender_not_allowed",
    );
    let incorrect = json!(RestoreDriveRequest::new(RUN.into()).with_worker("ab".repeat(32), 0));
    code(
        f.restore(&stray, incorrect).await,
        "restore_sender_not_allowed",
    );
    assert!(!status(&f).status.run.unwrap().alive);
    assert_eq!(
        f.restore(&worker, request.clone()).await[0].header.ty,
        FrameType::Response
    );
    f.owner.restore.connection_closed(worker.connection_id);
    let (again, _again_rx) = f.connection(3, None, false);
    assert_eq!(
        f.restore(&again, request.clone()).await[0].header.ty,
        FrameType::Response
    );
    f.owner.restore.worker_ended();
    code(
        f.restore(&again, request.clone()).await,
        "restore_sender_not_allowed",
    );
    f.owner.restore.new_worker(RUN.into(), "56".repeat(32));
    code(
        f.restore(&stray, request).await,
        "restore_sender_not_allowed",
    );
}

#[tokio::test]
async fn binding_the_driver_wakes_status_watchers_without_a_record_edit() {
    let f = Fixture::new();
    f.confirm();
    let (worker, _rx) = f.connection(1, None, false);
    let mut changes = f.owner.restore.changes();
    f.owner.restore.new_worker(RUN.into(), SECRET.into());
    assert!(!status(&f).status.run.unwrap().alive);
    let request = json!(RestoreDriveRequest::new(RUN.into()).with_worker(SECRET.into(), 0));
    assert_eq!(
        f.restore(&worker, request).await[0].header.ty,
        FrameType::Response
    );
    tokio::time::timeout(Duration::from_secs(1), changes.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(status(&f).status.run.unwrap().alive);
}

#[tokio::test]
async fn an_unreadable_record_says_whether_programs_may_change() {
    let root = cortexkit_test_support::ScratchDir::new("restore-unreadable-status");
    let key = crate::config_store::TestStoreKey::default();
    let store = ConfigStore::open_sealed_for_tests(
        StoreRoot::from_service_definition(root.join("settings")).unwrap(),
        key.clone(),
    );
    let (handler, owner) = Fixture::open_store(&root, store);
    let f = Fixture {
        root,
        handler,
        owner,
    };
    f.confirm();
    key.fail_anchor(true);
    let kept = f.owner.edit_restore(|records| {
        records.hold(RUN, &installed(MODULE), &BTreeSet::from([MODULE.into()]))
    });
    assert_eq!(kept.unwrap_err().body().code, "restore_unavailable");

    let (direct, _frames) = f.connection(1, None, false);
    let refused = f.restore(&direct, json!({"op":RESTORE_STATUS})).await;
    let body: ErrorBody = serde_json::from_slice(&refused[0].body).unwrap();
    assert_eq!(body.code, "restore_unavailable");
    // No part is half restored, so an update may repair this service.
    assert_eq!(body.detail, Some(json!({"blocks_update": false})));
    let refused = f.restore(&direct, json!({"op":RESTORE_ACTIVE})).await;
    assert_eq!(
        serde_json::from_slice::<ErrorBody>(&refused[0].body).unwrap(),
        body
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_delayed_seal_replays_the_start_of_a_released_module() {
    let root = cortexkit_test_support::ScratchDir::new("restore-delayed-seal");
    let key = crate::config_store::TestStoreKey::default();
    let store = ConfigStore::open_sealed_for_tests(
        StoreRoot::from_service_definition(root.join("settings")).unwrap(),
        key.clone(),
    );
    let (handler, owner) = Fixture::open_store(&root, store);
    let f = Fixture {
        root,
        handler,
        owner,
    };
    let module = live_module(&f);
    f.confirm();
    f.owner
        .edit_restore(|records| {
            records.hold(RUN, &installed(MODULE), &BTreeSet::from([MODULE.into()]))
        })
        .unwrap();
    module.stop_for_restore().await.unwrap();
    assert!(!module.status().unwrap().enabled);
    key.fail_anchor(true);
    let stop = f
        .owner
        .edit_restore(|records| records.stop(RUN, false, CONFIRMED_AT + 1));
    assert_eq!(stop.unwrap_err().body().code, "restore_unavailable");
    assert!(f.owner.restore.held(MODULE));
    key.fail_anchor(false);
    tokio::time::timeout(Duration::from_secs(8), async {
        while f.owner.restore.held(MODULE) {
            f.owner.poll_anchor_retry().unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    f.handler.replay_restore_starts(&f.owner).await;
    assert!(module.status().unwrap().process_alive);
    assert!(f
        .owner
        .read_restore(|records| Ok(records.modules_to_start().is_empty()))
        .unwrap());
}

#[tokio::test]
async fn an_unfinished_placement_stays_held_when_the_settings_record_is_replaced() {
    let f = Fixture::new();
    restore::begin_folder(f.root.path()).unwrap();
    f.owner
        .edit_restore(|records| {
            records.confirm(&placement_plan(), RUN.into(), CONFIRMED_AT, CONFIRMED_AT)
        })
        .unwrap();
    f.owner
        .edit_restore(|records| records.hold(RUN, &installed(MODULE), &BTreeSet::new()))
        .unwrap();
    f.owner
        .edit_restore(|records| records.modules_stopped(RUN, true))
        .unwrap();
    let mut place = None;
    for _ in 0..5 {
        let next = f
            .owner
            .edit_restore(|records| records.next(RUN, f.root.path(), |_| None, CONFIRMED_AT))
            .unwrap();
        let opening = match next {
            restore::Next::Ready(opening) => {
                f.owner
                    .edit_restore(|records| {
                        records.backup_ready(RUN, "sample-backup", &"a".repeat(64))
                    })
                    .unwrap();
                opening
            }
            restore::Next::Step { step, .. } => {
                if step.step.phase == Phase::Place {
                    place = step.step.undo;
                    break;
                }
                if step.step.phase == Phase::Prepare {
                    let folder = step.step.folder.unwrap();
                    f.owner
                        .edit_restore(|records| {
                            records.prepared(RUN, MODULE, &folder, "c".repeat(64))
                        })
                        .unwrap();
                }
                step.opening
            }
            _ => panic!("expected a step"),
        };
        f.owner
            .edit_restore(|records| {
                records.done(
                    RestoreDoneRequest::new(RUN.into(), opening, RestoreDoneResult::Done),
                    CONFIRMED_AT,
                )
            })
            .unwrap();
    }
    let path = place.expect("a place was opened");
    std::fs::write(path.join("the-old-data"), b"kept").unwrap();
    assert!(f.owner.restore.orphan(MODULE).is_none());
    let active = json!({"op":RESTORE_ACTIVE});
    let (direct, _frames) = f.connection(1, None, false);
    let answer = f.restore(&direct, active.clone()).await;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&answer[0].body).unwrap(),
        json!({"op":RESTORE_ACTIVE, "run":RUN, "half_placed":[MODULE], "waiting":[]})
    );
    let replaced = || {
        ConfigStore::open_digest_only_for_tests(
            StoreRoot::from_service_definition(f.root.join("recovered-settings")).unwrap(),
        )
    };
    f.owner.replace_restore_settings_for_test(replaced());
    assert_eq!(
        f.handler.supervisor.module_hold(MODULE),
        Some(crate::supervise::HoldReason::RestoreRecordLost)
    );
    let (handler, owner) = Fixture::open_store(&f.root, replaced());
    assert_eq!(
        handler.supervisor.module_hold(MODULE),
        Some(crate::supervise::HoldReason::RestoreRecordLost)
    );
    let (marker, message) = owner.restore.orphan(MODULE).unwrap();
    assert_eq!(message, format!("A restore of {MODULE} was cut off, and CortexKit has lost its record. Its data here may be half from the backup. The data from before lies in {}.", path.display()));
    assert!(!owner.restore.held(MODULE));
    let half = || {
        owner
            .read_restore(|records| owner.restore.half_placed(records))
            .unwrap()
    };
    // The record is lost, and the mark alone still says that the data may be half.
    assert_eq!(half(), BTreeSet::from([MODULE.to_owned()]));
    owner.restore.release_orphan(MODULE, &marker).unwrap();
    assert_eq!(handler.supervisor.module_hold(MODULE), None);
    assert_eq!(half(), BTreeSet::new());
    assert_eq!(std::fs::read(path.join("the-old-data")).unwrap(), b"kept");
}

#[tokio::test]
async fn credential_vault_reads_only_its_steps_and_history_while_running() {
    let f = Fixture::new();
    f.confirm();
    let (vault, _rx) = f.connection(1, Some(CREDENTIAL_VAULT), true);
    let request = json!({"op":RESTORE_RUN,"run":RUN});
    let before = f.restore(&vault, request.clone()).await;
    let before: Value = serde_json::from_slice(&before[0].body).unwrap();
    assert_eq!(before["plan"]["modules"], json!([]));
    assert_eq!(before["plan"]["backup"]["manifest_id"], "sample-backup");
    assert_eq!(before["state"], "running");
    assert!(before["plan_sha256"]
        .as_str()
        .is_some_and(|digest| digest.len() == 64));
    assert!(before.get("step").is_none());

    let f = Fixture::new();
    placed_and_stopped(&f);
    let (vault, _rx) = f.connection(1, Some(CREDENTIAL_VAULT), true);
    let (other, _rx) = f.connection(2, Some("another-module"), true);
    code(f.restore(&vault, request.clone()).await, "not_in_plan");
    f.owner
        .edit_restore(|records| {
            records.resume(RUN, f.root.path())?;
            records.next(RUN, f.root.path(), |_| None, CONFIRMED_AT)
        })
        .unwrap();
    let reply = f.restore(&vault, request.clone()).await;
    let reply: Value = serde_json::from_slice(&reply[0].body).unwrap();
    assert_eq!(reply["plan"]["backup"], json!(placement_plan().backup));
    assert_eq!(reply["finished"], json!([]));
    assert!(reply.get("step").is_none());
    code(f.restore(&other, request).await, "not_in_plan");
}

fn record_sample(sample: &Value) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vectors/restore-run-v1/undo-confirmation.json");
    let bytes = format!("{}\n", serde_json::to_string_pretty(sample).unwrap());
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(path, bytes).unwrap();
    } else {
        let recorded: Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(&recorded, sample);
    }
}

#[tokio::test]
async fn the_status_names_the_day_of_the_confirmed_backup() {
    let f = Fixture::new();
    placed_and_stopped(&f);
    let made = serde_json::to_value(placement_plan()).unwrap()["backup"]["made_at_ms"].clone();
    let (direct, _rx) = f.connection(1, None, false);
    let status = f.restore(&direct, json!({"op": "restore.status"})).await;
    let status: Value = serde_json::from_slice(&status[0].body).unwrap();
    assert_eq!(status["run"]["backup_made_at_ms"], made);
    assert!(status["recent"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["backup_made_at_ms"] == made));
}
