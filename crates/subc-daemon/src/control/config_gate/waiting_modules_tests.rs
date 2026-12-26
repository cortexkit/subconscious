//! Changed settings of a module that doesn't run, beside those of one that does.

use super::*;
use subc_control::config::ConfigPlanView;
use subc_protocol::config::ConfigReviewReply;

/// `a` and `b` have the approved limit 1, and nothing has changed yet. Only `a`
/// runs.
async fn rig() -> Fixture {
    let limit = json!({"limit":{"type":"integer","description":"Limit","default":1}});
    let mut fixture = Fixture::build_with_extra_settings(false, false, Some(limit)).await;
    std::fs::write(file(&fixture, "a"), b"{\"limit\":1}").unwrap();
    runs(&mut fixture, "a", true);
    fixture
}

fn runs(fixture: &mut Fixture, module: &str, runs: bool) {
    let replies = &mut Arc::get_mut(&mut fixture.handler)
        .unwrap()
        .config_review_test_replies;
    if runs {
        replies.insert(module.into(), ConfigReviewReply::new(vec![], vec![]));
    } else {
        replies.remove(module);
    }
}

fn file(fixture: &Fixture, module: &str) -> std::path::PathBuf {
    let name = format!("cortexkit/{module}.jsonc");
    fixture.scratch.0.join(name)
}

fn change(fixture: &Fixture, module: &str, text: &str) {
    std::fs::write(file(fixture, module), text).unwrap();
}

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

async fn try_plan(fixture: &Fixture) -> std::result::Result<ConfigPlanView, GateError> {
    let request = ConfigControlRequest::Plan {
        base_generations: None,
        edits: None,
    };
    match ask(fixture, request).await? {
        ConfigControlResponse::Plan { view } => Ok(view),
        other => panic!("unexpected reply {other:?}"),
    }
}

async fn plan(fixture: &Fixture) -> ConfigPlanView {
    let view = try_plan(fixture).await.unwrap();
    assert!(view.refusals.is_empty(), "{:?}", view.refusals);
    view
}

fn approve(fixture: &Fixture, view: &ConfigPlanView) -> std::result::Result<u64, GateError> {
    let facts = ApprovalFacts {
        connection: CALLER.get(),
        owner_uid: true,
        desktop_app: true,
        attested_operator_app: true,
        os_prompt_available: true,
        phone: None,
        caller: Default::default(),
    };
    fixture.owner.desktop_view_delivered(CALLER, view)?;
    let attempt = fixture
        .owner
        .begin_approval(&view.digest, &facts)?
        .attempt();
    fixture.owner.finish_approval(
        attempt,
        &facts,
        ApprovalReply::Presence(crate::config_gate::PresenceDecision::InteractiveApproval),
        2,
    )
}

fn changed_modules(view: &ConfigPlanView) -> Vec<&str> {
    view.plan
        .changeset
        .fields
        .iter()
        .map(|field| field.module_id.as_str())
        .collect()
}

/// The module's approved limit and the bytes it was read from.
fn approved(fixture: &Fixture, module: &str) -> (serde_json::Value, String) {
    let view = fixture
        .owner
        .approved_snapshot()
        .unwrap()
        .modules
        .remove(module)
        .unwrap();
    let path = file(fixture, module);
    let bytes = view
        .layers
        .iter()
        .find(|layer| layer.path.as_deref() == path.to_str())
        .and_then(|layer| layer.bytes.clone())
        .unwrap();
    (
        view.effective["limit"].clone(),
        String::from_utf8(bytes).unwrap(),
    )
}

async fn pending(fixture: &Fixture) -> u64 {
    let snapshot = fixture.owner.observed_snapshot().unwrap();
    let status = fixture.owner.polled_status_from(snapshot).await.unwrap();
    status.pending_proposals
}

/// The file also waits when its module couldn't use it: nobody has to repair it
/// before the others can be approved.
#[tokio::test]
async fn config_waiting_module_doesnt_hold_up_the_others_and_its_change_stays_unapproved() {
    for text in ["{\"limit\":5}", "{\"limit\":\"low\"}", "{"] {
        let mut fixture = rig().await;
        change(&fixture, "a", "{\"limit\":2}");
        change(&fixture, "b", text);
        let view = plan(&fixture).await;
        assert_eq!(changed_modules(&view), ["a"], "{text}");
        assert!(!view.nothing_to_approve);
        let [row] = view.waiting_modules.as_slice() else {
            panic!("{text}: {:?}", view.waiting_modules)
        };
        assert_eq!(row.module_id, "b");
        assert_eq!(row.files, [file(&fixture, "b")]);
        assert_eq!(row.state, "not_running");
        assert_eq!(
            row.message,
            "b isn't running, so its changed settings wait until it runs again."
        );
        // Whoever reads the plan again learns the same.
        let digest = view.digest.clone();
        assert_eq!(fixture.owner.plan_get(&digest).unwrap(), view);

        approve(&fixture, &view).unwrap();
        assert_eq!(approved(&fixture, "a").0, 2);
        assert_eq!(approved(&fixture, "b"), (json!(1), "{}".into()), "{text}");
        assert_eq!(std::fs::read(file(&fixture, "b")).unwrap(), text.as_bytes());
        if text == "{\"limit\":5}" {
            assert_eq!(pending(&fixture).await, 1, "the change still waits");
            runs(&mut fixture, "b", true);
            let next = plan(&fixture).await;
            assert_eq!(changed_modules(&next), ["b"]);
            assert_eq!(
                next.plan.changeset.fields[0].old,
                subc_config::RecordedValue::new(json!(1))
            );
            assert!(next.waiting_modules.is_empty());
            approve(&fixture, &next).unwrap();
            assert_eq!(approved(&fixture, "b").0, 5);
            assert_eq!(pending(&fixture).await, 0);
        }
        fixture.stop().await;
    }
}

#[tokio::test]
async fn config_waiting_module_alone_leaves_nothing_to_approve_and_nobody_is_asked() {
    let mut fixture = rig().await;
    let prompts = super::pending_settings_tests::install_presence_counter(&fixture);
    let before = fixture.owner.polled_status().unwrap().base_revision;
    change(&fixture, "b", "{\"limit\":5}");
    let view = plan(&fixture).await;
    assert!(view.nothing_to_approve);
    assert!(changed_modules(&view).is_empty());
    assert_eq!(view.waiting_modules[0].files, [file(&fixture, "b")]);
    let digest = view.digest.clone();
    let error = ask(&fixture, ConfigControlRequest::Apply { digest })
        .await
        .unwrap_err();
    assert_eq!(error.code, "plan_unknown");
    assert_eq!(prompts.count(), 0);
    assert!(fixture.frames.try_recv().is_err(), "no card either");
    let after = fixture.owner.polled_status().unwrap().base_revision;
    assert_eq!(after, before);
    assert_eq!(pending(&fixture).await, 1);

    // Written again with the approved content, the file waits for nobody.
    change(&fixture, "b", "{}");
    let view = plan(&fixture).await;
    assert!(view.waiting_modules.is_empty() && view.nothing_to_approve);
    fixture.stop().await;
}

/// A running module that says no stops the plan, as does one that can't review.
#[tokio::test]
async fn config_waiting_module_is_never_one_that_runs_and_refuses() {
    let mut fixture = rig().await;
    runs(&mut fixture, "b", true);
    change(&fixture, "a", "{\"limit\":2}");
    change(&fixture, "b", "{\"limit\":5}");
    *fixture.handler.config_review_test_refuse.lock().unwrap() = ["b".to_owned()].into();
    let error = try_plan(&fixture).await.unwrap_err();
    assert_eq!(error.code, "module_review_refused");

    runs(&mut fixture, "b", false);
    fixture
        .handler
        .registry
        .register_with_control_ops(
            subc_protocol::manifest::ModuleManifest::builder("b", "1.0.0").build(),
            subc_protocol::PROTOCOL_VERSION,
            ConnectionId::new(21),
            vec![],
        )
        .unwrap();
    let handler = Arc::get_mut(&mut fixture.handler).unwrap();
    *handler = handler
        .clone()
        .with_config_review_admission(Arc::new(AnyReviewer));
    let error = try_plan(&fixture).await.unwrap_err();
    assert_eq!(error.code, "module_review_unavailable");
    fixture.stop().await;
}

struct AnyReviewer;
impl crate::config_gate::ReviewAdmission for AnyReviewer {
    fn check(&self, _: &crate::registry::ModuleRegistration) -> std::result::Result<(), GateError> {
        Ok(())
    }
}

/// The plan's yes counts for what the plan showed, whatever starts, stops or
/// changes before it's applied.
#[tokio::test]
async fn config_waiting_module_that_starts_before_the_apply_gets_nothing_approved() {
    let mut fixture = rig().await;
    change(&fixture, "a", "{\"limit\":2}");
    change(&fixture, "b", "{\"limit\":5}");
    let view = plan(&fixture).await;
    runs(&mut fixture, "b", true);
    change(&fixture, "b", "{\"limit\":6}");
    approve(&fixture, &view).unwrap();
    assert_eq!(approved(&fixture, "a").0, 2);
    assert_eq!(approved(&fixture, "b"), (json!(1), "{}".into()));
    assert_eq!(changed_modules(&plan(&fixture).await), ["b"]);
    fixture.stop().await;
}

#[tokio::test]
async fn config_module_that_stops_before_the_apply_gets_only_what_it_reviewed() {
    let mut fixture = rig().await;
    change(&fixture, "a", "{\"limit\":2}");
    let view = plan(&fixture).await;
    runs(&mut fixture, "a", false);
    change(&fixture, "a", "{\"limit\":3}");
    let error = approve(&fixture, &view).unwrap_err();
    assert_eq!(error.code, "config_changed_since_review");
    assert_eq!(approved(&fixture, "a").0, 1);
    let left_out = plan(&fixture).await;
    assert_eq!(left_out.waiting_modules[0].module_id, "a");
    assert!(left_out.nothing_to_approve);

    runs(&mut fixture, "a", true);
    let view = plan(&fixture).await;
    runs(&mut fixture, "a", false);
    approve(&fixture, &view).unwrap();
    assert_eq!(approved(&fixture, "a").0, 3, "this is what it reviewed");
    fixture.stop().await;
}

/// The entry in `subc.jsonc` is approved without the module's own review. Its
/// settings aren't.
#[tokio::test]
async fn config_waiting_module_can_get_its_entry_approved_without_its_settings() {
    let fixture = rig().await;
    let path = fixture.scratch.0.join("subc.jsonc");
    let mut daemon: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    daemon["modules"]["b"]["args"] = json!(["--quiet"]);
    std::fs::write(&path, daemon.to_string()).unwrap();
    change(&fixture, "b", "{\"limit\":5}");
    let view = plan(&fixture).await;
    let entries = &view.plan.changeset.launch_manifests;
    assert_eq!(entries.keys().collect::<Vec<_>>(), ["b"]);
    assert!(changed_modules(&view).is_empty());
    assert_eq!(view.waiting_modules[0].files, [file(&fixture, "b")]);
    assert!(!view.nothing_to_approve);
    approve(&fixture, &view).unwrap();
    assert_eq!(approved(&fixture, "b"), (json!(1), "{}".into()));
    assert_eq!(pending(&fixture).await, 1);
    fixture.stop().await;
}

/// The connection of a module ends while the service waits for its answer.
#[tokio::test]
async fn config_waiting_module_can_stop_while_it_is_asked() {
    const B: ConnectionId = ConnectionId::new(21);
    let mut fixture = rig().await;
    let handler = Arc::get_mut(&mut fixture.handler).unwrap();
    *handler = handler
        .clone()
        .with_config_review_admission(Arc::new(AnyReviewer));
    fixture
        .handler
        .registry
        .register_with_control_ops(
            subc_protocol::manifest::ModuleManifest::builder("b", "1.0.0").build(),
            subc_protocol::PROTOCOL_VERSION,
            B,
            vec!["config.review".into()],
        )
        .unwrap();
    let (sender, mut asked) = mpsc::channel(8);
    fixture
        .handler
        .forwarding
        .register_module_connection(
            B,
            "b".into(),
            subc_protocol::PROTOCOL_VERSION,
            subc_protocol::manifest::Concurrency::ModuleManaged,
            crate::FrameSink::new(sender),
        )
        .unwrap();
    change(&fixture, "a", "{\"limit\":2}");
    change(&fixture, "b", "{\"limit\":5}");
    let stops = async {
        asked.recv().await.expect("b is asked");
        fixture.handler.cleanup_connection(B).unwrap();
    };
    let (view, ()) = tokio::join!(plan(&fixture), stops);
    assert_eq!(changed_modules(&view), ["a"]);
    assert_eq!(view.waiting_modules[0].module_id, "b");
    fixture.stop().await;
}

/// Whoever can't get a module started must still be able to turn protection off.
#[tokio::test]
async fn config_protection_can_be_turned_off_while_a_module_is_off_or_refuses() {
    for case in ["off", "off and changed", "refuses"] {
        let fixture = rig().await;
        match case {
            "off" => {}
            "off and changed" => change(&fixture, "b", "{\"limit\":5}"),
            "refuses" => {
                change(&fixture, "a", "{\"limit\":2}");
                let refuse = &fixture.handler.config_review_test_refuse;
                refuse.lock().unwrap().insert("a".into());
            }
            _ => unreachable!(),
        }
        let view = match ask(&fixture, ConfigControlRequest::Unstamp {}).await {
            Ok(ConfigControlResponse::Unstamp { view }) => view,
            other => panic!("{case}: {other:?}"),
        };
        approve(&fixture, &view).unwrap();
        let status = fixture.owner.polled_status().unwrap();
        assert_eq!(status.state, "unstamped", "{case}");
        fixture.stop().await;
    }
}
