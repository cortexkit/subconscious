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
    let local = rig.machine_local().await;
    let reply = local
        .call(
            RouteTarget::ToolProvider {
                module_id: "callosum".into(),
            },
            BindIdentity::new("approval-fixture", "pairing"),
            serde_json::to_vec(&ApproverPairing::new(device(), vec!["app".into()])).unwrap(),
            CallOptions {
                timeout: WAIT,
                ..Default::default()
            },
        )
        .await
        .unwrap_or_else(|error| panic!("pairing question failed: {error}: {}", rig.logs()));
    serde_json::from_slice(&reply).unwrap()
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
