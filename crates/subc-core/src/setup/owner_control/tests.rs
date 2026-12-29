use super::*;

use std::{
    fs,
    sync::atomic::{AtomicU64, Ordering},
    thread,
};

use cortexkit_test_support::ScratchDir;
use serde_json::json;
use subc_transport::{
    authenticate_server,
    connection_file::{ConnectionInfo, Endpoint, LocalEndpoint, SCHEMA_VERSION},
};

/// Tests keep scratch and socket names short: a macOS Unix socket path must be
/// shorter than 104 bytes, and CI scratch roots already use most of that.
pub(in crate::setup) use super::ModuleControl;

pub(in crate::setup) fn script(
    connection: &Path,
    socket: &Path,
    handler: impl FnOnce(tokio::net::UnixStream) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>
        + Send
        + 'static,
) -> thread::JoinHandle<()> {
    script_within(connection, socket, Duration::from_secs(5), handler)
}

/// A service that can stop modules for their updates and needs no approval.
/// `change` answers whatever changes a module.
pub(in crate::setup) fn update_service(
    connection: &Path,
    socket: &Path,
    mut change: impl FnMut(&Value) -> Value + Send + 'static,
) -> thread::JoinHandle<()> {
    script_within(
        connection,
        socket,
        Duration::from_secs(120),
        |mut stream| {
            Box::pin(async move {
                while let Some(request) = read_frame(&mut stream).await.unwrap() {
                    let body: Value = serde_json::from_slice(&request.body).unwrap();
                    let reply = match body["op"].as_str().unwrap() {
                        "supervisor.authorize_module_control" => serde_json::to_value(
                            SupervisorAuthorizeModuleControlReply::not_required(),
                        )
                        .unwrap(),
                        "server.describe" => json!({
                            "op": "server.describe",
                            "subc_ops": ["supervisor.stop_for_update"],
                        }),
                        "supervisor.list" => json!({"op": "supervisor.list", "modules": []}),
                        _ => change(&body),
                    };
                    let response = Frame::build_with_version(
                        request.header.ver,
                        FrameType::Response,
                        request.header.flags,
                        0,
                        0,
                        request.header.corr,
                        serde_json::to_vec(&reply).unwrap(),
                    )
                    .unwrap();
                    write_frame(&mut stream, &response).await.unwrap();
                }
            })
        },
    )
}

fn script_within(
    connection: &Path,
    socket: &Path,
    limit: Duration,
    handler: impl FnOnce(tokio::net::UnixStream) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>
        + Send
        + 'static,
) -> thread::JoinHandle<()> {
    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let info = ConnectionInfo {
        schema: SCHEMA_VERSION,
        wire_version: Some(subc_protocol::PROTOCOL_VERSION),
        endpoints: vec![Endpoint {
            host: "127.0.0.1".into(),
            port: 43219,
        }],
        key: subc_transport::generate_key().unwrap(),
        daemon_id: subc_transport::generate_daemon_id().unwrap(),
        pid: std::process::id(),
        daemon_ver: "fixture".into(),
    };
    connection_file::write_atomic_with_local_endpoint(
        connection,
        &info,
        Some(&LocalEndpoint::Unix {
            path: socket.to_owned(),
        }),
    )
    .unwrap();
    thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let listener = tokio::net::UnixListener::from_std(listener).unwrap();
                let (mut stream, _) = time::timeout(limit, listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
                authenticate_server(
                    &mut stream,
                    &info.key,
                    &info.daemon_id,
                    &info.daemon_ver,
                    CONNECT_TIMEOUT,
                )
                .await
                .unwrap();
                time::timeout(limit, handler(stream)).await.unwrap();
            });
    })
}

pub(in crate::setup) async fn exchange(
    stream: &mut tokio::net::UnixStream,
    expected: Value,
    ty: FrameType,
    reply: Value,
) {
    exchange_before_reply(stream, expected, ty, reply, || {}).await;
}

pub(in crate::setup) async fn exchange_before_reply(
    stream: &mut tokio::net::UnixStream,
    expected: Value,
    ty: FrameType,
    reply: Value,
    before_reply: impl FnOnce(),
) {
    let asked = exchange_unless_closed(stream, expected, ty, reply, before_reply).await;
    assert!(asked, "no request");
}

/// Answers the next request, or says `false` when the caller has hung up.
pub(in crate::setup) async fn exchange_unless_closed(
    stream: &mut tokio::net::UnixStream,
    expected: Value,
    ty: FrameType,
    reply: Value,
    before_reply: impl FnOnce(),
) -> bool {
    let Some(request) = read_frame(stream).await.unwrap() else {
        return false;
    };
    assert_eq!(
        (request.header.ty, request.header.channel),
        (FrameType::Request, 0)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&request.body).unwrap(),
        expected
    );
    before_reply();
    let response = Frame::build_with_version(
        request.header.ver,
        ty,
        request.header.flags,
        0,
        0,
        request.header.corr,
        serde_json::to_vec(&reply).unwrap(),
    )
    .unwrap();
    write_frame(stream, &response).await.unwrap();
    true
}

fn authorize() -> Value {
    json!({"op":"supervisor.authorize_module_control"})
}

async fn auth(stream: &mut tokio::net::UnixStream, required: bool, lifetime: u64) {
    let reply = if required {
        SupervisorAuthorizeModuleControlReply::approved(lifetime)
    } else {
        SupervisorAuthorizeModuleControlReply::not_required()
    };
    exchange(
        stream,
        authorize(),
        FrameType::Response,
        serde_json::to_value(reply).unwrap(),
    )
    .await;
}

async fn list(stream: &mut tokio::net::UnixStream) {
    exchange(
        stream,
        json!({"op":"supervisor.list"}),
        FrameType::Response,
        json!({"op":"supervisor.list","modules":[]}),
    )
    .await;
}

async fn restart(stream: &mut tokio::net::UnixStream, id: &str) {
    exchange(
        stream,
        json!({"op":"supervisor.restart","module_id":id,"drain_timeout_ms":30000}),
        FrameType::Response,
        json!({"applied":true}),
    )
    .await;
    list(stream).await;
}

fn preflight(control: &ModuleControl, root: &Path) -> Result<(), String> {
    control.preflight_with(
        &root.join("ck-subc"),
        &root.join("store"),
        &root.join("daemon.jsonc"),
        || panic!("unexpected early start"),
    )
}

#[test]
fn defaults_keep_the_existing_module_control_sequence_on_one_socket() {
    let root = ScratchDir::new("oc-default");
    let conn = root.join("connection.json");
    let worker = script(&conn, &root.join("s.sock"), |mut stream| {
        Box::pin(async move {
            auth(&mut stream, false, 0).await;
            restart(&mut stream, "first").await;
            restart(&mut stream, "second").await;
            list(&mut stream).await;
            exchange(
                &mut stream,
                json!({"op":"supervisor.rescan"}),
                FrameType::Response,
                json!({"added":[]}),
            )
            .await;
            for enabled in [false, true] {
                list(&mut stream).await;
                exchange(
                    &mut stream,
                    json!({"op":"supervisor.set_enabled","module_id":"first","enabled":enabled}),
                    FrameType::Response,
                    json!({"applied":true}),
                )
                .await;
                list(&mut stream).await;
            }
            exchange(
                &mut stream,
                json!({"op":"supervisor.restart","module_id":"third","drain_timeout_ms":30000}),
                FrameType::Error,
                json!({"code":"existing_code","message":"existing failure"}),
            )
            .await;
            assert!(read_frame(&mut stream).await.unwrap().is_none());
        })
    });
    let control = ModuleControl::new(Some(&conn), "ck upgrade").unwrap();
    preflight(&control, &root).unwrap();
    for id in ["first", "second"] {
        assert!(control.clone().restart(id, Some(30000)).is_ok());
    }
    assert_eq!(control.rescan().ok(), Some(json!({"added":[]})));
    for enabled in [false, true] {
        assert!(control.set_enabled("first", enabled).is_ok());
    }
    let error = control.restart("third", Some(30000)).unwrap_err();
    assert_eq!(error.exited("module restart third --drain-ms 30000"), "ck module restart third --drain-ms 30000 exited exit status: 1: existing_code — existing failure");
    drop(control);
    worker.join().unwrap();
}

/// A service from before `supervisor.stop_for_update` gets an ordinary stop.
#[test]
fn a_stop_for_an_update_falls_back_only_where_the_service_does_not_offer_it() {
    let answers = [
        (json!({"applied": true}), StopAnswer::Stopped),
        (json!({"applied": false}), StopAnswer::WasOff),
    ];
    for (offered, (answer, meaning)) in [true, false]
        .into_iter()
        .flat_map(|offered| answers.clone().map(|it| (offered, it)))
    {
        let root = ScratchDir::new("oc-stop-for-update");
        let conn = root.join("connection.json");
        let worker = script(&conn, &root.join("s.sock"), move |mut stream| {
            Box::pin(async move {
                auth(&mut stream, false, 0).await;
                let ops = if offered {
                    json!(["supervisor.list", "supervisor.stop_for_update"])
                } else {
                    json!(["supervisor.list"])
                };
                exchange(
                    &mut stream,
                    json!({"op":"server.describe"}),
                    FrameType::Response,
                    json!({"op":"server.describe", "subc_ops": ops}),
                )
                .await;
                let stop = if offered {
                    json!({"op":"supervisor.stop_for_update","module_id":"first","within_ms":1_800_000})
                } else {
                    list(&mut stream).await;
                    json!({"op":"supervisor.set_enabled","module_id":"first","enabled":false})
                };
                exchange(&mut stream, stop, FrameType::Response, answer).await;
                if !offered {
                    list(&mut stream).await;
                }
                assert!(read_frame(&mut stream).await.unwrap().is_none());
            })
        });
        let control = ModuleControl::new(Some(&conn), "ck upgrade").unwrap();
        preflight(&control, &root).unwrap();
        assert!(control
            .stop_for_update("first", false)
            .is_ok_and(|answer| answer == meaning));
        drop(control);
        worker.join().unwrap();
    }
}

#[test]
fn a_store_update_requires_both_advertisement_and_helper_proof() {
    let reply =
        json!({"op":"supervisor.stop_for_update","module_id":"first","applied":true,"until_ms":1});
    let mut proved = reply.clone();
    proved["helpers"] = json!("ended");
    for (offers_proof, frame, reply, expected) in [
        (
            false,
            FrameType::Response,
            reply.clone(),
            StopAnswer::HelpersUnsupported,
        ),
        (
            true,
            FrameType::Response,
            reply,
            StopAnswer::HelpersNotEnded,
        ),
        (true, FrameType::Response, proved, StopAnswer::Stopped),
        (
            true,
            FrameType::Error,
            json!({"code":"helpers_not_ended", "message":"Programs are still running."}),
            StopAnswer::HelpersNotEnded,
        ),
    ] {
        let root = ScratchDir::new("oc-stop-for-store-update");
        let conn = root.join("connection.json");
        let worker = script(&conn, &root.join("s.sock"), move |mut stream| {
            Box::pin(async move {
                auth(&mut stream, false, 0).await;
                let capabilities = if offers_proof {
                    json!(["stop-ends-helpers/v1"])
                } else {
                    json!([])
                };
                exchange(&mut stream, json!({"op":"server.describe"}), FrameType::Response,
                    json!({"op":"server.describe", "subc_ops":["supervisor.stop_for_update"], "capabilities":capabilities})).await;
                if offers_proof {
                    list(&mut stream).await;
                    exchange(&mut stream, json!({"op":"supervisor.stop_for_update","module_id":"first","within_ms":1_800_000,"end_helpers":true}), frame, reply).await;
                }
                assert!(
                    read_frame(&mut stream).await.unwrap().is_none(),
                    "a missing proof must not fall back to a plain stop"
                );
            })
        });
        let control = ModuleControl::new(Some(&conn), "ck upgrade").unwrap();
        preflight(&control, &root).unwrap();
        assert!(control
            .stop_for_update("first", true)
            .is_ok_and(|answer| answer == expected));
        drop(control);
        worker.join().unwrap();
    }
}

#[test]
fn undo_prefers_the_service_proof_and_only_uses_the_roster_when_it_cannot_answer() {
    let root = ScratchDir::new("oc-undo-helpers");
    let conn = root.join("connection.json");
    let modules = std::collections::BTreeSet::from(["first".into()]);
    let worker = script(&conn, &root.join("s.sock"), |mut stream| {
        Box::pin(async move {
            let description = json!({"op":"server.describe", "subc_ops":["supervisor.stop_for_update"], "capabilities":["stop-ends-helpers/v1"]});
            exchange(
                &mut stream,
                json!({"op":"server.describe"}),
                FrameType::Response,
                description.clone(),
            )
            .await;
            list(&mut stream).await;
            auth(&mut stream, false, 0).await;
            exchange(
                &mut stream,
                json!({"op":"server.describe"}),
                FrameType::Response,
                description,
            )
            .await;
            list(&mut stream).await;
            exchange(&mut stream, json!({"op":"supervisor.stop_for_update","module_id":"first","within_ms":1_800_000,"end_helpers":true}), FrameType::Response,
                json!({"op":"supervisor.stop_for_update","module_id":"first","applied":true,"until_ms":1,"helpers":"ended"})).await;
            assert!(read_frame(&mut stream).await.unwrap().is_none());
        })
    });
    assert!(stop_helpers_for_undo(Some(&conn), &modules).unwrap());
    worker.join().unwrap();
    assert!(!stop_helpers_for_undo(Some(&conn), &modules).unwrap());
}

#[test]
fn setup_removal_preview_requires_capability_on_the_authorized_socket() {
    for supports_preview in [false, true] {
        let root = ScratchDir::new("oc-preview");
        let conn = root.join("connection.json");
        let worker = script(&conn, &root.join("s.sock"), move |mut stream| {
            Box::pin(async move {
                auth(&mut stream, false, 0).await;
                let capabilities = if supports_preview {
                    vec![subc_control::RESCAN_CANDIDATE_PREVIEW_CAPABILITY]
                } else {
                    Vec::new()
                };
                exchange(
                    &mut stream,
                    json!({"op":"server.describe"}),
                    FrameType::Response,
                    json!({"op":"server.describe", "capabilities": capabilities}),
                )
                .await;
                if supports_preview {
                    exchange(
                        &mut stream,
                        json!({"op":"supervisor.rescan", "preview":true}),
                        FrameType::Response,
                        json!({"op":"supervisor.rescan", "preview":true}),
                    )
                    .await;
                }
                assert!(
                    read_frame(&mut stream).await.unwrap().is_none(),
                    "unexpected request after checking preview support"
                );
            })
        });
        let control = ModuleControl::new(Some(&conn), "ck setup").unwrap();
        preflight(&control, &root).unwrap();
        let result = control.preview_rescan();
        drop(control);
        worker.join().unwrap();
        if supports_preview {
            assert_eq!(result.unwrap()["preview"], true);
        } else {
            assert_eq!(
                result.unwrap_err(),
                "The CortexKit service cannot safely preview module changes. Upgrade it, then try again."
            );
        }
    }
}

#[test]
fn module_control_grant_expiry_is_measured_from_reply_receipt() {
    static CLOCK: AtomicU64 = AtomicU64::new(0);
    static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
    let root = ScratchDir::new("oc-expiry");
    let conn = root.join("connection.json");
    let worker = script(&conn, &root.join("s.sock"), |mut stream| {
        Box::pin(async move {
            // Simulate two minutes passing between request and approval.
            exchange_before_reply(
                &mut stream,
                authorize(),
                FrameType::Response,
                serde_json::to_value(SupervisorAuthorizeModuleControlReply::approved(1000))
                    .unwrap(),
                || CLOCK.store(120_000, Ordering::SeqCst),
            )
            .await;
            restart(&mut stream, "first").await;
            auth(&mut stream, true, 1000).await;
            restart(&mut stream, "second").await;
        })
    });
    let control = ModuleControl::new(Some(&conn), "ck upgrade").unwrap();
    control.session.lock().unwrap().now =
        || *START + Duration::from_millis(CLOCK.load(Ordering::SeqCst));
    preflight(&control, &root).unwrap();
    CLOCK.store(120_999, Ordering::SeqCst);
    assert!(control.restart("first", Some(30000)).is_ok());
    CLOCK.store(121_000, Ordering::SeqCst);
    assert!(control.restart("second", Some(30000)).is_ok());
    worker.join().unwrap();
}

/// A caller with something on the terminal that must stay whole asks before a step
/// whether a question could come.
#[test]
fn a_step_may_ask_once_an_approval_has_nearly_run_out_or_without_a_connection() {
    static CLOCK: AtomicU64 = AtomicU64::new(0);
    static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
    for (required, later) in [(true, true), (false, false)] {
        let root = ScratchDir::new("oc-may-ask");
        let conn = root.join("connection.json");
        let worker = script(&conn, &root.join("s.sock"), move |mut stream| {
            Box::pin(async move {
                auth(&mut stream, required, 900_000).await;
                assert!(read_frame(&mut stream).await.unwrap().is_none());
            })
        });
        let control = ModuleControl::new(Some(&conn), "ck setup").unwrap();
        CLOCK.store(0, Ordering::SeqCst);
        control.session.lock().unwrap().now =
            || *START + Duration::from_millis(CLOCK.load(Ordering::SeqCst));
        assert!(control.vault_start_may_ask(), "not connected yet");
        preflight(&control, &root).unwrap();
        assert!(!control.vault_start_may_ask());
        CLOCK.store(890_000, Ordering::SeqCst);
        assert_eq!(control.vault_start_may_ask(), later);
        CLOCK.store(0, Ordering::SeqCst);
        fs::remove_file(&conn).unwrap();
        assert!(control.vault_start_may_ask(), "the service has gone");
        drop(control);
        worker.join().unwrap();
    }
}

#[test]
fn new_connection_must_authorize_and_a_decline_sends_no_module_request() {
    let root = ScratchDir::new("oc-reconnect");
    let conn = root.join("connection.json");
    let first = script(&conn, &root.join("s1.sock"), |mut stream| {
        Box::pin(async move {
            auth(&mut stream, true, 900_000).await;
            restart(&mut stream, "first").await;
        })
    });
    let control = ModuleControl::new(Some(&conn), "ck upgrade").unwrap();
    preflight(&control, &root).unwrap();
    assert!(control.restart("first", Some(30000)).is_ok());
    first.join().unwrap();
    let second = script(&conn, &root.join("s2.sock"), |mut stream| {
        Box::pin(async move {
            exchange(
                &mut stream,
                authorize(),
                FrameType::Error,
                json!({"code":"operator_declined","message":"no"}),
            )
            .await;
            assert!(read_frame(&mut stream).await.unwrap().is_none());
        })
    });
    let failure = control.restart("second", Some(30000)).unwrap_err();
    assert!(failure
        .text
        .contains("or the password was wrong). Rerun `ck upgrade`"));
    assert_eq!(
        control.restart("third", Some(30000)).unwrap_err().text,
        failure.text
    );
    drop(control);
    second.join().unwrap();
}

/// Rerunning can't help as long as the rule isn't installed.
#[test]
fn a_computer_that_cannot_ask_is_told_what_to_set_up() {
    let root = ScratchDir::new("oc-setup-required");
    let conn = root.join("connection.json");
    let server = script(&conn, &root.join("s1.sock"), |mut stream| {
        Box::pin(async move {
            exchange(
                &mut stream,
                authorize(),
                FrameType::Error,
                json!({
                    "code":"operator_presence_unavailable",
                    "message":"no",
                    "detail":{"reason":"operator_prompt_setup_required"},
                }),
            )
            .await;
            assert!(read_frame(&mut stream).await.unwrap().is_none());
        })
    });
    let control = ModuleControl::new(Some(&conn), "ck upgrade").unwrap();
    let error = preflight(&control, &root).unwrap_err();
    assert!(
        error.contains("run `ck setup operator-prompt`") && !error.contains("to try again"),
        "{error}"
    );
    drop(control);
    server.join().unwrap();
}

#[test]
fn stopped_stack_uses_disk_and_denial_reports_only_the_early_start() {
    let root = ScratchDir::new("oc-start");
    let conn = root.join("connection.json");
    let daemon = root.join("ck-subc");
    let settings = root.join("daemon.jsonc");
    let store = root.join("store");
    fs::write(&daemon, "installed").unwrap();
    preflight(&ModuleControl::new(Some(&conn), "ck setup").unwrap(), &root).unwrap();

    fs::write(
        &settings,
        "{\n // Locked\n \"confirm_module_control\": true,\n}",
    )
    .unwrap();
    let control = ModuleControl::new(Some(&conn), "ck setup").unwrap();
    let mut server = None;
    let error = control
        .preflight_with(&daemon, &store, &settings, || {
            server = Some(script(&conn, &root.join("s.sock"), |mut stream| {
                Box::pin(async move {
                    exchange(
                        &mut stream,
                        authorize(),
                        FrameType::Error,
                        json!({"code":"operator_declined","message":"no"}),
                    )
                    .await;
                    assert!(read_frame(&mut stream).await.unwrap().is_none());
                })
            }));
            Ok(())
        })
        .unwrap_err();
    assert!(error.starts_with(
        "Only the CortexKit service and its configured modules were started; nothing else was done."
    ));
    assert!(error.contains("Rerun `ck setup`"));
    drop(control);
    server.unwrap().join().unwrap();
}

#[test]
fn failed_early_start_falls_back_to_first_connection_and_old_daemon_proceeds() {
    let root = ScratchDir::new("oc-fallback");
    let conn = root.join("connection.json");
    let daemon = root.join("ck-subc");
    let settings = root.join("daemon.jsonc");
    fs::write(&daemon, "installed").unwrap();
    fs::write(&settings, "{\"confirm_module_control\":true}").unwrap();
    let control = ModuleControl::new(Some(&conn), "ck setup").unwrap();
    let mut attempted = false;
    control
        .preflight_with(&daemon, &root.join("store"), &settings, || {
            attempted = true;
            Err("not registered".into())
        })
        .unwrap();
    assert!(attempted);
    let server = script(&conn, &root.join("s.sock"), |mut stream| {
        Box::pin(async move {
            exchange(
                &mut stream,
                authorize(),
                FrameType::Error,
                json!({"code":"unknown_control_op","message":"not supported"}),
            )
            .await;
            list(&mut stream).await;
            exchange(
                &mut stream,
                json!({"op":"supervisor.rescan"}),
                FrameType::Response,
                json!({"added":[]}),
            )
            .await;
        })
    });
    assert!(control.rescan().is_ok());
    server.join().unwrap();
}

#[test]
fn stamped_store_without_daemon_layer_ignores_pending_file() {
    let root = ScratchDir::new("oc-stamped");
    let settings = root.join("daemon.jsonc");
    let mut body = subc_daemon::config_store::StoreBody::default();
    fs::write(&settings, "{\"confirm_module_control\":true}").unwrap();
    let store = root.join(subc_daemon::config_store::STORE_FILE);
    fs::write(
        &store,
        json!({"body":body,"integrity":"sealed"}).to_string(),
    )
    .unwrap();
    assert_eq!(module_control_from_disk(&root, &settings), Ok(true));
    body.stamped = true;
    fs::write(
        &store,
        json!({"body":body,"integrity":"sealed"}).to_string(),
    )
    .unwrap();
    assert_eq!(module_control_from_disk(&root, &settings), Ok(false));
    fs::write(&store, "not JSON").unwrap();
    assert!(module_control_from_disk(&root, &settings).is_err());
}

#[test]
fn offline_daemon_settings_validate_screen_reader_actions() {
    for value in ["one_check_per_window", "check_each_action"] {
        let layer = json!({"screen_reader_actions":value, "confirm_module_control":true});
        assert_eq!(
            module_control_in_layer(layer.to_string().as_bytes()),
            Ok(true)
        );
    }
    for value in [json!("always"), json!(false), json!(null)] {
        let layer = json!({"screen_reader_actions":value});
        assert_eq!(
            module_control_in_layer(layer.to_string().as_bytes()),
            Err("invalid service setting screen_reader_actions".into())
        );
    }
}

#[test]
fn offline_daemon_settings_validate_question_details() {
    for value in [true, false] {
        let layer = json!({"question_details":value, "confirm_module_control":true});
        assert_eq!(
            module_control_in_layer(layer.to_string().as_bytes()),
            Ok(true)
        );
    }
    let layer = json!({"question_details":"yes"});
    assert_eq!(
        module_control_in_layer(layer.to_string().as_bytes()),
        Err("invalid service setting question_details".into())
    );
}

#[test]
fn undo_skips_only_for_an_active_false_from_the_owner_local_daemon() {
    let root = ScratchDir::new("oc-undo");
    let conn = root.join("connection.json");
    assert!(update_undo_needs_confirmation(Some(&conn)));
    for (index, setting, must_confirm) in [
        (0, json!(false), false),
        (1, json!(true), true),
        (2, json!("false"), true),
    ] {
        let worker = script(
            &conn,
            &root.join(format!("s{index}.sock")),
            move |mut stream| {
                Box::pin(async move {
                    exchange(&mut stream, json!({"op":"config.show","module_id":"daemon","through":"user"}), FrameType::Response, json!({
                "op":"config.show","module_id":"daemon","through":"user","stamped":true,"base_generation":4,
                "effective":{"confirm_update_undo":setting},"layers":[],"sources":{}
            })).await;
                })
            },
        );
        assert_eq!(update_undo_needs_confirmation(Some(&conn)), must_confirm);
        worker.join().unwrap();
    }
}

#[test]
fn update_stop_closes_the_connection_with_an_unanswered_question() {
    use crate::setup::update_run::{accept_stop_for_test, Begin, UpdateRun, STOPPED_SENTENCE};

    let root = ScratchDir::new("oc-stop");
    let conn = root.join("connection.json");
    let Begin::Started(run) = UpdateRun::begin_stoppable(&root).unwrap() else {
        panic!("a new run")
    };
    let (path, id) = (root.path().to_owned(), run.id().to_owned());
    let worker = script(&conn, &root.join("s.sock"), move |mut stream| {
        Box::pin(async move {
            exchange(&mut stream, json!({"op":"config.show","module_id":"daemon","through":"user"}), FrameType::Response, json!({
                "op":"config.show","module_id":"daemon","through":"user","stamped":true,"base_generation":4,
                "effective":{"confirm_module_control":true},"layers":[],"sources":{}
            })).await;
            let request = read_frame(&mut stream).await.unwrap().unwrap();
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["op"], "supervisor.authorize_module_control");
            assert_eq!(accept_stop_for_test(&path, &id).unwrap(), Ok(()));
            assert!(read_frame(&mut stream).await.unwrap().is_none());
        })
    });
    let control = ModuleControl::new(Some(&conn), "ck upgrade").unwrap();
    control.watch_update(Some(&run));
    control.try_connect(None).unwrap();
    assert_eq!(control.authorize().unwrap_err(), STOPPED_SENTENCE);
    worker.join().unwrap();
    assert_eq!(run.last_prompt(), Some(PromptEvent::NotApproved));
    assert_eq!(run.before_change().unwrap_err(), STOPPED_SENTENCE);
}
