use std::{fs, process::Command, thread, time::Duration};

use serde_json::Value;

use crate::common::kit::Kit;

const MODULE_ID: &str = "log-writer-mod";
const OWN_LOG_MARK: &str = "own-log-project-folder-marker";
const STDERR_MARK: &str = "module-stderr-ring-marker";

fn live_client_command(kit: &Kit) -> Command {
    let mut command = kit.ck_command();
    // Discover the kit's service through its runtime directory, without
    // `--subc` or SUBC_CONNECTION_FILE, and share the service's data and config
    // homes so the module's own log folder is the local one.
    command
        .env("XDG_RUNTIME_DIR", kit.root().join("daemon/runtime"))
        .env("XDG_DATA_HOME", kit.data_home())
        .env("LOCALAPPDATA", kit.data_home())
        .env("XDG_CONFIG_HOME", kit.root().join("daemon/config"))
        .env("APPDATA", kit.root().join("daemon/config"))
        .env_remove("SUBC_CONNECTION_FILE")
        .env_remove("CK_RESCUE_SESSION")
        .env_remove("SUBC_MODULE_ID");
    command
}

fn module_tails<'a>(tails: &'a [Value], module: &str) -> Vec<&'a Value> {
    tails
        .iter()
        .filter(|tail| tail["module"].as_str() == Some(module))
        .collect()
}

fn tail_contains(tail: &Value, needle: &str) -> bool {
    tail["entries"].as_array().is_some_and(|entries| {
        entries.iter().any(|entry| {
            entry["text"]
                .as_str()
                .is_some_and(|text| text.contains(needle))
        })
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn doctor_online_report_includes_module_own_log_file_beside_stderr_tail() {
    let holder = cortexkit_test_support::ScratchDir::new("doctor-own-log-release");
    let release_file = holder.join("release");
    let release_arg = release_file.display().to_string();
    let own_message = format!("{OWN_LOG_MARK} path=/projects/blueprints/folder-a");
    let own_message_for_child = own_message.clone();
    let stderr_line = format!("{STDERR_MARK} on stderr");

    let kit = tokio::task::spawn_blocking(move || {
        Kit::boot(
            "doctor-own-log-live",
            &[(
                MODULE_ID,
                serde_json::json!({
                    "program": env!("CARGO_BIN_EXE_log-child-fixture"),
                    "args": ["--hold-for-doctor-log"],
                    "protocol": "none",
                    "env": {
                        "LOG_CHILD_OWN_LOG_MESSAGE": own_message_for_child,
                        "LOG_CHILD_EXIT_WHEN_EXISTS": release_arg,
                        "LOG_CHILD_STDERR": stderr_line,
                    },
                }),
            )],
        )
    })
    .await
    .expect("boot kit task");

    kit.wait_json(
        "module supervised",
        &["--json", "module", "list"],
        |value| {
            value["modules"]
                .as_array()
                .or_else(|| value.as_array())
                .is_some_and(|rows| rows.iter().any(|row| row["module_id"] == MODULE_ID))
        },
    );

    // The module's own log lands in its data folder's dated log segment.
    let logs_dir = kit
        .data_home()
        .join("cortexkit")
        .join(MODULE_ID)
        .join("logs");
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let found = fs::read_dir(&logs_dir).ok().is_some_and(|entries| {
            entries.filter_map(Result::ok).any(|entry| {
                entry.file_name().to_string_lossy().ends_with(".log")
                    && fs::read_to_string(entry.path())
                        .is_ok_and(|text| text.contains(OWN_LOG_MARK))
            })
        });
        if found {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "module did not write its own log under {logs_dir:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }

    let report_path = kit.root().join("private-doctor-report.json");
    let mut report_cmd = live_client_command(&kit);
    report_cmd
        .args(["doctor", "--json", "--report"])
        .arg(&report_path);
    let output = super::doctor_output(report_cmd, Duration::from_secs(30)).await;
    assert_eq!(
        output.status.code(),
        Some(1),
        "expected error findings from empty install root: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["daemon_answered"], true, "{document}");
    assert_eq!(document["connection_override"], Value::Null);
    assert!(document.get("log_tails").is_none());
    assert!(!String::from_utf8_lossy(&output.stdout).contains(OWN_LOG_MARK));

    // On-disk document matches stdout apart from log_tails, and holds both sources.
    let tails = super::assert_doctor_report_file(&document, &report_path);
    let mine = module_tails(&tails, MODULE_ID);
    assert_eq!(mine.len(), 2, "one Tail per source for module: {mine:?}");
    let stderr_tail = mine
        .iter()
        .find(|tail| tail["source"] == "stderr_tail")
        .expect("stderr_tail source present");
    let log_tail = mine
        .iter()
        .find(|tail| tail["source"] == "log_file")
        .expect("log_file source present");
    assert!(stderr_tail["status"].is_string());
    assert_eq!(log_tail["status"], "read", "{log_tail}");
    assert!(tail_contains(log_tail, &own_message), "{log_tail}");

    // `--json` without `--report` carries neither log_tails nor module log lines.
    let mut plain_json_cmd = live_client_command(&kit);
    plain_json_cmd.args(["doctor", "--json"]);
    let json_only = super::doctor_output(plain_json_cmd, Duration::from_secs(30)).await;
    let json_doc = super::doctor_document(&json_only, 1);
    assert_eq!(json_doc["daemon_answered"], true);
    assert!(json_doc.get("log_tails").is_none());
    assert!(!String::from_utf8_lossy(&json_only.stdout).contains(OWN_LOG_MARK));

    // The plain printed report names the file and warns about folder/project names.
    let plain_report = kit.root().join("plain-doctor-report.json");
    let mut human_cmd = live_client_command(&kit);
    human_cmd.args(["doctor", "--report"]).arg(&plain_report);
    let human = super::doctor_output(human_cmd, Duration::from_secs(30)).await;
    let human_text = String::from_utf8_lossy(&human.stdout);
    assert!(
        human_text.contains("Saved unsanitized report to "),
        "{human_text}"
    );
    assert!(
        human_text.contains(
            "It holds module log lines, which can contain names of folders and projects."
        ),
        "{human_text}"
    );
    assert!(!human_text.contains(OWN_LOG_MARK));
    assert!(plain_report.exists());

    fs::write(&release_file, b"").unwrap();
}
