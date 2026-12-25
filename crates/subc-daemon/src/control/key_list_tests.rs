use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{json, Value};
use subc_protocol::session::{TrustKeysGet, TrustKeysRefresh, TrustKeysReply, TRUST_KEYS_GET_OP};

use super::{
    tests::{hello_frame, hello_via_sink, route_ctx},
    *,
};
use crate::{
    bootstrap::{KeyListReadError, KeyListSource},
    operator_apps::OperatorAppStamp,
};

const ENVELOPE: &str = "{ \"document\": \"{\\\"fixture\\\":true}\", \"key_id\": \"fleet-test-root-1\", \"signature\": \"test\" }\n";

#[derive(Debug, Default)]
struct Fixture(AtomicUsize);

impl KeyListSource for Fixture {
    fn local(&self) -> Result<Option<String>, KeyListReadError> {
        Ok(Some(ENVELOPE.into()))
    }

    fn refresh(&self) -> (Option<String>, TrustKeysRefresh) {
        let outcome = match self.0.fetch_add(1, Ordering::Relaxed) {
            0 => TrustKeysRefresh::Advanced,
            1 => TrustKeysRefresh::Unchanged,
            _ => TrustKeysRefresh::Failed,
        };
        (self.local().unwrap(), outcome)
    }
}

#[derive(Debug)]
struct LocalFixture(Option<KeyListReadError>);

impl KeyListSource for LocalFixture {
    fn local(&self) -> Result<Option<String>, KeyListReadError> {
        self.0.map_or(Ok(None), Err)
    }

    fn refresh(&self) -> (Option<String>, TrustKeysRefresh) {
        (None, TrustKeysRefresh::Failed)
    }
}

async fn request(handler: &ControlHandler, ctx: &RouteCtx, body: Vec<u8>) -> Frame {
    let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, 5, body).unwrap();
    let [reply]: [Frame; 1] = handler
        .handle_control_frame(ctx, frame)
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(reply.header.corr, 5);
    reply
}

#[tokio::test]
async fn key_list_serves_modules_unmodified_envelopes_with_explicit_outcomes() {
    let source = Arc::new(Fixture::default());
    let handler = ControlHandler {
        key_list_source: Some(source.clone()),
        ..ControlHandler::default()
    };
    let (module, mut rx) = route_ctx(ConnectionId::new(1));
    let ack = hello_via_sink(
        &handler,
        &module,
        &mut rx,
        hello_frame("fixture", PROTOCOL_VERSION, 1),
    )
    .await;
    let ack: ModuleHelloAckBody = serde_json::from_slice(&ack.body).unwrap();
    assert!(ack.subc_ops.iter().any(|op| op == TRUST_KEYS_GET_OP));

    let local = serde_json::to_vec(&TrustKeysGet::new(false)).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&local).unwrap(),
        json!({"op": TRUST_KEYS_GET_OP})
    );
    let reply = request(&handler, &module, local).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&reply.body).unwrap(),
        json!({"op": TRUST_KEYS_GET_OP, "source": "local", "envelope": ENVELOPE})
    );
    let typed: TrustKeysReply = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(typed.envelope.unwrap().as_bytes(), ENVELOPE.as_bytes());
    assert_eq!(source.0.load(Ordering::Relaxed), 0);

    for outcome in ["advanced", "unchanged", "failed"] {
        let reply = request(
            &handler,
            &module,
            serde_json::to_vec(&TrustKeysGet::new(true)).unwrap(),
        )
        .await;
        assert_eq!(
            serde_json::from_slice::<Value>(&reply.body).unwrap(),
            json!({"op": TRUST_KEYS_GET_OP, "refresh": outcome, "envelope": ENVELOPE})
        );
    }
    let malformed = request(
        &handler,
        &module,
        br#"{"op":"trust.keys_get","refresh":"yes"}"#.to_vec(),
    )
    .await;
    assert_eq!(
        serde_json::from_slice::<Value>(&malformed.body).unwrap()["code"],
        "invalid_control_body"
    );
    assert_eq!(source.0.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn key_list_is_not_advertised_without_a_source() {
    let handler = ControlHandler::default();
    let (module, mut rx) = route_ctx(ConnectionId::new(1));
    let ack = hello_via_sink(
        &handler,
        &module,
        &mut rx,
        hello_frame("fixture", PROTOCOL_VERSION, 1),
    )
    .await;
    let ack: ModuleHelloAckBody = serde_json::from_slice(&ack.body).unwrap();
    assert!(!ack.subc_ops.iter().any(|op| op == TRUST_KEYS_GET_OP));
    let reply = request(
        &handler,
        &module,
        serde_json::to_vec(&TrustKeysGet::new(false)).unwrap(),
    )
    .await;
    assert_eq!(
        serde_json::from_slice::<Value>(&reply.body).unwrap()["code"],
        "not_available"
    );
}

#[tokio::test]
async fn key_list_local_read_only_returns_null_for_an_empty_store() {
    let mut handler = ControlHandler {
        key_list_source: Some(Arc::new(LocalFixture(None))),
        ..ControlHandler::default()
    };
    let (module, mut rx) = route_ctx(ConnectionId::new(1));
    hello_via_sink(
        &handler,
        &module,
        &mut rx,
        hello_frame("fixture", PROTOCOL_VERSION, 1),
    )
    .await;
    let body = serde_json::to_vec(&TrustKeysGet::new(false)).unwrap();
    let reply = request(&handler, &module, body.clone()).await;
    assert_eq!(reply.header.ty, FrameType::Response);
    assert_eq!(
        serde_json::from_slice::<Value>(&reply.body).unwrap(),
        json!({"op": TRUST_KEYS_GET_OP, "source": "local", "envelope": null})
    );
    for (error, code) in [
        (KeyListReadError::LocalStateDamaged, "local_state_damaged"),
        (KeyListReadError::Busy, "busy"),
    ] {
        handler.key_list_source = Some(Arc::new(LocalFixture(Some(error))));
        let reply = request(&handler, &module, body.clone()).await;
        assert_eq!(reply.header.ty, FrameType::Error);
        assert_eq!(
            serde_json::from_slice::<Value>(&reply.body).unwrap()["code"],
            code
        );
    }
}

/// A source whose refresh waits until the test lets it finish.
#[derive(Debug)]
struct SlowRefresh(std::sync::Mutex<std::sync::mpsc::Receiver<()>>);

impl KeyListSource for SlowRefresh {
    fn local(&self) -> Result<Option<String>, KeyListReadError> {
        Ok(Some(ENVELOPE.into()))
    }

    fn refresh(&self) -> (Option<String>, TrustKeysRefresh) {
        self.0
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap();
        (Some(ENVELOPE.into()), TrustKeysRefresh::Advanced)
    }
}

async fn next_frame(socket: &mut tokio::io::DuplexStream) -> Frame {
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        crate::read_frame(socket),
    )
    .await
    .expect("a refresh in progress must not stop the daemon reading this connection")
    .unwrap()
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn key_list_refresh_does_not_hold_up_the_modules_other_requests() {
    use crate::{server::config_test_module_connection_loop, write_frame, Router};

    let (finish, wait) = std::sync::mpsc::channel();
    let handler = ControlHandler {
        key_list_source: Some(Arc::new(SlowRefresh(std::sync::Mutex::new(wait)))),
        ..ControlHandler::default()
    };
    let (_, mut module, _server) = config_test_module_connection_loop(Arc::new(
        Router::with_control_handler(Arc::new(handler)),
    ));
    write_frame(&mut module, &hello_frame("fixture", PROTOCOL_VERSION, 1))
        .await
        .unwrap();
    assert_eq!(next_frame(&mut module).await.header.ty, FrameType::HelloAck);
    for (corr, refresh) in [(2, true), (3, false)] {
        let body = serde_json::to_vec(&TrustKeysGet::new(refresh)).unwrap();
        let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, corr, body).unwrap();
        write_frame(&mut module, &frame).await.unwrap();
    }
    let local = next_frame(&mut module).await;
    assert_eq!(
        (local.header.ty, local.header.corr),
        (FrameType::Response, 3)
    );
    finish.send(()).unwrap();
    let refreshed = next_frame(&mut module).await;
    assert_eq!(
        (refreshed.header.ty, refreshed.header.corr),
        (FrameType::Response, 2)
    );
}

/// Counts refreshes that are waiting, and holds them until the test ends them.
#[derive(Debug, Default)]
struct CountedRefreshes {
    waiting: AtomicUsize,
    finish: std::sync::atomic::AtomicBool,
}

impl KeyListSource for CountedRefreshes {
    fn local(&self) -> Result<Option<String>, KeyListReadError> {
        Ok(Some(ENVELOPE.into()))
    }

    fn refresh(&self) -> (Option<String>, TrustKeysRefresh) {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let started = std::time::Instant::now();
        while !self.finish.load(Ordering::SeqCst) && started.elapsed().as_secs() < 30 {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        (Some(ENVELOPE.into()), TrustKeysRefresh::Unchanged)
    }
}

#[tokio::test]
async fn key_list_refreshes_beyond_the_limit_wait_without_holding_up_plain_reads() {
    use std::time::Duration;

    const LIMIT: usize = 8;
    let source = Arc::new(CountedRefreshes::default());
    let handler = Arc::new(ControlHandler {
        key_list_source: Some(source.clone()),
        ..ControlHandler::default()
    });
    let body = |refresh| serde_json::to_vec(&TrustKeysGet::new(refresh)).unwrap();
    let frame = |corr, refresh| {
        Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            corr,
            body(refresh),
        )
        .unwrap()
    };
    let calls: Vec<_> = (0..LIMIT as u64 + 4)
        .map(|corr| {
            let (handler, frame) = (handler.clone(), frame(corr, true));
            tokio::spawn(async move { handler.handle_trust_keys_get(frame).await })
        })
        .collect();
    tokio::time::timeout(Duration::from_secs(10), async {
        while source.waiting.load(Ordering::SeqCst) < LIMIT {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("refreshes up to the limit run together");
    let read = handler.handle_trust_keys_get(frame(100, false));
    let read = tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .expect("a plain read does not wait for refreshes")
        .unwrap();
    assert_eq!(read[0].header.ty, FrameType::Response);
    // Give refreshes over the limit time to start, if anything let them.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(source.waiting.load(Ordering::SeqCst), LIMIT);
    source.finish.store(true, Ordering::SeqCst);
    for call in calls {
        let reply = call.await.unwrap().unwrap();
        assert_eq!(reply[0].header.ty, FrameType::Response);
    }
}

fn with_source(source: Arc<dyn KeyListSource>) -> ControlHandler {
    ControlHandler {
        key_list_source: Some(source),
        ..ControlHandler::default()
    }
}

fn mark_as_desktop(handler: &ControlHandler, connection: ConnectionId) {
    handler.operator_apps.lock().unwrap().insert(
        connection,
        OperatorAppStamp::fixture("alfonso-desktop", 4242),
    );
}

fn get(refresh: bool) -> Vec<u8> {
    serde_json::to_vec(&TrustKeysGet::new(refresh)).unwrap()
}

fn code(frame: &Frame) -> String {
    assert_eq!(frame.header.ty, FrameType::Error);
    let body: Value = serde_json::from_slice(&frame.body).unwrap();
    body["code"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn key_list_refresh_is_only_for_the_desktop_app() {
    let source = Arc::new(Fixture::default());
    let handler = with_source(source.clone());
    let (plain, _plain_rx) = route_ctx(ConnectionId::new(1));
    let (other_app, _other_rx) = route_ctx(ConnectionId::new(2));
    handler.operator_apps.lock().unwrap().insert(
        other_app.connection_id,
        OperatorAppStamp::fixture("another-app", 4243),
    );
    for client in [&plain, &other_app] {
        let stored = request(&handler, client, get(false)).await;
        assert_eq!(stored.header.ty, FrameType::Response);
        let refused = request(&handler, client, get(true)).await;
        assert_eq!(code(&refused), "operator_carrier_required");
        let malformed = br#"{"op":"trust.keys_get","refresh":"yes"}"#.to_vec();
        let malformed = request(&handler, client, malformed).await;
        assert_eq!(code(&malformed), "invalid_control_body");
    }
    assert_eq!(source.0.load(Ordering::Relaxed), 0);

    mark_as_desktop(&handler, plain.connection_id);
    let refreshed = request(&handler, &plain, get(true)).await;
    assert_eq!(refreshed.header.ty, FrameType::Response);
    assert_eq!(source.0.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn key_list_answers_clients_with_the_modules_bytes() {
    let done = CountedRefreshes {
        finish: true.into(),
        ..CountedRefreshes::default()
    };
    let sources: [Arc<dyn KeyListSource>; 4] = [
        Arc::new(done),
        Arc::new(LocalFixture(None)),
        Arc::new(LocalFixture(Some(KeyListReadError::Busy))),
        Arc::new(LocalFixture(Some(KeyListReadError::LocalStateDamaged))),
    ];
    for source in sources {
        let handler = with_source(source);
        let (module, mut rx) = route_ctx(ConnectionId::new(1));
        hello_via_sink(
            &handler,
            &module,
            &mut rx,
            hello_frame("fixture", PROTOCOL_VERSION, 1),
        )
        .await;
        let (client, _client_rx) = route_ctx(ConnectionId::new(2));
        mark_as_desktop(&handler, client.connection_id);
        for refresh in [false, true] {
            let expected = request(&handler, &module, get(refresh)).await;
            let reply = request(&handler, &client, get(refresh)).await;
            assert_eq!(reply.header.ty, expected.header.ty);
            assert_eq!(reply.body, expected.body);
        }
    }
}

#[tokio::test]
async fn key_list_is_listed_and_known_to_clients_only_with_a_source() {
    let (client, _rx) = route_ctx(ConnectionId::new(1));
    for served in [false, true] {
        let handler = if served {
            with_source(Arc::new(Fixture::default()))
        } else {
            ControlHandler::default()
        };
        for op in ["server.describe", "catalog.list"] {
            let body = serde_json::to_vec(&json!({ "op": op })).unwrap();
            let reply = request(&handler, &client, body).await;
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            let listed = body["subc_ops"].as_array().unwrap();
            assert!(!listed.is_empty());
            assert_eq!(listed.contains(&json!(TRUST_KEYS_GET_OP)), served, "{op}");
        }
        let unknown = request(&handler, &client, br#"{"op":"no.such_op"}"#.to_vec()).await;
        assert_eq!(code(&unknown), "unknown_control_op");
        for refresh in [false, true] {
            let reply = request(&handler, &client, get(refresh)).await;
            let expected = match (served, refresh) {
                (false, _) => "unknown_control_op",
                (true, true) => "operator_carrier_required",
                (true, false) => {
                    assert_eq!(reply.header.ty, FrameType::Response);
                    continue;
                }
            };
            assert_eq!(code(&reply), expected);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn key_list_refresh_does_not_hold_up_the_desktops_other_requests() {
    use crate::{server::config_test_connection_loop, write_frame, Router};

    let (finish, wait) = std::sync::mpsc::channel();
    let handler = Arc::new(with_source(Arc::new(SlowRefresh(std::sync::Mutex::new(
        wait,
    )))));
    let router = Router::with_control_handler(handler.clone());
    let (id, mut desktop, _server) = config_test_connection_loop(Arc::new(router));
    mark_as_desktop(&handler, id);
    let describe = br#"{"op":"server.describe"}"#.to_vec();
    for (corr, body) in [(2, get(true)), (3, describe), (4, get(false))] {
        let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, corr, body).unwrap();
        write_frame(&mut desktop, &frame).await.unwrap();
    }
    let mut answered = Vec::new();
    for _ in 0..2 {
        let reply = next_frame(&mut desktop).await;
        assert_eq!(reply.header.ty, FrameType::Response);
        answered.push(reply.header.corr);
    }
    answered.sort_unstable();
    assert_eq!(answered, [3, 4]);
    finish.send(()).unwrap();
    let refreshed = next_frame(&mut desktop).await;
    assert_eq!(
        (refreshed.header.ty, refreshed.header.corr),
        (FrameType::Response, 2)
    );
}

/// The public list from the test key set, with a refresh outcome to choose.
#[derive(Debug)]
struct Sample(Option<TrustKeysRefresh>);

impl KeyListSource for Sample {
    fn local(&self) -> Result<Option<String>, KeyListReadError> {
        let list = include_str!("../../../subc-core/src/setup/key_list/test-bundle.json");
        Ok(self.0.map(|_| list.trim_end_matches('\n').to_owned()))
    }

    fn refresh(&self) -> (Option<String>, TrustKeysRefresh) {
        (self.local().unwrap(), self.0.unwrap())
    }
}

#[tokio::test]
async fn trust_keys_get_v1_vectors() {
    use sha2::{Digest, Sha256};
    use TrustKeysRefresh::{Advanced, Failed, Unchanged};

    let mut files = vec![
        ("request.json", get(false)),
        ("request-refresh.json", get(true)),
    ];
    let (plain, desktop) = (ConnectionId::new(1), ConnectionId::new(2));
    for (name, stored, caller, refresh, ty) in [
        (
            "reply-stored.json",
            Some(Unchanged),
            plain,
            false,
            FrameType::Response,
        ),
        (
            "reply-none-stored.json",
            None,
            plain,
            false,
            FrameType::Response,
        ),
        (
            "reply-refresh-advanced.json",
            Some(Advanced),
            desktop,
            true,
            FrameType::Response,
        ),
        (
            "reply-refresh-unchanged.json",
            Some(Unchanged),
            desktop,
            true,
            FrameType::Response,
        ),
        (
            "reply-refresh-failed.json",
            Some(Failed),
            desktop,
            true,
            FrameType::Response,
        ),
        (
            "refresh-refused.error.json",
            Some(Unchanged),
            plain,
            true,
            FrameType::Error,
        ),
    ] {
        let handler = with_source(Arc::new(Sample(stored)));
        mark_as_desktop(&handler, desktop);
        let (ctx, _rx) = route_ctx(caller);
        let reply = request(&handler, &ctx, get(refresh)).await;
        assert_eq!(reply.header.ty, ty, "{name}");
        files.push((name, reply.body));
    }
    files.sort_unstable_by_key(|(name, _)| *name);
    let sums: String = files
        .iter()
        .map(|(name, bytes)| format!("{:x}  {name}\n", Sha256::digest(bytes)))
        .collect();
    files.push(("SHA256SUMS", sums.into_bytes()));

    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/trust-keys-get-v1");
    for (name, bytes) in files {
        let path = dir.join(name);
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            std::fs::write(&path, &bytes).unwrap();
        }
        let expected = std::fs::read(&path).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert!(
            bytes == expected,
            "{name} differs:\n  actual:   {}\n  expected: {}",
            String::from_utf8_lossy(&bytes),
            String::from_utf8_lossy(&expected)
        );
    }
}
