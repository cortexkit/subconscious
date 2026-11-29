use super::{assert_exit, common, fs, json, platform_binary, text, Output, Path, Value};
use common::kit::Kit;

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
