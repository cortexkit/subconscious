use super::*;
use subc_protocol::approver::*;

fn computer() -> String {
    "01".repeat(32)
}

fn device() -> String {
    "02".repeat(32)
}

fn phone() -> ApproverKey {
    ApproverKey::paired(
        ApproverKind::Phone,
        ApproverAlg::P256,
        "BPaLHeD1zmhhkvS9D9NBY4Y_LonThfi8-4WXlTOlesmwTwIqtrCWyL9CgE2OZ9OLP4iGaYDMkD9o_enS4UPZMmc"
            .into(),
        device(),
        "7f3a9c01:12".into(),
        Some("Example Phone".into()),
    )
}

async fn request(rig: &Rig, request: impl serde::Serialize) -> Value {
    let staging = rig.root.join("approver-command-staging");
    let response_path = rig.root.join("approver-result");
    fs::write(&staging, serde_json::to_vec(&request).unwrap()).unwrap();
    fs::rename(staging, rig.root.join("approver-command")).unwrap();
    timeout(WAIT, async {
        loop {
            if let Ok(bytes) = fs::read(&response_path) {
                fs::remove_file(&response_path).unwrap();
                break serde_json::from_slice(&bytes).unwrap();
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the approver fixture did not answer: {}", rig.logs()))
}

/// Like [`request`], for a request that restarts Connected Devices. The old
/// process can take the command and end before it writes its answer, and then only
/// the new process can answer. The request must be one that may arrive twice.
async fn request_across_restart(rig: &Rig, body: impl serde::Serialize) -> Value {
    let command = rig.root.join("approver-command");
    let response_path = rig.root.join("approver-result");
    let registration = rig.root.join("callosum.registered");
    let body = serde_json::to_vec(&body).unwrap();
    let staging = rig.root.join("approver-command-staging");
    timeout(WAIT, async {
        loop {
            let asked = fs::read(&registration).ok();
            fs::write(&staging, &body).unwrap();
            fs::rename(&staging, &command).unwrap();
            loop {
                if let Ok(bytes) = fs::read(&response_path) {
                    fs::remove_file(&response_path).unwrap();
                    return serde_json::from_slice(&bytes).unwrap();
                }
                // A new process has registered, and nobody has the command any more.
                if fs::read(&registration).ok() != asked && !command.exists() {
                    sleep(Duration::from_secs(1)).await;
                    if !response_path.exists() {
                        break;
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the approver fixture did not answer: {}", rig.logs()))
}

async fn ck_status(rig: &Rig) -> Value {
    let output = isolated(env!("CARGO_BIN_EXE_ck"), rig.root.path())
        .args(["config", "status", "--json"])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

async fn confirm_pairing(rig: &Rig) -> Value {
    let pairing = ApproverPairing::new(device(), vec!["app".into()]);
    confirm(rig, serde_json::to_vec(&pairing).unwrap()).await
}

/// Run a command of Connected Devices that asks the person.
async fn confirm(rig: &Rig, body: Vec<u8>) -> Value {
    let local = rig.machine_local().await;
    let reply = local
        .call(
            RouteTarget::ToolProvider {
                module_id: "callosum".into(),
            },
            BindIdentity::new("approval-fixture", "pairing"),
            body,
            CallOptions {
                timeout: WAIT,
                ..Default::default()
            },
        )
        .await
        .unwrap_or_else(|error| panic!("question failed: {error}: {}", rig.logs()));
    serde_json::from_slice(&reply).unwrap()
}

#[tokio::test]
async fn approver_real_service_restarts_connected_devices_with_an_empty_list_after_local_yes() {
    let mut rig = Rig::start_with(UpgradeFixture::Approvers).await;
    let initial = request(&rig, TakeOverRequest::new(computer(), vec![phone()])).await;
    assert_eq!(initial["result"], "taken", "{initial}");
    let replacement = "09".repeat(32);
    let take_over = || TakeOverRequest::new(replacement.clone(), vec![phone()]);
    assert_eq!(request(&rig, take_over()).await["code"], COMPUTER_CHANGED);
    let events = rig.root.join("operator-events");
    let waits_for_prompt = |text: &'static str| {
        let events = events.clone();
        async move {
            timeout(WAIT, async {
                while !fs::read_to_string(&events).is_ok_and(|contents| contents.contains(text)) {
                    sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
        }
    };
    // The fixture's first yes is not interactive. Another take-over on the
    // same registration must not consume the interactive yes queued after it.
    waits_for_prompt("new identity in your account").await;
    for _ in 0..2 {
        assert_eq!(request(&rig, take_over()).await["code"], COMPUTER_CHANGED);
    }
    assert_eq!(
        ck_status(&rig).await["status"]["approvers"],
        json!({"taken":1,"waiting":0})
    );

    fs::remove_file(&events).unwrap();
    fs::write(rig.root.join("approvals"), "hang\n").unwrap();
    rig.restart_machine(machine_copy::HERE).await;
    assert_eq!(request(&rig, take_over()).await["code"], COMPUTER_CHANGED);
    waits_for_prompt("new identity in your account").await;
    // Killing the daemon with the question still open is not an approval.
    fs::write(rig.root.join("approvals"), "approve-interactively\n").unwrap();
    rig.restart_machine(machine_copy::HERE).await;
    let registration = rig.root.join("callosum.registered");
    // Let the new daemon start its bridge, then observe the bridge alone restart.
    assert_eq!(
        request(&rig, TakeOverRequest::new(computer(), vec![])).await["result"],
        "already_taken"
    );
    let old_bridge = fs::read_to_string(&registration).unwrap();
    assert_eq!(request(&rig, take_over()).await["code"], COMPUTER_CHANGED);
    timeout(WAIT, async {
        loop {
            let reply = request_across_restart(&rig, take_over()).await;
            if reply["result"] == "already_taken" {
                assert_eq!(reply["keys"], json!([]));
                break;
            }
            // The connection of the process that asked can end with the restart.
            if reply.get("error").is_none() {
                assert_eq!(reply["code"], COMPUTER_CHANGED, "{reply}");
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_ne!(fs::read_to_string(registration).unwrap(), old_bridge);
    assert_eq!(
        request(&rig, OfferRequest::new(phone())).await["result"],
        "waits"
    );
}

async fn start_anew(rig: &Rig, json: bool) -> std::process::Output {
    let mut command = isolated(env!("CARGO_BIN_EXE_ck"), rig.root.path());
    command.args(["config", "approvers", "start-anew"]);
    if json {
        command.arg("--json");
    }
    command.output().await.unwrap()
}

#[tokio::test]
async fn approver_real_service_starts_the_list_anew_with_the_yes_to_the_new_identity() {
    let rig = Rig::start_with(UpgradeFixture::Approvers).await;
    let initial = request(&rig, TakeOverRequest::new(computer(), vec![phone()])).await;
    assert_eq!(initial["result"], "taken", "{initial}");
    let registration = rig.root.join("callosum.registered");
    let registered = fs::read_to_string(&registration).unwrap();
    // The first yes of the fixture's script comes without a person, the second with one.
    for person in [false, true] {
        let answer = confirm(&rig, b"new identity".to_vec()).await;
        assert_eq!(answer["confirmed"], person);
    }
    let new = TakeOverRequest::new("09".repeat(32), vec![phone()]);
    let answer = request(&rig, new).await;
    assert_eq!(answer["result"], "already_taken", "{answer}");
    assert_eq!(answer["keys"], json!([]));
    let offer = request(&rig, OfferRequest::new(phone())).await;
    assert_eq!(offer["result"], "waits", "{offer}");
    assert_eq!(
        ck_status(&rig).await["status"]["approvers"],
        json!({"taken":0,"waiting":1})
    );
    let events = fs::read_to_string(rig.root.join("operator-events")).unwrap();
    assert!(
        events.contains("Your devices can't approve here until you allow them again."),
        "{events}"
    );
    assert!(!events.contains("new identity in your account"), "{events}");
    assert_eq!(fs::read_to_string(registration).unwrap(), registered);
}

#[tokio::test]
async fn approver_real_service_starts_the_list_anew_for_ck_in_a_terminal() {
    let mut rig = Rig::start_with(UpgradeFixture::Approvers).await;
    let initial = request(&rig, TakeOverRequest::new(computer(), vec![phone()])).await;
    assert_eq!(initial["result"], "taken", "{initial}");
    let nothing = start_anew(&rig, true).await;
    assert_eq!(nothing.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<Value>(&nothing.stdout).unwrap(),
        json!({"op":"approver.start_anew", "result":"nothing_to_do"})
    );

    // Nobody answers the service's own question, then a person says no and yes to ck.
    fs::write(
        rig.root.join("approvals"),
        "unavailable\ndecline\napprove-interactively\n",
    )
    .unwrap();
    rig.restart_machine(machine_copy::HERE).await;
    let new = || TakeOverRequest::new("09".repeat(32), vec![phone()]);
    assert_eq!(request(&rig, new()).await["code"], COMPUTER_CHANGED);
    let events = rig.root.join("operator-events");
    timeout(WAIT, async {
        while !fs::read_to_string(&events).is_ok_and(|text| text.contains("new identity in your")) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let registration = rig.root.join("callosum.registered");
    let registered = fs::read_to_string(&registration).unwrap();
    let declined = start_anew(&rig, false).await;
    assert!(!declined.status.success());
    assert_eq!(
        ck_status(&rig).await["status"]["approvers"],
        json!({"taken":1,"waiting":0})
    );
    let started = start_anew(&rig, false).await;
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let text = String::from_utf8_lossy(&started.stdout);
    assert!(text.contains("The list is empty now"), "{text}");
    let answer = request_across_restart(&rig, new()).await;
    assert_eq!(answer["result"], "already_taken", "{answer}");
    assert_eq!(answer["keys"], json!([]));
    assert_ne!(fs::read_to_string(registration).unwrap(), registered);
}

#[tokio::test]
async fn approver_real_service_takes_over_then_registers_and_ends_a_confirmed_pairing() {
    let mut rig = Rig::start_with(UpgradeFixture::Approvers).await;
    assert!(ck_status(&rig).await["status"].get("approvers").is_none());
    let initial = request(&rig, TakeOverRequest::new(computer(), vec![])).await;
    assert_eq!(initial["result"], "taken", "{initial}");
    assert_eq!(
        ck_status(&rig).await["status"]["approvers"],
        json!({"taken":0,"waiting":0})
    );
    rig.restart_machine(machine_copy::HERE).await;

    let before_take_over = request(&rig, OfferRequest::new(phone())).await;
    assert_eq!(
        before_take_over["code"], TAKE_OVER_FIRST,
        "{before_take_over}"
    );
    let already = request(&rig, TakeOverRequest::new(computer(), vec![phone()])).await;
    assert_eq!(already["result"], "already_taken", "{already}");
    assert_eq!(already["keys"], json!([]));

    assert_eq!(
        confirm_pairing(&rig).await["confirmed"],
        false,
        "a noninteractive local yes must not open a place"
    );
    let already = request(&rig, TakeOverRequest::new(computer(), vec![])).await;
    assert!(already.get("open_devices").is_none());
    assert_eq!(confirm_pairing(&rig).await["confirmed"], true);
    let already = request(&rig, TakeOverRequest::new(computer(), vec![])).await;
    assert_eq!(already["open_devices"], json!([device()]));

    let offer = request(&rig, OfferRequest::new(phone())).await;
    assert_eq!(offer["result"], "taken", "{offer}");
    let already = request(&rig, TakeOverRequest::new(computer(), vec![])).await;
    assert!(already.get("open_devices").is_none());
    assert_eq!(already["keys"][0]["pairing_id"], "7f3a9c01:12");
    assert_eq!(
        ck_status(&rig).await["status"]["approvers"],
        json!({"taken":1,"waiting":0})
    );
    let end = request(&rig, EndRequest::new(EndWhat::DeviceKey(device()))).await;
    assert_eq!(end["removed"], 1, "{end}");
    assert_eq!(
        ck_status(&rig).await["status"]["approvers"],
        json!({"taken":0,"waiting":0})
    );
}
