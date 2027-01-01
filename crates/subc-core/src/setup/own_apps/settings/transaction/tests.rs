use std::{collections::VecDeque, path::PathBuf};

use serde_json::json;

use super::*;

const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
type Reply = (&'static str, Result<Value, Refusal>);

struct Service {
    settings: PathBuf,
    protected: bool,
    decline: bool,
    declared_alternate: bool,
    unrelated: bool,
    calls: Vec<&'static str>,
    recovery: VecDeque<Reply>,
    lose_apply: bool,
    announced: usize,
}

impl Control for Service {
    async fn request(&mut self, request: Request, _: Duration) -> Result<Value, Refusal> {
        self.calls.push(request.op());
        let scripted = match request {
            Request::History {} | Request::PlanDiscard { .. } => self.recovery.pop_front(),
            _ => None,
        };
        if let Some((op, reply)) = scripted {
            assert_eq!(request.op(), op);
            if let Request::PlanDiscard { digest } = request {
                assert_eq!(serde_json::to_value(digest).unwrap(), DIGEST);
            }
            return reply;
        }
        match request {
            Request::Status {} => {
                let declarations = if self.declared_alternate {
                    json!({"aft": {}})
                } else {
                    json!({})
                };
                Ok(
                    json!({"status": {"approval": {"on": self.protected}, "declaration_pending": declarations}}),
                )
            }
            Request::Plan {
                edits: None,
                base_generations: None,
            } => {
                assert!(self.declared_alternate && self.settings.exists());
                let mut files =
                    vec![json!({"layer": "user", "module_id": "aft", "path": self.settings})];
                if self.unrelated {
                    files.push(
                        json!({"layer": "user", "module_id": "another", "path": "/other.jsonc"}),
                    );
                }
                Ok(
                    json!({"view": {"digest": DIGEST, "plan":{"changeset":{"fields":[{"module_id":"aft"}],
                        // Every plan after an update has such a row.
                        "policy_changes":[{"module_id":"aft","path":"reviewed_program","old":"a","new":"b"}]}}, "settings_file_change": {"files": files}}}),
                )
            }
            Request::Apply { digest } => {
                assert_eq!(serde_json::to_value(digest).unwrap(), DIGEST);
                if std::mem::take(&mut self.lose_apply) {
                    Err(Refusal::unconfirmed())
                } else if self.decline {
                    Err(Refusal::new("approval_declined", "Not approved."))
                } else {
                    self.declared_alternate = false;
                    Ok(json!({"generation": 3}))
                }
            }
            Request::PlanDiscard { .. } => Ok(json!({"op":"config.plan_discard"})),
            Request::History {} => Ok(history_reply(None)),
            other => panic!("unexpected request {other:?}"),
        }
    }

    async fn restart(&mut self, module: &str) -> Result<(), Refusal> {
        assert_eq!(module, "aft");
        self.calls.push("restart");
        self.declared_alternate = self.settings.exists();
        Ok(())
    }

    async fn wait_applied(&mut self, module: &str, generation: u64) -> Result<(), Refusal> {
        assert_eq!(module, "aft");
        assert_eq!(generation, if self.protected { 3 } else { 0 });
        self.calls.push("wait applied");
        Ok(())
    }

    fn approval_waiting(&mut self, message: &str) {
        assert_eq!(message, open_question(alfonso_is_installed()));
        self.announced += 1;
    }

    fn left_alone(&mut self, _: &Path) {
        panic!("test files are unedited");
    }
}

fn history_reply(generation: Option<u64>) -> Value {
    let rows: Vec<_> = generation
        .map(|id| json!({"id":id,"plan_digest":DIGEST}))
        .into_iter()
        .collect();
    json!({"generations":rows,"pruned":[]})
}

fn history_answer(generation: Option<u64>) -> Reply {
    ("config.history", Ok(history_reply(generation)))
}

fn discard(code: Option<&str>) -> Reply {
    (
        "config.plan_discard",
        code.map_or_else(
            || Ok(json!({"op":"config.plan_discard"})),
            |code| Err(Refusal::new(code, "Discard refused.")),
        ),
    )
}

fn applied(result: Result<Approved, Failure>) -> Approved {
    match result {
        Ok(receipt) => receipt,
        Err(Failure::Refused(error) | Failure::Uncertain(error)) => panic!("{error:?}"),
    }
}

fn staging(path: &Path) -> (Service, Staged) {
    let edit = FileEdit::alternate(
        path.to_owned(),
        &json!({"semantic":{"backend":"fastembed"}}),
    )
    .unwrap()
    .unwrap();
    (
        Service {
            settings: path.to_owned(),
            protected: true,
            decline: false,
            declared_alternate: false,
            unrelated: false,
            calls: Vec::new(),
            recovery: VecDeque::new(),
            lose_apply: false,
            announced: 0,
        },
        Staged::new(
            vec![ModuleEdit {
                module: "aft".into(),
                alternate: true,
                edit,
            }],
            Vec::new(),
        ),
    )
}

#[tokio::test(start_paused = true)]
async fn restart_declares_the_alternate_before_one_review_and_approved_files_stay() {
    for (protected, decline, unrelated) in [
        (true, false, false),
        (true, true, false),
        (true, false, true),
        (false, false, false),
    ] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("aft.module.jsonc");
        let (mut service, mut staged) = staging(&path);
        service.protected = protected;
        service.decline = decline;
        service.unrelated = unrelated;
        let mut saved = Vec::new();
        let result = staged
            .apply(&mut service, |s| {
                saved.push(serde_json::to_vec(s).unwrap());
                Ok(())
            })
            .await;
        let restored = staged
            .undo_unapproved(&mut service, |_| Ok(()))
            .await
            .unwrap();
        if decline || unrelated {
            assert!(matches!(result, Err(Failure::Refused(_))));
            assert!(restored);
            assert!(!path.exists());
            assert!(!service.declared_alternate);
        } else {
            let Ok(receipt) = result else {
                panic!("expected a settings receipt");
            };
            assert!(!restored);
            assert!(path.exists());
            assert!(receipt.matches_files().unwrap());
            assert!(!saved.is_empty());
        }
        assert_eq!(
            service
                .calls
                .iter()
                .filter(|&&m| m == "config.apply")
                .count(),
            usize::from(protected && !unrelated)
        );
        assert_eq!(
            service
                .calls
                .iter()
                .filter(|&&m| m == "config.plan")
                .count(),
            usize::from(protected)
        );
    }
}

async fn lose_apply(service: &mut Service, mut staged: Staged) -> Staged {
    service.lose_apply = true;
    let mut disk = Vec::new();
    let result = staged
        .apply(service, |phase| {
            disk = serde_json::to_vec(phase).unwrap();
            Ok(())
        })
        .await;
    assert!(matches!(result, Err(Failure::Uncertain(_))));
    assert!(service.settings.exists());
    assert!(matches!(staged.phase, Phase::Asking { .. }));
    service.calls.clear();
    serde_json::from_slice(&disk).unwrap()
}

#[tokio::test(start_paused = true)]
async fn lost_yes_keeps_approved_files_without_asking_again() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, staged) = staging(&root.path().join("aft.module.jsonc"));
    let mut staged = lose_apply(&mut service, staged).await;
    service.recovery = [history_answer(Some(3))].into();
    let receipt = applied(staged.apply(&mut service, |_| Ok(())).await);
    assert!(receipt.matches_files().unwrap());
    assert_eq!(receipt.generation, 3);
    assert_eq!(service.calls, ["config.history", "wait applied"]);
}

#[tokio::test(start_paused = true)]
async fn lost_no_with_discarded_or_gone_plan_prepares_again() {
    for replies in [
        vec![history_answer(None), discard(None)],
        vec![
            history_answer(None),
            discard(Some("unknown_plan")),
            history_answer(None),
        ],
    ] {
        let root = tempfile::tempdir().unwrap();
        let (mut service, staged) = staging(&root.path().join("aft.module.jsonc"));
        let mut staged = lose_apply(&mut service, staged).await;
        let count = replies.len();
        service.recovery = replies.into();
        let mut phases = Vec::new();
        let receipt = applied(
            staged
                .apply(&mut service, |s| {
                    phases.push(serde_json::to_value(&s.phase).unwrap());
                    Ok(())
                })
                .await,
        );
        assert!(receipt.matches_files().unwrap());
        assert_eq!(
            service.calls[count..],
            [
                "config.status",
                "config.status",
                "config.plan",
                "config.apply",
                "wait applied"
            ]
        );
        assert_eq!(phases[..2], [json!("declined"), json!("prepared")]);
    }
}

#[tokio::test(start_paused = true)]
async fn open_question_waits_and_approval_racing_discard_uses_second_history() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, staged) = staging(&root.path().join("aft.module.jsonc"));
    let mut staged = lose_apply(&mut service, staged).await;
    service.recovery = [
        history_answer(None),
        discard(Some("plan_in_review")),
        history_answer(None),
        discard(Some("unknown_plan")),
        (
            "config.history",
            Ok(json!({"generations":[], "pruned":[{"generation":3,"plan_digest":DIGEST}]})),
        ),
    ]
    .into();
    let started = tokio::time::Instant::now();
    applied(staged.apply(&mut service, |_| Ok(())).await);
    assert_eq!(started.elapsed(), APPROVAL_POLL);
    assert_eq!(service.announced, 1);
    assert_eq!(
        service.calls,
        [
            "config.history",
            "config.plan_discard",
            "config.history",
            "config.plan_discard",
            "config.history",
            "wait applied"
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn lost_discard_reply_keeps_asking_until_next_run() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, staged) = staging(&root.path().join("aft.module.jsonc"));
    let mut staged = lose_apply(&mut service, staged).await;
    service.recovery = [history_answer(None), discard(Some("outcome_unknown"))].into();
    let result = staged
        .apply(&mut service, |_| panic!("discard was not confirmed"))
        .await;
    assert!(matches!(result, Err(Failure::Uncertain(_))));
    assert!(matches!(staged.phase, Phase::Asking { .. }));
    assert!(service.settings.exists());
    service.recovery = [
        history_answer(None),
        discard(Some("unknown_plan")),
        history_answer(None),
    ]
    .into();
    applied(staged.apply(&mut service, |_| Ok(())).await);
}

#[tokio::test(start_paused = true)]
async fn undo_waits_for_a_definitive_result_before_restoring_files() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, staged) = staging(&root.path().join("aft.module.jsonc"));
    let mut staged = lose_apply(&mut service, staged).await;
    let before = std::fs::read(&service.settings).unwrap();
    service.recovery = [history_answer(None), discard(Some("plan_in_review"))].into();
    assert!(staged
        .undo_unapproved(&mut service, |_| panic!("question still open"))
        .await
        .is_err());
    assert_eq!(service.announced, 1);
    assert_eq!(std::fs::read(&service.settings).unwrap(), before);
    service.recovery = [history_answer(None), discard(None)].into();
    assert!(staged
        .undo_unapproved(&mut service, |s| {
            assert!(matches!(s.phase, Phase::Declined));
            Ok(())
        })
        .await
        .unwrap());
    assert!(!service.settings.exists());
}

#[test]
fn an_open_question_names_alfonso_only_where_it_is() {
    assert!(open_question(true).contains("in Alfonso"));
    let without = open_question(false);
    assert!(!without.contains("Alfonso"), "{without}");
    assert!(
        without.contains("on your phone, or in the window"),
        "{without}"
    );
}
