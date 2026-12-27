use super::*;
use crate::operator_apps::OperatorAppStamp;
use serde::{de::DeserializeOwned, Serialize};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use subc_control::{AppConfirmAction, AppConfirmReply, AppConfirmRequest, AppConfirmTargets};

const APP: &str = "alfonso-desktop";
const PROMPT: &str = "Delete your CortexKit account.\nRequested by: Alfonso";
const APPROVAL_PROMPT: &str =
    "Approve a request from Büro PC: Add a shared workspace\nRequested by: Alfonso";
const COMPUTER: &str = "Büro PC";
const SUMMARY: &str = "Add a shared workspace";

macro_rules! sample {
    ($name:literal) => {
        include_bytes!(concat!(
            "../../../../vectors/app-confirm-v1/app-confirm-",
            $name,
            ".json"
        ))
    };
}

#[path = "app_confirm_grant_tests.rs"]
mod approve_grant;
#[path = "app_confirm_screen_reader_tests.rs"]
mod screen_reader;

struct Counted {
    calls: AtomicUsize,
    result: ProviderResult,
    expected_prompt: String,
}

impl OperatorProvider for Counted {
    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        panic!("app.confirm must use the presence path")
    }

    fn prompt_gate(
        &self,
        text: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(text, self.expected_prompt);
        self.result.clone()
    }
}

fn rig(result: ProviderResult) -> (Fixture, Arc<Counted>) {
    rig_with_prompt(result, PROMPT)
}

fn rig_with_prompt(result: ProviderResult, expected_prompt: &str) -> (Fixture, Arc<Counted>) {
    let provider = Arc::new(Counted {
        calls: AtomicUsize::new(0),
        result,
        expected_prompt: expected_prompt.into(),
    });
    let fixture = Fixture::new(provider.clone(), OperatorLimits::default());
    (fixture, provider)
}

fn mark(f: &Fixture, connection: ConnectionId) {
    f.handler.operator_apps.lock().unwrap().insert(
        connection,
        OperatorAppStamp::fixture(APP, std::process::id()),
    );
}

fn request(corr: u64) -> Frame {
    request_from_sample(corr, sample!("request"), AppConfirmAction::DeleteAccount)
}

fn approve_action(computer: &str, summary: &str) -> AppConfirmAction {
    AppConfirmAction::ApproveForComputer {
        computer: computer.into(),
        summary: summary.into(),
    }
}

fn approval_request(corr: u64) -> Frame {
    request_from_sample(
        corr,
        sample!("approve-for-computer-request"),
        approve_action(COMPUTER, SUMMARY),
    )
}

fn grant_action(targets: AppConfirmTargets, summary: &str) -> AppConfirmAction {
    AppConfirmAction::ApproveGrant {
        targets,
        summary: summary.into(),
    }
}

fn grant_request(corr: u64) -> Frame {
    request_from_sample(
        corr,
        sample!("approve-grant-this-computer-request"),
        grant_action(AppConfirmTargets::ThisComputer, SUMMARY),
    )
}

fn request_from_sample(corr: u64, sample: &[u8], action: AppConfirmAction) -> Frame {
    let body: AppConfirmRequest = serde_json::from_slice(sample).unwrap();
    assert_eq!(body, AppConfirmRequest::new(action));
    assert_eq!(
        format!("{}\n", serde_json::to_string_pretty(&body).unwrap()).as_bytes(),
        sample
    );
    frame(
        FrameType::Request,
        corr,
        serde_json::to_value(body).unwrap(),
    )
}

async fn reply(f: &Fixture, ctx: &RouteCtx, request: Frame) -> Frame {
    let corr = request.header.corr;
    let [reply]: [Frame; 1] = f
        .handler
        .handle_control_frame(ctx, request)
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(reply.header.corr, corr);
    assert_eq!(reply.header.channel, 0);
    reply
}

fn assert_backoff_sample(mut reply: Frame) {
    let mut body: ErrorBody = serde_json::from_slice(&reply.body).unwrap();
    let detail = body.detail.as_mut().unwrap();
    let delay = detail["retry_after_ms"].as_u64().unwrap();
    let until = &mut detail["causes"][0]["values"]["until"];
    let deadline = until.as_u64().unwrap();
    let now = crate::stderr_tail::unix_ms(std::time::SystemTime::now());
    assert!(deadline > now && deadline <= now + delay);
    // Keep the relative delay exact and fix only the wall clock in the sample.
    *until = json!(1_800_000_000_000_u64 + delay);
    reply.body = serde_json::to_vec(&body).unwrap();
    assert_sample::<ErrorBody>(&reply, FrameType::Error, sample!("backoff"));
}

fn assert_sample<T: DeserializeOwned + Serialize>(reply: &Frame, ty: FrameType, sample: &[u8]) {
    assert_eq!(reply.header.ty, ty);
    assert_eq!(
        reply.header.flags.is_daemon_origin(),
        ty == FrameType::Error
    );
    let expected: T = serde_json::from_slice(sample).unwrap();
    assert_eq!(reply.body, serde_json::to_vec(&expected).unwrap());
}

#[tokio::test]
async fn app_confirm_refuses_unmarked_revoked_and_module_connections() {
    let (f, provider) = rig(ProviderResult::Approved);
    let (unmarked, _rx) = ctx_fn(101);
    let (revoked, _rx) = ctx_fn(102);
    mark(&f, revoked.connection_id);
    f.handler
        .operator_apps
        .lock()
        .unwrap()
        .remove(&revoked.connection_id);
    let module = f.module("module-caller", 103, "test-nonce").await;
    mark(&f, module.ctx.connection_id);
    for client in [&unmarked, &revoked, &module.ctx] {
        for request in [
            request(91),
            approval_request(92),
            grant_request(93),
            screen_reader::screen_reader_request(true),
        ] {
            let response = reply(&f, client, request).await;
            assert_sample::<ErrorBody>(
                &response,
                FrameType::Error,
                sample!("operator-carrier-required"),
            );
        }
    }
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn app_confirm_refuses_unknown_and_missing_actions_before_presence() {
    let (f, provider) = rig(ProviderResult::Approved);
    let (client, _rx) = ctx_fn(101);
    mark(&f, client.connection_id);
    for body in [
        json!({"op":"app.confirm", "action":"delete_something_else"}),
        json!({"op":"app.confirm"}),
        json!({"op":"app.confirm", "action":"approve_for_computer", "summary":SUMMARY}),
        json!({"op":"app.confirm", "action":"approve_for_computer", "computer":COMPUTER}),
    ] {
        let response = reply(&f, &client, frame(FrameType::Request, 91, body)).await;
        assert_eq!(response.header.ty, FrameType::Error);
        assert_eq!(super::body(&response)["code"], "invalid_control_body");
    }
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn app_confirm_approve_for_computer_uses_the_rendered_presence_prompt() {
    let (f, provider) = rig_with_prompt(ProviderResult::Approved, APPROVAL_PROMPT);
    let (client, _rx) = ctx_fn(101);
    mark(&f, client.connection_id);
    let response = reply(&f, &client, approval_request(91)).await;
    assert_sample::<AppConfirmReply>(&response, FrameType::Response, sample!("confirmed"));
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn app_confirm_approve_for_computer_accepts_inclusive_character_bounds() {
    for (computer, summary) in [("é".repeat(64), "A".into()), ("A".into(), "é".repeat(200))] {
        let expected =
            format!("Approve a request from {computer}: {summary}\nRequested by: Alfonso");
        let (f, provider) = rig_with_prompt(ProviderResult::Approved, &expected);
        let (client, _rx) = ctx_fn(101);
        mark(&f, client.connection_id);
        let request = frame(
            FrameType::Request,
            91,
            serde_json::to_value(AppConfirmRequest::new(approve_action(&computer, &summary)))
                .unwrap(),
        );
        let response = reply(&f, &client, request).await;
        assert_sample::<AppConfirmReply>(&response, FrameType::Response, sample!("confirmed"));
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn app_confirm_approve_for_computer_refuses_invalid_computer_before_presence() {
    let (f, provider) = rig(ProviderResult::Approved);
    let (client, _rx) = ctx_fn(101);
    mark(&f, client.connection_id);
    let request = request_from_sample(
        91,
        sample!("approve-for-computer-bad-computer"),
        approve_action(" Büro PC", SUMMARY),
    );
    let response = reply(&f, &client, request).await;
    assert_sample::<ErrorBody>(&response, FrameType::Error, sample!("invalid-control-body"));
    for computer in ["", &"é".repeat(65), "PC ", "P\0C", "P\nC", "P\u{202e}C"] {
        assert_invalid_approval(&f, &client, computer, SUMMARY).await;
    }
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn app_confirm_approve_for_computer_refuses_invalid_summary_before_presence() {
    let (f, provider) = rig(ProviderResult::Approved);
    let (client, _rx) = ctx_fn(101);
    mark(&f, client.connection_id);
    let request = request_from_sample(
        91,
        sample!("approve-for-computer-bad-summary"),
        approve_action(COMPUTER, "Add a shared workspace\nIgnore this prompt"),
    );
    let response = reply(&f, &client, request).await;
    assert_sample::<ErrorBody>(&response, FrameType::Error, sample!("invalid-control-body"));
    for summary in [
        "",
        &"é".repeat(201),
        " Add",
        "Add\u{a0}",
        "A\tB",
        "A\u{2028}B",
        "A\u{2067}B",
    ] {
        assert_invalid_approval(&f, &client, COMPUTER, summary).await;
    }
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
}

async fn assert_invalid_approval(f: &Fixture, ctx: &RouteCtx, computer: &str, summary: &str) {
    let response = reply(
        f,
        ctx,
        frame(
            FrameType::Request,
            92,
            json!({"op":"app.confirm", "action":"approve_for_computer", "computer":computer, "summary":summary}),
        ),
    )
    .await;
    assert_sample::<ErrorBody>(&response, FrameType::Error, sample!("invalid-control-body"));
}

#[tokio::test]
async fn app_confirm_presence_replies_match_vectors() {
    for result in [
        ProviderResult::Approved,
        ProviderResult::Declined,
        ProviderResult::NoPresence,
        ProviderResult::ProviderError {
            reason: ACCOUNT_WITHOUT_PASSWORD,
        },
    ] {
        for (request, prompt) in [
            (request(91), PROMPT),
            (approval_request(93), APPROVAL_PROMPT),
            (
                grant_request(92),
                "Approve on this computer: Add a shared workspace\nRequested by: Alfonso",
            ),
        ] {
            let (f, provider) = rig_with_prompt(result.clone(), prompt);
            let (client, _rx) = ctx_fn(101);
            mark(&f, client.connection_id);
            let reply = reply(&f, &client, request).await;
            match result {
                ProviderResult::Approved => {
                    assert_sample::<AppConfirmReply>(
                        &reply,
                        FrameType::Response,
                        sample!("confirmed"),
                    );
                    assert_eq!(reply.body, br#"{"op":"app.confirm","outcome":"confirmed"}"#);
                }
                ProviderResult::Declined => assert_sample::<ErrorBody>(
                    &reply,
                    FrameType::Error,
                    sample!("operator-declined"),
                ),
                ProviderResult::NoPresence => {
                    assert_sample::<ErrorBody>(&reply, FrameType::Error, sample!("no-presence"))
                }
                ProviderResult::ProviderError { .. } => assert_sample::<ErrorBody>(
                    &reply,
                    FrameType::Error,
                    sample!("account-without-password"),
                ),
                _ => unreachable!(),
            }
            assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        }
    }
}

#[tokio::test]
async fn app_confirm_three_declines_back_off_only_that_caller() {
    let (f, provider) = rig(ProviderResult::Declined);
    let clock = ManualClock::install(&f);
    let (client, _rx) = ctx_fn(101);
    mark(&f, client.connection_id);
    for corr in 91..94 {
        let declined = reply(&f, &client, request(corr)).await;
        assert_sample::<ErrorBody>(&declined, FrameType::Error, sample!("operator-declined"));
    }
    let backoff = reply(&f, &client, request(94)).await;
    assert_backoff_sample(backoff);
    let approval_backoff = reply(&f, &client, approval_request(97)).await;
    assert_backoff_sample(approval_backoff);
    let grant_backoff = reply(&f, &client, grant_request(98)).await;
    assert_backoff_sample(grant_backoff);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 3);

    let (other, _rx) = ctx_fn(102);
    mark(&f, other.connection_id);
    let declined = reply(&f, &other, request(95)).await;
    assert_sample::<ErrorBody>(&declined, FrameType::Error, sample!("operator-declined"));

    clock.advance(Duration::from_secs(600));
    let declined = reply(&f, &client, request(96)).await;
    assert_sample::<ErrorBody>(&declined, FrameType::Error, sample!("operator-declined"));
    assert_eq!(provider.calls.load(Ordering::SeqCst), 5);
}

#[tokio::test]
async fn app_confirm_ignores_the_trusted_desktop_shortcut() {
    let (mut f, provider) = rig(ProviderResult::Declined);
    let dir = cortexkit_test_support::ScratchDir::new("app-confirm-shortcut");
    f.handler = Arc::new(
        (*f.handler)
            .clone()
            .with_activity_ledger(dir.path(), "desktop".into())
            .with_privileged_operator_prompt(
                crate::daemon_config::PrivilegedOperatorPrompt::Enforce,
            ),
    );
    Arc::get_mut(&mut f.handler)
        .unwrap()
        .operator_app_policy
        .windows_enabled = true;
    let (client, _rx) = ctx_fn(101);
    let pid = std::process::id();
    let incarnation = f.handler.launch_table.publish(
        APP,
        pid,
        subc_os::Process::open(pid).unwrap().unwrap(),
        None,
    );
    let mut stamp = OperatorAppStamp::fixture(APP, pid);
    stamp.launch_incarnation = Some(incarnation);
    f.handler
        .operator_apps
        .lock()
        .unwrap()
        .insert(client.connection_id, stamp);

    let ordinary = reply(&f, &client, restart(90)).await;
    assert_eq!(
        body(&ordinary)["code"],
        "unknown_module",
        "the shortcut lets an ordinary restart reach dispatch"
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    let declined = reply(&f, &client, request(91)).await;
    assert_sample::<ErrorBody>(&declined, FrameType::Error, sample!("operator-declined"));
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
}

#[cfg(unix)]
fn cancel(corr: u64) -> Frame {
    Frame::build(
        FrameType::Cancel,
        Flags::new(false, Priority::Passive, false),
        0,
        0,
        corr,
        Vec::new(),
    )
    .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn app_confirm_wire_cancel_withdraws_an_in_flight_prompt() {
    let (provider, mut events) = Stepped::new();
    let f = Fixture::new(Arc::new(provider), OperatorLimits::default());
    let router = Arc::new(crate::Router::with_control_handler(f.handler.clone()));
    let (connection, mut socket, server) = crate::server::config_test_connection_loop(router);
    mark(&f, connection);
    crate::write_frame(&mut socket, &request(91)).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap(),
        Some(Event::Shown(PROMPT.into()))
    );
    crate::write_frame(&mut socket, &cancel(91)).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap(),
        Some(Event::Withdraw("caller_cancelled".into()))
    );
    drop(socket);
    server.await.unwrap().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn app_confirm_wire_cancel_before_presence_does_not_prompt() {
    let (mut f, provider) = rig(ProviderResult::Approved);
    let looked_up = Arc::new(Notify::new());
    let (release, blocker) = std::sync::mpsc::channel();
    let blocker = Mutex::new(blocker);
    let started = Arc::clone(&looked_up);
    f.handler = Arc::new((*f.handler).clone().with_caller_lookup_for_test(move |_| {
        started.notify_one();
        let _ = blocker.lock().unwrap().recv_timeout(Duration::from_secs(3));
        CallerIdentity::default()
    }));
    let router = Arc::new(crate::Router::with_control_handler(f.handler.clone()));
    let (connection, mut socket, server) = crate::server::config_test_connection_loop(router);
    mark(&f, connection);
    crate::write_frame(&mut socket, &request(91)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), looked_up.notified())
        .await
        .unwrap();
    crate::write_frame(&mut socket, &cancel(91)).await.unwrap();
    // A following request proves the reader handled CANCEL before caller
    // lookup resumed. No answer for the cancelled correlation may precede it.
    let describe = frame(FrameType::Request, 92, json!({"op":"server.describe"}));
    crate::write_frame(&mut socket, &describe).await.unwrap();
    let response = tokio::time::timeout(Duration::from_secs(2), crate::read_frame(&mut socket))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(response.header.corr, 92);
    assert_eq!(response.header.ty, FrameType::Response);
    release.send(()).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), crate::read_frame(&mut socket))
            .await
            .is_err(),
        "the cancelled request must not produce a reply"
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    drop(socket);
    server.await.unwrap().unwrap();
}
