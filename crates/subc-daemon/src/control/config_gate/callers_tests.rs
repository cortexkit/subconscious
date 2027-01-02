//! What a module's process gets when it applies a plan.

use super::*;
use subc_control::config::{ConfigApplyWaiting, ConfigEdit};
#[cfg(unix)]
use {crate::control::RouteOpenerConnection, subc_os::local_peer::DiagnosticProcess};

const PENDING: &str = "{\n  // counted by hand\n  \"other\": 7\n}\n";

async fn ask(
    fixture: &Fixture,
    request: ConfigControlRequest,
) -> std::result::Result<ConfigControlResponse, GateError> {
    let (sender, _receiver) = mpsc::channel(1);
    let ctx = RouteCtx {
        connection_id: CALLER,
        egress: crate::FrameSink::new(sender),
    };
    let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, 990, Vec::new()).unwrap();
    fixture
        .handler
        .execute_config_request(&ctx, &frame, fixture.owner.clone(), request)
        .await
}

async fn rig() -> Fixture {
    rig_with(json!({
        "limit":{"type":"integer","description":"Limit","default":1},
        "other":{"type":"integer","description":"Other","default":1}
    }))
    .await
}

async fn rig_with(settings: serde_json::Value) -> Fixture {
    let mut fixture = Fixture::build_with_extra_settings(false, false, Some(settings)).await;
    std::fs::write(file(&fixture, "a"), b"{\"limit\":1}").unwrap();
    let handler = Arc::get_mut(&mut fixture.handler).unwrap();
    for module in ["a", "b"] {
        handler.config_review_test_replies.insert(
            module.into(),
            subc_protocol::config::ConfigReviewReply::new(vec![], vec![]),
        );
    }
    fixture
}

fn file(fixture: &Fixture, module: &str) -> std::path::PathBuf {
    fixture
        .scratch
        .0
        .join("cortexkit")
        .join(format!("{module}.jsonc"))
}

async fn plan_edit(fixture: &Fixture, module: &str, limit: i64) -> subc_config::Digest {
    plan_edits(fixture, module, [("/limit".to_owned(), json!(limit))]).await
}

async fn plan_edits(
    fixture: &Fixture,
    module: &str,
    settings: impl IntoIterator<Item = (String, serde_json::Value)>,
) -> subc_config::Digest {
    let shown = ask(
        fixture,
        ConfigControlRequest::Show {
            module_id: module.into(),
            project_id: None,
            through: None,
        },
    )
    .await
    .unwrap();
    let base = serde_json::to_value(shown).unwrap()["base_generation"]
        .as_u64()
        .unwrap();
    let edits: Vec<ConfigEdit> = settings
        .into_iter()
        .map(|(path, value)| {
            serde_json::from_value(
                json!({"module_id":module,"layer":"user","path":path,"set":value}),
            )
            .unwrap()
        })
        .collect();
    match ask(
        fixture,
        ConfigControlRequest::Plan {
            base_generations: Some([(module.to_owned(), base)].into()),
            edits: Some(edits),
        },
    )
    .await
    .unwrap()
    {
        ConfigControlResponse::Plan { view } => {
            assert!(view.refusals.is_empty(), "{:?}", view.refusals);
            view.digest
        }
        other => panic!("unexpected reply {other:?}"),
    }
}

fn prompts(fixture: &Fixture) -> Arc<super::pending_settings_tests::CountPresence> {
    super::pending_settings_tests::install_presence_counter(fixture)
}

fn approved_limit(fixture: &Fixture) -> serde_json::Value {
    let view = fixture
        .owner
        .approved_snapshot()
        .unwrap()
        .modules
        .remove("b")
        .unwrap();
    view.effective["limit"].clone()
}

async fn first_card(fixture: &mut Fixture) -> (u64, ConsentRequest) {
    let mut outbound = tokio::time::timeout(Duration::from_secs(90), fixture.frames.recv())
        .await
        .expect("the change must get a card")
        .unwrap();
    if let Some(flushed) = outbound.flushed.take() {
        let _ = flushed.send(());
    }
    (
        outbound.frame.header.corr,
        serde_json::from_slice(&outbound.frame.body).unwrap(),
    )
}

/// Apply an edit from a module's process, next to a change that already waits.
async fn propose(fixture: &Fixture) {
    std::fs::write(file(fixture, "b"), PENDING).unwrap();
    let counter = prompts(fixture);
    let digest = plan_edit(fixture, "b", 5).await;
    fixture.owner.set_caller_is_a_modules_for_tests(true);
    let reply = ask(
        fixture,
        ConfigControlRequest::Apply {
            digest: digest.clone(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        reply,
        ConfigControlResponse::ApplyWaiting(ConfigApplyWaiting::new())
    );
    assert_eq!(counter.count(), 0, "nobody is asked to verify");
    assert_eq!(
        std::fs::read_to_string(file(fixture, "b")).unwrap(),
        "{\n  // counted by hand\n  \"other\": 7,\n  \"limit\": 5\n}\n",
        "the edit stands next to the other change, comments included"
    );
    assert_eq!(
        approved_limit(fixture),
        1,
        "the approved value still counts"
    );
    assert_eq!(
        fixture.owner.plan_get(&digest).unwrap_err().code,
        "unknown_plan"
    );
}

#[tokio::test]
async fn config_module_caller_edit_waits_for_one_card_and_a_yes_makes_it_count() {
    let mut fixture = rig().await;
    propose(&fixture).await;
    tokio::time::pause();
    let worker = fixture.handler.spawn_pending_settings_worker().unwrap();
    let (corr, card) = first_card(&mut fixture).await;
    let fields: Vec<_> = card
        .plan
        .changeset
        .fields
        .iter()
        .map(|field| (field.module_id.as_str(), field.path.as_str()))
        .collect();
    assert_eq!(fields, [("b", "/limit"), ("b", "/other")]);
    fixture.answer(PHONE, corr, &card);
    tokio::time::timeout(Duration::from_secs(60), async {
        while approved_limit(&fixture) != 5 {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("the yes must make the change count");
    worker.abort();
    let _ = worker.await;
    tokio::time::resume();
    fixture.stop().await;
}

#[tokio::test]
async fn config_module_caller_edit_is_put_back_after_a_no() {
    let mut fixture = rig().await;
    propose(&fixture).await;
    tokio::time::pause();
    let worker = fixture.handler.spawn_pending_settings_worker().unwrap();
    let (corr, card) = first_card(&mut fixture).await;
    let body = serde_json::to_vec(&ConsentResponse::new(&card, ConsentDecision::Declined)).unwrap();
    let frame = Frame::build(FrameType::Response, control_flags(), 0, 0, corr, body).unwrap();
    fixture
        .handler
        .handle_module_relay_response(PHONE, frame)
        .unwrap();
    tokio::time::timeout(Duration::from_secs(60), async {
        while std::fs::read_to_string(file(&fixture, "b")).unwrap_or_default() != "{}" {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("the no must put the approved file back");
    assert_eq!(approved_limit(&fixture), 1);
    worker.abort();
    let _ = worker.await;
    tokio::time::resume();
    fixture.stop().await;
}

#[tokio::test]
async fn config_module_caller_plan_of_changed_files_waits_without_a_question() {
    let fixture = rig().await;
    let counter = prompts(&fixture);
    std::fs::write(file(&fixture, "a"), b"{\"limit\":4}").unwrap();
    let ConfigControlResponse::Plan { view } = ask(
        &fixture,
        ConfigControlRequest::Plan {
            base_generations: None,
            edits: None,
        },
    )
    .await
    .unwrap() else {
        panic!("expected a plan")
    };
    fixture.owner.set_caller_is_a_modules_for_tests(true);
    let reply = ask(
        &fixture,
        ConfigControlRequest::Apply {
            digest: view.digest.clone(),
        },
    )
    .await
    .unwrap();
    assert!(matches!(reply, ConfigControlResponse::ApplyWaiting(_)));
    assert_eq!(counter.count(), 0);
    assert_eq!(
        std::fs::read(file(&fixture, "a")).unwrap(),
        b"{\"limit\":4}"
    );
    assert!(fixture.owner.plan_get(&view.digest).is_err());
    fixture.stop().await;
}

#[tokio::test]
async fn config_module_caller_never_hears_waits_for_what_no_card_covers() {
    let fixture = rig().await;
    let daemon = fixture.scratch.0.join("subc.jsonc");
    let mut raw: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&daemon).unwrap()).unwrap();
    raw["modules"]["a"]["args"] = json!(["changed"]);
    std::fs::write(&daemon, serde_json::to_vec(&raw).unwrap()).unwrap();
    std::fs::write(file(&fixture, "a"), b"{\"limit\":4}").unwrap();
    let ConfigControlResponse::Plan { view } = ask(
        &fixture,
        ConfigControlRequest::Plan {
            base_generations: None,
            edits: None,
        },
    )
    .await
    .unwrap() else {
        panic!("expected a plan")
    };
    assert!(fixture
        .owner
        .proposal(&view.digest)
        .await
        .unwrap()
        .is_none());
    fixture.stop().await;
}

#[tokio::test]
async fn config_person_caller_keeps_the_immediate_check() {
    let fixture = rig().await;
    let counter = prompts(&fixture);
    let digest = plan_edit(&fixture, "b", 5).await;
    let apply = || {
        ask(
            &fixture,
            ConfigControlRequest::Apply {
                digest: digest.clone(),
            },
        )
    };
    let refused = apply().await.unwrap_err();
    assert_eq!(refused.code, "approval_declined");
    assert_eq!(
        refused.wire_detail.as_deref(),
        Some(&json!({"causes": [{
            "code": "verify_declined", "group": "permission", "module": "subc"
        }]}))
    );
    assert_eq!(counter.count(), 1);
    assert_eq!(std::fs::read(file(&fixture, "b")).unwrap(), b"{}");

    // After the third "no", nobody is asked, and the refusal says for how long.
    for _ in 0..2 {
        apply().await.unwrap_err();
    }
    let refused = apply().await.unwrap_err();
    assert_eq!(counter.count(), 3);
    assert_eq!(refused.code, "approval_declined");
    let detail = refused.wire_detail.unwrap();
    assert_eq!(detail["reason"], "backoff");
    assert!((1..=600_000).contains(&detail["retry_after_ms"].as_u64().unwrap()));
    fixture.stop().await;
}

#[tokio::test]
async fn config_person_caller_timeout_is_unanswered_and_never_starts_backoff() {
    use crate::operator_confirm::{
        OperatorLimits, OperatorProvider, OperatorWithdraw, ProviderResult,
    };
    use std::sync::{Condvar, Mutex};

    #[derive(Default)]
    struct Pending(Mutex<bool>, Condvar);
    impl OperatorWithdraw for Pending {
        fn withdraw(&self, _: &str) {
            *self.0.lock().unwrap() = true;
            self.1.notify_one();
        }
    }
    struct NoAnswer(mpsc::UnboundedSender<()>);
    impl OperatorProvider for NoAnswer {
        fn config_gate_ready(&self) -> bool {
            true
        }

        fn prompt(
            &self,
            _: &str,
            started: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
        ) -> ProviderResult {
            let pending = Arc::<Pending>::default();
            started(pending.clone());
            let _ = self.0.send(());
            drop(
                pending
                    .1
                    .wait_while(pending.0.lock().unwrap(), |done| !*done)
                    .unwrap(),
            );
            ProviderResult::Unavailable
        }
    }

    let fixture = rig().await;
    let (shown, mut prompts) = mpsc::unbounded_channel();
    fixture.owner.set_os_prompt_policy_for_tests();
    fixture.handler.forwarding.operator_confirms().configure(
        Arc::new(NoAnswer(shown)),
        OperatorLimits {
            prompt_timeout: Duration::from_secs(1),
            ..OperatorLimits::default()
        },
    );
    let digest = plan_edit(&fixture, "b", 5).await;
    // Three actual declines stop the fourth prompt. These four requests all
    // reach the prompt and none is approved.
    for _ in 0..4 {
        let error = ask(
            &fixture,
            ConfigControlRequest::Apply {
                digest: digest.clone(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(prompts.try_recv(), Ok(()));
        let request =
            Frame::build(FrameType::Request, control_flags(), 0, 0, 990, Vec::new()).unwrap();
        let frame = config_error_frame(&request, error).unwrap();
        let reply: ErrorBody = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(reply.code, "approval_declined");
        assert_eq!(reply.message, "Nobody answered before the question ended.");
        assert_eq!(
            reply.detail,
            Some(json!({"reason": "timeout", "causes": [{
                "code": "verify_timed_out", "group": "permission", "module": "subc"
            }]}))
        );
        assert_eq!(approved_limit(&fixture), 1);
    }
    fixture.stop().await;
}

/// A module `b` with this many settings, at the safety level Open.
async fn open_rig(settings: usize) -> Fixture {
    let mut properties = json!({"limit":{"type":"integer","description":"Limit","default":1}});
    for index in 1..settings {
        properties[format!("s{index}")] =
            json!({"type":"integer","description":"A number","default":0});
    }
    let fixture = rig_with(properties).await;
    let own = plan_edits(
        &fixture,
        "daemon",
        [("/settings_changes".to_owned(), json!("no_prompt"))],
    )
    .await;
    let view = fixture.owner.plan_get(&own).unwrap();
    super::one_card_tests::approve_here(&fixture, &view);
    fixture
}

async fn change_all(fixture: &Fixture, settings: usize) -> subc_config::Digest {
    let edits = (1..settings).map(|index| (format!("/s{index}"), json!(5)));
    let limit = ("/limit".to_owned(), json!(5));
    plan_edits(fixture, "b", edits.chain([limit])).await
}

#[tokio::test]
async fn config_at_open_an_agents_change_of_more_settings_than_a_card_holds_is_refused() {
    let fixture = open_rig(65).await;
    let counter = prompts(&fixture);
    let digest = change_all(&fixture, 65).await;
    fixture.owner.set_caller_is_a_modules_for_tests(true);
    let refused = ask(&fixture, ConfigControlRequest::Apply { digest })
        .await
        .unwrap_err();
    assert_eq!(refused.code, "approval_plan_too_large");
    assert!(
        refused.detail.contains("changes 65 settings")
            && refused.detail.contains("at most 64 settings"),
        "{refused}"
    );
    assert_eq!(std::fs::read(file(&fixture, "b")).unwrap(), b"{}");
    assert_eq!(approved_limit(&fixture), 1);

    let digest = change_all(&fixture, 64).await;
    let reply = ask(&fixture, ConfigControlRequest::Apply { digest })
        .await
        .unwrap();
    assert!(matches!(reply, ConfigControlResponse::ApplyWaiting(_)));
    assert_eq!(approved_limit(&fixture), 1);
    assert_eq!(counter.count(), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn config_at_open_an_agents_change_asks_here_when_no_card_can_come() {
    let mut fixture = open_rig(2).await;
    let counter = prompts(&fixture);
    // A service that sends no cards.
    Arc::get_mut(&mut fixture.handler)
        .unwrap()
        .operator_app_policy
        .settings_cards = false;
    let digest = plan_edit(&fixture, "b", 5).await;
    fixture.owner.set_caller_is_a_modules_for_tests(true);
    let refused = ask(&fixture, ConfigControlRequest::Apply { digest })
        .await
        .unwrap_err();
    assert_eq!(refused.code, "approval_declined");
    assert_eq!(counter.count(), 1);
    assert_eq!(std::fs::read(file(&fixture, "b")).unwrap(), b"{}");
    assert_eq!(approved_limit(&fixture), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn config_an_agents_change_asks_here_while_connected_devices_is_away() {
    let fixture = rig().await;
    let counter = prompts(&fixture);
    let digest = plan_edit(&fixture, "b", 5).await;
    fixture.owner.set_caller_is_a_modules_for_tests(true);
    // The part is still configured, but nobody would take the card.
    fixture
        .handler
        .registry
        .deregister_connection(PHONE)
        .unwrap();
    let refused = ask(&fixture, ConfigControlRequest::Apply { digest })
        .await
        .unwrap_err();
    assert_eq!(refused.code, "approval_declined");
    assert_eq!(counter.count(), 1);
    assert_eq!(std::fs::read(file(&fixture, "b")).unwrap(), b"{}");
    fixture.stop().await;
}

/// A surface that takes a yes to a card with content that it couldn't show gets
/// no card at all.
#[tokio::test]
async fn config_cards_need_a_surface_that_checks_what_a_yes_is_for() {
    use subc_protocol::consent::{CONSENT_V1, CONSENT_WAITS_V1};
    let fixture = rig().await;
    assert!(fixture.handler.config_phone_surface().await.is_some());
    fixture
        .handler
        .registry
        .deregister_connection(PHONE)
        .unwrap();
    super::one_card_tests::register_surface(&fixture, &[CONSENT_V1, CONSENT_WAITS_V1]);
    assert!(fixture.handler.config_phone_surface().await.is_none());
    fixture.stop().await;
}

/// A wrong value still refuses the whole file, even beside an unknown setting.
#[tokio::test]
async fn config_a_file_with_a_wrong_value_beside_an_unknown_setting_gets_no_question() {
    let fixture = rig().await;
    let counter = prompts(&fixture);
    std::fs::write(file(&fixture, "a"), b"{\"limit\":false,\"hidden\":true}").unwrap();
    let planned = ask(
        &fixture,
        ConfigControlRequest::Plan {
            base_generations: None,
            edits: None,
        },
    )
    .await;
    if let Ok(ConfigControlResponse::Plan { view }) = &planned {
        assert!(!view.refusals.is_empty(), "{view:?}");
        let refused = ask(
            &fixture,
            ConfigControlRequest::Apply {
                digest: view.digest.clone(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code, "plan_refused");
    } else {
        planned.unwrap_err();
    }
    assert_eq!(counter.count(), 0);
    let approved = fixture.owner.approved_snapshot().unwrap();
    assert_eq!(approved.modules["a"].effective["limit"], 1);
    fixture.stop().await;
}

/// A server without Alfonso and without a phone has only this question.
#[tokio::test]
async fn config_a_setting_that_restarts_its_part_can_be_asked_about() {
    for (apply, says) in [
        ("module_restart", "The part restarts for it."),
        ("daemon_restart", "after the CortexKit service restarts"),
        ("live", "It counts at once."),
    ] {
        let fixture = rig_with(json!({
            "limit":{"type":"integer","description":"Limit","default":1},
            "pool":{"type":"integer","description":"Pool","default":1,"x-ck-apply":apply}
        }))
        .await;
        let counter = prompts(&fixture);
        let digest = plan_edits(&fixture, "b", [("/pool".to_owned(), json!(5))]).await;
        let refused = ask(&fixture, ConfigControlRequest::Apply { digest })
            .await
            .unwrap_err();
        assert_eq!(refused.code, "approval_declined", "{apply}");
        assert_eq!(counter.count(), 1, "{apply}");
        let question = counter.last_question();
        assert!(question.contains(says), "{question}");
        fixture.stop().await;
    }
}

#[tokio::test]
async fn config_at_open_a_persons_own_changes_apply_without_a_question() {
    let mut fixture = open_rig(65).await;
    let counter = prompts(&fixture);
    let digest = change_all(&fixture, 65).await;
    let reply = ask(&fixture, ConfigControlRequest::Apply { digest })
        .await
        .unwrap();
    assert!(matches!(reply, ConfigControlResponse::Applied { .. }));
    assert_eq!(approved_limit(&fixture), 5);

    Arc::get_mut(&mut fixture.handler)
        .unwrap()
        .operator_app_policy
        .settings_cards = false;
    let digest = plan_edit(&fixture, "b", 6).await;
    let reply = ask(&fixture, ConfigControlRequest::Apply { digest })
        .await
        .unwrap();
    assert!(matches!(reply, ConfigControlResponse::Applied { .. }));
    assert_eq!(approved_limit(&fixture), 6);
    assert_eq!(counter.count(), 0);
    fixture.stop().await;
}

#[tokio::test]
async fn config_module_caller_cannot_make_the_big_questions_appear() {
    let mut fixture = rig().await;
    let counter = prompts(&fixture);
    let mut plans = Vec::new();
    for request in [
        ConfigControlRequest::Unstamp {},
        ConfigControlRequest::Rollback { generation: 1 },
        ConfigControlRequest::Stamp {},
    ] {
        match ask(&fixture, request).await {
            Ok(
                ConfigControlResponse::Unstamp { view }
                | ConfigControlResponse::Rollback { view }
                | ConfigControlResponse::Stamp { view },
            ) => plans.push(view.digest),
            other => assert!(other.is_err(), "{other:?}"),
        }
    }
    assert!(!plans.is_empty());
    fixture.owner.set_caller_is_a_modules_for_tests(true);
    if let Err(error) = ask(&fixture, ConfigControlRequest::Stamp {}).await {
        assert_ne!(error.code, "person_only", "a plan alone asks nobody");
    }
    let requests = [
        ConfigControlRequest::Unstamp {},
        ConfigControlRequest::Rollback { generation: 1 },
    ]
    .into_iter()
    .chain(
        plans
            .into_iter()
            .map(|digest| ConfigControlRequest::Apply { digest }),
    );
    for request in requests {
        let refused = ask(&fixture, request).await.unwrap_err();
        assert_eq!(refused.code, "person_only");
        assert!(refused.detail.starts_with("Only a person can "));
    }
    assert_eq!(counter.count(), 0);
    assert!(fixture.frames.try_recv().is_err());
    fixture.stop().await;
}

/// The test's own process stands for the app and for the service that opened it.
#[cfg(unix)]
#[tokio::test]
async fn config_app_caller_keeps_the_immediate_check_for_its_ck() {
    const APP: ConnectionId = ConnectionId::new(61);
    let fixture = rig().await;
    let counter = prompts(&fixture);
    let mut ck = std::process::Command::new("/bin/sleep")
        .arg("120")
        .spawn()
        .unwrap();
    let local = |pid| RouteOpenerConnection::Local(Some(DiagnosticProcess::capture(pid)));
    let handler = &fixture.handler;
    handler.record_route_opener(CALLER, local(ck.id()));
    handler.record_route_opener(APP, local(std::process::id()));
    handler.observed_peers.lock().unwrap().insert(
        APP,
        subc_protocol::peer::ObservedPeer::observed_uid(subc_os::effective_uid()),
    );
    let mut replies = Vec::new();
    for app in [Some(APP), None] {
        fixture.owner.place_callers_by_process_for_tests(app);
        let digest = plan_edit(&fixture, "b", 5).await;
        replies.push(ask(&fixture, ConfigControlRequest::Apply { digest }).await);
    }
    ck.kill().unwrap();
    ck.wait().unwrap();
    assert_eq!(replies[0].as_ref().unwrap_err().code, "approval_declined");
    assert!(
        matches!(replies[1], Ok(ConfigControlResponse::ApplyWaiting(_))),
        "without a recognised app the service is nearest: {:?}",
        replies[1]
    );
    assert_eq!(counter.count(), 1);
    fixture.stop().await;
}

/// Recognised as the app for ordinary confirmations, as a build that the person
/// trusted is, but not as one that may review settings.
fn mark_as_an_alfonso_that_is_not_released(fixture: &Fixture) {
    let app = "alfonso-desktop";
    let pid = std::process::id();
    let incarnation = fixture.handler.launch_table.publish(
        app,
        pid,
        subc_os::Process::open(pid).unwrap().unwrap(),
        None,
    );
    let mut stamp = crate::operator_apps::OperatorAppStamp::fixture(app, pid);
    stamp.launch_incarnation = Some(incarnation);
    let mut apps = fixture.handler.operator_apps.lock().unwrap();
    apps.insert(CALLER, stamp);
}

#[tokio::test]
async fn config_an_alfonso_that_is_not_released_hears_what_can_turn_protection_off() {
    let fixture = rig().await;
    let counter = prompts(&fixture);
    fixture.owner.set_caller_is_a_modules_for_tests(true);
    let before = ask(&fixture, ConfigControlRequest::Unstamp {})
        .await
        .unwrap_err();
    assert!(before.wire_detail.is_none());
    mark_as_an_alfonso_that_is_not_released(&fixture);
    let refused = ask(&fixture, ConfigControlRequest::Unstamp {})
        .await
        .unwrap_err();
    assert_eq!(refused.code, "person_only");
    assert_eq!(
        refused.wire_detail.as_deref(),
        Some(&json!({"reason": "app_not_released"}))
    );
    assert!(refused.detail.contains("Use a released Alfonso"));
    assert_eq!(counter.count(), 0);
    fixture.stop().await;
}

/// A "waiting" would answer the person's Approve with nothing, and drop the plan.
#[tokio::test]
async fn config_an_alfonso_that_is_not_released_cannot_approve_what_waits() {
    let fixture = rig().await;
    let counter = prompts(&fixture);
    std::fs::write(file(&fixture, "a"), b"{\"limit\":4}").unwrap();
    let ConfigControlResponse::Plan { view } = ask(
        &fixture,
        ConfigControlRequest::Plan {
            base_generations: None,
            edits: None,
        },
    )
    .await
    .unwrap() else {
        panic!("expected a plan")
    };
    fixture.owner.set_caller_is_a_modules_for_tests(true);
    mark_as_an_alfonso_that_is_not_released(&fixture);
    for _ in 0..2 {
        let digest = view.digest.clone();
        let refused = ask(&fixture, ConfigControlRequest::Apply { digest })
            .await
            .unwrap_err();
        assert_eq!(refused.code, "person_only");
        assert_eq!(
            refused.wire_detail.as_deref(),
            Some(&json!({"reason": "app_not_released"}))
        );
        assert!(refused.detail.contains("can't approve changed settings"));
    }
    assert!(fixture.owner.plan_get(&view.digest).is_ok());

    // A change that it makes itself still goes onto the person's card.
    let digest = plan_edit(&fixture, "b", 5).await;
    let reply = ask(&fixture, ConfigControlRequest::Apply { digest }).await;
    assert!(
        matches!(reply, Ok(ConfigControlResponse::ApplyWaiting(_))),
        "{reply:?}"
    );
    assert_eq!(counter.count(), 0);
    fixture.stop().await;
}

/// `UPDATE_GOLDEN=1` writes the samples. Their rows in SHA256SUMS are separate.
#[tokio::test]
async fn config_module_caller_vectors_match_the_real_replies() {
    let fixture = rig().await;
    std::fs::write(file(&fixture, "b"), PENDING).unwrap();
    let digest = plan_edit(&fixture, "b", 5).await;
    fixture.owner.set_caller_is_a_modules_for_tests(true);
    let (sender, _receiver) = mpsc::channel(1);
    let ctx = RouteCtx {
        connection_id: CALLER,
        egress: crate::FrameSink::new(sender),
    };
    let samples = [
        ("apply-waiting", ConfigControlRequest::Apply { digest }),
        ("unstamp-person-only", ConfigControlRequest::Unstamp {}),
        ("unstamp-app-not-released", ConfigControlRequest::Unstamp {}),
    ];
    for (name, request) in samples {
        if name == "unstamp-app-not-released" {
            mark_as_an_alfonso_that_is_not_released(&fixture);
        }
        let mut wire = serde_json::to_value(&request).unwrap();
        let frame = Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            991,
            serde_json::to_vec(&request).unwrap(),
        )
        .unwrap();
        let answer = fixture
            .handler
            .handle_config_gate_request(&ctx, frame, request.op())
            .await
            .unwrap()
            .remove(0);
        if wire.get("digest").is_some() {
            wire["digest"] = json!(format!("sha256:{}", "a".repeat(64)));
        }
        let mut sample = json!({
            "request": wire,
            "reply": serde_json::from_slice::<serde_json::Value>(&answer.body).unwrap(),
        });
        sample.sort_all_objects();
        crate::config_gate::fleet::test_support::vector(&format!("{name}.json"), &sample);
    }
    fixture.stop().await;
}
