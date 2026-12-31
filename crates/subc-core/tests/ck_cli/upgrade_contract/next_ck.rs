use super::*;

const NOTICE: &str = "Run ck upgrade again: Example Builds has a newer version, too.";

#[test]
fn upgrade_names_installed_parts_only_the_next_ck_can_update() {
    for mode in ["pipe", "terminal", "stream", "unchanged"] {
        let fixture = UpgradeFixture::new("upgrade-next-ck");
        let data = fixture.home.join(".local/share/cortexkit");
        let ck = data.join("bin/ck");
        common::copy_executable(Path::new(env!("CARGO_BIN_EXE_ck-under-test")), &ck);
        let manifest = data.join("installer-manifest.json");
        let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        inventory["mutations"][0]["path"] = json!(ck);
        fs::write(manifest, inventory.to_string()).unwrap();
        let part = data.join("bin/ck-example-builds");
        write_executable(&part, "#!/bin/sh\nexit 99\n");
        add_upgrade_inventory_rows(
            &data,
            [json!({
                "kind": "managed-binary", "path": part, "component": "example-builds", "version": "1.1.0",
            })],
        );

        let index = serve_signed_index(move |base| {
            let (mut index, mut archives) = current_upgrade_index(base);
            index["components"]["example-builds"] =
                json!({"release":"v1.2.0", "version":"1.2.0", "display_name":"Example Builds"});
            index["components"]["not-installed"] =
                json!({"release":"v2.0.0", "version":"2.0.0", "display_name":"Not Installed"});
            if mode != "unchanged" {
                let archive = stored_zip(&[("ck", b"#!/bin/sh\necho 'ck 0.17.10'\n")]);
                index["components"]["core"]["version"] = json!("0.17.10");
                index["components"]["core"]["assets"][host_target()]["ck"] = fixture_asset(
                    format!("{base}/ck.zip"),
                    sha256_hex(&archive),
                    archive.len() as u64,
                    Some("0.17.10"),
                );
                archives.insert("/ck.zip".into(), archive);
            }
            (index, archives)
        });
        let command = |args: &[&str]| {
            let template = fixture.command(&index, args);
            let mut command = Command::new(&ck);
            command.args(template.get_args());
            for (key, value) in template.get_envs() {
                if let Some(value) = value {
                    command.env(key, value);
                } else {
                    command.env_remove(key);
                }
            }
            command.env("CK_TEST_UPGRADE_PROTECTION", "unstamped");
            command
        };
        let output = match mode {
            "stream" => {
                let preview = command(&["--json", "upgrade", "--dry-run"])
                    .output()
                    .unwrap();
                assert_exit(&preview, 0);
                let preview: Value = serde_json::from_slice(&preview.stdout).unwrap();
                let digest = preview["plan"]["digest"].as_str().unwrap();
                let output = command(&["upgrade", "--stream", "--plan", digest, "--no-backup"])
                    .output()
                    .unwrap();
                assert_exit(&output, 0);
                let lines = super::super::upgrade_run::lines(&output.stdout);
                assert!(
                    lines
                        .iter()
                        .any(|line| line["type"] == "notice" && line["text"] == NOTICE),
                    "{lines:?}"
                );
                assert_eq!(lines.last().unwrap()["upgrade"]["result"], "updated");
                text(&output.stdout).to_owned()
            }
            "terminal" => terminal_output(&command(&["upgrade", "--no-backup"])),
            _ => {
                let output = command(&["upgrade", "--no-backup"]).output().unwrap();
                assert_exit(&output, 0);
                text(&output.stdout).to_owned()
            }
        };
        assert_eq!(
            output.contains(NOTICE),
            mode != "unchanged",
            "{mode}: {output}"
        );
        assert!(!output.contains("Not Installed"), "{mode}: {output}");
    }
}

fn terminal_output(template: &Command) -> String {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use std::io::Read;

    let pty = native_pty_system().openpty(PtySize::default()).unwrap();
    let mut command = CommandBuilder::new(template.get_program());
    command.args(template.get_args());
    for (key, value) in template.get_envs() {
        if let Some(value) = value {
            command.env(key, value);
        } else {
            command.env_remove(key);
        }
    }
    let mut reader = pty.master.try_clone_reader().unwrap();
    let mut child = pty.slave.spawn_command(command).unwrap();
    drop(pty.slave);
    let screen = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        // On Linux a pseudo-terminal can report an input/output error when the child exits.
        let _ = reader.read_to_end(&mut bytes);
        text(&bytes).to_owned()
    });
    let status = child.wait().unwrap();
    let text = screen.join().unwrap();
    assert!(status.success(), "{status}: {text}");
    text
}
