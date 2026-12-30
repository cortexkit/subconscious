#![forbid(unsafe_code)]

#[test]
fn released_connect_is_not_offered_and_has_no_help() {
    use std::process::Command;

    let temp = tempfile::tempdir().unwrap();
    let command = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ck"))
            .env_clear()
            .env("HOME", temp.path())
            .env("USERPROFILE", temp.path())
            .env("LOCALAPPDATA", temp.path())
            .env("XDG_DATA_HOME", temp.path())
            .args(args)
            .output()
            .unwrap()
    };
    for args in [
        &["connect", "--json"][..],
        &["connect", "--report", "--json"],
        &["connect", "--clean-up", "--yes", "--json"],
        &["connect", "opencode", "--yes", "--json"],
    ] {
        let output = command(args);
        assert_eq!(output.status.code(), Some(2));
        let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["code"], "connect_not_offered");
    }
    assert!(!temp.path().join("cortexkit/setup/own-apps").exists());
    let output = command(&["connect", "--help"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("isn't offered yet"));
    let output = command(&["disconnect", "opencode", "--yes", "--json"]);
    let unknown = command(&["not-a-ck-command", "opencode", "--yes", "--json"]);
    assert!(!output.status.success());
    assert_eq!(output.status.code(), unknown.status.code());
    assert!(!temp.path().join("cortexkit/setup/own-apps").exists());
    for args in [
        &["--help"][..],
        &["help", "connect"],
        &["help", "disconnect"],
        &["--ck-cli-face-reserved-names"],
    ] {
        let output = command(args);
        assert!(!String::from_utf8_lossy(&output.stdout).contains("ck connect"));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("ck disconnect"));
        assert!(!String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| matches!(line.trim(), "connect" | "disconnect")));
    }
}

#[cfg(all(unix, feature = "test-support"))]
#[path = "ck_connect/framed.rs"]
mod framed;
