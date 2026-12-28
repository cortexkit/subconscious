use super::*;

#[test]
fn upgrade_record_removes_window_even_with_an_external_face_on_path() {
    let data = TempDir::new("ck-removed-window");
    let bin = data.join("cortexkit/bin");
    fs::create_dir_all(&bin).unwrap();
    let fixture = cortexkit_test_support::ckdev_binary(env!("CARGO_BIN_EXE_external-face-fixture"));
    fs::copy(fixture, bin.join(platform_binary("ck-window"))).unwrap();
    let command = || {
        let mut command = ck_command();
        command
            .env("XDG_DATA_HOME", data.path())
            .env("LOCALAPPDATA", data.path())
            .env("PATH", &bin);
        command
    };
    for verb in [
        "begin", "current", "record", "done", "keep", "revert", "abandon", "list", "--help",
    ] {
        let output = command().args(["window", verb]).output().unwrap();
        assert_exit(&output, 2);
        assert!(output.stdout.is_empty(), "{verb}: {output:?}");
        assert!(
            text(&output.stderr).contains("unknown command 'window'"),
            "{verb}: {output:?}"
        );
    }
    let help = command().arg("--help").output().unwrap();
    assert_exit(&help, 0);
    assert!(!text(&help.stdout)
        .lines()
        .any(|line| line.trim_start().starts_with("window ")));
}

#[test]
fn uninstall_names_the_command_that_removes_cortexkit() {
    let output = ck_command().arg("uninstall").output().unwrap();
    assert_exit(&output, 2);
    assert!(text(&output.stderr).contains("run `ck setup --uninstall`"));
}

#[test]
fn upgrade_record_hidden_help_and_usage_errors() {
    let output = ck_command().args(["upgrade", "--help"]).output().unwrap();
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    for flag in ["--backup", "--no-backup"] {
        assert!(stdout.contains(flag), "missing {flag}: {stdout}");
    }
    assert!(!stdout.contains("undo"), "{stdout}");
    assert!(!stdout.contains("--record-"), "{stdout}");
    let output = ck_command()
        .args(["upgrade", "--undo", "--help"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let undo = text(&output.stdout);
    for flag in ["--list", "--forget"] {
        assert!(undo.contains(flag), "missing {flag}: {undo}");
    }
    assert!(undo.contains("restore the previous installation"), "{undo}");
    for args in [
        &["--undo", "--check"][..],
        &["--undo", "--dry-run"],
        &["--undo", "--backup"],
        &["--undo", "--no-backup"],
        &["--undo", "--list", "--forget"],
        &["--backup", "--no-backup"],
        &["--list"],
        &["--forget"],
        &["--check", "--dry-run"],
        &["--record-begin", "Title"],
        &["--record-current", "--check"],
        &["--clean-up", "--check"],
        &["--record-current", "--record-end"],
        &[
            "--record-step",
            "bundle",
            "--update",
            "id",
            "--owner-pid",
            "1",
            "--target",
            "dir",
        ],
        &["--record-done", "0", "--update", "id", "--owner-pid", "1"],
        &["--record-end", "--window", "id"],
        &["--record-end", "--update", "id", "--update", "id"],
    ] {
        let output = ck_command().arg("upgrade").args(args).output().unwrap();
        assert_exit(&output, 2);
        assert!(
            output.stdout.is_empty() && !output.stderr.is_empty(),
            "{args:?}: {output:?}"
        );
    }
    let output = ck_command()
        .args(["--json", "upgrade", "--record-current"])
        .output()
        .unwrap();
    assert_exit(&output, 2);
    assert!(output.stdout.is_empty());
    assert!(
        text(&output.stderr).contains("--json is not supported for ck upgrade --record-current")
    );
}

#[test]
fn upgrade_record_current_is_silent_with_no_active_record_and_undo_refuses_none_open() {
    let data = TempDir::new("ck-record-empty-install");
    fs::create_dir(data.join("cortexkit")).unwrap();
    let missing = data.join("missing.json");
    let command = || {
        let mut command = ck_command();
        command
            .env("XDG_DATA_HOME", data.path())
            .env("LOCALAPPDATA", data.path())
            .arg("--subc")
            .arg(&missing);
        command
    };
    let current = command()
        .args(["upgrade", "--record-current"])
        .output()
        .unwrap();
    assert_exit(&current, 3);
    assert!(current.stdout.is_empty() && current.stderr.is_empty());
    for flag in [None, Some("--forget")] {
        let output = command()
            .args(["--json", "upgrade", "--undo"])
            .args(flag)
            .output()
            .unwrap();
        assert_exit(&output, 2);
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["error"]["code"], "none_open");
    }
}

#[test]
fn upgrade_record_begin_refuses_when_the_service_does_not_answer() {
    let data = TempDir::new("ck-record-offline-install");
    fs::create_dir(data.join("cortexkit")).unwrap();
    let connection = data.join("connection.json");
    let output = ck_command()
        .env("XDG_DATA_HOME", data.path())
        .env("LOCALAPPDATA", data.path())
        .arg("--subc")
        .arg(&connection)
        .args([
            "upgrade",
            "--record-begin",
            "Fleet cut",
            "--owner-pid",
            &std::process::id().to_string(),
        ])
        .output()
        .unwrap();
    assert_exit(&output, 2);
    assert!(
        text(&output.stderr).contains("the CortexKit service isn't answering"),
        "{output:?}"
    );
    assert!(output.stdout.is_empty());
    assert!(fs::read_dir(data.join("cortexkit/windows"))
        .unwrap()
        .all(|entry| !entry.unwrap().path().is_dir()));
}

#[cfg(unix)]
mod fleet {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use subc_core::window::update::UpdateMetadata;

    fn record(kit: &common::kit::Kit, root: &Path) -> Command {
        let mut command = kit.ck_command();
        command
            .env("XDG_DATA_HOME", root.parent().unwrap())
            .arg("upgrade");
        command
    }

    fn stdout(output: Output) -> String {
        assert_exit(&output, 0);
        text(&output.stdout).trim().to_owned()
    }

    #[test]
    fn upgrade_record_driver_groups_steps_and_a_finished_update_does_not_block() {
        let (fixture, index, root, _, _) = upgrade_backup::setup();
        let kit = common::kit::Kit::boot_with_config_gate("ck-record-driver", &[]);
        let pid = std::process::id().to_string();
        let ck = |args: &[&str]| record(&kit, &root).args(args).output().unwrap();
        let begin = |title| stdout(ck(&["--record-begin", title, "--owner-pid", &pid]));

        let cut = begin("Cut with placements");
        for (i, name) in ["one", "two"].into_iter().enumerate() {
            assert_eq!(stdout(ck(&["--record-current"])), cut);
            let path = root.join("bin").join(name);
            fs::write(&path, b"old binary").unwrap();
            let step = stdout(ck(&[
                "--record-step",
                "file",
                "--update",
                &cut,
                "--owner-pid",
                &pid,
                "--target",
                path.to_str().unwrap(),
                "--remove",
            ]));
            assert_eq!(step, (i + 1).to_string());
            let premature = ck(&["--record-end", "--update", &cut]);
            assert_exit(&premature, 2);
            assert!(text(&premature.stderr).contains("busy"));
            let unchanged = ck(&[
                "--record-done",
                &step,
                "--update",
                &cut,
                "--owner-pid",
                &pid,
            ]);
            assert_exit(&unchanged, 2);
            fs::remove_file(path).unwrap();
            assert_eq!(
                stdout(ck(&[
                    "--record-done",
                    &step,
                    "--update",
                    &cut,
                    "--owner-pid",
                    &pid
                ])),
                ""
            );
        }
        assert_eq!(stdout(ck(&["--record-end", "--update", &cut])), "");
        let later = begin("Later driver update");
        assert_ne!(later, cut);
        assert_eq!(stdout(ck(&["--record-current"])), later);
        assert_eq!(stdout(ck(&["--record-end", "--update", &later])), "");
        assert_exit(&ck(&["--record-current"]), 3);
        let metadata = |id: &str| {
            UpdateMetadata::read(&root.join("windows").join(id))
                .unwrap()
                .unwrap()
        };
        assert!(metadata(&cut).finished_ms.is_some());
        assert!(metadata(&later).finished_ms.is_some());

        let output = upgrade_backup::run(&fixture, &index, &["--backup"], 10 << 30);
        assert_exit(&output, 0);
        let status: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            status["backup"], true,
            "the native upgrade must actually record its own changes"
        );
    }

    fn kill_placement(kit: &common::kit::Kit, root: &Path, mark_done: bool) -> String {
        let target = root.join("bin/placement-target");
        fs::write(&target, b"old binary").unwrap();
        let ck = record(kit, root);
        let mut owner = Command::new("/bin/sh");
        owner.args(["-ec", r#"
            update=$("$1" upgrade --record-begin 'Fleet placement' --owner-pid "$$")
            step=$("$1" upgrade --record-step file --update "$update" --owner-pid "$$" --target "$2" --remove)
            rm -- "$2"
            if [ "$3" = done ]; then
                "$1" upgrade --record-done "$step" --update "$update" --owner-pid "$$"
            fi
            printf '%s\n' "$update"
            read -r keep_owner_alive
        "#, "test-owner"]);
        owner
            .arg(ck.get_program())
            .arg(&target)
            .arg(if mark_done { "done" } else { "pending" });
        for (key, value) in ck.get_envs() {
            if let Some(value) = value {
                owner.env(key, value);
            } else {
                owner.env_remove(key);
            }
        }
        let mut owner = owner
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut id = String::new();
        BufReader::new(owner.stdout.take().unwrap())
            .read_line(&mut id)
            .unwrap();
        if !id.is_empty() {
            owner.kill().unwrap();
        }
        assert!(!owner.wait().unwrap().success());
        assert!(
            !id.trim().is_empty(),
            "placement didn't reach the requested interruption point"
        );
        id.trim().to_owned()
    }

    fn assert_interrupted(root: &Path, id: &str, now: u64) {
        let output = ck_command()
            .env("XDG_DATA_HOME", root.parent().unwrap())
            .env("CK_TEST_UPGRADE_NOW_MS", now.to_string())
            .env("CK_TEST_UPGRADE_FREE_BYTES", "0")
            .args(["--json", "upgrade", "--undo", "--list"])
            .output()
            .unwrap();
        assert_exit(&output, 0);
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["updates"][0]["id"], id, "{report}");
        assert_eq!(report["updates"][0]["state"], "interrupted", "{report}");
        assert_eq!(report["updates"][0]["finished"], Value::Null, "{report}");
        assert!(root.join("windows").join(id).join("saved/1").is_file());
    }

    #[test]
    fn upgrade_record_killed_between_step_and_done_blocks_native_upgrade() {
        let (fixture, index, root, _, _) = upgrade_backup::setup();
        let kit = common::kit::Kit::boot_with_config_gate("ck-record-step-crash", &[]);
        let id = kill_placement(&kit, &root, false);
        assert_interrupted(&root, &id, 2_000_000_000_000);
        let expected = "update Fleet placement was interrupted; run `ck upgrade --undo` or `ck upgrade --undo --forget`";
        let current = record(&kit, &root)
            .arg("--record-current")
            .output()
            .unwrap();
        assert_exit(&current, 2);
        assert!(current.stdout.is_empty());
        assert!(text(&current.stderr).contains(expected), "{current:?}");
        let upgrade = upgrade_backup::run(&fixture, &index, &["--backup"], 10 << 30);
        assert_exit(&upgrade, 1);
        assert!(text(&upgrade.stderr).contains(expected), "{upgrade:?}");
    }

    #[test]
    fn upgrade_record_sweep_does_not_close_an_all_done_fleet_record_without_end() {
        let (_fixture, _index, root, _, _) = upgrade_backup::setup();
        let kit = common::kit::Kit::boot_with_config_gate("ck-record-end-crash", &[]);
        let id = kill_placement(&kit, &root, true);
        let metadata = UpdateMetadata::read(&root.join("windows").join(&id))
            .unwrap()
            .unwrap();
        assert!(metadata.finished_ms.is_none());
        assert_interrupted(&root, &id, 2_000_000_000_000);
        assert_interrupted(&root, &id, 2_000_691_200_000);
    }
}
