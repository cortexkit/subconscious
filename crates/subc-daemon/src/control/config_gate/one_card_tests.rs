//! One card for everything that waits, and how long it stays.

use super::*;
use crate::operator_confirm::{OperatorLimits, OperatorProvider, OperatorWithdraw, ProviderResult};
use subc_config::RecordedValue;
use subc_protocol::consent::{CONSENT_STRICT_V1, CONSENT_V1, CONSENT_WAITS_V1};
use subc_protocol::error_codes;

const A: &str = "a.jsonc";
const B: &str = "b.jsonc";
const OWN: &str = "daemon.jsonc";
/// Longer than two rounds of the worker's longest wait, the five minutes after
/// which it asks a device again. A card that hasn't come by then never comes.
/// The time is simulated, but the worker reads the files every two seconds of
/// it, so a longer wait makes the tests slow.
pub(super) const NOTHING_COMES: Duration = Duration::from_secs(660);
/// The service forgets a plan that nobody used for an hour.
const LONGER_THAN_AN_UNUSED_PLAN: Duration = Duration::from_secs(62 * 60);

pub(super) fn limit() -> serde_json::Value {
    json!({
        "limit":{"type":"integer","description":"Limit","default":1},
        "other":{"type":"integer","description":"Other","default":1}
    })
}

pub(super) fn register_surface(fixture: &Fixture, ops: &[&str]) {
    let mut manifest =
        subc_protocol::manifest::ModuleManifest::builder("callosum", "1.0.0").build();
    manifest.ready = Some(true);
    fixture
        .handler
        .registry
        .register_unpublished_verified_with_control_ops(
            manifest,
            subc_protocol::PROTOCOL_VERSION,
            PHONE,
            ops.iter().map(|op| (*op).to_owned()).collect(),
            true,
        )
        .unwrap();
    fixture
        .handler
        .registry
        .publish_registration(PHONE)
        .unwrap();
}

/// A fixture whose modules accept every change, with a surface that keeps cards
/// or one that doesn't.
async fn rig(keeps_cards: bool) -> Fixture {
    let mut fixture = Fixture::build_with_extra_settings(false, false, Some(limit())).await;
    std::fs::write(path(&fixture, A), b"{\"limit\":1}").unwrap();
    let handler = Arc::get_mut(&mut fixture.handler).unwrap();
    for module in ["a", "b"] {
        handler.config_review_test_replies.insert(
            module.into(),
            subc_protocol::config::ConfigReviewReply::new(vec![], vec![]),
        );
    }
    if keeps_cards {
        fixture
            .handler
            .registry
            .deregister_connection(PHONE)
            .unwrap();
        register_surface(&fixture, &[CONSENT_V1, CONSENT_WAITS_V1, CONSENT_STRICT_V1]);
    }
    fixture
}

fn path(fixture: &Fixture, name: &str) -> std::path::PathBuf {
    fixture.scratch.0.join("cortexkit").join(name)
}

fn write(fixture: &Fixture, name: &str, text: &str) {
    std::fs::write(path(fixture, name), text).unwrap();
}

fn read(fixture: &Fixture, name: &str) -> String {
    std::fs::read_to_string(path(fixture, name)).unwrap()
}

pub(super) async fn next_frame(fixture: &mut Fixture, limit: Duration) -> Option<Frame> {
    let mut outbound = tokio::time::timeout(limit, fixture.frames.recv())
        .await
        .ok()??;
    if let Some(flushed) = outbound.flushed.take() {
        let _ = flushed.send(());
    }
    Some(outbound.frame)
}

pub(super) async fn next_card(fixture: &mut Fixture, limit: Duration) -> (u64, ConsentRequest) {
    let frame = next_frame(fixture, limit).await.expect("a card must come");
    assert_eq!(frame.header.ty, FrameType::Request);
    (
        frame.header.corr,
        serde_json::from_slice(&frame.body).unwrap(),
    )
}

pub(super) fn modules(card: &ConsentRequest) -> Vec<&str> {
    let mut modules: Vec<_> = card
        .plan
        .changeset
        .fields
        .iter()
        .map(|field| field.module_id.as_str())
        .collect();
    modules.sort_unstable();
    modules.dedup();
    modules
}

pub(super) fn reply(
    fixture: &Fixture,
    corr: u64,
    card: &ConsentRequest,
    decision: ConsentDecision,
) {
    let body = serde_json::to_vec(&ConsentResponse::new(card, decision)).unwrap();
    let frame = Frame::build(FrameType::Response, control_flags(), 0, 0, corr, body).unwrap();
    // The answer to a request that ended is dropped, not refused.
    let _ = fixture.handler.handle_module_relay_response(PHONE, frame);
}

/// Start the worker with the files as they are, and wait until it knows them.
async fn start(fixture: &Fixture) -> tokio::task::JoinHandle<()> {
    tokio::time::pause();
    let worker = fixture.handler.spawn_pending_settings_worker().unwrap();
    tokio::time::sleep(Duration::from_secs(40)).await;
    worker
}

async fn stop(fixture: Fixture, worker: tokio::task::JoinHandle<()>) {
    worker.abort();
    let _ = worker.await;
    tokio::time::resume();
    fixture.stop().await;
}

pub(super) async fn wait_for(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(limit, async {
        let mut poll = tokio::time::interval(Duration::from_millis(500));
        while !done() {
            poll.tick().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}"));
}

fn reason(fixture: &Fixture) -> Option<String> {
    fixture.owner.pending_settings_card_reason().unwrap()
}

#[tokio::test]
async fn config_one_card_holds_three_files_changed_ten_seconds_apart() {
    let mut fixture = rig(true).await;
    let worker = start(&fixture).await;
    let started = Instant::now();
    write(&fixture, A, "{\"limit\":2}");
    tokio::time::sleep(Duration::from_secs(10)).await;
    write(&fixture, B, "{\"limit\":2}");
    tokio::time::sleep(Duration::from_secs(10)).await;
    write(&fixture, OWN, "{\"confirm_module_control\":true}");
    let (_, card) = next_card(&mut fixture, Duration::from_secs(60)).await;
    assert_eq!(modules(&card), ["a", "b", "daemon"]);
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_secs(50) && waited < Duration::from_secs(60),
        "30 seconds after the last change, not {waited:?}"
    );
    assert!(card.waits);
    assert!(card.replaces.is_none());
    let view = fixture.owner.plan_get(&card.plan_digest).unwrap();
    assert!(view.settings_file_change.is_some());
    assert!(view.settings_first_changed_ms.unwrap() <= view.settings_last_changed_ms.unwrap());
    assert!(
        next_frame(&mut fixture, NOTHING_COMES).await.is_none(),
        "one card"
    );
    stop(fixture, worker).await;
}

#[tokio::test]
async fn config_one_card_leaves_out_an_invalid_file() {
    let mut fixture = rig(true).await;
    let worker = start(&fixture).await;
    write(&fixture, A, "{\"limit\":2}");
    write(&fixture, B, "{\"limit\":\"many\"}");
    write(&fixture, OWN, "{\"confirm_module_control\":true}");
    let (_, card) = next_card(&mut fixture, Duration::from_secs(60)).await;
    assert_eq!(modules(&card), ["a", "daemon"]);
    let errors = fixture.owner.polled_status().unwrap().file_errors;
    assert!(errors.iter().any(|row| row.module_id == "b"), "{errors:?}");
    stop(fixture, worker).await;
}

#[tokio::test]
async fn config_one_card_a_change_in_another_file_replaces_it_after_two_quiet_minutes() {
    let mut fixture = rig(true).await;
    let worker = start(&fixture).await;
    write(&fixture, A, "{\"limit\":2}");
    let (first_corr, first) = next_card(&mut fixture, Duration::from_secs(60)).await;
    write(&fixture, B, "{\"limit\":2}");
    assert!(
        next_frame(&mut fixture, Duration::from_secs(115))
            .await
            .is_none(),
        "the open card stays as it is"
    );
    assert_eq!(
        fixture.owner.pending_settings_card().unwrap(),
        Some(first.plan_digest.clone())
    );
    // No CANCEL comes first: the surface exchanges the cards.
    let (corr, second) = next_card(&mut fixture, Duration::from_secs(30)).await;
    assert_eq!(modules(&second), ["a", "b"]);
    assert_eq!(second.replaces, Some(first.plan_digest.clone()));
    assert_ne!(second.plan_digest, first.plan_digest);

    // A yes for the earlier card approves nothing, neither from the phone nor
    // with its digest from another program.
    let base = fixture.owner.polled_status().unwrap().base_revision;
    reply(&fixture, first_corr, &first, ConsentDecision::Approved);
    reply(&fixture, corr, &first, ConsentDecision::Approved);
    fixture.plan.digest = first.plan_digest.clone();
    let refused = fixture.apply().await.unwrap().unwrap_err();
    assert_eq!(refused.code, "plan_unknown");
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(
        fixture.owner.polled_status().unwrap().base_revision,
        base,
        "nothing was approved"
    );
    stop(fixture, worker).await;
}

#[tokio::test]
async fn config_one_card_a_file_that_keeps_changing_gets_fewer_cards() {
    let mut fixture = rig(true).await;
    let worker = start(&fixture).await;
    let mut limit = 1;
    let mut change = |fixture: &Fixture| {
        limit += 1;
        write(fixture, A, &format!("{{\"limit\":{limit}}}"));
    };
    change(&fixture);
    for _ in 0..3 {
        next_card(&mut fixture, Duration::from_secs(60)).await;
        change(&fixture);
        let taken_back = next_frame(&mut fixture, Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(taken_back.header.ty, FrameType::Cancel);
    }
    for _ in 0..(12 * 60 / 5) {
        change(&fixture);
        assert!(
            next_frame(&mut fixture, Duration::from_secs(5))
                .await
                .is_none(),
            "only three cards while the file keeps changing"
        );
    }
    let early = next_frame(&mut fixture, Duration::from_secs(9 * 60)).await;
    assert!(
        early.is_none(),
        "the fourth card within an hour waits: {:?}",
        early.map(|frame| (frame.header.ty, String::from_utf8(frame.body)))
    );
    let (_, card) = next_card(&mut fixture, Duration::from_secs(2 * 60)).await;
    assert_eq!(modules(&card), ["a"]);
    stop(fixture, worker).await;
}

/// Everybody who is asked at this computer gives this answer.
struct AnswersHere(ProviderResult);

impl OperatorProvider for AnswersHere {
    fn config_gate_ready(&self) -> bool {
        true
    }

    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.0.clone()
    }

    fn prompt_gate(
        &self,
        text: &str,
        withdraw: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.prompt(text, withdraw)
    }
}

/// `ck config apply` at this computer for the change that is on the card.
async fn apply_here(
    fixture: &mut Fixture,
    card: &ConsentRequest,
    answer: ProviderResult,
) -> std::result::Result<ConfigControlResponse, GateError> {
    fixture.owner.set_os_prompt_policy_for_tests();
    fixture
        .handler
        .forwarding
        .operator_confirms()
        .configure(Arc::new(AnswersHere(answer)), OperatorLimits::default());
    fixture.plan = fixture.owner.plan_get(&card.plan_digest).unwrap();
    fixture.apply().await.unwrap()
}

#[tokio::test]
async fn config_one_card_declined_here_goes_away_without_changing_the_file() {
    let mut fixture = rig(true).await;
    let worker = start(&fixture).await;
    write(&fixture, A, "{\"limit\":2}");
    let (corr, card) = next_card(&mut fixture, Duration::from_secs(60)).await;
    let refused = apply_here(&mut fixture, &card, ProviderResult::Declined)
        .await
        .unwrap_err();
    assert_eq!(refused.code, "approval_declined");
    assert_eq!(
        read(&fixture, A),
        "{\"limit\":2}",
        "only a no on the card puts the file back"
    );
    let taken_down = next_frame(&mut fixture, Duration::from_secs(20))
        .await
        .expect("a terminal no takes down the card");
    assert_eq!(taken_down.header.ty, FrameType::Cancel);
    assert_eq!(taken_down.header.corr, corr);
    assert_eq!(waiting_changes(&fixture).await, 1);
    assert!(next_frame(&mut fixture, NOTHING_COMES).await.is_none());

    write(&fixture, B, "{\"limit\":3}");
    let (other_corr, other) = next_card(&mut fixture, Duration::from_secs(60)).await;
    assert_eq!(
        modules(&other),
        ["b"],
        "only the plan's files were declined"
    );
    reply(&fixture, other_corr, &other, ConsentDecision::Declined);
    assert!(next_frame(&mut fixture, NOTHING_COMES).await.is_none());

    apply_here(&mut fixture, &card, ProviderResult::Approved)
        .await
        .unwrap();
    let approved = fixture.owner.approved_snapshot().unwrap();
    assert_eq!(approved.modules["a"].effective["limit"], 2);
    write(&fixture, A, "{\"limit\":4}");
    let (_, updated) = next_card(&mut fixture, Duration::from_secs(60)).await;
    assert_eq!(modules(&updated), ["a"]);
    stop(fixture, worker).await;
}

#[tokio::test]
async fn config_one_card_unanswered_here_retries_the_card() {
    for reason in ["timeout", "not_authenticated"] {
        let mut fixture = rig(true).await;
        let worker = start(&fixture).await;
        write(&fixture, A, "{\"limit\":2}");
        let (_, card) = next_card(&mut fixture, Duration::from_secs(60)).await;
        apply_here(
            &mut fixture,
            &card,
            ProviderResult::ProviderError { reason },
        )
        .await
        .unwrap_err();
        let (_, again) = next_card(&mut fixture, Duration::from_secs(60)).await;
        assert_eq!(again.plan_digest, card.plan_digest);
        stop(fixture, worker).await;
    }
}

#[tokio::test]
async fn config_one_card_replacement_applies_with_one_yes() {
    let mut fixture = rig(true).await;
    let worker = start(&fixture).await;
    write(&fixture, A, "{\"limit\":2}");
    let (first_corr, first) = next_card(&mut fixture, Duration::from_secs(60)).await;
    write(&fixture, B, "{\"limit\":2}");
    let (corr, second) = next_card(&mut fixture, Duration::from_secs(140)).await;
    reply(&fixture, first_corr, &first, ConsentDecision::Expired);
    let base = fixture.owner.polled_status().unwrap().base_revision;
    reply(&fixture, corr, &second, ConsentDecision::Approved);
    let owner = fixture.owner.clone();
    wait_for("the yes must be applied", Duration::from_secs(60), || {
        owner.polled_status().unwrap().base_revision > base
    })
    .await;
    assert!(
        next_frame(&mut fixture, NOTHING_COMES).await.is_none(),
        "nobody is asked again about the same changes"
    );
    stop(fixture, worker).await;
}

/// The same as `config.plan` does: the others go on without the module that
/// doesn't run, and it gets its turn once it runs.
#[tokio::test]
async fn config_one_card_comes_without_the_module_that_is_off() {
    let mut fixture = rig(true).await;
    Arc::get_mut(&mut fixture.handler)
        .unwrap()
        .config_review_test_replies
        .remove("b");
    let worker = start(&fixture).await;
    write(&fixture, A, "{\"limit\":2}");
    write(&fixture, B, "{\"limit\":3}");
    let (corr, card) = next_card(&mut fixture, Duration::from_secs(300)).await;
    assert_eq!(modules(&card), ["a"]);
    let base = fixture.owner.polled_status().unwrap().base_revision;
    reply(&fixture, corr, &card, ConsentDecision::Approved);
    let owner = fixture.owner.clone();
    wait_for("the yes must count", Duration::from_secs(60), || {
        owner.polled_status().unwrap().base_revision > base
    })
    .await;
    assert!(
        next_frame(&mut fixture, NOTHING_COMES).await.is_none(),
        "no card for a module that can't look at it"
    );
    let approved = fixture.owner.approved_snapshot().unwrap();
    assert_eq!(approved.modules["b"].effective["limit"], 1);
    assert_eq!(read(&fixture, B), "{\"limit\":3}");
    stop(fixture, worker).await;
}

async fn waiting_changes(fixture: &Fixture) -> u64 {
    let snapshot = fixture.owner.observed_snapshot().unwrap();
    let status = fixture.owner.polled_status_from(snapshot).await.unwrap();
    status.pending_proposals
}

#[tokio::test]
async fn config_one_card_goes_and_nothing_waits_when_the_file_is_put_back() {
    let mut fixture = rig(true).await;
    let worker = start(&fixture).await;
    assert_eq!(waiting_changes(&fixture).await, 0);
    let approved = read(&fixture, A);
    write(&fixture, A, "{\"limit\":2}");
    let (corr, _) = next_card(&mut fixture, Duration::from_secs(60)).await;
    // `ck config plan` records the change in the store.
    fixture
        .owner
        .prepare_capture(crate::config_gate::PlanKind::Change)
        .await
        .unwrap();
    assert_eq!(waiting_changes(&fixture).await, 1);

    write(&fixture, A, &approved);
    let cancel = next_frame(&mut fixture, Duration::from_secs(5))
        .await
        .expect("the card goes at once");
    assert_eq!(cancel.header.ty, FrameType::Cancel);
    assert_eq!(cancel.header.corr, corr);
    assert_eq!(waiting_changes(&fixture).await, 0);
    assert!(next_frame(&mut fixture, NOTHING_COMES).await.is_none());
    assert_eq!(reason(&fixture), None);
    stop(fixture, worker).await;
}

#[tokio::test]
async fn config_one_card_a_no_keeps_a_later_change_in_another_file() {
    let mut fixture = rig(true).await;
    let worker = start(&fixture).await;
    write(&fixture, A, "{\"limit\":2}");
    let (corr, card) = next_card(&mut fixture, Duration::from_secs(60)).await;
    write(&fixture, B, "{\"limit\":3}");
    tokio::time::sleep(Duration::from_secs(5)).await;
    reply(&fixture, corr, &card, ConsentDecision::Declined);
    let (_, next) = next_card(&mut fixture, Duration::from_secs(120)).await;
    assert_eq!(read(&fixture, A), "{\"limit\":1}");
    assert_eq!(read(&fixture, B), "{\"limit\":3}");
    assert_eq!(modules(&next), ["b"], "A was answered");
    assert!(next.replaces.is_none(), "no card stands any more");
    stop(fixture, worker).await;
}

#[tokio::test]
async fn config_one_card_has_no_end_and_holds_up_nothing() {
    let mut fixture = rig(true).await;
    let worker = start(&fixture).await;
    write(&fixture, A, "{\"limit\":2}");
    let (corr, card) = next_card(&mut fixture, Duration::from_secs(60)).await;
    assert_eq!(
        card.note_code.as_deref(),
        Some(subc_protocol::consent::NOTE_RESTORES_THE_FILE)
    );
    assert!(card.note.is_none() && card.answers.is_empty());
    assert!(
        next_frame(&mut fixture, LONGER_THAN_AN_UNUSED_PLAN)
            .await
            .is_none(),
        "the card stays as it is"
    );
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    assert_eq!(
        fixture.owner.upgrade_blocker(),
        Ok(None),
        "an update of the service doesn't wait for the person"
    );
    let base = fixture.owner.polled_status().unwrap().base_revision;
    reply(&fixture, corr, &card, ConsentDecision::Approved);
    let owner = fixture.owner.clone();
    wait_for("the late yes must count", Duration::from_secs(60), || {
        owner.polled_status().unwrap().base_revision > base
    })
    .await;
    stop(fixture, worker).await;
}

#[tokio::test]
async fn config_one_card_stays_when_the_surface_is_drained() {
    let mut fixture = rig(true).await;
    let worker = start(&fixture).await;
    write(&fixture, A, "{\"limit\":2}");
    let (_, card) = next_card(&mut fixture, Duration::from_secs(60)).await;
    // The registration ends while the connection still carries frames.
    fixture
        .handler
        .registry
        .deregister_connection(PHONE)
        .unwrap();
    assert!(
        next_frame(&mut fixture, Duration::from_secs(600))
            .await
            .is_none(),
        "a request that merely ends must not take the card away"
    );
    assert_eq!(read(&fixture, A), "{\"limit\":2}");
    assert_eq!(
        reason(&fixture).as_deref(),
        Some("no approving device to send the card to")
    );
    register_surface(&fixture, &[CONSENT_V1, CONSENT_WAITS_V1, CONSENT_STRICT_V1]);
    let (_, again) = next_card(&mut fixture, Duration::from_secs(60)).await;
    assert_eq!(again.plan_digest, card.plan_digest);
    assert!(again.replaces.is_none());

    // Now the plan itself is over.
    write(&fixture, A, "{\"limit\":1}");
    let cancel = next_frame(&mut fixture, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(cancel.header.ty, FrameType::Cancel);
    stop(fixture, worker).await;
}

#[tokio::test]
async fn config_one_card_expired_is_not_a_no() {
    let mut fixture = rig(true).await;
    let worker = start(&fixture).await;
    write(&fixture, A, "{\"limit\":2}");
    let (corr, card) = next_card(&mut fixture, Duration::from_secs(60)).await;
    let ended = Instant::now();
    reply(&fixture, corr, &card, ConsentDecision::Expired);
    let (corr, again) = next_card(&mut fixture, Duration::from_secs(400)).await;
    assert!(ended.elapsed() >= Duration::from_secs(300));
    assert_eq!(again.plan_digest, card.plan_digest);
    assert_eq!(read(&fixture, A), "{\"limit\":2}");
    reply(
        &fixture,
        corr,
        &again,
        ConsentDecision::Unknown("later".into()),
    );
    let (_, again) = next_card(&mut fixture, Duration::from_secs(400)).await;
    assert_eq!(again.plan_digest, card.plan_digest);
    assert_eq!(read(&fixture, A), "{\"limit\":2}");
    stop(fixture, worker).await;
}

#[tokio::test]
async fn config_one_card_on_an_older_surface_ends_once_and_is_not_filed_again() {
    let mut fixture = rig(false).await;
    let worker = start(&fixture).await;
    write(&fixture, A, "{\"limit\":2}");
    let (_, card) = next_card(&mut fixture, Duration::from_secs(60)).await;
    assert!(!card.waits);
    let cancel = next_frame(&mut fixture, Duration::from_secs(301))
        .await
        .expect("the service ends the request before the surface does");
    assert_eq!(cancel.header.ty, FrameType::Cancel);
    assert!(next_frame(&mut fixture, NOTHING_COMES).await.is_none());
    assert_eq!(read(&fixture, A), "{\"limit\":2}");
    assert_eq!(
        reason(&fixture).as_deref(),
        Some("no approving device to send the card to")
    );
    fixture
        .handler
        .registry
        .deregister_connection(PHONE)
        .unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    register_surface(&fixture, &[CONSENT_V1, CONSENT_STRICT_V1]);
    let (_, again) = next_card(&mut fixture, Duration::from_secs(60)).await;
    assert_eq!(again.plan_digest, card.plan_digest);
    stop(fixture, worker).await;
}

#[tokio::test]
async fn config_one_card_too_large_for_the_surface_waits_for_this_computer() {
    let mut fixture = rig(true).await;
    let worker = start(&fixture).await;
    write(&fixture, A, "{\"limit\":2}");
    let (corr, _) = next_card(&mut fixture, Duration::from_secs(60)).await;
    fixture.reject(corr, error_codes::APPROVAL_PLAN_TOO_LARGE);
    assert!(next_frame(&mut fixture, NOTHING_COMES).await.is_none());
    assert_eq!(
        reason(&fixture).as_deref(),
        Some("approve this change in Alfonso on this computer")
    );
    let status = fixture.owner.polled_status().unwrap();
    assert_eq!(
        status.pending_settings_card_code.as_deref(),
        Some("only_this_computer")
    );
    assert_eq!(read(&fixture, A), "{\"limit\":2}");
    // It doesn't hold up a change in another file.
    write(&fixture, B, "{\"limit\":2}");
    let (_, card) = next_card(&mut fixture, Duration::from_secs(60)).await;
    assert_eq!(modules(&card), ["b"]);
    stop(fixture, worker).await;
}

#[tokio::test]
async fn config_one_card_too_large_together_goes_back_to_the_card_that_stands() {
    let mut fixture = rig(true).await;
    let worker = start(&fixture).await;
    write(&fixture, A, "{\"limit\":2}");
    let (_, first) = next_card(&mut fixture, Duration::from_secs(60)).await;
    write(&fixture, B, "{\"limit\":2}");
    let (corr, both) = next_card(&mut fixture, Duration::from_secs(140)).await;
    assert_eq!(modules(&both), ["a", "b"]);
    fixture.reject(corr, error_codes::APPROVAL_PLAN_TOO_LARGE);
    let (corr, again) = next_card(&mut fixture, Duration::from_secs(30)).await;
    assert_eq!(again.plan_digest, first.plan_digest);
    assert!(again.replaces.is_none());
    reply(&fixture, corr, &again, ConsentDecision::Approved);
    let (_, then) = next_card(&mut fixture, Duration::from_secs(120)).await;
    assert_eq!(modules(&then), ["b"], "B gets its own turn");
    stop(fixture, worker).await;
}

#[tokio::test]
async fn config_one_card_without_a_device_asks_again_every_five_minutes() {
    let mut fixture = rig(true).await;
    let worker = start(&fixture).await;
    write(&fixture, A, "{\"limit\":2}");
    let (corr, card) = next_card(&mut fixture, Duration::from_secs(60)).await;
    fixture.reject(corr, error_codes::APPROVAL_SURFACE_UNAVAILABLE);
    let refused = Instant::now();
    tokio::time::sleep(Duration::from_secs(10)).await;
    // Connected Devices runs, but nobody has paired a device. The person at this
    // computer is the only one who can answer.
    let (_, shown) = shown_here(&fixture).await.expect("the plan must stay");
    assert_eq!(shown.digest, card.plan_digest);
    let (_, again) = next_card(&mut fixture, Duration::from_secs(400)).await;
    assert!(refused.elapsed() >= Duration::from_secs(300));
    assert_eq!(again.plan_digest, card.plan_digest);
    stop(fixture, worker).await;
}

/// The one plan that the rows of the modules name, with those modules, as an app on
/// this computer finds it.
async fn shown_here(
    fixture: &Fixture,
) -> Option<(Vec<String>, subc_control::config::ConfigPlanView)> {
    let reply = fixture
        .owner
        .settings_modules(["a".to_owned(), "b".to_owned()].into())
        .unwrap();
    let ConfigControlResponse::Modules { modules, .. } = reply else {
        panic!("expected config.modules")
    };
    let rows: Vec<_> = modules
        .into_iter()
        .filter_map(|row| Some((row.module_id, row.pending_plan?)))
        .collect();
    let (_, digest) = rows.first()?;
    assert!(rows.iter().all(|(_, other)| other == digest), "{rows:?}");
    let view = fixture.owner.plan_get(digest).unwrap();
    Some((rows.into_iter().map(|(module, _)| module).collect(), view))
}

#[tokio::test]
async fn config_one_card_that_no_device_can_get_stays_for_this_computer() {
    let fixture = rig(true).await;
    fixture
        .handler
        .registry
        .deregister_connection(PHONE)
        .unwrap();
    let worker = start(&fixture).await;
    write(&fixture, A, "{\"limit\":2}");
    tokio::time::sleep(Duration::from_secs(40)).await;
    let (_, first) = shown_here(&fixture).await.expect("the change is shown");
    let files = &first.settings_file_change.as_ref().unwrap().files;
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, path(&fixture, A));
    assert!(first.settings_last_changed_ms.is_some());
    assert_eq!(
        reason(&fixture).as_deref(),
        Some("no approving device to send the card to")
    );

    // The next change joins it: there is one plan with everything that waits.
    write(&fixture, B, "{\"limit\":3}");
    tokio::time::sleep(Duration::from_secs(40)).await;
    let (_, both) = shown_here(&fixture).await.unwrap();
    assert_ne!(both.digest, first.digest);
    assert_eq!(both.settings_file_change.as_ref().unwrap().files.len(), 2);
    assert!(fixture.owner.plan_get(&first.digest).is_err());

    // A plan that somebody asks for, as `ck config plan` does, has no such words.
    // Whether it has another digest or this one, the rows go on naming the service's.
    let (tx, _rx) = mpsc::channel(1);
    let ctx = RouteCtx {
        connection_id: CALLER,
        egress: crate::FrameSink::new(tx),
    };
    let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, 42, Vec::new()).unwrap();
    let request = serde_json::from_value(json!({"op":"config.plan"})).unwrap();
    let reply = fixture
        .handler
        .execute_config_request(&ctx, &frame, fixture.owner.clone(), request)
        .await
        .unwrap();
    let ConfigControlResponse::Plan { view: asked } = reply else {
        panic!("expected config.plan")
    };
    tokio::time::sleep(Duration::from_secs(10)).await;
    let (_, still) = shown_here(&fixture).await.unwrap();
    assert_eq!(still.settings_file_change.as_ref().unwrap().files.len(), 2);
    assert!(fixture.owner.plan_get(&asked.digest).is_ok());

    // It waits as long as the change does.
    tokio::time::sleep(LONGER_THAN_AN_UNUSED_PLAN).await;
    tokio::time::sleep(LONGER_THAN_AN_UNUSED_PLAN).await;
    assert_eq!(shown_here(&fixture).await.unwrap().1.digest, both.digest);

    // An answer to something else changes what the files are compared with.
    set_here(&fixture, "b", "/other", 5).await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    let (_, renewed) = shown_here(&fixture).await.expect("still waits");
    assert_eq!(
        renewed.settings_file_change.as_ref().unwrap().files.len(),
        2
    );
    approve_here(&fixture, &renewed);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(shown_here(&fixture).await.is_none());
    let approved = fixture.owner.approved_snapshot().unwrap();
    assert_eq!(approved.modules["a"].effective["limit"], 2);
    assert_eq!(approved.modules["b"].effective["limit"], 3);

    // "Undo" puts the file back.
    let before = read(&fixture, B);
    write(&fixture, B, "{\"limit\":4,\"other\":5}");
    tokio::time::sleep(Duration::from_secs(40)).await;
    let (_, undo) = shown_here(&fixture).await.unwrap();
    let request = ConfigControlRequest::Revert {
        digest: undo.digest,
    };
    fixture
        .handler
        .execute_config_request(&ctx, &frame, fixture.owner.clone(), request)
        .await
        .unwrap();
    assert_eq!(read(&fixture, B), before);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(shown_here(&fixture).await.is_none());

    // Put back by hand, nothing waits.
    write(&fixture, B, "{\"limit\":4,\"other\":5}");
    tokio::time::sleep(Duration::from_secs(40)).await;
    assert!(shown_here(&fixture).await.is_some());
    write(&fixture, B, &before);
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(shown_here(&fixture).await.is_none());
    stop(fixture, worker).await;
}

/// Say yes at this computer.
pub(super) fn approve_here(fixture: &Fixture, view: &subc_control::config::ConfigPlanView) -> u64 {
    let facts = ApprovalFacts {
        connection: CALLER.get(),
        owner_uid: true,
        desktop_app: true,
        attested_operator_app: true,
        os_prompt_available: true,
        phone: None,
        caller: Default::default(),
    };
    let owner = &fixture.owner;
    owner.desktop_view_delivered(CALLER, view).unwrap();
    let challenge = owner.begin_approval(&view.digest, &facts).unwrap();
    owner
        .finish_approval(
            challenge.attempt(),
            &facts,
            ApprovalReply::Presence(crate::config_gate::PresenceDecision::InteractiveApproval),
            1,
        )
        .unwrap()
}

/// Change a setting on a settings page of this computer and approve it there.
async fn set_here(fixture: &Fixture, module: &str, setting: &str, value: u64) -> u64 {
    let base = fixture.owner.module_base_generation_for_test(module);
    let edit = serde_json::from_value(json!({
        "module_id": module, "layer": "user", "path": setting, "set": value
    }))
    .unwrap();
    let prepared = fixture
        .owner
        .prepare_control_edits([(module.to_owned(), base)].into(), vec![edit])
        .await
        .unwrap();
    let view = fixture
        .handler
        .review_config_plan(fixture.owner.clone(), prepared)
        .await
        .unwrap();
    assert!(view.refusals.is_empty(), "{:?}", view.refusals);
    approve_here(fixture, &view)
}

fn changes(card: &ConsentRequest) -> Vec<(String, serde_json::Value, serde_json::Value)> {
    card.plan
        .changeset
        .fields
        .iter()
        .map(|field| {
            let value =
                |value: &RecordedValue| serde_json::to_value(value).unwrap()["value"].clone();
            (field.path.clone(), value(&field.old), value(&field.new))
        })
        .collect()
}

#[tokio::test]
async fn config_one_card_never_lists_what_was_approved_here_while_it_waited() {
    let mut fixture = rig(true).await;
    let worker = start(&fixture).await;
    write(&fixture, B, "{\n  // an agent's\n  \"limit\": 2\n}\n");
    let (_, first) = next_card(&mut fixture, Duration::from_secs(60)).await;
    let agents = [("/limit".to_owned(), json!(1), json!(2))];
    assert_eq!(changes(&first), agents);

    set_here(&fixture, "b", "/other", 7).await;
    let cancel = next_frame(&mut fixture, Duration::from_secs(10))
        .await
        .expect("a card for the earlier approved settings goes");
    assert_eq!(cancel.header.ty, FrameType::Cancel);
    let (corr, second) = next_card(&mut fixture, Duration::from_secs(60)).await;
    assert_eq!(changes(&second), agents);
    let base = fixture.owner.polled_status().unwrap().base_revision;
    reply(&fixture, corr, &second, ConsentDecision::Approved);
    let owner = fixture.owner.clone();
    wait_for("the yes must be applied", Duration::from_secs(60), || {
        owner.polled_status().unwrap().base_revision > base
    })
    .await;
    assert_eq!(
        fixture.owner.approved_snapshot().unwrap().modules["b"].effective,
        json!({"limit": 2, "other": 7})
    );
    assert!(read(&fixture, B).contains("// an agent's"));
    stop(fixture, worker).await;
}

fn allow_writes(fixture: &Fixture, allow: bool) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        fixture.scratch.0.join("cortexkit"),
        std::fs::Permissions::from_mode(if allow { 0o700 } else { 0o500 }),
    )
    .unwrap();
}

#[tokio::test]
async fn config_one_card_never_asks_to_undo_a_yes_that_was_not_written() {
    let mut fixture = rig(true).await;
    // The service ended between the approval and the write.
    allow_writes(&fixture, false);
    set_here(&fixture, "b", "/other", 7).await;
    allow_writes(&fixture, true);
    assert_eq!(read(&fixture, B), "{}");
    let worker = start(&fixture).await;
    assert!(read(&fixture, B).contains("\"other\": 7"));

    // An agent's change waits in the file when the next write fails.
    write(&fixture, B, "{\"other\":7,\"limit\":2}");
    allow_writes(&fixture, false);
    set_here(&fixture, "b", "/other", 8).await;
    assert!(
        next_frame(&mut fixture, NOTHING_COMES).await.is_none(),
        "no card is made from a file that lacks an approved setting"
    );
    assert_eq!(
        fixture.owner.write_back_status().unwrap()["b"],
        "the approved settings could not be safely written back"
    );
    allow_writes(&fixture, true);
    let (_, card) = next_card(&mut fixture, Duration::from_secs(60)).await;
    assert_eq!(changes(&card), [("/limit".to_owned(), json!(1), json!(2))]);
    assert_eq!(read(&fixture, B), "{\"other\":8,\"limit\":2}");
    stop(fixture, worker).await;
}

fn refusals(fixture: &Fixture) -> Vec<String> {
    let status = fixture.owner.polled_status().unwrap();
    status
        .file_errors
        .into_iter()
        .filter(|row| row.error.code == "module_review_refused")
        .map(|row| row.module_id)
        .collect()
}

#[tokio::test]
async fn config_one_card_comes_once_the_module_takes_a_value_that_it_refused() {
    let mut fixture = rig(true).await;
    let (seen, mut reviews) = mpsc::unbounded_channel();
    Arc::get_mut(&mut fixture.handler)
        .unwrap()
        .config_review_test_seen = Some(seen);
    let mut looks_at_b = || {
        let mut looks = 0;
        while let Ok(module) = reviews.try_recv() {
            looks += usize::from(module == "b");
        }
        looks
    };
    let refuse = fixture.handler.config_review_test_refuse.clone();
    refuse.lock().unwrap().insert("b".into());
    let worker = start(&fixture).await;
    write(&fixture, B, "{\"limit\":5}");
    assert!(next_frame(&mut fixture, NOTHING_COMES).await.is_none());
    assert_eq!(refusals(&fixture), ["b"]);
    assert_eq!(looks_at_b(), 1);

    // Another approval leads to one more look, and the refusal stays.
    set_here(&fixture, "a", "/limit", 3).await;
    assert_eq!(refusals(&fixture), ["b"]);
    assert!(next_frame(&mut fixture, NOTHING_COMES).await.is_none());
    assert_eq!(refusals(&fixture), ["b"]);
    assert_eq!(looks_at_b(), 1, "a look must not lead to the next one");

    // An update brings a version that knows the value.
    refuse.lock().unwrap().clear();
    assert!(next_frame(&mut fixture, NOTHING_COMES).await.is_none());
    let mut settings = limit();
    settings["limit"]["description"] = json!("How many");
    fixture.owner.disconnected(ConnectionId::new(21));
    fixture
        .owner
        .declare(
            ConnectionId::new(22),
            "b",
            subc_protocol::config::ConfigDeclareRequest::new(
                json!({
                    "$schema":"https://json-schema.org/draft/2020-12/schema", "type":"object",
                    "properties":settings, "unevaluatedProperties":false,
                    "x-ck-layers":["user"], "x-ck-apply":"live"
                }),
                path(&fixture, B).to_string_lossy(),
                vec![],
            ),
            true,
        )
        .unwrap();
    let (_, card) = next_card(&mut fixture, Duration::from_secs(60)).await;
    assert_eq!(modules(&card), ["b"]);
    assert!(refusals(&fixture).is_empty());
    stop(fixture, worker).await;
}

#[tokio::test]
async fn config_one_card_says_nothing_about_a_device_once_nothing_waits() {
    let fixture = rig(true).await;
    fixture
        .handler
        .registry
        .deregister_connection(PHONE)
        .unwrap();
    let worker = start(&fixture).await;
    write(&fixture, A, "{\"limit\":2}");
    let owner = fixture.owner.clone();
    let waits = || owner.pending_settings_card_reason().unwrap().is_some();
    wait_for("the change waits", Duration::from_secs(60), waits).await;
    let plan = fixture
        .owner
        .finish_plan(
            fixture.owner.prepare(PlanKind::Change).unwrap(),
            daemon_review,
        )
        .unwrap();
    approve_here(&fixture, &plan);
    wait_for("nothing waits any more", Duration::from_secs(10), || {
        !waits()
    })
    .await;
    tokio::time::sleep(NOTHING_COMES).await;
    assert_eq!(reason(&fixture), None);
    assert_eq!(waiting_changes(&fixture).await, 0);
    stop(fixture, worker).await;
}

#[tokio::test]
async fn config_one_card_a_no_is_not_asked_again_after_another_approval() {
    let mut fixture = rig(true).await;
    let worker = start(&fixture).await;
    write(&fixture, A, "{\"limit\":2}");
    let (corr, card) = next_card(&mut fixture, Duration::from_secs(60)).await;
    // The file can't be put back, so it still says what the person refused.
    allow_writes(&fixture, false);
    reply(&fixture, corr, &card, ConsentDecision::Declined);
    tokio::time::sleep(Duration::from_secs(30)).await;
    allow_writes(&fixture, true);
    assert_eq!(read(&fixture, A), "{\"limit\":2}");
    set_here(&fixture, "b", "/other", 7).await;
    assert!(next_frame(&mut fixture, NOTHING_COMES).await.is_none());
    stop(fixture, worker).await;
}
