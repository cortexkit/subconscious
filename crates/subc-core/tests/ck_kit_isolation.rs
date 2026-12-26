#![forbid(unsafe_code)]

//! The private-daemon kit (`common::kit`) keeps `ck` away from every daemon
//! but its own, on every platform.
//!
//! Connection-file discovery's last rungs are built from HOME and the temp
//! directory, not from the XDG folders, so a `ck` given only private
//! XDG folders can still reach the operator's daemon. The kit gives each `ck`
//! its own HOME and temp directory too; these tests prove that with no
//! `--subc` it finds no daemon anywhere outside the test, that with `--subc`
//! the daemon answering is the kit's, and that `ck --json daemon` prints
//! every capability the daemon advertises.

use std::path::Path;

use serde_json::Value;
use subc_client_rs::{ConsumerOptions, SubcConsumer};

mod common;
use common::kit::Kit;

/// The paths a discovery failure reports trying, from `ck`'s one-line
/// stderr: `no usable subc connection file found; tried: <path> (<reason>),
/// <path> (<reason>), …`.
fn tried_paths(stderr: &str) -> Vec<String> {
    let line = stderr.lines().next().unwrap_or_default();
    let tried = line
        .split_once("tried: ")
        .unwrap_or_else(|| panic!("no tried list in ck's stderr: {stderr}"))
        .1;
    tried
        .split("), ")
        .map(|candidate| {
            candidate
                .rsplit_once(" (")
                .unwrap_or_else(|| panic!("unexpected candidate {candidate:?} in {stderr}"))
                .0
                .to_string()
        })
        .collect()
}

/// Where a fresh setup writes the daemon's service definition in the kit.
/// With it present, `ck` treats CortexKit as
/// installed, so a failed discovery reports the connection-file paths it
/// tried instead of offering setup.
fn service_definition(client_root: &Path) -> std::path::PathBuf {
    if cfg!(target_os = "macos") {
        client_root.join("home/Library/LaunchAgents/cortexkit.subc.plist")
    } else if cfg!(windows) {
        client_root.join("data/cortexkit/cortexkit-subc-daemon.xml")
    } else {
        client_root.join("config/systemd/user/cortexkit-subc.service")
    }
}

#[test]
fn ck_in_the_kit_reaches_only_the_kit_daemon() {
    let kit = Kit::boot("ck-kit-isolation", &[]);
    let definition = service_definition(&kit.client_root());
    std::fs::create_dir_all(definition.parent().unwrap()).unwrap();
    std::fs::write(&definition, "").unwrap();
    if cfg!(windows) {
        // Model the kit's own receipt, regardless of what the host task scheduler reports.
        std::fs::write(
            definition.with_file_name("installer-manifest.json"),
            serde_json::json!({"schema_version": 1, "mutations": [
                {"kind": "runtime-registration", "path": definition}
            ]})
            .to_string(),
        )
        .unwrap();
    }

    // Without --subc, ck looks only inside the test's own folders and finds
    // nothing there.
    let output = kit
        .ck_command()
        .env_remove("SUBC_CONNECTION_FILE")
        .args(["--json", "module", "list"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(2),
        "ck without --subc found a daemon:\n{}{stderr}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(output.stdout.is_empty());
    assert!(
        stderr.contains("no usable subc connection file found"),
        "{stderr}"
    );
    let tried = tried_paths(&stderr);
    assert_eq!(
        tried.len(),
        if cfg!(windows) { 3 } else { 4 },
        "expected the runtime, home and temp candidates, and outside Windows the data home: {tried:?}"
    );
    let client_root = kit.client_root();
    let outside: Vec<&String> = tried
        .iter()
        .filter(|path| !Path::new(path).starts_with(&client_root))
        .collect();
    assert!(
        outside.is_empty(),
        "ck looked for a daemon outside the test's folders ({}): {outside:?}",
        client_root.display()
    );

    // With --subc, the daemon answering is the one the kit started.
    assert_eq!(kit.answering_pid(), kit.pid());
}

#[cfg(unix)]
#[test]
fn ck_module_list_skips_a_refused_caller_data_home() {
    use subc_transport::connection_file::{self, CONNECTION_FILE_NAME};

    let kit = Kit::boot("ck-kit-stale-data-home", &[]);
    let client = kit.client_root();
    let definition = service_definition(&client);
    std::fs::create_dir_all(definition.parent().unwrap()).unwrap();
    std::fs::write(&definition, "").unwrap();
    let ordinary =
        connection_file::run_dir(&client.join("home/.local/share")).join(CONNECTION_FILE_NAME);
    let inferred = connection_file::run_dir(&client.join("data")).join(CONNECTION_FILE_NAME);
    let live = connection_file::read(kit.connection()).unwrap();
    connection_file::write_atomic(&ordinary, &live).unwrap();

    // Keep the port reserved but not listening, so the kernel refuses it even
    // if another test starts a listener while ck is being launched.
    let refused = tokio::net::TcpSocket::new_v4().unwrap();
    refused.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let mut stale = live.clone();
    stale.endpoints[0].port = refused.local_addr().unwrap().port();
    connection_file::write_atomic(&inferred, &stale).unwrap();

    let module_list = || {
        let mut command = kit.ck_command();
        command
            .env_remove("SUBC_CONNECTION_FILE")
            .args(["--json", "module", "list"]);
        command
    };
    let output = module_list().output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("skipped stale connection file"), "{stderr}");
    assert!(stderr.contains(&ordinary.display().to_string()), "{stderr}");
    let roster: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(roster["modules"], serde_json::json!([]));

    let explicit = module_list()
        .env("SUBC_CONNECTION_FILE", &inferred)
        .output()
        .unwrap();
    assert_eq!(explicit.status.code(), Some(3), "{explicit:?}");
    assert!(String::from_utf8_lossy(&explicit.stderr).contains(&inferred.display().to_string()));

    connection_file::write_atomic(&ordinary, &stale).unwrap();
    let offline = module_list().output().unwrap();
    let stderr = String::from_utf8_lossy(&offline.stderr);
    assert_eq!(offline.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "CortexKit service at {} did not answer",
            ordinary.display()
        )),
        "{stderr}"
    );
    connection_file::write_atomic(&ordinary, &live).unwrap();

    let mut wrong_identity = live;
    wrong_identity.key[0] ^= 1;
    connection_file::write_atomic(&inferred, &wrong_identity).unwrap();
    let auth = module_list().output().unwrap();
    let stderr = String::from_utf8_lossy(&auth.stderr);
    assert_eq!(auth.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("invalid server auth proof"), "{stderr}");
    assert!(
        stderr.contains("does not try after a failed identity check"),
        "{stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ck_json_daemon_prints_every_capability_the_daemon_advertises() {
    let kit = tokio::task::spawn_blocking(|| Kit::boot("ck-kit-capabilities", &[]))
        .await
        .unwrap();
    let consumer = SubcConsumer::connect(&kit.connection(), ConsumerOptions::default())
        .await
        .unwrap();
    let advertised = consumer.server_describe().await.unwrap().capabilities;
    consumer.close().await;
    assert!(
        !advertised.is_empty(),
        "the daemon advertises no capability"
    );

    let output = tokio::task::spawn_blocking(move || kit.ck(&["--json", "daemon"]))
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed: Value = serde_json::from_slice(&output.stdout).unwrap();
    let printed: Vec<&str> = printed["capabilities"]
        .as_array()
        .expect("ck --json daemon prints a capabilities list")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let missing: Vec<&String> = advertised
        .iter()
        .filter(|capability| !printed.contains(&capability.as_str()))
        .collect();
    assert!(
        missing.is_empty(),
        "ck --json daemon left out advertised capabilities {missing:?}; it printed {printed:?}"
    );
}
