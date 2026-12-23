use cortexkit_test_support::ScratchDir;
use std::{
    fs,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

fn isolated_mcp_command(home: &ScratchDir) -> Command {
    let mut command = cortexkit_test_support::dev_command(cortexkit_test_support::ckdev_binary(
        env!("CARGO_BIN_EXE_ck-subc-mcp"),
    ));
    command
        .env_clear()
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("LOCALAPPDATA", home.path())
        .env("XDG_DATA_HOME", home.path())
        .env("XDG_RUNTIME_DIR", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("CK_PROFILE_PATH", home.join("profile"));
    if cfg!(windows) {
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        if let Some(system_root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", system_root);
        }
    }
    command
}

#[test]
fn manifest_is_emitted_offline_without_module_setup() {
    let home = ScratchDir::new("subc-mcp-manifest");
    let output = isolated_mcp_command(&home)
        .arg("--manifest")
        .output()
        .expect("subc MCP manifest binary starts");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let manifest: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("manifest JSON");
    assert_eq!(manifest["runtime_computed"], serde_json::json!([]));
    assert_eq!(
        manifest["provenance"]["wire_crate_version"],
        subc_protocol::SUBC_PROTOCOL_CRATE_VERSION
    );
    assert!(manifest["provenance"]["build_git_sha"].as_str().is_some());
    assert!(manifest["provenance"].get("launch_nonce_source").is_none());
    assert_eq!(manifest["module_id"], "ck-subc-mcp");
    // The version is the crate's own, so a release bump never needs this test
    // edited; everything else is compared whole against the captured
    // pre-logger manifest. Compared as parsed values, independent of
    // serde_json's preserve_order feature, which other crates enable in
    // workspace builds.
    assert_eq!(manifest["module_version"], env!("CARGO_PKG_VERSION"));
    let mut rest = manifest.clone();
    rest.as_object_mut().unwrap().remove("module_version");
    rest.as_object_mut().unwrap().remove("provenance");
    let baseline = "{\"capabilities\":{\"provides\":[\"doctor/v1\"],\"requires\":[],\"must_never_reach\":[]},\"consumes\":[{\"of\":[],\"role\":\"tool_client\"}],\"display_name\":\"MCP Gateway\",\"hosts_third_party_code\":false,\"icon\":\"plug\",\"module_id\":\"ck-subc-mcp\",\"module_name\":\"ck-subc-mcp\",\"protocol_ver\":2,\"provides\":[],\"runtime_computed\":[]}";
    assert_eq!(
        rest,
        serde_json::from_str::<serde_json::Value>(baseline).unwrap()
    );
}

#[test]
fn ck_domain_probe_is_a_single_line_response_before_startup_checks() {
    let home = ScratchDir::new("subc-mcp-domain-probe");
    let blocked_data_home = home.join("not-a-directory");
    fs::write(&blocked_data_home, b"this path is a file, not a directory")
        .expect("create an unusable data home");
    let missing_runtime_dir = home.join("missing-runtime");
    let started = Instant::now();
    let mut child = isolated_mcp_command(&home)
        // The cleared environment omits SUBC_MODULE_ID and SUBC_LAUNCH_NONCE. The
        // file-valued data paths and absent runtime directory also make logging
        // and connection-file access fail if startup reaches those steps.
        .env("HOME", &blocked_data_home)
        .env("USERPROFILE", &blocked_data_home)
        .env("LOCALAPPDATA", &blocked_data_home)
        .env("XDG_DATA_HOME", &blocked_data_home)
        .env("XDG_RUNTIME_DIR", &missing_runtime_dir)
        .env("XDG_CONFIG_HOME", &blocked_data_home)
        .env("CK_PROFILE_PATH", blocked_data_home.join("profile"))
        .arg("--ck-domain")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("subc MCP domain probe starts");

    // This only bounds a broken probe that hangs; process startup speed is not
    // part of the behavior this test measures.
    let timeout = Duration::from_secs(30);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < timeout => {
                thread::sleep(Duration::from_millis(25));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("subc MCP domain probe did not exit within {timeout:?}");
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("failed to wait for subc MCP domain probe: {error}");
            }
        }
    }
    let output = child
        .wait_with_output()
        .expect("collect subc MCP domain probe output");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"CortexKit MCP gateway\n");
    assert!(
        output.stderr.is_empty(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !home.join("cortexkit/ck-subc-mcp/logs").exists(),
        "a domain probe must not initialize logging"
    );
}

#[test]
fn module_startup_writes_dated_r2_segment() {
    let home = ScratchDir::new("subc-mcp-log");
    let output = isolated_mcp_command(&home)
        .env("CK_LOG", "info")
        .env("SUBC_MODULE_ID", "ck-subc-mcp")
        .env("SUBC_LAUNCH_NONCE", "test-nonce")
        .arg("module")
        .arg("--subc")
        .arg(home.join("missing-connection.json"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    let logs = home.join("cortexkit/ck-subc-mcp/logs");
    let entries: Vec<_> = fs::read_dir(&logs)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1);
    let name = entries[0].file_name().unwrap().to_string_lossy();
    assert!(
        name.starts_with("ck-subc-mcp.20") && name.ends_with(".log"),
        "{name}"
    );
    let date = name
        .strip_prefix("ck-subc-mcp.")
        .unwrap()
        .strip_suffix(".log")
        .unwrap();
    assert_eq!(date.len(), 10);
    assert!(date.chars().enumerate().all(|(i, c)| if i == 4 || i == 7 {
        c == '-'
    } else {
        c.is_ascii_digit()
    }));
    let line = fs::read_to_string(&entries[0]).unwrap();
    assert!(
        line.lines()
            .any(|line| line.contains(" INFO  ck-subc-mcp: module starting")
                && line.ends_with("module starting")),
        "{line}"
    );
    assert!(
        line.lines()
            .all(|line| line.contains('T') && line.contains('Z')),
        "{line}"
    );
}

#[test]
fn shim_logs_without_daemon_environment_or_protocol_stdout() {
    let home = ScratchDir::new("subc-mcp-shim-log");
    let output = isolated_mcp_command(&home)
        .env("CK_LOG", "info")
        .args(["shim", "--module-connection-file"])
        .arg(home.join("missing-connection.json"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "shim must reserve stdout for MCP");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("CortexKit's gateway is not running or can't be reached on this computer")
            && stderr.contains("Retrying won't start it.")
            && stderr.contains("Stop calling CortexKit tools")
            && stderr.contains("run `ck setup`")
            && stderr.contains("The CortexKit service's status is unknown."),
        "{stderr}"
    );
    let entries: Vec<_> = fs::read_dir(home.join("cortexkit/ck-subc-mcp/logs"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1);
    assert!(fs::read_to_string(&entries[0])
        .unwrap()
        .contains("ck-subc-mcp.shim: [harness=mcp:generic] shim starting"));
}
