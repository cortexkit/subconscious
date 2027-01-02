use super::*;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use cortexkit_approval_statement::update::{Computer, Statement};
use p256::ecdsa::{Signature, SigningKey as DeviceKey};
use subc_protocol::{
    approver::{ApproverAlg, ApproverKey, ApproverKind, TakeOverRequest},
    update_consent::{AcceptRequest, StartRequest},
};

async fn bridge(rig: &Rig, request: impl serde::Serialize) -> Value {
    let staging = rig.root.join("approver-command-staging");
    let response_path = rig.root.join("approver-result");
    fs::write(&staging, serde_json::to_vec(&request).unwrap()).unwrap();
    fs::rename(staging, rig.root.join("approver-command")).unwrap();
    tokio::time::timeout(LIMIT, async {
        loop {
            if let Ok(bytes) = fs::read(&response_path) {
                fs::remove_file(&response_path).unwrap();
                break serde_json::from_slice(&bytes).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Connected Devices did not answer")
}

async fn read(rig: &Rig) -> Value {
    let published = read_with_local_endpoint(rig.connection()).unwrap();
    let Some(LocalEndpoint::Unix { path }) = published.local_endpoint else {
        panic!("the service did not publish its local socket");
    };
    let mut stream = UnixStream::connect(path).await.unwrap();
    authenticate_client_with_role(&mut stream, &published.info, LIMIT, "client")
        .await
        .unwrap();
    send(&mut stream, &json!({"op":"computer.read"})).await
}

async fn restart_service(rig: &Rig) {
    let before = rig.pid_of_service();
    assert!(Command::new("/bin/kill")
        .args(["-KILL", &before.to_string()])
        .status()
        .unwrap()
        .success());
    tokio::time::timeout(LIMIT, async {
        while subc_os::process_identity::liveness(before as u32, None)
            != subc_os::process_identity::Liveness::Dead
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the killed service did not exit");
    rig.start_service();
    rig.wait_service().await;
    assert_ne!(rig.pid_of_service(), before);
}

async fn ready_plan(rig: &Rig) -> String {
    tokio::time::timeout(LIMIT, async {
        loop {
            let status = read(rig).await;
            if status["update_from_here"]["possible"] == true {
                break status["updates"]["report"]["plan_digest"]
                    .as_str()
                    .unwrap()
                    .to_owned();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the service didn't publish the update plan")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of the test rig"]
async fn an_update_started_by_a_paired_device_installs_and_records_the_approval() {
    let rig = Rig::new(&Extra::default());
    rig.edit_settings(|modules| {
        modules.insert("callosum".into(), json!({
            "program": env!("CARGO_BIN_EXE_channel-module-rs"),
            "registration_channel": true, "reserved": true,
            "env": {"CHANNEL_MODULE_ROOT": rig.root, "CHANNEL_MODULE_UPGRADE_FIXTURE":"approver-bridge"}
        }));
    });
    let mut replacement = fs::read(rig.bin("ck")).unwrap();
    replacement.extend_from_slice(b"\nremote update fixture\n");
    rig.publish(vec![release("ck", CORE, replacement)]);
    rig.start().await;
    let computer = "01".repeat(32);
    let device = [2_u8; 32];
    let static_key = "02".repeat(32);
    let fingerprint = format!("{:x}", Sha256::digest(device))[..32].to_owned();
    let pairing = "test-update-pairing";
    let signer = DeviceKey::from_slice(&[3; 32]).unwrap();
    let key = ApproverKey::paired(
        ApproverKind::PairedDesktop,
        ApproverAlg::P256,
        URL_SAFE_NO_PAD.encode(signer.verifying_key().to_encoded_point(false)),
        static_key,
        pairing.into(),
        None,
    );
    let taken = bridge(&rig, TakeOverRequest::new(computer.clone(), vec![key])).await;
    assert_eq!(taken["result"], "taken", "{taken}");
    let plan = ready_plan(&rig).await;

    let issued = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let statement = Statement::new(
        vec![Computer::new(computer, pairing, &plan).unwrap()],
        &fingerprint,
        issued,
    )
    .unwrap()
    .to_bytes();
    let signature: Signature = signer.sign(&statement);
    let accepted = bridge(
        &rig,
        AcceptRequest::new(
            &fingerprint,
            pairing,
            &plan,
            &URL_SAFE_NO_PAD.encode(statement),
            &URL_SAFE_NO_PAD.encode(signature.to_der()),
        ),
    )
    .await;
    assert_eq!(accepted["accepted"], true, "{accepted}");

    // Leave the same durable state as a service that died after recording
    // the intent and before handing it to the worker.
    let path = rig.data().join("config-store/update-consent.json");
    let mut kept: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let reserved = subc_daemon::update_runs::next_id(None, chrono::Utc::now()).unwrap();
    kept["devices"][&fingerprint]["kept"]["run_id"] = json!(reserved);
    fs::write(path, serde_json::to_vec(&kept).unwrap()).unwrap();
    restart_service(&rig).await;
    assert_eq!(ready_plan(&rig).await, plan);
    let started = bridge(&rig, StartRequest::new(&fingerprint, pairing, &plan)).await;
    let id = started["run_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no run: {started}"));
    assert_eq!(id, reserved);
    let end = tokio::time::timeout(LIMIT, async {
        loop {
            let status = read(&rig).await;
            let apply = &status["updates"]["apply"];
            if apply["run_id"] == id && apply["state"] != "running" {
                break apply.clone();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the update did not finish");
    assert_eq!(end["state"], "succeeded", "{end}");
    assert_eq!(end["by"], fingerprint);
    assert_eq!(end["issued_at_ms"], issued.to_string());
    assert!(fs::read(rig.bin("ck"))
        .unwrap()
        .ends_with(b"\nremote update fixture\n"));
    // Lose the answer and service after the worker recorded the run. The
    // new service has to answer from that record, not from its current plan.
    restart_service(&rig).await;
    assert_eq!(
        bridge(&rig, StartRequest::new(&fingerprint, pairing, &plan)).await,
        started
    );
    assert_eq!(
        subc_daemon::update_runs::ids(&rig.data()).unwrap(),
        [reserved]
    );
}
