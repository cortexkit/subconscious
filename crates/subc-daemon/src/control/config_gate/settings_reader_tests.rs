//! Slow settings requests through the real connection reader: what else the
//! connection sends is handled while they run.

use super::*;
use subc_protocol::manifest::{Concurrency, ModuleManifest};
use tokio::io::DuplexStream;

struct Admitted;
impl crate::config_gate::ReviewAdmission for Admitted {
    fn check(&self, _: &crate::registry::ModuleRegistration) -> Result<(), GateError> {
        Ok(())
    }
}

/// Connect a client of this computer's owner to the reader of `handler`.
fn connect(
    handler: &ControlHandler,
) -> (
    DuplexStream,
    tokio::task::JoinHandle<Result<(), crate::ConnectionError>>,
) {
    let router = Arc::new(crate::Router::with_control_handler(Arc::new(
        handler.clone(),
    )));
    let (connection, socket, server) = crate::server::config_test_connection_loop(router);
    let mut peers = handler.observed_peers.lock().unwrap();
    let owner = peers[&ConnectionId::new(77)].clone();
    peers.insert(connection, owner);
    drop(peers);
    (socket, server)
}

async fn send(socket: &mut DuplexStream, ty: FrameType, corr: u64) {
    let frame = Frame::build(ty, control_flags(), 0, 0, corr, vec![]).unwrap();
    crate::write_frame(socket, &frame).await.unwrap();
}

async fn ask(socket: &mut DuplexStream, corr: u64, body: Value) {
    crate::write_frame(socket, &request_with_corr(body, corr))
        .await
        .unwrap();
}

async fn next(socket: &mut DuplexStream) -> Frame {
    tokio::time::timeout(Duration::from_secs(10), crate::read_frame(socket))
        .await
        .expect("the connection must go on while a settings request runs")
        .unwrap()
        .unwrap()
}

/// The next frame is the answer to a Ping that is sent now.
async fn answers_a_ping(socket: &mut DuplexStream, corr: u64) {
    send(socket, FrameType::Ping, corr).await;
    let frame = next(socket).await;
    assert_eq!(
        (frame.header.ty, frame.header.corr),
        (FrameType::Pong, corr)
    );
}

async fn close(
    socket: DuplexStream,
    server: tokio::task::JoinHandle<Result<(), crate::ConnectionError>>,
) {
    drop(socket);
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("a running settings request must end with its connection")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn a_settings_watch_that_reads_its_first_state_lets_other_frames_pass() {
    let rig = SettingsRig::new();
    let handler = handler(&rig);
    let (mut socket, server) = connect(&handler);
    let watch = json!({"op":"config.watch","modules":["sample-reader"]});

    // Hold the first look at the settings until `release` is dropped.
    let (release, held) = std::sync::mpsc::channel::<()>();
    let (reached, reading) = tokio::sync::oneshot::channel();
    let mut reached = Some(reached);
    *rig.owner.settings_observation_hook.lock().unwrap() = Some(Box::new(move || {
        if let Some(reached) = reached.take() {
            let _ = reached.send(());
        }
        let _ = held.recv();
    }));
    ask(&mut socket, 91, watch.clone()).await;
    tokio::time::timeout(Duration::from_secs(10), reading)
        .await
        .expect("the watch reads the settings")
        .unwrap();
    answers_a_ping(&mut socket, 92).await;

    // While it waits, the subscription counts: its number is taken, and a
    // CANCEL ends it.
    ask(&mut socket, 91, watch.clone()).await;
    let duplicate = next(&mut socket).await;
    assert_eq!(duplicate.header.ty, FrameType::Error);
    assert_eq!(
        serde_json::from_slice::<Value>(&duplicate.body).unwrap()["code"],
        "duplicate_subscription"
    );
    send(&mut socket, FrameType::Cancel, 91).await;
    answers_a_ping(&mut socket, 93).await;
    assert!(handler.config_settings_streams.lock().unwrap().is_empty());

    drop(release);
    ask(&mut socket, 94, watch).await;
    let opened = next(&mut socket).await;
    assert_eq!(
        (opened.header.ty, opened.header.corr),
        (FrameType::StreamData, 94)
    );
    close(socket, server).await;
    assert!(handler.config_settings_streams.lock().unwrap().is_empty());
}

/// An editor can leave a file half written for a moment.
#[tokio::test(start_paused = true)]
async fn a_settings_watch_opens_with_a_broken_file_only_after_a_second_look() {
    let rig = SettingsRig::new();
    rig.write(b"{");
    let handler = handler(&rig);
    let (ctx, mut rx) = context();
    let since = tokio::time::Instant::now();
    let watch = request(json!({"op":"config.watch","modules":["sample-reader"]}));
    handler.handle_control_frame(&ctx, watch).await.unwrap();
    let opened = event(&mut rx).await;
    assert_eq!(opened["event"], "resync");
    assert_eq!(opened["modules"][0]["file_error"]["code"], "value_invalid");
    assert!(since.elapsed() >= Duration::from_secs(2));
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

#[tokio::test]
async fn a_settings_plan_that_waits_for_a_silent_module_lets_other_frames_pass() {
    let rig = SettingsRig::new();
    rig.stamp();
    rig.activate();
    rig.write(br#"{"limit":5,"credential":{"vault_ref":"sample-reference"}}"#);
    let handler = handler(&rig).with_config_review_admission(Arc::new(Admitted));
    let reviewer = ConnectionId::new(10);
    handler
        .registry
        .register_with_control_ops(
            ModuleManifest::builder("sample-reader", "0.1.0").build(),
            PROTOCOL_VERSION,
            reviewer,
            vec!["config.review".into()],
        )
        .unwrap();
    let (tx, mut to_module) = tokio::sync::mpsc::channel(8);
    handler
        .forwarding
        .register_module_connection(
            reviewer,
            "sample-reader".into(),
            PROTOCOL_VERSION,
            Concurrency::ModuleManaged,
            crate::FrameSink::new(tx),
        )
        .unwrap();
    let (mut socket, server) = connect(&handler);

    ask(&mut socket, 91, json!({"op":"config.plan"})).await;
    let review = tokio::time::timeout(Duration::from_secs(10), to_module.recv())
        .await
        .unwrap()
        .unwrap()
        .frame;
    assert_eq!(review.header.ty, FrameType::Request);
    answers_a_ping(&mut socket, 92).await;

    // The next plan of this connection waits until the first one has ended. It
    // asks no module itself.
    ask(&mut socket, 93, json!({"op":"config.unstamp"})).await;
    answers_a_ping(&mut socket, 94).await;
    assert!(to_module.try_recv().is_err());

    // An apply waits, too, and one that was withdrawn meanwhile changes nothing.
    let digest = subc_config::raw_digest(b"plan");
    ask(
        &mut socket,
        95,
        json!({"op":"config.apply","digest":digest}),
    )
    .await;
    send(&mut socket, FrameType::Cancel, 95).await;
    answers_a_ping(&mut socket, 96).await;

    // A withdrawn plan gets no answer and gives its turn to the next.
    send(&mut socket, FrameType::Cancel, 91).await;
    let mut answers = BTreeMap::new();
    while answers.len() < 2 {
        let frame = next(&mut socket).await;
        answers.insert(frame.header.corr, frame);
    }
    assert_eq!(answers.keys().copied().collect::<Vec<_>>(), [93, 95]);
    assert_eq!(answers[&95].header.ty, FrameType::Error);
    assert_eq!(
        serde_json::from_slice::<Value>(&answers[&95].body).unwrap()["code"],
        "approval_surface_unavailable"
    );

    // A plan that still runs ends with its connection.
    ask(&mut socket, 97, json!({"op":"config.plan"})).await;
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(10), to_module.recv())
            .await
            .unwrap()
            .unwrap()
            .frame;
        if frame.header.ty == FrameType::Request {
            break;
        }
    }
    close(socket, server).await;
}

/// The service made a module's channel itself, so nobody was observed on it. The
/// module may read there what it could read on a connection that it opens, and
/// nothing more.
#[cfg(unix)]
#[tokio::test]
async fn a_module_reads_settings_state_on_the_channel_it_registered_on() {
    let settings = SettingsRig::new();
    let owner = settings.owner.clone();
    let mut rig =
        super::super::super::claims::tests::rig_with(|handler| handler.with_config_runtime(owner))
            .await;
    let asked = |corr, body: Value| request_with_corr(body, corr);

    let router = rig.router.clone();
    let modules = rig
        .primary
        .call(&router, asked(2, json!({"op":"config.modules"})))
        .await;
    let body: Value = serde_json::from_slice(&modules.body).unwrap();
    assert_eq!(modules.header.ty, FrameType::Response, "{body}");
    assert_eq!(body["stamped"], false, "{body}");
    let levels = rig
        .primary
        .call(&router, asked(8, json!({"op":"config.safety_levels"})))
        .await;
    let body: Value = serde_json::from_slice(&levels.body).unwrap();
    assert_eq!(levels.header.ty, FrameType::Response, "{body}");
    assert!(body["entries"].is_array(), "{body}");

    let watch = rig
        .primary
        .call(&router, asked(3, json!({"op":"config.watch"})))
        .await;
    let body: Value = serde_json::from_slice(&watch.body).unwrap();
    assert_eq!(watch.header.ty, FrameType::StreamData, "{body}");
    assert_eq!(body["event"], "resync", "{body}");
    rig.handler
        .cancel_config_settings_subscription(rig.primary.connection.id(), 3);

    for (corr, body) in [
        (4, json!({"op":"config.stamp"})),
        (5, json!({"op":"config.unstamp"})),
        (
            6,
            json!({"op":"config.plan","base_generations":{"sample-reader":0},"edits":[]}),
        ),
    ] {
        let reply = rig.primary.call(&router, asked(corr, body.clone())).await;
        let refusal: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(refusal["code"], "owner_required", "{body}: {refusal}");
    }

    // Once the module's program has ended, its channel stands for nobody, and the
    // service closes it without an answer.
    rig.spawn.retire_registration_channel();
    let reply = rig
        .handler
        .handle_control_frame(&rig.primary.ctx, asked(7, json!({"op":"config.modules"})))
        .await
        .unwrap();
    assert!(reply.is_empty(), "{reply:?}");
}
