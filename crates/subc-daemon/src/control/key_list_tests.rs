use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{json, Value};
use subc_protocol::session::{TrustKeysGet, TrustKeysRefresh, TrustKeysReply, TRUST_KEYS_GET_OP};

use super::{
    tests::{hello_frame, hello_via_sink, route_ctx},
    *,
};
use crate::bootstrap::{KeyListReadError, KeyListSource};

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
async fn key_list_serves_unmodified_envelopes_with_explicit_outcomes_only_to_modules() {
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
    let reply = request(&handler, &module, local.clone()).await;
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
    let (client, _rx) = route_ctx(ConnectionId::new(2));
    let refusal = request(&handler, &client, local).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&refusal.body).unwrap()["code"],
        "not_registered"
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn key_list_refresh_does_not_hold_up_the_modules_other_requests() {
    use crate::{read_frame, server::config_test_module_connection_loop, write_frame, Router};

    let (finish, wait) = std::sync::mpsc::channel();
    let handler = ControlHandler {
        key_list_source: Some(Arc::new(SlowRefresh(std::sync::Mutex::new(wait)))),
        ..ControlHandler::default()
    };
    let (_, mut module, _server) = config_test_module_connection_loop(Arc::new(
        Router::with_control_handler(Arc::new(handler)),
    ));
    async fn next(module: &mut tokio::io::DuplexStream) -> Frame {
        tokio::time::timeout(std::time::Duration::from_secs(10), read_frame(module))
            .await
            .expect("a refresh in progress must not stop the daemon reading this connection")
            .unwrap()
            .unwrap()
    }
    write_frame(&mut module, &hello_frame("fixture", PROTOCOL_VERSION, 1))
        .await
        .unwrap();
    assert_eq!(next(&mut module).await.header.ty, FrameType::HelloAck);
    for (corr, refresh) in [(2, true), (3, false)] {
        let body = serde_json::to_vec(&TrustKeysGet::new(refresh)).unwrap();
        let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, corr, body).unwrap();
        write_frame(&mut module, &frame).await.unwrap();
    }
    let local = next(&mut module).await;
    assert_eq!(
        (local.header.ty, local.header.corr),
        (FrameType::Response, 3)
    );
    finish.send(()).unwrap();
    let refreshed = next(&mut module).await;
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
