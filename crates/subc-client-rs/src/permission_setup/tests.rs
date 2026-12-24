use super::*;
use crate::{CancellationToken, ModuleHelloAckBody, PROTOCOL_VERSION};
use std::time::Duration;
use tokio::{sync::mpsc, time::timeout};

pub(crate) fn example(index: usize) -> &'static str {
    include_str!("../../../subc-control/tests/golden/permission_setup.jsonl")
        .lines()
        .nth(index - 1)
        .unwrap()
}

fn ack(ops: &[&str]) -> ModuleHelloAckBody {
    ModuleHelloAckBody {
        resume_token: None,
        negotiated_ver: PROTOCOL_VERSION,
        subc_ops: ops.iter().map(|op| (*op).into()).collect(),
        subc_capabilities: Vec::new(),
        storage: None,
        machine_id: None,
    }
}

fn module(ops: &[&str]) -> (ModuleHandle, mpsc::Receiver<Frame>) {
    let (writer, wire) = mpsc::channel(1);
    let handle = ModuleHandle::new(
        &ack(ops),
        writer,
        1,
        CancellationToken::new(),
        tokio::runtime::Handle::current(),
    );
    (handle, wire)
}

async fn recv(wire: &mut mpsc::Receiver<Frame>) -> Frame {
    timeout(Duration::from_secs(2), wire.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn show(
    handle: &ModuleHandle,
) -> Result<(PermissionSetupRequestId, u64), PermissionSetupError> {
    use PermissionSetupPermission::{Accessibility, ScreenRecording};
    handle
        .setup_show(
            PermissionSetupFeature::ComputerUse,
            vec![Accessibility, ScreenRecording],
        )
        .await
}

async fn withdraw(handle: &ModuleHandle) -> Result<(), PermissionSetupError> {
    handle.setup_withdraw("r1".parse().unwrap()).await
}

fn reply(handle: &ModuleHandle, request: &Frame, ty: FrameType, body: &str) {
    assert!(handle.handle_control_reply(
        Frame::build(
            ty,
            control_flags(),
            0,
            0,
            request.header.corr,
            body.as_bytes().to_vec(),
        )
        .unwrap()
    ));
}

async fn module_reconnect_race<T>(
    op: &'static str,
    call: impl AsyncFn(&ModuleHandle) -> Result<T, PermissionSetupError>,
) {
    let (handle, mut old_wire) = module(&[op]);
    let old = handle.shared();
    let (writer, mut new_wire) = mpsc::channel(1);
    let swapping = handle.clone();
    advertisement_test_hook::set(op, move || {
        let ack = ack(&[]);
        let connection = ModuleHandleShared::new(
            &ack,
            writer,
            2,
            CancellationToken::new(),
            tokio::runtime::Handle::current(),
        );
        swapping.generations.install(&ack, connection);
    });
    let result = timeout(Duration::from_secs(2), call(&handle))
        .await
        .unwrap();
    assert!(matches!(result, Err(PermissionSetupError::NotSent)));
    assert_eq!(handle.shared().connection_token, 2);
    assert!(old.lock_inner().pending_permission_setup.is_empty());
    assert!(handle
        .shared()
        .lock_inner()
        .pending_permission_setup
        .is_empty());
    assert!(matches!(
        call(&handle).await,
        Err(PermissionSetupError::Unsupported)
    ));
    assert!(matches!(
        old_wire.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        new_wire.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn permission_setup_show_does_not_send_after_reconnect() {
    module_reconnect_race(PermissionSetupShowRequest::OP, show).await;
}

#[tokio::test]
async fn permission_setup_withdraw_does_not_send_after_reconnect() {
    module_reconnect_race(PermissionSetupWithdrawRequest::OP, withdraw).await;
}

#[tokio::test]
async fn permission_setup_module_round_trips_show_and_withdraw_vectors() {
    let (handle, mut wire) = module(&[
        PermissionSetupShowRequest::OP,
        PermissionSetupWithdrawRequest::OP,
    ]);
    let caller = handle.clone();
    let call = tokio::spawn(async move { show(&caller).await });
    let request = recv(&mut wire).await;
    assert_eq!(
        (
            request.header.ty,
            request.header.channel,
            request.header.epoch
        ),
        (FrameType::Request, 0, 0)
    );
    assert!(!request.header.flags.is_subscription());
    assert_eq!(request.body, example(1).as_bytes());
    reply(&handle, &request, FrameType::Response, example(2));
    let (id, remaining_ms) = call.await.unwrap().unwrap();
    assert_eq!(id, "r1".parse().unwrap());
    assert_eq!(remaining_ms, 300000);

    let caller = handle.clone();
    let call = tokio::spawn(async move { caller.setup_withdraw(id).await });
    let request = recv(&mut wire).await;
    assert_eq!(request.body, example(3).as_bytes());
    reply(&handle, &request, FrameType::Response, example(4));
    call.await.unwrap().unwrap();
}

#[tokio::test]
async fn permission_setup_dropping_show_waiter_does_not_withdraw_or_cancel() {
    let (handle, mut wire) = module(&[
        PermissionSetupShowRequest::OP,
        PermissionSetupWithdrawRequest::OP,
    ]);
    let caller = handle.clone();
    let call = tokio::spawn(async move { show(&caller).await });
    let request = recv(&mut wire).await;
    assert_eq!(request.body, example(1).as_bytes());
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    assert!(handle
        .shared()
        .lock_inner()
        .pending_permission_setup
        .is_empty());
    assert!(matches!(
        wire.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn permission_setup_module_preserves_refusal_codes_without_detail() {
    let (handle, mut wire) = module(&[PermissionSetupShowRequest::OP]);
    for code in [
        "busy",
        "desktop_unavailable",
        "invalid_params",
        "not_authorized",
    ] {
        let caller = handle.clone();
        let call = tokio::spawn(async move { show(&caller).await });
        let request = recv(&mut wire).await;
        let error = serde_json::json!({"code": code, "message":"/sensitive/path", "detail":{"private": true}});
        reply(&handle, &request, FrameType::Error, &error.to_string());
        let error = call.await.unwrap().unwrap_err();
        assert_eq!(error.code(), Some(code));
        assert!(!format!("{error:?} {error}").contains("sensitive"));
        assert!(!format!("{error:?} {error}").contains("private"));
    }
}

#[tokio::test]
async fn permission_setup_module_disconnect_after_dispatch_is_outcome_unknown() {
    let (handle, mut wire) = module(&[PermissionSetupShowRequest::OP]);
    let caller = handle.clone();
    let call = tokio::spawn(async move { show(&caller).await });
    let _ = recv(&mut wire).await;
    handle.shared().close_connection();
    assert_eq!(
        call.await.unwrap(),
        Err(PermissionSetupError::OutcomeUnknown)
    );
}

#[test]
fn permission_setup_management_types_from_sdk_replay_closed_vectors() {
    use crate::{PermissionStatusReply, PermissionStatusRequest};

    let request: PermissionStatusRequest = serde_json::from_str(example(11)).unwrap();
    let response: PermissionStatusReply = serde_json::from_str(example(12)).unwrap();
    assert_eq!(serde_json::to_string(&request).unwrap(), example(11));
    assert_eq!(serde_json::to_string(&response).unwrap(), example(12));
    assert!(serde_json::from_str::<PermissionStatusRequest>(
        r#"{"method":"permission.status","method":"permission.status","params":{"rows":[{"feature":"mail","permission":"full-disk-access"}]}}"#,
    ).is_err());
    assert!(serde_json::from_str::<PermissionStatusReply>(
        r#"{"result":{"rows":[{"feature":"mail","permission":"full-disk-access","state":"unknown","extra":true}]}}"#,
    ).is_err());
}

/// Alfonso Desktop lets a person drag the app when there is one, and the plain
/// program otherwise.
#[test]
fn a_reply_tells_the_app_around_the_program() {
    use std::path::Path;

    let read = |text: &str| -> PermissionSetupResolveReply { serde_json::from_str(text).unwrap() };
    let sample = include_str!("../../../../vectors/permission-setup-v1/resolve-reply-in-app.json");
    let app = "/Users/example/.local/share/cortexkit/apps/cerebellum/Browser and Computer Use.app";
    let in_app = read(sample);
    assert_eq!(in_app.app_path(), Some(Path::new(app)));
    assert_eq!(
        in_app.path,
        Path::new(app).join("Contents/MacOS/ck-cerebellum-fda")
    );
    assert_eq!(read(example(10)).app_path(), None, "a plain program");

    for folder in [
        "/data/Mail.app/Contents/Helpers",
        "/data/Mail.app/MacOS",
        "/data/Mail/Contents/MacOS",
        "/data/.app/Contents/MacOS",
        "/Contents/MacOS",
        "/data/Mail.app/Contents/MacOS/more",
    ] {
        let mut value: serde_json::Value = serde_json::from_str(sample).unwrap();
        value["path"] = format!("{folder}/ck-cerebellum-fda").into();
        assert_eq!(read(&value.to_string()).app_path(), None, "{folder}");
    }
}
