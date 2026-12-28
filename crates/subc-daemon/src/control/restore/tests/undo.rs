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

type Prompts = mpsc::UnboundedReceiver<(String, blocking::Sender<ProviderResult>)>;

fn prompts(handler: &ControlHandler) -> Prompts {
    let (send, receive) = mpsc::unbounded_channel();
    handler
        .forwarding
        .operator_confirms()
        .configure(Arc::new(Prompt(send)), OperatorLimits::default());
    receive
}

async fn asked(prompts: &mut Prompts) -> (String, blocking::Sender<ProviderResult>) {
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
            records.drive(RUN, &root)?;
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
                    restore::Next::Ready(opening) => {
                        records.backup_ready(RUN, "sample-backup", &"a".repeat(64))?;
                        opening
                    }
                    restore::Next::Step { step, .. } if step.step.phase == Phase::Start => {
                        records.stop(RUN, &root, false, CONFIRMED_AT)?;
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
                records.done(done, &root, CONFIRMED_AT)?;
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

fn status(f: &Fixture) -> RestoreStatus {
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
    let run = status(&restarted).run.unwrap();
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
    let drive = json!(RestoreDriveRequest::new(RUN.into()));
    let reply = restarted.restore(&connection, drive).await;
    let reply: RestoreDriveReply = serde_json::from_slice(&reply[0].body).unwrap();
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
    let drive = json!(RestoreDriveRequest::new(RUN.into()));
    code(
        f.restore(&module, drive.clone()).await,
        "restore_sender_not_allowed",
    );
    for _ in 0..2 {
        let reply = f.restore(&first, drive.clone()).await;
        assert_eq!(reply[0].header.ty, FrameType::Response);
    }
    assert!(status(&f).run.unwrap().alive);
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
    assert!(!status(&f).run.unwrap().alive);
    let reply = f.restore(&second, drive).await;
    assert_eq!(reply[0].header.ty, FrameType::Response);
    // A stop reaches the driver. Without one the service stops the run itself.
    let stop = json!(RestoreStopRequest::new(RUN.into()));
    f.restore(&first, stop.clone()).await;
    assert!(f.owner.restore.running());
    f.owner.restore.connection_closed(second.connection_id);
    f.restore(&first, stop).await;
    assert_eq!(status(&f).run.unwrap().state, RestoreStatusState::Stopped);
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
