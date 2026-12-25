use std::os::unix::fs::symlink;
use std::process::Command;

use base64::Engine;
use cortexkit_release_index::linux::{current_path, stage_generation};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};

use super::*;

fn fixture_key() -> SigningKey {
    let seed =
        include_str!("../../../../cortexkit-release-index/tests/fixtures/index-signing-seed.b64");
    let seed = base64::engine::general_purpose::STANDARD
        .decode(seed.trim())
        .unwrap();
    SigningKey::from_bytes(&seed.try_into().unwrap())
}

fn publish(root: &Path, index: &Value, tamper: bool) {
    let mut bytes = serde_json::to_vec(index).unwrap();
    let signature =
        base64::engine::general_purpose::STANDARD.encode(fixture_key().sign(&bytes).to_bytes());
    if tamper {
        bytes.push(b' ');
    }
    let current = current_path(root);
    if current.is_symlink() {
        fs::remove_file(&current).unwrap();
    }
    symlink(stage_generation(root, &bytes, &signature).unwrap(), current).unwrap();
}

#[test]
fn linux_app_host_line_follows_verification_order_and_the_floor_seam() {
    const CHILD: &str = "CK_DOCTOR_LINUX_APP_HOST_TEST";
    let Some(mode) = std::env::var_os(CHILD) else {
        let data = tempfile::tempdir().unwrap();
        let public_key = base64::engine::general_purpose::STANDARD
            .encode(fixture_key().verifying_key().to_bytes());
        for mode in ["shipped-floor", "test-floor"] {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "doctor::linux_app::tests::linux_app_host_line_follows_verification_order_and_the_floor_seam",
                ])
                .env(CHILD, mode)
                .env("XDG_DATA_HOME", data.path().join(mode))
                .env("CK_TEST_RELEASE_INDEX_PUBKEY", &public_key);
            if mode == "shipped-floor" {
                command.env_remove("SUBC_TEST_LINUX_APP_FLOOR");
            } else {
                command.env("SUBC_TEST_LINUX_APP_FLOOR", "2.0.0");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{mode}: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    };

    let paths = LinuxPaths::from_env().unwrap();
    let root = paths.release_index_dir();
    let app = paths.app_install_path();
    let target = AlphaTarget::from_parts("linux", std::env::consts::ARCH)
        .unwrap()
        .label();
    let status = |kernel: fn() -> bool, scope: fn() -> Option<u32>| {
        host_status(&root, &app, Some(target), kernel, scope)
    };
    let line = |message| format!("Alfonso Desktop (local Linux host): {message}");
    assert_eq!(
        linux_app_host_line(),
        line("the signed release index is missing; run `ck setup alfonso-desktop`.")
    );
    let mut index = json!({
        "schema": 1, "channel": "stable", "generated_at_ms": 0,
        "components": {"alfonso-desktop": {"release": "v1.2.3", "version": "0.1.9"}}
    });
    publish(&root, &index, true);
    assert_eq!(
        linux_app_host_line(),
        line("the signed release index could not be verified; run `ck setup alfonso-desktop`.")
    );
    publish(&root, &index, false);
    assert_eq!(
        linux_app_host_line(),
        line("the signed release index has no app asset for this Linux target.")
    );
    let component = &mut index["components"]["alfonso-desktop"];
    component["assets"] = json!({(target): {"alfonso-desktop": {
        "url": "https://example.com/app.zip", "sha256": "archive-digest"
    }}});
    publish(&root, &index, false);
    assert_eq!(
        linux_app_host_line(),
        line("the app asset has no executable digest in the signed release index.")
    );
    index["components"]["alfonso-desktop"]["assets"][target]["alfonso-desktop"]
        ["executable_sha256"] =
        json!("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    publish(&root, &index, false);
    assert_eq!(linux_app_host_advice(), None);
    assert_eq!(
        linux_app_host_line(),
        line("the indexed app version does not meet the Linux release floor.")
    );
    let accepted = if mode == "shipped-floor" {
        "0.2.0"
    } else {
        "2.0.0"
    };
    index["components"]["alfonso-desktop"]["version"] = json!(accepted);
    publish(&root, &index, false);
    assert_eq!(
        linux_app_host_line(),
        line("app not installed; run `ck setup alfonso-desktop`.")
    );
    fs::create_dir_all(&app).unwrap();
    assert_eq!(
        linux_app_host_line(),
        line("the installed app could not be read as a regular file.")
    );
    fs::remove_dir(&app).unwrap();
    fs::write(&app, b"xyz").unwrap();
    assert_eq!(
        linux_app_host_line(),
        line("the installed app does not match the signed executable digest; run `ck setup alfonso-desktop`.")
    );
    assert!(linux_app_host_advice()
        .unwrap()
        .ends_with("Run: ck setup alfonso-desktop"));
    fs::write(&app, b"abc").unwrap();
    assert_eq!(
        status(|| false, || panic!("the setting before the kernel")),
        "opening the app needs Linux 5.9 or later (close_range)."
    );
    assert_eq!(
        status(|| true, || Some(0)),
        "`kernel.yama.ptrace_scope` is 0; run `ck setup operator-prompt`."
    );
    let ready = status(|| true, || Some(1));
    assert_eq!(ready, "the app is ready to be verified at launch.");
    assert_eq!(advice(ready), None);
    // `service.program_protection` says it, on every computer, and once is enough.
    assert_eq!(advice(status(|| true, || Some(0))), None);
    assert!(advice(status(|| false, || Some(0)))
        .unwrap()
        .contains("Linux 5.9"));
    // No command can help without the setting, so none is named.
    let without = advice(status(|| true, || None)).unwrap();
    assert!(without.contains("can't recognize Alfonso") && !without.contains("Run"));

    // A newer version was downloaded and waits until the app is closed. The
    // installed one is in an older list and wasn't changed.
    let current = &mut index["components"]["alfonso-desktop"];
    current["version"] = json!("3.0.0");
    current["assets"][target]["alfonso-desktop"]["executable_sha256"] = json!("0".repeat(64));
    publish(&root, &index, false);
    let ready = status(|| true, || Some(1));
    assert_eq!(ready, "the app is ready to be verified at launch.");
    assert_eq!(advice(ready), None);

    // The newest list withdrew the installed version.
    index["components"]["alfonso-desktop"]["min_version"] = json!("3.0.0");
    publish(&root, &index, false);
    assert!(linux_app_host_advice()
        .unwrap()
        .ends_with("Run: ck upgrade"));

    // A program in none of the lists is still a changed one.
    fs::write(&app, b"xyz").unwrap();
    assert!(linux_app_host_advice()
        .unwrap()
        .contains("was changed after CortexKit installed it"));
}
