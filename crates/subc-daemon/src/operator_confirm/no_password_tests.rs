//! Questions on a computer whose account has no password.

use super::*;
use crate::operator_prompt::Reader;
use std::sync::atomic::{AtomicUsize, Ordering};
use subc_control::operator_prompt::OperatorPrompt;

/// Stands for the question on Linux: only the account's own password answers it. Approves.
#[derive(Default)]
pub(super) struct OwnPassword(AtomicUsize);

impl OwnPassword {
    pub(super) fn asked(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

impl OperatorProvider for Arc<OwnPassword> {
    fn needs_account_password(&self) -> bool {
        true
    }

    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.0.fetch_add(1, Ordering::SeqCst);
        ProviderResult::Approved
    }
}

/// Let the service read `source` instead of this computer's real state.
pub(super) fn computer(f: &Fixture, source: impl Fn() -> OperatorPrompt + Send + Sync + 'static) {
    f.forwarding.operator_confirms().lock().readiness = Arc::new(Reader::reading(source));
}

pub(super) fn no_password() -> OperatorPrompt {
    OperatorPrompt::password_missing("ada")
}

fn assert_no_password(reply: &Frame) {
    assert_eq!(
        body(reply)["code"],
        error_codes::OPERATOR_PRESENCE_UNAVAILABLE
    );
    assert_reason(reply, "account_without_password");
}

#[tokio::test]
async fn a_module_is_refused_before_anyone_is_asked() {
    let provider = Arc::new(OwnPassword::default());
    let f = Fixture::new(Arc::new(provider.clone()), OperatorLimits::default());
    computer(&f, no_password);
    let mut module = f.module("asking-module", 43, "nonce").await;
    assert!(f.request(&module, 7, "Apply the changes").await.is_empty());
    assert_no_password(&receive(&mut module.rx).await);
    assert_eq!(provider.asked(), 0);
}

#[tokio::test]
async fn the_services_own_questions_work_again_once_there_is_a_password() {
    let provider = Arc::new(OwnPassword::default());
    let f = privileged_fixture(Arc::new(provider.clone()), OperatorLimits::default());
    let state = Arc::new(Mutex::new(no_password()));
    let source = Arc::clone(&state);
    computer(&f, move || source.lock().unwrap().clone());
    let (client, _rx) = ctx_fn(800);
    assert_no_password(&decision(held_restart(&f, client.clone(), 1)).await);
    assert_eq!(provider.asked(), 0);

    // The person sets one and tries again at once, with the same service.
    *state.lock().unwrap() = OperatorPrompt::ready();
    let answer = decision(held_restart(&f, client, 2)).await;
    assert_eq!(body(&answer)["code"], "unknown_module", "it was approved");
    assert_eq!(provider.asked(), 1);
}

#[tokio::test]
async fn an_unknown_state_asks_as_before() {
    for (case, source) in [
        (
            "unreadable",
            (|| panic!("the state can't be read")) as fn() -> OperatorPrompt,
        ),
        ("no rule", OperatorPrompt::rule_missing),
        ("no polkit", OperatorPrompt::no_polkit),
    ] {
        let provider = Arc::new(OwnPassword::default());
        let f = privileged_fixture(Arc::new(provider.clone()), OperatorLimits::default());
        computer(&f, source);
        let (client, _rx) = ctx_fn(800);
        let answer = decision(held_restart(&f, client, 1)).await;
        assert_eq!(body(&answer)["code"], "unknown_module", "{case}");
        assert_eq!(provider.asked(), 1, "{case}");
    }
}

#[tokio::test]
async fn the_check_after_a_press_in_the_app_is_refused_too() {
    let provider = Arc::new(OwnPassword::default());
    let f = Fixture::new(Arc::new(provider.clone()), OperatorLimits::default());
    computer(&f, no_password);
    let confirms = f.forwarding.operator_confirms();
    let prompt = confirms
        .reserve_review_prompt(ConnectionId::new(71))
        .unwrap();
    assert_eq!(
        prompt.run("Approve the review.".into()).await.unwrap(),
        ProviderResult::ProviderError {
            reason: "account_without_password"
        }
    );
    assert_eq!(provider.asked(), 0);
    assert!(confirms.lock().review_prompt.is_none());
}

/// Touch ID and Windows Hello don't need the password.
#[tokio::test]
async fn only_a_question_for_the_password_looks_whether_there_is_one() {
    let f = privileged_fixture(
        Arc::new(Immediate(ProviderResult::Approved)),
        OperatorLimits::default(),
    );
    computer(&f, || panic!("nobody needs to know"));
    let (client, _rx) = ctx_fn(800);
    let answer = decision(held_restart(&f, client, 1)).await;
    assert_eq!(body(&answer)["code"], "unknown_module");
    assert_eq!(f.forwarding.operator_confirms().readiness().last(), None);
    assert_eq!(
        OsProvider {
            prompt_timeout: Duration::ZERO
        }
        .needs_account_password(),
        cfg!(target_os = "linux")
    );
}

/// Questions and `server.describe` share one answer, so that a client that reads
/// it first makes the question wait for nothing.
#[tokio::test]
async fn server_describe_and_questions_read_the_same_state() {
    let f = Fixture::new(
        Arc::new(Immediate(ProviderResult::Approved)),
        OperatorLimits::default(),
    );
    computer(&f, no_password);
    let (client, _rx) = ctx_fn(800);
    let describe = frame(
        FrameType::Request,
        1,
        serde_json::json!({"op": "server.describe"}),
    );
    let reply = f
        .handler
        .handle_control_frame(&client, describe)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(body(&reply)["operator_prompt"]["state"], "password_missing");
}

/// Setup installs the rule while the service runs. Nothing is restarted, and nobody
/// has to ask a question first.
#[tokio::test(start_paused = true)]
async fn server_describe_sees_a_rule_that_was_installed_meanwhile() {
    let f = Fixture::new(
        Arc::new(Immediate(ProviderResult::Approved)),
        OperatorLimits::default(),
    );
    let state = Arc::new(Mutex::new(OperatorPrompt::rule_missing()));
    let source = Arc::clone(&state);
    computer(&f, move || source.lock().unwrap().clone());
    let (client, _rx) = ctx_fn(800);
    let mut seen = Vec::new();
    for corr in 1..=3 {
        let describe = frame(
            FrameType::Request,
            corr,
            serde_json::json!({"op": "server.describe"}),
        );
        let reply = f
            .handler
            .handle_control_frame(&client, describe)
            .await
            .unwrap()
            .remove(0);
        seen.push(body(&reply)["operator_prompt"]["state"].clone());
        if corr == 1 {
            *state.lock().unwrap() = OperatorPrompt::ready();
        } else {
            tokio::time::advance(Duration::from_secs(2)).await;
        }
    }
    // The second look comes at once and gets the kept answer.
    assert_eq!(seen, ["setup_required", "setup_required", "ready"]);
}
