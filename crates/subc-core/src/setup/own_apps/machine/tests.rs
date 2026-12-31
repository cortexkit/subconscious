use std::{fs, future::pending, path::PathBuf, process::Command};

use super::*;
use crate::setup::own_apps::{
    journal::{Journal, LockError},
    settings::FileEdit,
};

const OLD: &[u8] = b"before\r\n";
const NEW: &[u8] = b"after\n";
const EFFECTS: [Step; 4] = [Step::Record, Step::Move, Step::Settings, Step::Switch];
const STEPS: [Step; 10] = [
    Step::Look,
    Step::Ask,
    Step::Close,
    Step::Record,
    Step::Move,
    Step::Settings,
    Step::LookAgain,
    Step::Switch,
    Step::Prove,
    Step::Finish,
];

struct Fake {
    root: PathBuf,
    fail: Option<(Step, bool)>,
    undo: Vec<Step>,
    proof: usize,
    settings: Option<FileEdit>,
    approved: Option<Approved>,
    asked: usize,
    interrupt: Option<(Step, tokio::sync::oneshot::Sender<()>)>,
}

impl Fake {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            fail: None,
            undo: Vec::new(),
            proof: 0,
            settings: None,
            approved: None,
            asked: 0,
            interrupt: None,
        }
    }

    fn path(&self, step: Step) -> PathBuf {
        self.root.join(format!("effect-{}", step.number()))
    }

    fn initialize(&self) {
        for step in EFFECTS {
            fs::write(self.path(step), OLD).unwrap();
        }
    }

    fn assert_effects(&self, bytes: &[u8]) {
        for step in EFFECTS {
            assert_eq!(fs::read(self.path(step)).unwrap(), bytes, "{step:?}");
        }
    }

    async fn run(&mut self, lock: &mut Locked) -> Outcome {
        run(lock, vec![App::OpenCode, App::Pi], self, pending(), || {}).await
    }
}

impl Actions for Fake {
    fn previous_settings(&mut self, approved: Option<&Approved>) {
        self.approved = approved.cloned();
    }

    async fn apply(&mut self, step: Step, _: &Active, _: &mut Locked) -> Result<(), Failure> {
        if self
            .interrupt
            .as_ref()
            .is_some_and(|(target, _)| step == *target)
        {
            let (_, sender) = self.interrupt.take().unwrap();
            sender.send(()).unwrap();
            tokio::task::yield_now().await;
        }
        if self.fail == Some((step, false)) {
            return Err(Refusal::new("refused", "Refused.").into());
        }
        if EFFECTS.contains(&step) {
            fs::write(self.path(step), NEW).unwrap();
        }
        if step == Step::Settings {
            if let Some(edit) = &self.settings {
                if self
                    .approved
                    .as_ref()
                    .is_none_or(|receipt| !receipt.matches_files().unwrap())
                {
                    edit.publish()?;
                    self.asked += 1;
                    self.approved = Some(Approved {
                        generation: 1,
                        files: vec![edit.approved_file()],
                    });
                }
            }
        }
        if step == Step::Prove {
            self.proof += 1;
        }
        if self.fail == Some((step, true)) {
            return Err(Refusal::new("timeout", "Timed out.").into());
        }
        if step == Step::Finish {
            // This effect cannot be undone. Ambiguity about it must be resolved
            // before a resumed run retries proof or rolls back.
            fs::write(self.path(step), NEW).unwrap();
        }
        Ok(())
    }

    async fn finish_committed(&mut self, _: &Active) -> Result<bool, Refusal> {
        Ok(self.path(Step::Finish).exists())
    }

    async fn undo(&mut self, step: Step, _: &Active) -> Result<(), Refusal> {
        self.undo.push(step);
        fs::write(self.path(step), OLD).unwrap();
        Ok(())
    }

    fn completed(&mut self, active: &Active) -> Result<Completed, Refusal> {
        Ok(Completed {
            id: active.id.clone(),
            apps: active.requested.clone(),
            moved_data: true,
        })
    }

    fn approved_settings(&self) -> Option<Approved> {
        self.approved.clone()
    }
}

#[tokio::test]
async fn refusals_and_timeouts_at_every_step_undo_in_reverse_order() {
    for step in STEPS {
        for after in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let mut fake = Fake::new(root.path().to_owned());
            fake.initialize();
            fake.fail = Some((step, after));
            let outcome = fake
                .run(&mut Locked::acquire(root.path()).ok().unwrap())
                .await;
            let Outcome::RolledBack(Some(reason)) = outcome else {
                panic!("expected an undo at {step:?}, after={after}");
            };
            assert_eq!(reason.code, if after { "timeout" } else { "refused" });
            fake.assert_effects(OLD);
            assert!(!fake.path(Step::Finish).exists());
            assert_eq!(
                fake.undo,
                EFFECTS
                    .into_iter()
                    .rev()
                    .filter(|s| s.number() <= step.number())
                    .collect::<Vec<_>>()
            );
            assert!(Journal::read(root.path()).ok().unwrap().active.is_none());
        }
    }
}

const CHILD_CASE: &str = "CK_OWN_APPS_TEST_CRASH_CASE";
const CHILD_ROOT: &str = "CK_OWN_APPS_TEST_CRASH_ROOT";

#[tokio::test]
async fn crash_child() {
    let Some(root) = std::env::var_os(CHILD_ROOT).map(PathBuf::from) else {
        return;
    };
    let mut fake = Fake::new(root.clone());
    let mut lock = Locked::acquire(&root).ok().unwrap();
    lock.write_hook = Some(|position, saved| {
        if format!("{position:?} {saved}") == std::env::var(CHILD_CASE).unwrap() {
            // Bypass destructors, leaving only what made it into durable state.
            std::process::exit(86);
        }
    });
    let _ = fake.run(&mut lock).await;
    panic!("the requested crash point was not reached");
}

#[tokio::test]
async fn every_step_recovers_after_a_process_exits_at_either_side_of_a_journal_write() {
    let binary = std::env::current_exe().unwrap();
    for step in STEPS {
        for position in [Position::Before(step), Position::After(step)] {
            for saved in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let mut fake = Fake::new(root.path().to_owned());
                fake.initialize();
                let output = Command::new(&binary)
                    .args(["--exact", "setup::own_apps::machine::tests::crash_child"])
                    .env(CHILD_CASE, format!("{:?} {saved}", Some(position)))
                    .env(CHILD_ROOT, root.path())
                    .output()
                    .unwrap();
                assert_eq!(output.status.code(), Some(86), "{position:?}: {output:?}");
                let previous_id = Journal::read(root.path())
                    .ok()
                    .unwrap()
                    .active
                    .map(|a| a.id);
                let mut lock = Locked::acquire(root.path()).ok().unwrap();
                assert!(
                    matches!(fake.run(&mut lock).await, Outcome::Completed),
                    "{position:?} {saved}"
                );
                fake.assert_effects(NEW);
                assert!(fake.path(Step::Finish).exists());
                assert!(lock.current().active.is_none());
                assert_eq!(lock.current().completed.len(), 1);
                if let Some(id) = previous_id {
                    assert_eq!(lock.current().completed[0].id, id);
                }
            }
        }
    }
}

#[test]
fn second_connect_reads_the_holders_position_and_corruption_stops_before_locking() {
    let root = tempfile::tempdir().unwrap();
    let mut lock = Locked::acquire(root.path()).ok().unwrap();
    lock.update(|journal| {
        journal.active = Some(Active {
            id: format!("mv_{:032x}", 1),
            position: Position::Before(Step::Close),
            requested: vec![App::Pi],
        });
    })
    .unwrap();
    assert!(matches!(
        Locked::acquire(root.path()),
        Err(LockError::Busy(Some(Step::Close)))
    ));
    let journal = crate::setup::own_apps::journal::directory(root.path()).join("journal.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&journal).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    drop(lock);
    fs::write(&journal, b"unreadable").unwrap();
    assert!(matches!(
        Locked::acquire(root.path()),
        Err(LockError::Unreadable)
    ));
    assert_eq!(fs::read(&journal).unwrap(), b"unreadable");
}

#[tokio::test]
async fn proof_failure_restores_old_plugins_without_asking_again_about_approved_settings() {
    let root = tempfile::tempdir().unwrap();
    let mut fake = Fake::new(root.path().to_owned());
    fake.initialize();
    let legacy = root.path().join("aft.jsonc");
    let alternate = root.path().join("aft.module.jsonc");
    fs::write(&legacy, OLD).unwrap();
    fake.settings = FileEdit::alternate(
        alternate.clone(),
        &serde_json::json!({"semantic": {"backend": "fastembed"}}),
    )
    .unwrap();
    fake.fail = Some((Step::Prove, false));
    let mut lock = Locked::acquire(root.path()).ok().unwrap();
    assert!(matches!(fake.run(&mut lock).await, Outcome::RolledBack(_)));
    assert_eq!(fs::read(&legacy).unwrap(), OLD);
    fake.assert_effects(OLD);
    let approved = fs::read(&alternate).unwrap();
    assert!(lock
        .current()
        .approved_settings
        .as_ref()
        .unwrap()
        .matches_files()
        .unwrap());
    assert_eq!(fake.asked, 1);
    drop(lock);
    fake.fail = None;
    let mut lock = Locked::acquire(root.path()).ok().unwrap();
    assert!(matches!(fake.run(&mut lock).await, Outcome::Completed));
    assert_eq!(fake.asked, 1);
    assert_eq!(fs::read(&alternate).unwrap(), approved);
    assert_eq!(fs::read(&legacy).unwrap(), OLD);
}

#[tokio::test]
async fn interruption_pauses_before_switching_but_finishes_the_critical_steps() {
    for step in STEPS {
        let root = tempfile::tempdir().unwrap();
        let mut fake = Fake::new(root.path().to_owned());
        fake.initialize();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        fake.interrupt = Some((step, sender));
        let mut lock = Locked::acquire(root.path()).ok().unwrap();
        let mut waited = 0;
        let outcome = run(
            &mut lock,
            vec![App::Pi],
            &mut fake,
            async { receiver.await.unwrap() },
            || waited += 1,
        )
        .await;
        if step.number() >= Step::Switch.number() {
            assert!(matches!(outcome, Outcome::Completed), "{outcome:?}");
            assert_eq!(waited, 1);
        } else {
            assert!(
                matches!(outcome, Outcome::Interrupted(Position::Before(at)) if at == step),
                "{outcome:?}"
            );
            assert_eq!(waited, 0);
            assert!(matches!(fake.run(&mut lock).await, Outcome::Completed));
        }
        fake.assert_effects(NEW);
    }
}
