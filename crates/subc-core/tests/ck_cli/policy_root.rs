use super::{assert_exit, common, fs, json, platform_binary, text, Output, Path, Value};
use common::kit::Kit;

const PUBLIC_KEY: &str = "5f4c819018e2b68d18dbce6ac36f9b84652884147555e8442ef76d7fb47a42f4";
const KEY_ID: &str = "c9ad111282d1da10";
const FINGERPRINT: &str = "c9ad 1112 82d1 da10 cfdc de55 915b 89c0";

fn install_vault_cli(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    common::copy_executable(
        Path::new(env!("CARGO_BIN_EXE_vault-cli-fixture")),
        &dir.join(platform_binary("ck-auth")),
    );
}

fn policy_root_set(kit: &Kit, id: &str, json: bool, path: &Path) -> Output {
    let mut command = kit.ck_command();
    if json {
        command.arg("--json");
    }
    command
        .env("PATH", path)
        .args(["policy-root", "set", "--vault-key", id])
        .output()
        .unwrap()
}

#[test]
fn policy_root_set_reads_vault_cli_and_prepares_a_plan() {
    let kit = Kit::boot_with_config_gate("ck-policy-root-set", &[]);
    install_vault_cli(&kit.client_root().join("data/cortexkit/bin"));
    let output = policy_root_set(&kit, "signing:policy-root:1", true, kit.root());

    assert_exit(&output, 0);
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    let digest = response["digest"].as_str().unwrap();
    assert_eq!(response["state"], "pending");
    assert_eq!(
        response["review"],
        "Set the agent policy trust root: 21fe 31df a154 a261 626b f854 046f d227"
    );
    assert_eq!(
        response["apply_command"],
        json!(format!("ck config apply {digest}"))
    );
}

#[tokio::test]
async fn policy_root_set_from_public_key_prepares_a_reviewable_pin() {
    use subc_client_rs::{ConsumerOptions, SubcConsumer};

    let kit = Kit::boot_with_config_gate("ck-policy-root-public", &[]);
    let output = kit.ck(&[
        "policy-root",
        "set",
        "--public-key",
        PUBLIC_KEY,
        "--key-id",
        KEY_ID,
    ]);
    assert_exit(&output, 0);
    let plan_text = text(&output.stdout);
    assert!(plan_text.contains(FINGERPRINT), "{plan_text}");
    assert!(
        plan_text.contains(&format!("Key id: {KEY_ID}")),
        "{plan_text}"
    );
    assert!(
        plan_text.contains("from a public key typed on the command line"),
        "{plan_text}"
    );
    let digest = plan_text
        .lines()
        .find_map(|line| line.strip_prefix("Plan digest: "))
        .unwrap();
    assert!(
        plan_text.contains(&format!("Next: ck config apply {digest}")),
        "{plan_text}"
    );

    let consumer = SubcConsumer::connect_local(&kit.connection(), ConsumerOptions::default())
        .await
        .unwrap();
    let view = consumer
        .config_plan_get(serde_json::from_value(json!(digest)).unwrap())
        .await
        .unwrap();
    let review = &view.plan.changeset.policy_changes[0];
    assert_eq!(review["path"], "/agent_policy_root");
    assert_eq!(
        review["summary"],
        format!("Set the agent policy trust root: {FINGERPRINT}")
    );
    let next = &review["change"]["next"];
    assert_eq!(next["key_id"], KEY_ID);
    assert_eq!(
        subc_protocol::policy_root::decode_public_key(next["public_key_hex"].as_str().unwrap()),
        Some(hex_literal::hex!(
            "5f4c819018e2b68d18dbce6ac36f9b84652884147555e8442ef76d7fb47a42f4"
        ))
    );
    let show = kit.ck(&["policy-root", "show"]);
    assert_exit(&show, 0);
    assert_eq!(text(&show.stdout).trim(), "no pin");
}

#[test]
fn policy_root_set_refuses_invalid_public_inputs_without_preparing_a_plan() {
    let kit = Kit::boot_with_config_gate("ck-policy-root-public-refused", &[]);
    let bad_public_key = "--public-key must be exactly 64 lowercase hexadecimal characters.";
    let bad_key_id = "--key-id must be exactly 16 lowercase hexadecimal characters.";
    for (public, id, refusal) in [
        (
            PUBLIC_KEY,
            "0000000000000000",
            "The key id does not match the public key.",
        ),
        (&PUBLIC_KEY.to_uppercase(), KEY_ID, bad_public_key),
        (&PUBLIC_KEY[1..], KEY_ID, bad_public_key),
        (&format!("z{}", &PUBLIC_KEY[1..]), KEY_ID, bad_public_key),
        (PUBLIC_KEY, &KEY_ID.to_uppercase(), bad_key_id),
        (PUBLIC_KEY, &KEY_ID[1..], bad_key_id),
        (PUBLIC_KEY, &format!("z{}", &KEY_ID[1..]), bad_key_id),
        (
            &"0".repeat(64),
            "66687aadf862bd77",
            "--public-key must be a valid Ed25519 public key.",
        ),
    ] {
        let output = kit.ck(&["policy-root", "set", "--public-key", public, "--key-id", id]);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(text(&output.stderr).contains(refusal), "{output:?}");
    }
    let output = kit.ck(&[
        "policy-root",
        "set",
        "--vault-key",
        "signing:policy-root:1",
        "--public-key",
        PUBLIC_KEY,
        "--key-id",
        KEY_ID,
    ]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(text(&output.stderr)
        .contains("Use either --vault-key or --public-key with --key-id, not both."));

    // The daemon allows only one pending policy-root plan, so a valid input
    // could not prepare a plan if any of the refusals had already created one.
    let output = kit.ck(&[
        "policy-root",
        "set",
        "--key-id",
        KEY_ID,
        "--public-key",
        PUBLIC_KEY,
    ]);
    assert_exit(&output, 0);
}

#[test]
fn policy_root_set_reports_the_vault_cli_exit_and_first_stderr_line() {
    let kit = Kit::boot_with_config_gate("ck-policy-root-refused", &[]);
    install_vault_cli(&kit.client_root().join("data/cortexkit/bin"));
    let output = policy_root_set(&kit, "signing:refused:1", false, kit.root());

    assert_exit(&output, 1);
    assert!(output.stdout.is_empty());
    let stderr = text(&output.stderr);
    assert!(
        stderr
            .contains("the vault refused to read signing:refused:1 (exit 3): vault lease is held"),
        "{stderr}"
    );
    assert!(!stderr.contains("internal detail"), "{stderr}");
}

#[test]
fn policy_root_set_reports_missing_managed_vault_cli_without_using_path() {
    let kit = Kit::boot_with_config_gate("ck-policy-root-missing-auth", &[]);
    let fallback = kit.root().join("path-bin");
    install_vault_cli(&fallback);
    let output = policy_root_set(&kit, "signing:policy-root:1", false, &fallback);

    assert_exit(&output, 1);
    assert!(output.stdout.is_empty());
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("ck auth is not installed in this CortexKit install; run ck setup"),
        "{stderr}"
    );
}
