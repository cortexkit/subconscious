use cortexkit_test_support::ScratchDir;
use std::fs;

#[test]
fn manifest_is_emitted_offline_before_startup_attestation() {
    let home = ScratchDir::new("mcp-adapter-manifest");
    let output = cortexkit_test_support::dev_command(cortexkit_test_support::ckdev_binary(env!(
        "CARGO_BIN_EXE_ck-mcp-stdio-adapter"
    )))
    .env_clear()
    .env("XDG_DATA_HOME", home.path())
    .env("XDG_RUNTIME_DIR", home.path())
    .env("XDG_CONFIG_HOME", home.path())
    .arg("--manifest")
    .output()
    .expect("adapter manifest binary starts");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let manifest: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("manifest JSON");
    assert_eq!(manifest["runtime_computed"], serde_json::json!([]));
    assert_eq!(manifest["module_id"], "mcp-stdio-adapter");
    assert_eq!(manifest["hosts_third_party_code"], true);
    // Other workspace crates can enable serde_json's preserve_order feature;
    // compare the pre-logger manifest independent of map serialization order.
    let normalized = String::from_utf8(output.stdout).unwrap().replace(
        &format!("\"module_version\":\"{}\"", env!("CARGO_PKG_VERSION")),
        "\"module_version\":\"0.1.0\"",
    );
    let baseline = r#"{"module_id":"mcp-stdio-adapter","module_version":"0.1.0","protocol_ver":2,"provides":[{"concurrency":"module_managed","config_schema":{"type":"object"},"identity_scope":["project","session"],"observability":[{"kind":"snapshot","name":"health"}],"operations":[
        {"description":"List the MCP tools exposed by the configured child servers and return their names, descriptions, and input schemas.","kind":"query","name":"tools/list"},
        {"description":"Invoke a named tool on a configured child server and return the child's MCP result.","kind":"mutate","name":"tools/call"},
        {"description":"Read an installed MCP server entry and its digest without resolving credentials.","kind":"query","name":"mcp.server_entry"},
        {"description":"List installed MCP server slugs, digests, and disabled flags for reserved:plexus.","kind":"query","name":"mcp.server_list"},
        {"description":"See the MCP servers set up on this computer, whether they run, and which folders they may change.","kind":"query","name":"connectors.list"},
        {"description":"Be told when an MCP server on this computer changes or stops.","kind":"query","name":"connectors.watch"}
    ],"role":"management_surface"}],"operation_delivery":{"connectors.watch":"watch"},"operation_titles":{"connectors.list":"See local MCP servers","connectors.watch":"Follow local MCP servers"},"capabilities":{"provides":["mcp-expect-digest/v1","operator-app/v1"],"requires":[],"must_never_reach":[]},"runtime_computed":[]}"#;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&normalized).unwrap(),
        {
            let mut expected = serde_json::from_str::<serde_json::Value>(baseline).unwrap();
            expected["hosts_third_party_code"] = serde_json::json!(true);
            expected["display_name"] = serde_json::json!("Local MCP Servers");
            expected["icon"] = serde_json::json!("plug");
            expected["module_name"] = serde_json::json!("ck-mcp-stdio-adapter");
            expected
        }
    );
}

#[test]
fn unattested_binary_exits_before_any_startup_connection_work() {
    let home = ScratchDir::new("mcp-adapter-unattested");
    let output = cortexkit_test_support::dev_command(cortexkit_test_support::ckdev_binary(env!(
        "CARGO_BIN_EXE_ck-mcp-stdio-adapter"
    )))
    .env_clear()
    .env("XDG_DATA_HOME", home.path())
    .env("XDG_RUNTIME_DIR", home.path())
    .env("XDG_CONFIG_HOME", home.path())
    .output()
    .expect("adapter binary starts");

    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8(output.stderr).expect("stderr is UTF-8"),
        "ck-mcp-stdio-adapter: startup attestation requires SUBC_MODULE_ID\n"
    );
}

#[test]
fn forged_registration_handoff_exits_before_reading_or_converting_settings() {
    use subc_os::registration_channel::{
        DAEMON_PID_ENV, REGISTRATION_FD_ENV, REGISTRATION_PIPE_ENV,
    };

    let home = ScratchDir::new("mcp-forged-registration");
    fs::create_dir(home.join("cortexkit")).unwrap();
    let legacy = home.join("cortexkit/mcp-servers.jsonc");
    let original = r#"{"fixture":{"command":"do-not-start"}}"#;
    fs::write(&legacy, original).unwrap();
    let output = cortexkit_test_support::dev_command(cortexkit_test_support::ckdev_binary(env!(
        "CARGO_BIN_EXE_ck-mcp-stdio-adapter"
    )))
    .env_clear()
    .env("XDG_DATA_HOME", home.path())
    .env("XDG_CONFIG_HOME", home.path())
    .env("SUBC_MODULE_ID", "mcp-stdio-adapter")
    .env(DAEMON_PID_ENV, std::process::id().to_string())
    .env(REGISTRATION_FD_ENV, "forged")
    .env(REGISTRATION_PIPE_ENV, "forged")
    .arg("--subc")
    .arg(home.join("missing-connection.json"))
    .output()
    .unwrap();
    assert!(!output.status.success());
    assert_eq!(String::from_utf8(output.stderr).unwrap(), "ck-mcp-stdio-adapter: startup attestation requires a validated registration channel or SUBC_LAUNCH_NONCE\n");
    assert_eq!(fs::read_to_string(&legacy).unwrap(), original);
    assert!(!home.join("cortexkit/mcp-stdio-adapter.jsonc").exists());
    assert!(!home.join("cortexkit/mcp-stdio-adapter").exists());
}

#[test]
fn adapter_startup_writes_dated_r2_segment() {
    let home = ScratchDir::new("mcp-adapter-log");
    let output = cortexkit_test_support::dev_command(cortexkit_test_support::ckdev_binary(env!(
        "CARGO_BIN_EXE_ck-mcp-stdio-adapter"
    )))
    .env("XDG_DATA_HOME", home.path())
    .env("XDG_RUNTIME_DIR", home.path())
    .env("XDG_CONFIG_HOME", home.path())
    .env("CK_LOG", "info")
    .env("SUBC_MODULE_ID", "mcp-stdio-adapter")
    .env("SUBC_LAUNCH_NONCE", "test-nonce")
    .arg("--subc")
    .arg(home.join("missing-connection.json"))
    .output()
    .unwrap();
    assert!(!output.status.success());
    let logs = home.join("cortexkit/mcp-stdio-adapter/logs");
    let entries: Vec<_> = fs::read_dir(&logs)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1);
    let name = entries[0].file_name().unwrap().to_string_lossy();
    assert!(
        name.starts_with("mcp-stdio-adapter.20") && name.ends_with(".log"),
        "{name}"
    );
    let date = name
        .strip_prefix("mcp-stdio-adapter.")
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
        line.lines().any(
            |line| line.contains(" INFO  mcp-stdio-adapter: adapter starting")
                && line.ends_with("adapter starting")
        ),
        "{line}"
    );
    assert!(
        line.lines()
            .all(|line| line.contains('T') && line.contains('Z')),
        "{line}"
    );
}
