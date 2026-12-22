use super::*;
use crate::{CancellationToken, ModuleHelloAckBody, PROTOCOL_VERSION};
use serde_json::{json, Value};
use tokio::{sync::mpsc, task::JoinHandle};

const BUDGET: Duration = Duration::from_secs(2);
const ENVELOPE: &str = "{ \"document\": \"{}\" }\n";

type Outcome = Result<TrustKeysReply, TrustKeysError>;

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
    let (writer, wire) = mpsc::channel(4);
    let handle = ModuleHandle::new(
        &ack(ops),
        writer,
        1,
        CancellationToken::new(),
        tokio::runtime::Handle::current(),
    );
    (handle, wire)
}

/// Start a call and return the request it puts on the wire.
async fn sent(
    handle: &ModuleHandle,
    wire: &mut mpsc::Receiver<Frame>,
    refresh: bool,
) -> (Frame, JoinHandle<Outcome>) {
    let caller = handle.clone();
    let call = tokio::spawn(async move { caller.trust_keys_get(refresh).await });
    let request = timeout(BUDGET, wire.recv()).await.unwrap().unwrap();
    (request, call)
}

fn answer(handle: &ModuleHandle, request: &Frame, ty: FrameType, body: &str) {
    let corr = request.header.corr;
    let frame = Frame::build(
        ty,
        crate::control_flags(),
        0,
        0,
        corr,
        body.as_bytes().to_vec(),
    );
    assert!(handle.handle_control_reply(frame.unwrap()));
}

async fn ended(call: JoinHandle<Outcome>) -> Outcome {
    timeout(BUDGET, call).await.unwrap().unwrap()
}

fn assert_nothing_waits(handle: &ModuleHandle) {
    assert!(handle.shared().lock_inner().pending_trust_keys.is_empty());
}

#[tokio::test]
async fn trust_keys_returns_the_stored_list_without_a_refresh() {
    let (handle, mut wire) = module(&[TRUST_KEYS_GET_OP]);
    let (request, call) = sent(&handle, &mut wire, false).await;
    assert_eq!(
        (
            request.header.ty,
            request.header.channel,
            request.header.epoch
        ),
        (FrameType::Request, 0, 0)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&request.body).unwrap(),
        json!({"op": "trust.keys_get"})
    );
    let body = json!({"op": "trust.keys_get", "source": "local", "envelope": ENVELOPE});
    answer(&handle, &request, FrameType::Response, &body.to_string());
    let reply = ended(call).await.unwrap();
    assert_eq!(reply.envelope.as_deref(), Some(ENVELOPE));
    let source = TrustKeysSource::Local;
    assert_eq!(reply.result, TrustKeysResult::Local { source });
    assert_nothing_waits(&handle);

    let (request, call) = sent(&handle, &mut wire, false).await;
    let empty = r#"{"op":"trust.keys_get","source":"local","envelope":null}"#;
    answer(&handle, &request, FrameType::Response, empty);
    assert_eq!(ended(call).await.unwrap().envelope, None);
}

#[tokio::test]
async fn trust_keys_refresh_reports_each_outcome() {
    let (handle, mut wire) = module(&[TRUST_KEYS_GET_OP]);
    for (word, refresh) in [
        ("advanced", TrustKeysRefresh::Advanced),
        ("unchanged", TrustKeysRefresh::Unchanged),
        ("failed", TrustKeysRefresh::Failed),
    ] {
        let (request, call) = sent(&handle, &mut wire, true).await;
        assert_eq!(
            serde_json::from_slice::<Value>(&request.body).unwrap(),
            json!({"op": "trust.keys_get", "refresh": true})
        );
        let body = json!({"op": "trust.keys_get", "refresh": word, "envelope": ENVELOPE});
        answer(&handle, &request, FrameType::Response, &body.to_string());
        let reply = ended(call).await.unwrap();
        assert_eq!(reply.result, TrustKeysResult::Refreshed { refresh });
        assert_eq!(reply.envelope.as_deref(), Some(ENVELOPE));
    }
}

#[tokio::test]
async fn trust_keys_sends_nothing_to_a_daemon_without_the_operation() {
    let (handle, mut wire) = module(&["catalog.update"]);
    for refresh in [false, true] {
        let result = timeout(BUDGET, handle.trust_keys_get(refresh)).await;
        assert!(matches!(result, Ok(Err(TrustKeysError::Unsupported))));
    }
    assert!(matches!(
        wire.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(!handle.is_closed());
}

#[tokio::test]
async fn trust_keys_keeps_the_daemons_refusal() {
    let (handle, mut wire) = module(&[TRUST_KEYS_GET_OP]);
    for code in ["busy", "local_state_damaged", "a_code_from_a_newer_daemon"] {
        let (request, call) = sent(&handle, &mut wire, false).await;
        let body = json!({"code": code, "message": "why", "detail": {"a": 1}});
        answer(&handle, &request, FrameType::Error, &body.to_string());
        let error = ended(call).await.unwrap_err();
        assert_eq!(error.code(), Some(code));
        let TrustKeysError::Refused(refusal) = error else {
            panic!("expected the daemon's refusal, got {error:?}");
        };
        assert_eq!(refusal.message, "why");
        assert_eq!(refusal.detail, Some(json!({"a": 1})));
    }
    assert!(!handle.is_closed());
}

#[tokio::test]
async fn trust_keys_refuses_malformed_and_mismatched_replies() {
    use FrameType::{Error, Response};
    let (handle, mut wire) = module(&[TRUST_KEYS_GET_OP]);
    let local = r#"{"op":"trust.keys_get","source":"local","envelope":"x"}"#;
    let refreshed = r#"{"op":"trust.keys_get","refresh":"unchanged","envelope":"x"}"#;
    for (refresh, ty, body) in [
        (false, Response, "not json"),
        (false, Response, "{}"),
        (false, Response, r#"{"op":"trust.keys_get","envelope":"x"}"#),
        (
            false,
            Response,
            r#"{"op":"another.op","source":"local","envelope":"x"}"#,
        ),
        (
            false,
            Response,
            r#"{"op":"trust.keys_get","source":"local","envelope":7}"#,
        ),
        (
            true,
            Response,
            r#"{"op":"trust.keys_get","refresh":"later","envelope":"x"}"#,
        ),
        (false, Error, "not json"),
        // Well formed, but the answer to the other question.
        (true, Response, local),
        (false, Response, refreshed),
    ] {
        let (request, call) = sent(&handle, &mut wire, refresh).await;
        answer(&handle, &request, ty, body);
        let result = ended(call).await;
        assert!(
            matches!(result, Err(TrustKeysError::Protocol(_))),
            "{body}: {result:?}"
        );
    }
    assert!(!handle.is_closed());
    assert_nothing_waits(&handle);
}

/// A later daemon may add fields. A module built today must still get its list.
#[tokio::test]
async fn trust_keys_ignores_reply_fields_it_does_not_know() {
    let (handle, mut wire) = module(&[TRUST_KEYS_GET_OP]);
    for (refresh, body) in [
        (
            false,
            r#"{"op":"trust.keys_get","source":"local","envelope":"x","later":1}"#,
        ),
        (
            true,
            r#"{"op":"trust.keys_get","refresh":"advanced","envelope":"x","later":1}"#,
        ),
    ] {
        let (request, call) = sent(&handle, &mut wire, refresh).await;
        answer(&handle, &request, FrameType::Response, body);
        let reply = ended(call).await.unwrap();
        assert_eq!(reply.envelope.as_deref(), Some("x"), "{body}");
    }
}

#[tokio::test]
async fn trust_keys_ends_when_the_connection_is_lost() {
    let (handle, mut wire) = module(&[TRUST_KEYS_GET_OP]);
    let (_, call) = sent(&handle, &mut wire, true).await;
    handle.close_connection();
    let result = ended(call).await;
    assert!(matches!(result, Err(TrustKeysError::ConnectionClosed)));
    let result = timeout(BUDGET, handle.trust_keys_get(false)).await.unwrap();
    assert!(matches!(result, Err(TrustKeysError::ConnectionClosed)));
}

#[tokio::test]
async fn trust_keys_follows_the_advertisement_of_a_replaced_connection() {
    let (handle, mut old_wire) = module(&[TRUST_KEYS_GET_OP]);
    let (writer, mut new_wire) = mpsc::channel(4);
    let ack = ack(&[]);
    let next = ModuleHandleShared::new(
        &ack,
        writer,
        2,
        CancellationToken::new(),
        tokio::runtime::Handle::current(),
    );
    handle.generations.install(&ack, next);
    let result = timeout(BUDGET, handle.trust_keys_get(false)).await.unwrap();
    assert!(matches!(result, Err(TrustKeysError::Unsupported)));
    assert!(old_wire.try_recv().is_err());
    assert!(new_wire.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn trust_keys_waits_longer_for_a_refresh_than_the_daemons_network_limit() {
    let (handle, _wire) = module(&[TRUST_KEYS_GET_OP]);
    for (refresh, seconds) in [(false, 10), (true, 45)] {
        let started = tokio::time::Instant::now();
        let result = handle.trust_keys_get(refresh).await;
        assert!(matches!(result, Err(TrustKeysError::Timeout)));
        assert_eq!(started.elapsed().as_secs(), seconds);
        assert_nothing_waits(&handle);
    }
}
