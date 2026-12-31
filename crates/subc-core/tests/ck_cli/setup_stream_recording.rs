use std::{fs, path::Path};

use serde_json::{json, Value};

pub(super) fn check(name: &str, mut recorded: String, events: &[Value]) {
    // The sample set is recorded on x86-64 Linux. Other platforms still run
    // the assertions about what the command did.
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return;
    }
    for event in events {
        for (key, example) in [
            ("log_path", "/example/state/cortexkit/setup/setup.log"),
            ("settings_path", "/example/config/cortexkit/subc.jsonc"),
        ] {
            if let Some(path) = event[key].as_str() {
                recorded = recorded.replace(path, example);
            }
        }
    }
    // Commands for an administrator name the account.
    #[cfg(unix)]
    {
        let uid = rustix::process::getuid().as_raw();
        recorded = recorded
            .replace(&format!(".elevate.u{uid}"), ".elevate.u1000")
            .replace(&format!("unix-user:{uid}<"), "unix-user:1000<");
    }

    let filename = format!("{name}.jsonl");
    if let Some(directory) = std::env::var_os("CK_RECORD_SETUP_STREAM") {
        fs::write(Path::new(&directory).join(filename), recorded).unwrap();
        return;
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vectors/ck-setup-stream-v1")
        .join(&filename);
    let expected =
        fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    // Every sample names the `ck` that recorded it. A new version alone changes nothing.
    let recorded_by = |recording: &str| -> String {
        let start = serde_json::from_str::<Value>(recording.lines().next().unwrap()).unwrap();
        format!("\"version\":{}", start["version"])
    };
    let recorded = recorded.replace(&recorded_by(&recorded), &recorded_by(&expected));
    match name {
        "full-install"
        | "newer-parts-available"
        | "safety-timeout"
        | "search-unavailable"
        | "update-first"
        | "update-first-dry-run"
        | "update-first-failed" => {
            let actual = without_build_sizes(&recorded);
            let expected = without_build_sizes(&expected);
            assert_eq!(actual.len(), expected.len(), "{filename}");
            for (index, (got, want)) in actual.iter().zip(&expected).enumerate() {
                assert_eq!(got, want, "{filename}: comparable event {}", index + 1);
            }
        }
        "first-install-app-alfonso" | "continued-first-install" | "continued-app-in-place" => {
            assert_eq!(
                without_fixture_digest(&recorded),
                without_fixture_digest(&expected),
                "{filename}"
            );
        }
        _ => assert_eq!(recorded, expected, "{filename}"),
    }
}

fn build_sized(component: &Value) -> bool {
    matches!(component.as_str(), Some("core" | "claustrum"))
}

fn without_build_sizes(recording: &str) -> Vec<Value> {
    let mut compared = Vec::new();
    for (index, line) in recording.lines().enumerate() {
        let mut event = serde_json::from_str::<Value>(line).unwrap();
        assert_eq!(event["seq"], index + 1, "{event}");
        if event["type"] == "plan" {
            let parts = event["parts"].as_array_mut().unwrap();
            let mut original_total = 0;
            let mut comparable_total = 0;
            for part in parts {
                let bytes = part["download_bytes"].as_u64().unwrap();
                original_total += bytes;
                // Core and Vault archives contain compiled fixture programs, or a script
                // with the test folder's path. Their byte sizes vary with the build and
                // the computer; the other parts' sizes don't.
                let bytes = if build_sized(&part["component"]) && bytes > 0 {
                    part["download_bytes"] = json!(1);
                    1
                } else {
                    bytes
                };
                comparable_total += bytes;
            }
            assert_eq!(event["total_download_bytes"], original_total);
            event["total_download_bytes"] = json!(comparable_total);
        } else if event["type"] == "part"
            && event["state"] == "working"
            && event["text"] == "downloading"
            && build_sized(&event["component"])
        {
            if let Some(total) = event["total_bytes"].as_u64() {
                let done = event["done_bytes"].as_u64().unwrap();
                assert!(total > 0 && done <= total, "{event}");
                if 0 < done && done < total {
                    // This tick depends on elapsed time. The start and completion
                    // of each download still have to appear in the right place.
                    assert_eq!(event["schema"], "ck.setup.event/v1", "{event}");
                    assert_eq!(event.as_object().unwrap().len(), 8, "{event}");
                    continue;
                }
                event["total_bytes"] = json!(1);
                event["done_bytes"] = json!(u64::from(done == total));
            }
        }
        event["seq"] = json!(compared.len() + 1);
        compared.push(event);
    }
    compared
}

fn without_fixture_digest(recording: &str) -> String {
    let end = recording.lines().last().unwrap();
    let event: Value = serde_json::from_str(end).unwrap();
    let digest = event["installed_app"]["index_pair_sha256"]
        .as_str()
        .unwrap();
    assert!(digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
    // The handoff tests check the real digest. It depends on the fixture index's
    // loopback port and timestamp, so use a fixed value only for the comparison.
    recording.replace(
        &format!("\"index_pair_sha256\":\"{digest}\""),
        &format!("\"index_pair_sha256\":\"{}\"", "00".repeat(32)),
    )
}
