use super::*;
use std::{os::unix::fs::PermissionsExt, time::Instant};

struct MenuFixture(UpgradeFixture);

impl MenuFixture {
    fn new() -> Self {
        let fixture = UpgradeFixture::new("upgrade-menu-lifecycle");
        let root = fixture.home.join(".local/share/cortexkit");
        let ck = root.join("bin/ck");
        common::copy_executable(Path::new(env!("CARGO_BIN_EXE_ck-under-test")), &ck);
        SetupFixture::write_runtime_definition_at(&fixture.home, &root, false);
        let manifest = root.join("installer-manifest.json");
        let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        inventory["mutations"][0]["path"] = json!(ck);
        fs::write(manifest, serde_json::to_vec(&inventory).unwrap()).unwrap();
        Self(fixture)
    }

    fn root(&self) -> PathBuf {
        self.0.home.join(".local/share/cortexkit")
    }

    fn login(&self) -> PathBuf {
        self.0.home.join(".config/autostart/cortexkit-menu.desktop")
    }

    fn state_dir(&self) -> PathBuf {
        self.0.home.join("state/cortexkit/menu")
    }

    fn trace(&self) -> String {
        fs::read_to_string(self.0.home.join("menu-trace")).unwrap_or_default()
    }

    fn ck_version(&self) -> String {
        let output = Command::new(self.root().join("bin/ck"))
            .arg("--version")
            .output()
            .unwrap();
        assert_exit(&output, 0);
        text(&output.stdout).trim().to_owned()
    }

    fn wait_for_launch(&self, line: &str) {
        self.wait_for_launch_after(0, line);
    }

    fn wait_for_launch_after(&self, previous_lines: usize, line: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self
            .trace()
            .lines()
            .skip(previous_lines)
            .any(|entry| entry == line)
        {
            assert!(Instant::now() < deadline, "menu trace: {}", self.trace());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn command(&self, index: &SignedIndex, args: &[&str]) -> Command {
        let template = self.0.command(index, args);
        let mut command = Command::new(self.root().join("bin/ck"));
        command.args(template.get_args());
        for (key, value) in template.get_envs() {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        menu_desktop(&mut command)
            .env("XDG_STATE_HOME", self.0.home.join("state"))
            .env("CK_TEST_UPGRADE_PROTECTION", "unstamped")
            .env("CK_TEST_UPGRADE_FREE_BYTES", (10_u64 << 30).to_string())
            .env("CK_TEST_UPGRADE_UNDO_PRESENCE", "1")
            .env("CK_TEST_UPGRADE_UNDO_STACK_OK", "1");
        command
    }

    fn terminal_command(&self, index: &SignedIndex, args: &[&str], has_display: bool) -> Command {
        let mut command = self.command(index, args);
        command
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("XDG_CURRENT_DESKTOP")
            .env("MENU_TRACE_DISPLAY", "1")
            .env(
                "CK_TEST_MENU_MANAGER_ENVIRONMENT",
                if has_display {
                    json!({"data": ["DISPLAY=:81", "XAUTHORITY=/fixture/menu-authority", "XDG_CURRENT_DESKTOP=manager-desktop"]})
                } else {
                    json!({"data": []})
                }
                .to_string(),
            );
        command
    }
}

fn menu_asset(base: &str, version: &str, release: &mut (Value, BTreeMap<String, Vec<u8>>)) {
    let script = format!(
        r#"#!/bin/sh
entry="$XDG_CONFIG_HOME/autostart/cortexkit-menu.desktop"
state="$XDG_STATE_HOME/cortexkit/menu"
trace="$HOME/menu-trace"
case "$1" in
  --version) echo 'ck-menu {version}';;
  --open-at-login)
    test "$2" = init || exit 91
    echo 'init {version}' >> "$trace"
    if test "$MENU_INIT_FAIL" = 1; then echo 'init refused' >&2; exit 1; fi
    mkdir -p "$state" "${{entry%/*}}"
    if ! test -f "$state/menu-state.json"; then
      touch "$entry" "$state/menu-state.json"
    fi;;
  --quit)
    echo 'quit {version}' >> "$trace"
    if test "$MENU_QUIT_FAIL" = 1; then echo 'menu did not quit' >&2; exit 3; fi
    login=false
    if test -f "$entry"; then login=true; fi
    printf '{{"was_running":%s,"login_entry_present":%s}}\n' "${{MENU_RUNNING:-false}}" "$login";;
  --forget)
    echo 'forget {version}' >> "$trace"
    if test "$MENU_FORGET_FAIL" = 1; then echo 'forget refused' >&2; exit 3; fi
    rm -f "$entry" "$state/menu-state.json" "$state/menu.lock";;
  '') if test "$MENU_TRACE_DISPLAY" = 1; then
        printf 'desktop %s %s %s\n' "$DISPLAY" "$XAUTHORITY" "$XDG_CURRENT_DESKTOP" >> "$trace"
      fi
      printf 'launch {version}: %s\n' "$("${{0%/*}}/ck" --version)" >> "$trace";;
  *) exit 92;;
esac
"#
    );
    let archive = stored_zip(&[("ck-menu", script.as_bytes())]);
    release.0["components"]["core"]["assets"][host_target()]["ck-menu"] = fixture_asset(
        format!("{base}/ck-menu.zip"),
        sha256_hex(&archive),
        archive.len() as u64,
        Some(version),
    );
    release.1.insert("/ck-menu.zip".into(), archive);
}

fn release(version: &'static str, ck: Option<bool>) -> SignedIndex {
    serve_signed_index(move |base| {
        let mut release = current_upgrade_index(base);
        menu_asset(base, version, &mut release);
        release.0["components"]["core"]["version"] = json!(version);
        if let Some(valid) = ck {
            let script = format!("#!/bin/sh\necho 'ck {version}'\n");
            let archive = stored_zip(&[(if valid { "ck" } else { "not-ck" }, script.as_bytes())]);
            release.0["components"]["core"]["assets"][host_target()]["ck"] = fixture_asset(
                format!("{base}/ck.zip"),
                sha256_hex(&archive),
                archive.len() as u64,
                Some(version),
            );
            release.1.insert("/ck.zip".into(), archive);
        }
        release
    })
}

#[test]
fn menu_lifecycle_upgrade_relaunches_after_new_ck_without_restoring_login_entry() {
    let fixture = MenuFixture::new();
    let old_ck = fixture.ck_version();
    let first = fixture
        .command(&release("0.17.10", None), &["upgrade", "--no-backup"])
        .output()
        .unwrap();
    assert_exit(&first, 0);
    fixture.wait_for_launch(&format!("launch 0.17.10: {old_ck}"));
    assert!(fixture.login().is_file());
    fs::remove_file(fixture.login()).unwrap();
    let next = fixture
        .command(&release("0.17.11", Some(true)), &["upgrade", "--no-backup"])
        .env("MENU_RUNNING", "true")
        .output()
        .unwrap();
    assert_exit(&next, 0);
    fixture.wait_for_launch("launch 0.17.11: ck 0.17.11");
    assert_eq!(
        fixture.trace(),
        format!(
            "init 0.17.10\nlaunch 0.17.10: {old_ck}\nquit 0.17.10\nlaunch 0.17.11: ck 0.17.11\n"
        )
    );
    assert!(!fixture.login().exists());
}

#[test]
fn menu_lifecycle_upgrade_skips_menu_if_old_control_fails_and_continues_ck() {
    let fixture = MenuFixture::new();
    let output = fixture
        .command(&release("0.17.10", None), &["upgrade", "--no-backup"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    fixture.wait_for_launch(&format!("launch 0.17.10: {}", fixture.ck_version()));
    let old = fs::read(fixture.root().join("bin/ck-menu")).unwrap();
    let output = fixture
        .command(&release("0.17.11", Some(true)), &["upgrade", "--no-backup"])
        .env("MENU_QUIT_FAIL", "1")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("Skipped replacing the CortexKit menu")
            && stdout.contains("menu did not quit"),
        "{output:?}"
    );
    assert_eq!(fs::read(fixture.root().join("bin/ck-menu")).unwrap(), old);
    assert_eq!(fixture.trace().lines().last(), Some("quit 0.17.10"));
    let ck = Command::new(fixture.root().join("bin/ck"))
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(text(&ck.stdout), "ck 0.17.11\n");
}

#[test]
fn menu_lifecycle_upgrade_gives_manual_command_on_ck_failure() {
    let fixture = MenuFixture::new();
    let output = fixture
        .command(&release("0.17.10", None), &["upgrade", "--no-backup"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    fixture.wait_for_launch(&format!("launch 0.17.10: {}", fixture.ck_version()));
    let output = fixture
        .command(
            &release("0.17.11", Some(false)),
            &["upgrade", "--no-backup"],
        )
        .env("MENU_RUNNING", "true")
        .output()
        .unwrap();
    assert_exit(&output, 1);
    assert!(
        text(&output.stdout).contains("To start the CortexKit menu, run"),
        "{output:?}"
    );
    assert_eq!(fixture.trace().lines().last(), Some("quit 0.17.10"));
    assert!(fixture.login().is_file());
}

#[test]
fn menu_lifecycle_upgrade_leaves_quit_menu_closed_with_or_without_login_entry() {
    let fixture = MenuFixture::new();
    let upgrade = |version| {
        fixture
            .command(&release(version, None), &["upgrade", "--no-backup"])
            .output()
            .unwrap()
    };
    assert_exit(&upgrade("0.17.10"), 0);
    fixture.wait_for_launch(&format!("launch 0.17.10: {}", fixture.ck_version()));
    let output = upgrade("0.17.11");
    assert_exit(&output, 0);
    assert!(
        text(&output.stdout).contains("It opens at the next sign-in"),
        "{output:?}"
    );
    assert!(fixture.login().is_file());
    fs::remove_file(fixture.login()).unwrap();
    let output = upgrade("0.17.12");
    assert_exit(&output, 0);
    assert!(
        text(&output.stdout).contains("To start the CortexKit menu, run"),
        "{output:?}"
    );
    assert!(!fixture.login().exists());
    assert_eq!(
        fixture.trace(),
        format!(
            "init 0.17.10\nlaunch 0.17.10: {}\nquit 0.17.10\nquit 0.17.11\n",
            fixture.ck_version()
        )
    );
}

#[test]
fn menu_lifecycle_undo_relaunches_the_previous_running_menu() {
    let fixture = MenuFixture::new();
    let ck = fixture.ck_version();
    let first = fixture
        .command(&release("0.17.10", None), &["upgrade", "--no-backup"])
        .output()
        .unwrap();
    assert_exit(&first, 0);
    fixture.wait_for_launch(&format!("launch 0.17.10: {ck}"));

    let index = release("0.17.11", None);
    let next = fixture
        .terminal_command(&index, &["upgrade", "--backup"], true)
        .env("MENU_RUNNING", "true")
        .output()
        .unwrap();
    assert_exit(&next, 0);
    fixture.wait_for_launch(&format!("launch 0.17.11: {ck}"));
    fs::remove_file(fixture.login()).unwrap();
    let undo = fixture
        .terminal_command(&index, &["upgrade", "--undo"], true)
        .env("MENU_RUNNING", "true")
        .output()
        .unwrap();
    assert_exit(&undo, 0);
    let restored = format!("launch 0.17.10: {ck}");
    fixture.wait_for_launch_after(5, &restored);
    assert_eq!(
        fixture.trace(),
        format!(
            "init 0.17.10\nlaunch 0.17.10: {ck}\nquit 0.17.10\ndesktop :81 /fixture/menu-authority manager-desktop\nlaunch 0.17.11: {ck}\nquit 0.17.11\ndesktop :81 /fixture/menu-authority manager-desktop\n{restored}\n"
        )
    );
    assert!(!fixture.login().exists());
}

#[test]
fn menu_lifecycle_undo_reports_when_the_previous_running_menu_cannot_start() {
    let fixture = MenuFixture::new();
    let ck = fixture.ck_version();
    let first = fixture
        .command(&release("0.17.10", None), &["upgrade", "--no-backup"])
        .output()
        .unwrap();
    assert_exit(&first, 0);
    fixture.wait_for_launch(&format!("launch 0.17.10: {ck}"));

    let index = release("0.17.11", None);
    let next = fixture
        .command(&index, &["upgrade", "--backup"])
        .env("MENU_RUNNING", "true")
        .output()
        .unwrap();
    assert_exit(&next, 0);
    fixture.wait_for_launch(&format!("launch 0.17.11: {ck}"));

    let undo = fixture
        .terminal_command(&index, &["upgrade", "--undo"], false)
        .env("MENU_RUNNING", "true")
        .output()
        .unwrap();
    assert_exit(&undo, 0);
    assert!(
        text(&undo.stdout)
            .contains("The CortexKit menu was not started. It opens at the next sign-in."),
        "{undo:?}"
    );
    assert_eq!(fixture.trace().lines().last(), Some("quit 0.17.11"));
    assert!(fixture.login().is_file());
}

#[test]
fn menu_lifecycle_undo_uses_lock_only_when_forget_cannot_spawn() {
    let fixture = MenuFixture::new();
    let index = release("0.17.10", None);
    let output = fixture
        .command(&index, &["upgrade", "--backup"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    fixture.wait_for_launch(&format!("launch 0.17.10: {}", fixture.ck_version()));
    let menu = fixture.root().join("bin/ck-menu");
    let state = fixture.state_dir().join("menu-state.json");
    let lock = fixture.state_dir().join("menu.lock");
    fs::write(&lock, "").unwrap();
    let undo = || fixture.command(&index, &["upgrade", "--undo"]);
    let output = undo().env("MENU_FORGET_FAIL", "1").output().unwrap();
    assert!(!output.status.success());
    assert!(
        text(&output.stderr).contains("forget refused"),
        "{output:?}"
    );
    assert!(menu.is_file() && state.is_file() && lock.is_file() && fixture.login().is_file());

    fs::set_permissions(&menu, fs::Permissions::from_mode(0o644)).unwrap();
    let holder = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock)
        .unwrap();
    holder.try_lock().unwrap();
    let output = undo().output().unwrap();
    assert!(!output.status.success());
    assert!(
        text(&output.stderr).contains("menu is running"),
        "{output:?}"
    );
    assert!(menu.is_file() && state.is_file() && lock.is_file() && fixture.login().is_file());
    drop(holder);

    let output = undo().output().unwrap();
    assert_exit(&output, 0);
    assert!(!menu.exists() && !state.exists() && !lock.exists() && !fixture.login().exists());
    let output = fixture
        .command(&index, &["upgrade", "--no-backup"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert!(menu.is_file() && state.is_file() && fixture.login().is_file());
}

#[test]
fn menu_lifecycle_setup_leaves_placement_after_init_refusal_and_never_resets_login_choice() {
    let fixture = SetupFixture::installed("setup-menu-lifecycle");
    set_setup_managed_modes(&fixture);
    let index = serve_signed_index(|base| {
        let mut release = setup_stack_index(base);
        menu_asset(base, "0.17.9", &mut release);
        release
    });
    let menu = fixture.data_home.join("cortexkit/bin/ck-menu");
    let ck = fixture.data_home.join("cortexkit/bin/ck");
    write_executable(&ck, "#!/bin/sh\necho 'ck setup-fixture'\n");
    let login = fixture.config_home.join("autostart/cortexkit-menu.desktop");
    let trace = fixture.home.join("menu-trace");
    let command = |args: &[&str]| {
        let mut command = fixture.command(&index, args);
        menu_desktop(&mut command).env("XDG_STATE_HOME", fixture.home.join("state"));
        command
    };
    let output = command(&["setup", "aft"])
        .env("MENU_INIT_FAIL", "1")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert!(text(&output.stdout).contains("init refused"), "{output:?}");
    assert!(menu.is_file() && !login.exists());
    assert_eq!(fs::read_to_string(&trace).unwrap(), "init 0.17.9\n");

    let wait = |count| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while fs::read_to_string(&trace)
            .unwrap()
            .lines()
            .filter(|line| line.starts_with("launch 0.17.9: "))
            .count()
            < count
        {
            assert!(Instant::now() < deadline, "menu did not launch");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    assert_exit(&command(&["setup", "aft"]).output().unwrap(), 0);
    wait(1);
    fs::remove_file(&login).unwrap();
    assert_exit(&command(&["setup", "aft"]).output().unwrap(), 0);
    wait(2);
    assert!(!login.exists());

    let output = command(&["setup", "--uninstall", "--yes"])
        .env("MENU_FORGET_FAIL", "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        format!("{}{}", text(&output.stdout), text(&output.stderr)).contains("forget refused"),
        "{output:?}"
    );
    assert!(menu.is_file());
    assert_exit(
        &command(&["setup", "--uninstall", "--yes"])
            .output()
            .unwrap(),
        0,
    );
    assert!(!menu.exists());
}
