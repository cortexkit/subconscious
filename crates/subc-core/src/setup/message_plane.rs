use std::path::Path;

use serde_json::json;

use super::{apply::vault::Auth, config, runtime::CommandRunner};

pub(super) const GRANT_STEP: &str = "Let the message module use this computer's message-plane keys";
pub(super) const HUB_STEP: &str = "Install an idle message hub entry";
const MESSAGE_SIGNING_KEY: &str = "signing:msgsig";

/// Individual signing and opening keys require the operator's grants, not a module's
/// declaration. The vault CLI owns idempotence, including on older vaults.
pub(super) fn grant_keys(
    auth: &Path,
    runner: &mut dyn CommandRunner,
) -> Result<(bool, String), String> {
    if !auth.is_absolute() {
        return Err("refusal: the vault CLI must have an absolute installed path".into());
    }
    let mut vault = Auth {
        program: auth,
        runner,
        wait: std::thread::sleep,
    };
    let listed = vault.list()?;
    let minted = vault.ensure_key(&listed, "mint-signing-key", MESSAGE_SIGNING_KEY)?;
    let mut selectors = Vec::new();
    for key in [
        "signing:bus-leaf:1",
        "signing:bus-hub-operator:1",
        "signing:bus-hub-account:1",
        "signing:bus-federation-account:1",
        "signing:bus-hub-tls:1",
    ] {
        for operation in ["read", "sign"] {
            selectors.push(("reserved:ckbus", "exact", key, operation));
        }
    }
    selectors.extend([
        ("reserved:ckbus", "exact", "kem:bus-seal:1", "open"),
        ("reserved:ckbus", "exact", MESSAGE_SIGNING_KEY, "sign"),
        ("reserved:callosum", "exact", "kem:bus-seal:1", "read"),
        (
            "reserved:callosum",
            "exact",
            "kem:fleet-epoch-wrap:1",
            "read",
        ),
        (
            "reserved:callosum",
            "exact",
            "signing:fleet-record:1",
            "read",
        ),
        (
            "reserved:entorhinal",
            "exact",
            "signing:fleet-record:1",
            "read",
        ),
        (
            "reserved:entorhinal",
            "exact",
            "signing:fleet-record:1",
            "sign",
        ),
        (
            "reserved:ckbus",
            "audience",
            "cortexkit-hub",
            "account_token",
        ),
    ]);
    let mut changed = minted;
    let mut lines = Vec::new();
    if minted {
        lines.push(format!("Ensured message-signing key {MESSAGE_SIGNING_KEY}"));
    }
    for (principal, kind, selector, operation) in selectors {
        let args = [
            "grant",
            "--principal",
            principal,
            "--selector-kind",
            kind,
            "--selector",
            selector,
            "--operation",
            operation,
        ]
        .map(str::to_string);
        let rerun = format!("\"{}\" {}", auth.display(), args.join(" "));
        let result = runner
            .run(&auth.to_string_lossy(), &args)
            .map_err(|error| format!("{GRANT_STEP} failed: {error}\nRerun: {rerun}"))?;
        if !result.success {
            return Err(format!(
                "{GRANT_STEP} failed:\n{}\nRerun: {rerun}",
                result.stderr.trim()
            ));
        }
        let output = result.stdout.trim();
        changed |= output != "already granted (no change)";
        lines.push(output.to_string());
    }
    let detail = if changed {
        format!("{}\nMessage-plane grants applied", lines.join("\n"))
    } else {
        "Message-plane grants: nothing changed (all already granted)".into()
    };
    Ok((changed, detail))
}

pub(super) fn wait_for_vault(
    ck: &Path,
    connection: Option<&Path>,
    runner: &mut dyn CommandRunner,
    timeout: std::time::Duration,
) -> Result<(), String> {
    // CLI integration fixtures have no daemon. Use the same readiness stub as
    // setup's other control calls, but still execute every grant in the fake CLI.
    #[cfg(feature = "test-support")]
    if std::env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some() {
        return Ok(());
    }
    let mut args = Vec::new();
    if let Some(connection) = connection {
        args.extend(["--subc".into(), connection.to_string_lossy().into_owned()]);
    }
    args.extend(["--json", "module", "status", "claustrum"].map(str::to_string));
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let live = runner
            .run(&ck.to_string_lossy(), &args)
            .ok()
            .filter(|r| r.success)
            .and_then(|r| serde_json::from_str::<serde_json::Value>(&r.stdout).ok())
            .is_some_and(|v| v["module"]["live"] == true);
        if live {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err("The vault is not running. Run ck module start claustrum, then rerun ck setup or ck upgrade to grant the message-plane keys.".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/// Keep the hub process enabled because supervisor.set_enabled does not persist
/// across daemon restarts. It idles until ck-bus says this computer is the hub,
/// so no module needs to edit the daemon configuration when the hub is chosen.
/// A moved Windows store is the one case where setup repairs an existing entry.
pub(super) fn plan_hub(
    config_path: &Path,
    binary_home: &Path,
    data_dir: &Path,
    connection: &Path,
) -> Result<Option<config::ConfigChange>, String> {
    #[cfg(windows)]
    let roaming = roaming_hub_config(data_dir);
    #[cfg(not(windows))]
    let roaming: Option<std::path::PathBuf> = None;
    plan_hub_with_roaming(
        config_path,
        binary_home,
        data_dir,
        connection,
        roaming.as_deref(),
    )
}

#[cfg(windows)]
fn roaming_hub_config(data_dir: &Path) -> Option<std::path::PathBuf> {
    use std::{env, path::PathBuf};

    let env_path = |key| {
        env::var_os(key)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let app_data = |key, tier| {
        env_path(key)
            .or_else(|| env_path("USERPROFILE").map(|home| home.join("AppData").join(tier)))
    };
    let local = app_data("LOCALAPPDATA", "Local")?.join("cortexkit");
    if data_dir != local || env_path("XDG_DATA_HOME").is_some() {
        return None;
    }
    let roaming = app_data("APPDATA", "Roaming")?;
    roaming.is_absolute().then(|| {
        roaming
            .join("cortexkit")
            .join("nats-hub")
            .join("server.conf")
    })
}

fn plan_hub_with_roaming(
    config_path: &Path,
    binary_home: &Path,
    data_dir: &Path,
    connection: &Path,
    roaming: Option<&Path>,
) -> Result<Option<config::ConfigChange>, String> {
    const ENTRY: &[&str] = &["modules", "nats-hub"];
    const ARGS: &[&str] = &["modules", "nats-hub", "args"];
    let config_file = data_dir.join("nats-hub").join("server.conf");
    let (before, document) = subc_jsonc::read_document(config_path)?;
    let mut after = before.clone();
    if let Some(entry) = config::existing_value(&document, "modules.nats-hub") {
        let Some(roaming) = roaming.filter(|path| *path != config_file && config_file.is_file())
        else {
            return Ok(None);
        };
        let Some(args) = entry["args"].as_array() else {
            return Ok(None);
        };
        let mut flags = args.iter().enumerate().filter(|(_, arg)| *arg == "-c");
        let Some((flag, _)) = flags.next() else {
            return Ok(None);
        };
        if flags.next().is_some()
            || args
                .get(flag + 1)
                .and_then(serde_json::Value::as_str)
                .map(Path::new)
                != Some(roaming)
        {
            return Ok(None);
        }
        subc_jsonc::set_element(&mut after, ARGS, flag + 1, &json!(config_file))?;
    } else {
        let entry = json!({
            "program": binary_home.join(if cfg!(windows) { "ck-nats-server.exe" } else { "ck-nats-server" }),
            "args": ["-c", config_file, "--subc", connection],
            "protocol": "subc",
            "registration_channel": true,
            "reserved": true,
            "enabled": true,
        });
        subc_jsonc::insert_member(&mut after, ENTRY, &entry)?;
    }
    Ok(Some(config::ConfigChange {
        path: config_path.to_path_buf(),
        before,
        after,
    }))
}

#[cfg(test)]
fn rollback_hub(change: &config::ConfigChange) -> Result<bool, String> {
    if std::fs::metadata(&change.path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(false);
    }
    let (_, current) = subc_jsonc::read_document(&change.path)?;
    let written: serde_json::Value =
        serde_json::from_str(&subc_jsonc::jsonc_to_json(&change.after).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    // Once the operator has changed the placeholder, its program and flags
    // must stay together rather than rolling back individual unchanged leaves.
    if current["modules"]["nats-hub"] != written["modules"]["nats-hub"] {
        return Ok(false);
    }
    config::rollback_change(change)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use cortexkit_test_support::ScratchDir;
    use subc_jsonc::read_document;

    use super::*;

    #[test]
    fn message_plane_waits_for_a_live_vault_before_granting() {
        struct Status(bool);
        impl CommandRunner for Status {
            fn run(
                &mut self,
                _: &str,
                args: &[String],
            ) -> Result<super::super::runtime::CommandResult, String> {
                assert_eq!(
                    args,
                    [
                        "--subc",
                        "isolated-connection",
                        "--json",
                        "module",
                        "status",
                        "claustrum"
                    ]
                );
                Ok(super::super::runtime::CommandResult {
                    success: true,
                    exit_code: Some(0),
                    stdout: json!({"module":{"live":self.0}}).to_string(),
                    stderr: String::new(),
                })
            }
        }
        let error = wait_for_vault(
            Path::new("isolated-ck"),
            Some(Path::new("isolated-connection")),
            &mut Status(false),
            std::time::Duration::ZERO,
        )
        .unwrap_err();
        assert!(error.contains("Run ck module start claustrum"));
        wait_for_vault(
            Path::new("isolated-ck"),
            Some(Path::new("isolated-connection")),
            &mut Status(true),
            std::time::Duration::ZERO,
        )
        .unwrap();
    }

    #[cfg(unix)]
    fn fake_vault(root: &Path, fail: bool, mint_exit: u8) -> std::path::PathBuf {
        let auth = root.join("vault cli");
        let log = root.join("calls");
        let seen = root.join("grants");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\n\
             case \"$*\" in\n\
               'list --json')\n\
                 if [ -f '{minted}' ]; then\n\
                   echo '{{\"v\":1,\"credentials\":[{{\"id\":\"signing:msgsig\",\"state\":\"active\"}}]}}'\n\
                 else\n\
                   echo '{{\"v\":1,\"credentials\":[]}}'\n\
                 fi\n\
                 exit 0 ;;\n\
               'mint-signing-key --id signing:msgsig') touch '{minted}'; exit {mint_exit} ;;\n\
             esac\n\
             if [ '{fail}' = true ] && [ \"$7\" = signing:bus-hub-operator:1 ]; then\n\
               echo 'vault refused the operator grant' >&2; exit 7\n\
             fi\n\
             if [ -f '{seen}' ] && /usr/bin/grep -Fxq -- \"$*\" '{seen}'; then\n\
               echo 'already granted (no change)'\n\
             else\n\
               printf '%s\\n' \"$*\" >> '{seen}'\n\
               echo \"granted $*\"\n\
             fi\n",
            log = log.display(),
            seen = seen.display(),
            minted = root.join("minted").display(),
        );
        super::super::test_exec::write_executable(&auth, script.as_bytes());
        auth
    }

    #[cfg(unix)]
    #[test]
    fn message_plane_grants_run_in_order_and_repeat_without_changes() {
        let root = ScratchDir::new("message-grants-repeat");
        let auth = fake_vault(&root, false, 0);
        let mut runner = super::super::runtime::SystemCommandRunner;
        let first = grant_keys(&auth, &mut runner).unwrap();
        assert!(first.0);
        assert!(first.1.contains("granted grant"));
        let expected = [
            "grant --principal reserved:ckbus --selector-kind exact --selector signing:bus-leaf:1 --operation read",
            "grant --principal reserved:ckbus --selector-kind exact --selector signing:bus-leaf:1 --operation sign",
            "grant --principal reserved:ckbus --selector-kind exact --selector signing:bus-hub-operator:1 --operation read",
            "grant --principal reserved:ckbus --selector-kind exact --selector signing:bus-hub-operator:1 --operation sign",
            "grant --principal reserved:ckbus --selector-kind exact --selector signing:bus-hub-account:1 --operation read",
            "grant --principal reserved:ckbus --selector-kind exact --selector signing:bus-hub-account:1 --operation sign",
            "grant --principal reserved:ckbus --selector-kind exact --selector signing:bus-federation-account:1 --operation read",
            "grant --principal reserved:ckbus --selector-kind exact --selector signing:bus-federation-account:1 --operation sign",
            "grant --principal reserved:ckbus --selector-kind exact --selector signing:bus-hub-tls:1 --operation read",
            "grant --principal reserved:ckbus --selector-kind exact --selector signing:bus-hub-tls:1 --operation sign",
            "grant --principal reserved:ckbus --selector-kind exact --selector kem:bus-seal:1 --operation open",
            "grant --principal reserved:ckbus --selector-kind exact --selector signing:msgsig --operation sign",
            "grant --principal reserved:callosum --selector-kind exact --selector kem:bus-seal:1 --operation read",
            "grant --principal reserved:callosum --selector-kind exact --selector kem:fleet-epoch-wrap:1 --operation read",
            "grant --principal reserved:callosum --selector-kind exact --selector signing:fleet-record:1 --operation read",
            "grant --principal reserved:entorhinal --selector-kind exact --selector signing:fleet-record:1 --operation read",
            "grant --principal reserved:entorhinal --selector-kind exact --selector signing:fleet-record:1 --operation sign",
            "grant --principal reserved:ckbus --selector-kind audience --selector cortexkit-hub --operation account_token",
        ];
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        let mut lines = calls.lines();
        assert_eq!(lines.next(), Some("list --json"));
        assert_eq!(lines.next(), Some("mint-signing-key --id signing:msgsig"));
        assert_eq!(lines.collect::<Vec<_>>(), expected);
        let grants = fs::read(root.join("grants")).unwrap();
        let second = grant_keys(&auth, &mut runner).unwrap();
        assert!(!second.0);
        assert!(second.1.contains("nothing changed"), "{second:?}");
        assert_eq!(fs::read(root.join("grants")).unwrap(), grants);
        assert_eq!(
            fs::read_to_string(root.join("calls")).unwrap(),
            format!("{calls}list --json\n{}\n", expected.join("\n"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn message_plane_resolves_mint_exit_five_by_listing_before_granting() {
        let root = ScratchDir::new("message-grants-uncertain-mint");
        let auth = fake_vault(&root, false, 5);
        let (changed, detail) =
            grant_keys(&auth, &mut super::super::runtime::SystemCommandRunner).unwrap();
        assert!(changed);
        assert!(detail.contains("Ensured message-signing key signing:msgsig"));
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        assert!(
            calls.starts_with(
                "list --json\nmint-signing-key --id signing:msgsig\nlist --json\ngrant "
            ),
            "{calls}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn message_plane_grant_failure_stops_with_stderr_and_rerun_command() {
        let root = ScratchDir::new("message-grants-failure");
        let auth = fake_vault(&root, true, 0);
        let error = grant_keys(&auth, &mut super::super::runtime::SystemCommandRunner).unwrap_err();
        assert!(
            error.contains("vault refused the operator grant"),
            "{error}"
        );
        assert!(
            error.contains(&format!("Rerun: \"{}\" grant", auth.display())),
            "{error}"
        );
        assert!(
            error.contains("--selector signing:bus-hub-operator:1 --operation read"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(root.join("calls"))
                .unwrap()
                .lines()
                .count(),
            5
        );
    }

    #[test]
    fn message_plane_hub_is_added_once_and_unrelated_entries_are_left_alone() {
        let root = ScratchDir::new("message-hub-add");
        let path = root.join("subc.jsonc");
        let before = "{\n  // operator comment\n  \"modules\": {}\n}\n";
        fs::write(&path, before).unwrap();
        let home = root.join("bin");
        let connection = root.join("connection.json");
        let change = plan_hub(&path, &home, &root, &connection).unwrap().unwrap();
        config::apply(&change).unwrap();
        let (text, doc) = read_document(&path).unwrap();
        assert!(text.contains("// operator comment"));
        assert_eq!(
            doc["modules"]["nats-hub"],
            json!({
                "program": home.join(if cfg!(windows) { "ck-nats-server.exe" } else { "ck-nats-server" }),
                "args": ["-c", root.join("nats-hub").join("server.conf"), "--subc", connection],
                "protocol": "subc", "registration_channel": true, "reserved": true, "enabled": true,
            })
        );
        assert!(plan_hub(&path, &home, &root, &connection)
            .unwrap()
            .is_none());
        assert_eq!(fs::read_to_string(&path).unwrap(), text);

        let custom =
            "{\"modules\":{\"nats-hub\":{\"enabled\":false,\"program\":\"operator-hub\"}}}";
        fs::write(&path, custom).unwrap();
        assert!(plan_hub(&path, &home, &root, &connection)
            .unwrap()
            .is_none());
        assert_eq!(fs::read_to_string(&path).unwrap(), custom);
    }

    #[test]
    fn message_plane_hub_updates_only_the_roaming_config_argument_after_the_move() {
        let root = ScratchDir::new("message-hub-move");
        let path = root.join("subc.jsonc");
        let local = root.join("Local").join("cortexkit");
        let config_file = local.join("nats-hub").join("server.conf");
        let roaming = root
            .join("Roaming")
            .join("cortexkit")
            .join("nats-hub")
            .join("server.conf");
        let before = format!(
            "{{\n  \"modules\": {{\"nats-hub\": {{\n    \"enabled\": false,\n    \"args\": [\"-c\", /* keep this comment */ {}, \"--subc\", \"connection.json\",],\n  }}}}\n}}\n",
            json!(roaming),
        );
        fs::write(&path, &before).unwrap();
        let home = local.join("bin");
        let connection = root.join("connection.json");
        let plan = || plan_hub_with_roaming(&path, &home, &local, &connection, Some(&roaming));
        assert!(
            plan().unwrap().is_none(),
            "do not change the path before the move"
        );

        fs::create_dir_all(config_file.parent().unwrap()).unwrap();
        fs::write(&config_file, "existing hub configuration").unwrap();
        let change = plan().unwrap().unwrap();
        assert_eq!(change.before, before);
        assert_eq!(
            change.after,
            before.replace(&json!(roaming).to_string(), &json!(config_file).to_string())
        );
        config::apply(&change).unwrap();
        assert!(
            plan().unwrap().is_none(),
            "a repaired entry is a no-op on retry"
        );
        rollback_hub(&change).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), before);
    }

    #[test]
    fn message_plane_hub_rollback_removes_only_the_entry_this_run_added() {
        let root = ScratchDir::new("message-hub-rollback");
        let path = root.join("subc.jsonc");
        let before = "{\"modules\":{\"keep\":{\"program\":\"keep\"}}}\n";
        fs::write(&path, before).unwrap();
        let change = plan_hub(&path, &root.join("bin"), &root, &root.join("conn"))
            .unwrap()
            .unwrap();
        config::apply(&change).unwrap();
        rollback_hub(&change).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), before);

        config::apply(&change).unwrap();
        let mut edited = change.after.clone();
        subc_jsonc::set_member(
            &mut edited,
            &["modules", "nats-hub", "enabled"],
            &json!(false),
        )
        .unwrap();
        fs::write(&path, &edited).unwrap();
        assert!(!rollback_hub(&change).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        fs::remove_file(&path).unwrap();
        assert!(!rollback_hub(&change).unwrap());
    }
}
