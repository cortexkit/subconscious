use super::*;
use crate::{
    operator_apps::{AppOpenPlatform, OperatorAppStamp, TestOperatorAppPolicy},
    router::OutboundFrame,
};
use serde_json::{json, Value};
use subc_protocol::{Flags, FLAG_SUBSCRIPTION};
use tokio::sync::mpsc;

const APP: &str = "alfonso-desktop";
const NAME: &str = "@scope/name";

fn handler(launch: fn() -> Result<u32, crate::app_open::AppOpenRefusal>) -> Arc<ControlHandler> {
    let mut handler =
        ControlHandler::default().with_test_operator_app_policy(TestOperatorAppPolicy {
            // Fixture marks have no launch incarnation, so they use the
            // same switch as the connection stamps from macOS.
            macos_enabled: true,
            windows_enabled: true,
            linux_enabled: true,
            app: APP,
            requirement: "always",
            floor: semver::Version::new(1, 0, 0),
            windows_path: None,
            linux_path: Some(std::env::current_exe().unwrap()),
            windows_breakaway: true,
            linux_force_direct: true,
        });
    handler.app_open_test_platform = Some(AppOpenPlatform::Linux);
    handler.app_open_test_launch = Some(launch);
    let handler = Arc::new(handler);
    let _router = crate::router::Router::with_control_handler(handler.clone());
    handler
}

fn connection(id: u64) -> (RouteCtx, mpsc::Receiver<OutboundFrame>) {
    let (tx, rx) = mpsc::channel(8);
    (
        RouteCtx {
            connection_id: ConnectionId::new(id),
            egress: FrameSink::new(tx),
        },
        rx,
    )
}

fn mark(handler: &ControlHandler, ctx: &RouteCtx, app: &str) {
    handler
        .operator_apps
        .lock()
        .unwrap()
        .insert(ctx.connection_id, OperatorAppStamp::fixture(app, 4242));
}

fn request(body: &Value, subscription: bool, corr: u64) -> Frame {
    let flags = Flags(control_flags().0 | if subscription { FLAG_SUBSCRIPTION } else { 0 });
    Frame::build(
        FrameType::Request,
        flags,
        0,
        0,
        corr,
        serde_json::to_vec(body).unwrap(),
    )
    .unwrap()
}

fn open(name: &str) -> Value {
    json!({"op":"app.open","app":APP,"show":{"kind":"catalog_package","name":name}})
}

async fn call(handler: &ControlHandler, ctx: &RouteCtx, body: &Value) -> Frame {
    let [reply]: [Frame; 1] = handler
        .handle_control_frame(ctx, request(body, false, 21))
        .await
        .unwrap()
        .try_into()
        .unwrap();
    reply
}

async fn watch(handler: &ControlHandler, ctx: &RouteCtx, corr: u64) -> Vec<Frame> {
    handler
        .handle_control_frame(ctx, request(&json!({"op":"app.show_watch"}), true, corr))
        .await
        .unwrap()
}

fn body(frame: &Frame) -> Value {
    serde_json::from_slice(&frame.body).unwrap()
}

fn push(rx: &mut mpsc::Receiver<OutboundFrame>, corr: u64) -> Frame {
    let frame = rx.try_recv().expect("watch item").frame;
    assert_eq!(
        (frame.header.ty, frame.header.corr, frame.header.channel),
        (FrameType::Push, corr, 0)
    );
    frame
}

#[tokio::test]
async fn invalid_app_show_name_refuses_before_launch() {
    let handler = handler(|| panic!("a malformed page request must not launch anything"));
    let (ctx, _) = connection(1);
    let reply = call(&handler, &ctx, &open("@scope/-name")).await;
    assert_eq!(reply.header.ty, FrameType::Error);
    assert_eq!(body(&reply)["code"], subc_control::APP_SHOW_INVALID_NAME);
    assert!(handler.lock_app_shows().waiting.is_none());
}

#[tokio::test]
async fn app_show_requires_current_alfonso_mark() {
    let handler = handler(|| Ok(4242));
    let (ctx, mut rx) = connection(1);
    let (caller, _) = connection(2);
    assert_eq!(
        body(&call(&handler, &caller, &open(NAME)).await)["show"],
        "waits"
    );
    for app in [None, Some("another-app")] {
        if let Some(app) = app {
            mark(&handler, &ctx, app);
        }
        let responses = watch(&handler, &ctx, 7).await;
        assert_eq!(responses[0].header.ty, FrameType::Error);
        assert_eq!(body(&responses[0])["code"], "operator_carrier_required");
        assert!(rx.try_recv().is_err());
    }
    assert!(handler.lock_app_shows().waiting.is_some());
}

#[tokio::test]
async fn app_show_is_given_once_to_the_newest_watch() {
    let handler = handler(|| Ok(4242));
    let (caller, _) = connection(1);
    let (older, mut older_rx) = connection(2);
    let (newer, mut newer_rx) = connection(3);
    mark(&handler, &older, APP);
    mark(&handler, &newer, APP);
    assert!(watch(&handler, &older, 7).await.is_empty());
    assert!(watch(&handler, &newer, 8).await.is_empty());
    assert_eq!(body(&push(&mut older_rx, 7))["event"], "ready");
    assert_eq!(body(&push(&mut newer_rx, 8))["event"], "ready");
    assert_eq!(
        body(&call(&handler, &caller, &open(NAME)).await)["show"],
        "given"
    );
    assert_eq!(body(&push(&mut newer_rx, 8))["show"]["name"], NAME);
    assert!(newer_rx.try_recv().is_err());
    assert!(older_rx.try_recv().is_err());
    let cancel = Frame::build(FrameType::Cancel, control_flags(), 0, 0, 8, b"{}".to_vec()).unwrap();
    assert!(handler
        .handle_control_frame(&newer, cancel)
        .await
        .unwrap()
        .is_empty());
    assert!(watch(&handler, &newer, 9).await.is_empty());
    assert_eq!(body(&push(&mut newer_rx, 9))["event"], "ready");
    assert!(newer_rx.try_recv().is_err());
}

#[tokio::test]
async fn app_show_waiting_slot_keeps_only_the_newest() {
    let handler = handler(|| Ok(4242));
    let (caller, _) = connection(1);
    for name in ["@scope/old", NAME] {
        assert_eq!(
            body(&call(&handler, &caller, &open(name)).await)["show"],
            "waits"
        );
    }
    let (app, mut rx) = connection(2);
    mark(&handler, &app, APP);
    assert!(watch(&handler, &app, 7).await.is_empty());
    assert_eq!(body(&push(&mut rx, 7))["event"], "ready");
    assert_eq!(body(&push(&mut rx, 7))["show"]["name"], NAME);
    assert!(rx.try_recv().is_err());
}

#[test]
fn app_show_waiting_slot_expires_after_sixty_suspend_inclusive_seconds() {
    let mut shows = AppShows::default();
    let order = shows.next_order();
    shows.offer(
        order,
        AppShow::catalog_package(NAME).unwrap(),
        Duration::from_secs(10),
    );
    shows.expire(Duration::from_millis(69_999));
    assert!(shows.waiting.is_some());
    shows.expire(Duration::from_secs(70));
    assert!(shows.waiting.is_none());
}

#[tokio::test]
async fn app_open_without_show_keeps_legacy_response_bytes() {
    let handler = handler(|| Ok(4242));
    let (ctx, _) = connection(1);
    let legacy = b"{\"op\":\"app.open\",\"app\":\"alfonso-desktop\"}";
    assert_eq!(
        serde_json::to_vec(&subc_control::AppOpenRequest::new(APP)).unwrap(),
        legacy
    );
    let frame = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        2,
        legacy.to_vec(),
    )
    .unwrap();
    let reply = &handler.handle_control_frame(&ctx, frame).await.unwrap()[0];
    assert_eq!(
        reply.body,
        b"{\"op\":\"app.open\",\"status\":\"launched\",\"pid\":4242}"
    );
}

#[tokio::test]
async fn app_show_vectors_match_real_handler_bytes() {
    use sha2::{Digest, Sha256};
    use std::{collections::BTreeMap, fs, path::Path};

    let handler = handler(|| Ok(4242));
    let (caller, _) = connection(1);
    let (app, mut rx) = connection(2);
    let mut samples = BTreeMap::new();
    let open = open(NAME);
    samples.insert(
        "app-open.request.json",
        serde_json::to_vec(
            &subc_control::AppOpenRequest::new(APP)
                .with_show(AppShow::catalog_package(NAME).unwrap()),
        )
        .unwrap(),
    );
    samples.insert(
        "app-open.waits.reply.json",
        call(&handler, &caller, &open).await.body,
    );
    let mut bad = open.clone();
    bad["show"]["kind"] = json!("settings");
    samples.insert(
        "app-open.app_show_unknown_kind.error.json",
        call(&handler, &caller, &bad).await.body,
    );
    bad = open.clone();
    bad["show"]["name"] = json!("@scope/-name");
    samples.insert(
        "app-open.app_show_invalid_name.error.json",
        call(&handler, &caller, &bad).await.body,
    );
    bad = open.clone();
    bad["app"] = json!("another-app");
    samples.insert(
        "app-open.app_show_wrong_app.error.json",
        call(&handler, &caller, &bad).await.body,
    );
    bad = open.clone();
    bad["after_exit"] = json!(true);
    samples.insert(
        "app-open.app_show_after_exit.error.json",
        call(&handler, &caller, &bad).await.body,
    );
    bad = open.clone();
    bad["show"] = Value::Null;
    samples.insert(
        "app-open.invalid_control_body.error.json",
        call(&handler, &caller, &bad).await.body,
    );
    samples.insert(
        "app-show-watch.operator_carrier_required.error.json",
        watch(&handler, &app, 6).await.remove(0).body,
    );
    mark(&handler, &app, APP);
    let invalid = request(&json!({"op":"app.show_watch"}), false, 6);
    samples.insert(
        "app-show-watch.invalid_control_body.error.json",
        handler
            .handle_control_frame(&app, invalid)
            .await
            .unwrap()
            .remove(0)
            .body,
    );
    assert!(watch(&handler, &app, 7).await.is_empty());
    samples.insert(
        "app-show-watch.request.json",
        serde_json::to_vec(&AppShowWatchRequest::new()).unwrap(),
    );
    samples.insert("app-show-watch.ready.push.json", push(&mut rx, 7).body);
    samples.insert("app-show-watch.show.push.json", push(&mut rx, 7).body);
    samples.insert(
        "app-open.given.reply.json",
        call(&handler, &caller, &open).await.body,
    );
    assert_eq!(
        samples["app-show-watch.show.push.json"],
        push(&mut rx, 7).body
    );
    samples.insert(
        "app-show-watch.already_watching.error.json",
        watch(&handler, &app, 8).await.remove(0).body,
    );

    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/app-show-v1");
    let update = std::env::var_os("UPDATE_GOLDEN").is_some();
    let mut sums = String::new();
    for (name, mut bytes) in samples {
        bytes.push(b'\n');
        let path = directory.join(name);
        if update {
            fs::write(&path, &bytes).unwrap();
        }
        assert_eq!(
            fs::read(path).unwrap(),
            bytes,
            "{name}; regenerate with UPDATE_GOLDEN=1"
        );
        sums.push_str(&format!("{:x}  {name}\n", Sha256::digest(&bytes)));
    }
    let path = directory.join("SHA256SUMS");
    if update {
        fs::write(&path, &sums).unwrap();
    }
    assert_eq!(fs::read_to_string(path).unwrap(), sums);
}
