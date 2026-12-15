use super::*;
use crate::operator_confirm::{OperatorLimits, OperatorProvider, OperatorWithdraw, ProviderResult};
use crate::{ControlHandler, Registry, SupervisorHandle};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use subc_control::config::{ConfigControlRequest, ConfigPlanView};

const CLIENT: ConnectionId = ConnectionId::new(73);

struct CountPresence {
    ready: bool,
    calls: AtomicUsize,
}

impl OperatorProvider for CountPresence {
    fn config_gate_ready(&self) -> bool {
        self.ready
    }

    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        ProviderResult::Declined
    }

    fn prompt_gate(
        &self,
        text: &str,
        withdraw: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.prompt(text, withdraw)
    }
}

fn fixture() -> (Rig, Arc<RuntimeOwner>) {
    let mut rig = Rig::new();
    rig.write_native_program("sleep");
    rig.declaration.schema["properties"] = json!({
        "limit": {"type":"integer", "description":"Limit", "default":20, "x-ck-bound":"raise_only"},
        "unbounded": {"type":"integer", "description":"No bound", "default":0}
    });
    std::fs::write(
        rig.path.join("cortexkit/a.jsonc"),
        br#"{"limit":10,"unbounded":1}"#,
    )
    .unwrap();
    let owner = Arc::new(rig.owner("tightening-approval"));
    rig.declare(&owner, 10);
    let stamp = rig.stamp(&owner);
    activate(&owner, stamp);
    owner.set_os_prompt_policy_for_tests();
    (rig, owner)
}

fn activate(owner: &RuntimeOwner, generation: u64) {
    let mut state = owner.lock().unwrap();
    let tuple = crate::config_store::Tuple {
        module: "a".into(),
        project: None,
    };
    state
        .store
        .record_delivery(&tuple, generation, true)
        .unwrap();
    let body = state.store.body().unwrap();
    let (_, version) = body
        .versions
        .iter()
        .find(|(target, _)| target == &tuple)
        .unwrap();
    assert_eq!(version.active, Some(generation));
}

fn plan(owner: &RuntimeOwner, generation: u64, edits: &[serde_json::Value]) -> ConfigPlanView {
    let prepared = if edits.is_empty() {
        owner.prepare(PlanKind::Change)
    } else {
        owner.prepare_edits(
            BTreeMap::from([("a".into(), generation)]),
            edits
                .iter()
                .cloned()
                .map(|edit| serde_json::from_value(edit).unwrap())
                .collect(),
        )
    }
    .unwrap();
    let captured = &prepared.candidate.modules["a"];
    let fields = crate::config_gate::review::expected_fields(
        "a",
        &captured.schema,
        prepared.bases.get("a"),
        prepared.base_schemas.get("a"),
        &captured.view,
    )
    .unwrap();
    let view = owner
        .finish_plan(prepared, |old, new| {
            let mut changeset = daemon_review(old, new)?;
            changeset.fields.extend(fields.into_values());
            Ok(changeset)
        })
        .unwrap();
    assert!(view.refusals.is_empty());
    owner.desktop_view_delivered(CLIENT, &view).unwrap();
    view
}

fn set(path: &str, value: u64) -> serde_json::Value {
    json!({"module_id":"a", "layer":"user", "path":path, "set":value})
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn local_fleet_override_tightening_requires_an_existing_user_key() {
    use crate::config_gate::fleet::{subject::FleetValue, test_support};
    use subc_protocol::fleet_settings::FleetRecordState;

    let mut rig = Rig::new();
    rig.write_native_program("sleep");
    rig.declaration.schema["properties"] = json!({
        "limit": {"type":"integer", "description":"Limit", "x-ck-required":false,
            "x-ck-bound":"lower_only", "x-ck-fleet":true}
    });
    std::fs::write(rig.path.join("cortexkit/a.jsonc"), b"{}").unwrap();
    let owner = Arc::new(rig.owner("fleet-tightening-approval"));
    rig.declare(&owner, 10);
    let stamp = rig.stamp(&owner);
    activate(&owner, stamp);
    owner.set_os_prompt_policy_for_tests();

    let device = test_support::TestDevice::new(1);
    let (record, payload) = test_support::setting(
        "a",
        "/limit",
        &FleetValue::Set(json!(100)),
        1,
        None,
        &test_support::id('a'),
    );
    let delivered = owner
        .fleet_deliver(
            Some(test_support::MACHINE),
            test_support::request(
                vec![device.row(1, None)],
                vec![device.sign(&record, &payload)],
            ),
        )
        .unwrap();
    assert_eq!(delivered.results[0].state, FleetRecordState::Applied);
    let generation = owner.history().unwrap().0.last().unwrap().id;
    activate(&owner, generation);

    let first = plan(&owner, generation, &[set("/limit", 75)]);
    let [field] = first.plan.changeset.fields.as_slice() else {
        panic!("expected one field: {first:?}");
    };
    assert_eq!(field.old_source, subc_config::Layer::Fleet);
    assert_eq!(field.new_source, subc_config::Layer::User);
    assert_desktop_prompts(&rig, owner.clone(), first, 2).await;

    let higher = plan(&owner, generation, &[set("/limit", 125)]);
    let mut facts = Rig::facts();
    facts.connection = CLIENT.get();
    let challenge = owner.begin_approval(&higher.digest, &facts).unwrap();
    let generation = owner
        .finish_approval(
            challenge.attempt(),
            &facts,
            ApprovalReply::Presence(crate::config_gate::PresenceDecision::InteractiveApproval),
            2,
        )
        .unwrap();
    activate(&owner, generation);

    // Lower than the existing local value, but still higher than the fleet value.
    let tighter = plan(&owner, generation, &[set("/limit", 110)]);
    assert!(tighter.tightening_only);
    let remove = plan(
        &owner,
        generation,
        &[json!({"module_id":"a", "layer":"user", "path":"/limit", "remove":true})],
    );
    assert_desktop_prompts(&rig, owner, remove, 3).await;
}

fn apply_handler(rig: &Rig, owner: Arc<RuntimeOwner>) -> ControlHandler {
    let registry = Arc::new(Registry::default());
    let handle = SupervisorHandle::new();
    let supervisor =
        crate::supervise::Supervisor::new_for_test(registry.clone(), Default::default())
            .with_handle(handle.clone());
    ControlHandler::new(registry)
        .with_supervisor(handle)
        .with_supervisor_rescan(supervisor, rig.path.join("subc.jsonc"), None)
        .with_config_runtime(owner)
}

#[cfg(target_os = "linux")]
async fn apply(
    rig: &Rig,
    owner: Arc<RuntimeOwner>,
    view: &ConfigPlanView,
    stamped: bool,
    ready: bool,
) -> (serde_json::Value, usize) {
    let handler = apply_handler(rig, owner);
    handler.record_config_desktop_for_test(CLIENT, stamped);
    apply_from(&handler, view, ready).await
}

async fn apply_from(
    handler: &ControlHandler,
    view: &ConfigPlanView,
    ready: bool,
) -> (serde_json::Value, usize) {
    let presence = Arc::new(CountPresence {
        ready,
        calls: AtomicUsize::new(0),
    });
    handler
        .forwarding()
        .operator_confirms()
        .configure(presence.clone(), OperatorLimits::default());
    let (sender, _receiver) = tokio::sync::mpsc::channel(8);
    let ctx = crate::RouteCtx {
        connection_id: CLIENT,
        egress: crate::FrameSink::new(sender),
    };
    let request = subc_protocol::Frame::build(
        subc_protocol::FrameType::Request,
        subc_protocol::Flags::new(false, subc_protocol::Priority::Passive, false),
        0,
        0,
        91,
        serde_json::to_vec(&ConfigControlRequest::Apply {
            digest: view.digest.clone(),
        })
        .unwrap(),
    )
    .unwrap();
    let replies = handler.handle_control_frame(&ctx, request).await.unwrap();
    assert_eq!(replies.len(), 1);
    (
        serde_json::from_slice(&replies[0].body).unwrap(),
        presence.calls.load(Ordering::SeqCst),
    )
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn large_attested_desktop_applies_tightening_without_prompt() {
    use crate::operator_apps::{
        add_large_sealed_resource_for_test, TestOperatorAppPolicy, COMPILED_APP,
    };
    use subc_os::local_peer::fixture::SignedAppFixture;

    let (rig, owner) = fixture();
    let view = plan(&owner, 1, &[set("/limit", 12)]);
    assert!(view.tightening_only);

    let identifier = COMPILED_APP.macos_bundle_id;
    let bundle = SignedAppFixture::new(
        &rig.path.join("desktop"),
        identifier,
        Some("1.2.10"),
        true,
        None,
    );
    add_large_sealed_resource_for_test(&bundle, identifier);
    let mut process = bundle.launch();
    let (_socket, peer) = process.connect();
    let handler =
        apply_handler(&rig, owner.clone()).with_test_operator_app_policy(TestOperatorAppPolicy {
            macos_enabled: true,
            windows_enabled: false,
            linux_enabled: false,
            app: "desktop-fixture",
            // Only the test signing requirement and release floor are substituted.
            requirement: "identifier \"io.cortexkit.alfonso.desktop\"",
            floor: semver::Version::new(1, 2, 10),
            windows_path: None,
            linux_path: None,
            windows_breakaway: true,
            linux_force_direct: false,
        });
    handler
        .record_signed_config_desktop_for_test(CLIENT, peer)
        .await;

    let (reply, calls) = apply_from(&handler, &view, true).await;
    assert_eq!(calls, 0, "{reply}");
    assert_eq!(reply["generation"], 2, "{reply}");
    let history = owner.history().unwrap().0;
    assert_eq!(
        history[1].approval_channel,
        subc_config::ApprovalChannel::AttestedDesktop
    );
    assert_eq!(
        history[1].presence_skipped.as_deref(),
        Some("tightening_only")
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn stamped_desktop_tightening_applies_without_presence_even_when_provider_unavailable() {
    for ready in [true, false] {
        let (rig, owner) = fixture();
        let view = plan(&owner, 1, &[set("/limit", 12)]);
        let (reply, calls) = apply(&rig, owner.clone(), &view, true, ready).await;
        assert_eq!(calls, 0, "{reply}");
        assert_eq!(reply["generation"], 2, "{reply}");
        assert!(view.tightening_only);
        let saved = std::fs::read(rig.path.join("cortexkit/a.jsonc")).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&saved).unwrap()["limit"],
            12
        );
        let history = owner.history().unwrap().0;
        assert_eq!(
            history[1].approval_channel,
            subc_config::ApprovalChannel::AttestedDesktop
        );
        assert_eq!(
            history[1].presence_skipped.as_deref(),
            Some("tightening_only")
        );
        let status = owner.status().unwrap();
        let approval = status
            .approval_channels
            .iter()
            .find(|row| row.generation == 2)
            .unwrap();
        assert_eq!(
            approval.presence_skipped.as_deref(),
            Some("tightening_only")
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn unstamped_route_prompts_for_the_same_tightening_plan() {
    let (rig, owner) = fixture();
    let view = plan(&owner, 1, &[set("/limit", 12)]);
    assert!(view.tightening_only);
    let (reply, calls) = apply(&rig, owner.clone(), &view, false, true).await;
    assert_eq!(calls, 1, "{reply}");
    assert_eq!(owner.history().unwrap().0.len(), 1);
}

#[cfg(target_os = "linux")]
async fn assert_desktop_prompts(
    rig: &Rig,
    owner: Arc<RuntimeOwner>,
    view: ConfigPlanView,
    generations: usize,
) {
    assert!(!view.tightening_only);
    let (reply, calls) = apply(rig, owner.clone(), &view, true, true).await;
    assert_eq!(calls, 1, "{reply}");
    assert_eq!(owner.history().unwrap().0.len(), generations);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn mixed_bounded_and_unbounded_changes_prompt() {
    let (rig, owner) = fixture();
    let view = plan(&owner, 1, &[set("/limit", 12), set("/unbounded", 2)]);
    assert_desktop_prompts(&rig, owner, view, 1).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn change_against_bound_prompts() {
    let (rig, owner) = fixture();
    let view = plan(&owner, 1, &[set("/limit", 9)]);
    assert_desktop_prompts(&rig, owner, view, 1).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn removing_key_prompts_even_when_default_tightens() {
    let (rig, owner) = fixture();
    let view = plan(
        &owner,
        1,
        &[json!({"module_id":"a", "layer":"user", "path":"/limit", "remove":true})],
    );
    assert_desktop_prompts(&rig, owner, view, 1).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn changing_program_bytes_prompts() {
    let (rig, owner) = fixture();
    std::fs::write(rig.path.join("program"), b"new program").unwrap();
    let view = plan(&owner, 1, &[]);
    assert!(!view.plan.changeset.launch_manifests.is_empty());
    assert_desktop_prompts(&rig, owner, view, 1).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn approved_tightening_that_loosens_active_settings_prompts() {
    let (rig, owner) = fixture();
    let relaxed = plan(&owner, 1, &[set("/limit", 5)]);
    let mut facts = Rig::facts();
    facts.connection = CLIENT.get();
    let challenge = owner.begin_approval(&relaxed.digest, &facts).unwrap();
    assert_eq!(
        owner
            .finish_approval(
                challenge.attempt(),
                &facts,
                ApprovalReply::Presence(crate::config_gate::PresenceDecision::InteractiveApproval),
                2,
            )
            .unwrap(),
        2
    );
    let view = plan(&owner, 2, &[set("/limit", 7)]);
    assert_desktop_prompts(&rig, owner, view, 2).await;
}
