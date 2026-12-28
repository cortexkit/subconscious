//! The vault's password in `ck setup` and `ck upgrade`, with a vault that is
//! only a fixture: choosing one, and entering it when the vault is locked.

use super::*;

const LOCKED: &str =
    "Your vault is locked since this computer started. Run `ck auth unlock`, then run this again. Forgot the password? Run `ck setup` in a terminal.";
const PASSWORD: &str = "correct horse battery";

/// One answer of the vault to the question how it is.
fn vault_health(locked: bool) -> Vec<ScriptedControlStep> {
    let mut report = json!({
        "op": "supervisor.health_probe", "module_id": "claustrum",
        "status": if locked { "degraded" } else { "ok" },
    });
    if locked {
        report["detail"] = json!("Locked. Enter the vault's password with `ck auth unlock`.");
        report["metrics"] = json!({"locked": "password_needed"});
    }
    vec![ScriptedControlStep {
        expected: ClientControlRequest::SupervisorHealthProbe {
            module_id: "claustrum".into(),
        },
        action: ScriptedControlAction::Reply(Box::new(serde_json::from_value(report).unwrap())),
    }]
}

/// Runs `command` in a real terminal and types each answer once its text is
/// there. Returns the exit code and everything the terminal showed.
pub(super) fn in_terminal(command: &Command, answers: &[(&str, &str)]) -> (u32, String) {
    in_terminal_within(command, answers, Duration::from_secs(60))
}

/// The same for a program that may take longer.
pub(super) fn in_terminal_within(
    command: &Command,
    answers: &[(&str, &str)],
    within: Duration,
) -> (u32, String) {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use std::{
        io::{Read, Write},
        sync::mpsc,
        time::Instant,
    };

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 40,
            cols: 200,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut builder = CommandBuilder::new(command.get_program());
    builder.args(command.get_args());
    for (name, value) in command.get_envs() {
        match value {
            Some(value) => builder.env(name, value),
            None => builder.env_remove(name),
        }
    }
    // Without the full screen, so that the text can be read as it comes.
    if command.get_envs().all(|(name, _)| name != "TERM") {
        builder.env("TERM", "dumb");
    }
    let mut child = pair.slave.spawn_command(builder).unwrap();
    drop(pair.slave);
    let mut input = pair.master.take_writer().unwrap();
    let mut output = pair.master.try_clone_reader().unwrap();
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = [0; 4096];
        while let Ok(count @ 1..) = output.read(&mut bytes) {
            if send.send(bytes[..count].to_vec()).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + within;
    let mut shown = Vec::new();
    let mut read = 0;
    let mut answers = answers.iter();
    let mut next = answers.next();
    let code = loop {
        if let Ok(bytes) = receive.recv_timeout(Duration::from_millis(20)) {
            shown.extend(bytes);
        } else if let Some(status) = child.try_wait().unwrap() {
            break status.exit_code();
        }
        let text = String::from_utf8_lossy(&shown[read..]).into_owned();
        if let Some((wanted, answer)) = next {
            if text.contains(wanted) {
                read = shown.len();
                input.write_all(answer.as_bytes()).unwrap();
                input.flush().unwrap();
                next = answers.next();
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!(
                "still running, and the next answer would be {next:?}: {}",
                String::from_utf8_lossy(&shown)
            );
        }
    };
    // The program can write its last lines and end between two looks.
    while let Ok(bytes) = receive.recv_timeout(Duration::from_secs(2)) {
        shown.extend(bytes);
    }
    let shown = String::from_utf8_lossy(&shown).into_owned();
    assert!(next.is_none(), "never asked for {next:?}: {shown}");
    (code, shown)
}

struct Vault(TempDir);

impl Vault {
    fn new(name: &str) -> Self {
        Self(TempDir::new(name))
    }

    /// A vault that already has [`PASSWORD`].
    fn with_password(name: &str) -> Self {
        let vault = Self::new(name);
        fs::write(vault.0.join("chosen"), format!("{PASSWORD}\n")).unwrap();
        vault
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.0.join(name)).unwrap_or_default()
    }

    /// The password went through the pipe and nowhere else.
    fn assert_kept(&self, shown: &str) {
        for text in [shown, &self.read("calls"), &self.read("environment")] {
            assert!(!text.contains("horse"), "{text}");
        }
    }
}

#[cfg(target_os = "linux")]
fn setup_logs(state: &Path) -> String {
    let logs = fs::read_dir(state.join("cortexkit/setup")).unwrap();
    logs.map(|log| fs::read_to_string(log.unwrap().path()).unwrap())
        .collect()
}

/// Every file of an installation and its settings, to see that nothing changed.
pub(super) fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() && !path.is_symlink() {
                folders.push(path);
            } else {
                found.insert(path.clone(), fs::read(&path).unwrap_or_default());
            }
        }
    }
    found
}

#[cfg(target_os = "linux")]
#[test]
fn setup_asks_for_a_password_and_creates_the_vault_with_it() {
    let fixture = SetupFixture::fresh("setup-vault-password");
    let vault = Vault::new("setup-vault-password-folder");
    let state = fixture._root.path().join("state");
    fixture.stub_loginctl(false);
    let index = serve_signed_index(|base| fresh_setup_index(base, &fixture));
    let mut command = fixture.command(&index, &["setup"]);
    command
        .env("CK_TEST_SETUP_RUNTIME_MISSING", "1")
        .env("CK_TEST_VAULT_PASSWORD", vault.0.path())
        .env("XDG_STATE_HOME", &state);
    let (code, shown) = in_terminal(
        &command,
        &[
            ("Continue? [y/N]", "y\n"),
            ("Password: ", "too short\r"),
            (
                "Use at least 12 characters.",
                "\x7f\x7f\x7f\x7f\x7f\x7f\x7f\x7f\x7fcorrect horse battery\r",
            ),
            ("Again: ", "correct horse battery\r"),
        ],
    );
    assert_eq!(code, 0, "{shown}");
    assert!(
        shown.contains("Choose a password for your vault"),
        "{shown}"
    );
    assert!(
        shown.contains(
            "After a restart of this computer, run `ck auth unlock` and enter your vault's password."
        ),
        "{shown}"
    );
    assert!(
        shown.contains("work stop when you log out of this computer. To keep it running, type this once: loginctl enable-linger"),
        "{shown}"
    );
    assert_eq!(vault.read("chosen"), format!("{PASSWORD}\n"));
    assert_eq!(
        vault.read("calls"),
        "bootstrap --check --json\nbootstrap --password-stdin\nkey status --json\nkey status --json\n"
    );
    // Without a recovery key only the password opens the vault.
    assert!(
        shown.contains("Recovery key: not set up. If you forget your password, everything saved in CortexKit on this computer is lost."),
        "{shown}"
    );
    vault.assert_kept(&shown);
    let log = setup_logs(&state);
    assert!(log.contains("bootstrap --password-stdin"), "{log}");
    assert!(
        !log.contains("horse") && !log.contains("too short"),
        "{log}"
    );
    let downloads = index.requests.lock().unwrap().clone();
    // Setup reads the release list again once the plan is confirmed, and at its end to
    // say what came out meanwhile. The password comes after the programs, so a run that
    // began anew would show up between them.
    let is_program = |request: &String| !request.starts_with("/index.json");
    let first = downloads
        .iter()
        .position(is_program)
        .expect("programs were downloaded");
    let last = downloads.iter().rposition(is_program).unwrap();
    let programs = &downloads[first..=last];
    for request in programs {
        assert!(!request.starts_with("/index.json"), "{downloads:?}");
        let count = programs.iter().filter(|other| *other == request).count();
        assert_eq!(count, 1, "{request} was downloaded again");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn setup_without_a_person_says_where_to_choose_the_password() {
    for stream in [false, true] {
        let fixture = SetupFixture::fresh("setup-vault-password-nobody");
        let vault = Vault::new("setup-vault-password-nobody-folder");
        let index = serve_signed_index(|base| fresh_setup_index(base, &fixture));
        let args: &[&str] = if stream {
            &["setup", "--stream", "--first-computer"]
        } else {
            &["setup", "--yes"]
        };
        let mut command = fixture.command(&index, args);
        command
            .env("CK_TEST_SETUP_RUNTIME_MISSING", "1")
            .env("CK_TEST_VAULT_PASSWORD", vault.0.path())
            .env("XDG_STATE_HOME", fixture._root.path().join("state"));
        let shown = if stream {
            let mut run = setup_stream::SetupRun::new(&mut command);
            let question = run.question("confirm_plan");
            run.answer(&question, Some(0));
            let events = run.finish(1, None);
            events
                .iter()
                .find(|event| event["type"] == "part" && event["state"] == "failed")
                .unwrap_or_else(|| panic!("{events:?}"))
                .to_string()
        } else {
            let output = command.output().unwrap();
            assert_exit(&output, 1);
            text(&output.stdout)
        };
        let sentence = if stream {
            "Your vault needs a password. Run ck setup in a terminal to choose one, then try again."
        } else {
            "Your vault needs a password. Run `ck setup` in a terminal to choose one."
        };
        assert!(shown.contains(sentence), "{shown}");
        assert_eq!(vault.read("calls"), "bootstrap --check --json\n");
        assert!(!fixture.data_home.join("cortexkit/claustrum").exists());
        assert!(!fixture.data_home.join("cortexkit/bin/ck-auth").exists());
    }
}

/// Setup after an uninstall that kept the vault: the old password opens it, and
/// no new one is ever set.
#[cfg(target_os = "linux")]
#[test]
fn setup_opens_a_kept_vault_with_its_own_password() {
    for entered in [Some(PASSWORD), None] {
        let fixture = SetupFixture::fresh("setup-kept-vault");
        let vault = Vault::with_password("setup-kept-vault-folder");
        let kept = fixture.data_home.join("cortexkit/claustrum/store.db");
        fs::create_dir_all(kept.parent().unwrap()).unwrap();
        fs::write(&kept, "kept").unwrap();
        let index = serve_signed_index(|base| fresh_setup_index(base, &fixture));
        let mut command = fixture.command(&index, &["setup"]);
        command
            .env("CK_TEST_SETUP_RUNTIME_MISSING", "1")
            .env("CK_TEST_VAULT_PASSWORD", vault.0.path())
            .env("XDG_STATE_HOME", fixture._root.path().join("state"));
        let last = format!("{}\r", entered.unwrap_or_default());
        let (code, shown) = in_terminal(
            &command,
            &[
                ("Continue? [y/N]", "y\n"),
                ("Password: ", "wrong horse\r"),
                ("Choose an answer [1]:", "\n"),
                ("Password: ", &last),
            ],
        );
        assert!(shown.contains("Your vault is still here"), "{shown}");
        assert!(!shown.contains("Choose a password"), "{shown}");
        assert_eq!(code == 0, entered.is_some(), "{shown}");
        assert_eq!(
            shown.contains("Your vault from the earlier installation is locked. Run `ck setup` in a terminal and enter its password."),
            entered.is_none(),
            "{shown}"
        );
        assert_eq!(vault.0.join("open").exists(), entered.is_some());
        assert!(!vault.read("calls").contains("bootstrap --password-stdin"));
        assert_eq!(vault.read("chosen"), format!("{PASSWORD}\n"));
        assert_eq!(fs::read_to_string(&kept).unwrap(), "kept");
        vault.assert_kept(&shown);
        // The sentence names `ck setup`, because `ck auth` is gone in this case.
        let program = fixture.data_home.join("cortexkit/bin/ck-auth");
        assert_eq!(program.exists(), entered.is_some());
    }
}

/// Runs `ck setup` with `args` on a computer that still has a vault whose
/// password the person doesn't know. Returns the vault, the exit code, what the
/// terminal showed and the log.
#[cfg(target_os = "linux")]
fn setup_with_a_forgotten_password(
    args: &[&str],
    prepare: &[(&str, &str)],
    answers: &[(&str, &str)],
) -> (Vault, u32, String, String) {
    let fixture = SetupFixture::fresh("setup-forgotten");
    let vault = Vault::with_password("setup-forgotten-folder");
    for (name, content) in prepare {
        fs::write(vault.0.join(name), content).unwrap();
    }
    let state = fixture._root.path().join("state");
    let index = serve_signed_index(|base| fresh_setup_index(base, &fixture));
    let mut command = fixture.command(&index, args);
    command
        .env("CK_TEST_SETUP_RUNTIME_MISSING", "1")
        .env("CK_TEST_VAULT_PASSWORD", vault.0.path())
        .env("XDG_STATE_HOME", &state);
    let mut all = vec![("Continue? [y/N]", "y\n"), ("Password: ", "wrong horse\r")];
    all.extend(answers);
    let (code, shown) = in_terminal(&command, &all);
    vault.assert_kept(&shown);
    let log = setup_logs(&state);
    assert!(!log.contains("horse"), "{log}");
    (vault, code, shown, log)
}

#[cfg(target_os = "linux")]
const REPLACE: &str = "bootstrap --replace-empty --password-stdin\n";
#[cfg(target_os = "linux")]
const OFFER: &str =
    "Forgot it? Start again with an empty vault. Nothing is lost: this one was never used.";

#[cfg(target_os = "linux")]
#[test]
fn setup_starts_again_with_an_empty_vault_after_a_yes() {
    let (vault, code, shown, log) = setup_with_a_forgotten_password(
        &["setup"],
        &[("never-used", "true")],
        &[
            ("Choose an answer [1]:", "2\n"),
            ("Password: ", "a new staple horse\r"),
            ("Again: ", "a new staple horse\r"),
        ],
    );
    assert_eq!(code, 0, "{shown}");
    assert!(shown.contains(OFFER), "{shown}");
    assert!(
        shown.contains("Choose a password for your vault"),
        "{shown}"
    );
    // The last page is the one of a new computer.
    assert!(
        shown.contains(
            "After a restart of this computer, run `ck auth unlock` and enter your vault's password."
        ),
        "{shown}"
    );
    assert_eq!(vault.read("chosen"), "a new staple horse\n");
    assert_eq!(vault.read("aside"), format!("{PASSWORD}\n"));
    assert_eq!(vault.read("calls").matches(REPLACE).count(), 1);
    let line = "The empty vault that was here is now in";
    assert!(log.contains(line), "{log}");
    assert!(!shown.contains(line), "{shown}");
}

#[cfg(target_os = "linux")]
#[test]
fn setup_replaces_no_vault_without_a_yes_or_with_something_in_it() {
    let recovery = "while Setup waits here:\r\n  ck auth recover --data-dir ";
    let in_setup = "Forgot it? Run `ck setup`. There you can start again with an empty vault.";
    let leave = ("Password: ", "\r");
    let no = [("Choose an answer [1]:", "\n"), leave];
    let yes = [
        ("Choose an answer [1]:", "2\n"),
        ("Password: ", "a new staple horse\r"),
        ("Again: ", "a new staple horse\r"),
        leave,
    ];
    let with_key = [("Choose an answer [1]:", "2\n"), leave];
    let after_wrong = [("That's not the password.", "\r")];
    type Case<'a> = (
        &'a [&'a str],
        &'a [(&'a str, &'a str)],
        &'a [(&'a str, &'a str)],
        Option<&'a str>,
        bool,
        usize,
    );
    let cases: [Case; 5] = [
        (&["setup"], &[("never-used", "true")], &no, None, true, 0),
        (
            &["setup"],
            &[("never-used", "false")],
            &with_key,
            Some(recovery),
            false,
            0,
        ),
        (&["setup"], &[], &with_key, Some(recovery), false, 0),
        (
            &["setup"],
            &[("never-used", "true"), ("holds-something", "")],
            &yes,
            Some(recovery),
            true,
            1,
        ),
        // This run gives other modules nothing back.
        (
            &["setup", "claustrum"],
            &[("never-used", "true")],
            &after_wrong,
            Some(in_setup),
            false,
            0,
        ),
    ];
    for (args, prepare, answers, hint, offered, replacements) in cases {
        let (vault, code, shown, _) = setup_with_a_forgotten_password(args, prepare, answers);
        assert_eq!(code, 1, "{shown}");
        assert_eq!(shown.contains(OFFER), offered, "{shown}");
        for text in [recovery, in_setup] {
            assert_eq!(shown.contains(text), hint == Some(text), "{shown}");
        }
        assert!(
            shown.contains("Your vault from the earlier installation is locked. Run `ck setup` in a terminal and enter its password."),
            "{shown}"
        );
        assert_eq!(vault.read("chosen"), format!("{PASSWORD}\n"));
        assert!(!vault.0.join("aside").exists() && !vault.0.join("open").exists());
        assert_eq!(vault.read("calls").matches(REPLACE).count(), replacements);
    }
}

/// An uninstall kept the vault. The question comes in the middle of a setup that
/// has just installed the service again, so the folder moves from there.
#[cfg(target_os = "linux")]
#[test]
fn setup_after_an_uninstall_starts_from_the_beginning() {
    let fixture = SetupFixture::fresh("setup-fresh-start");
    let state = fixture._root.path().join("state");
    write_executable(
        &fixture.tools.join("systemctl"),
        r#"#!/bin/sh
case "$2" in
  is-enabled) echo enabled ;;
  is-active) [ -e "$HOME/active" ] && echo active || { echo inactive; exit 3; } ;;
  start|restart) : > "$HOME/active" ;;
  stop) rm -f "$HOME/active"; echo stopped >> "$HOME/stopped" ;;
  show) echo "FragmentPath=$XDG_CONFIG_HOME/systemd/user/cortexkit-subc.service" ;;
esac
"#,
    );
    let folder = fixture.data_home.join("cortexkit/claustrum");
    fs::create_dir_all(&folder).unwrap();
    for (name, content) in [("chosen", PASSWORD), ("never-used", "false")] {
        fs::write(folder.join(name), content).unwrap();
    }
    let account = state.join("cortexkit/account");
    fs::create_dir_all(&account).unwrap();
    fs::write(account.join("state.json"), "a key of the old vault").unwrap();
    let index = serve_signed_index(|base| fresh_setup_index(base, &fixture));
    let mut command = fixture.command(&index, &["setup"]);
    command
        .env("CK_TEST_VAULT_PASSWORD", &folder)
        .env("XDG_STATE_HOME", &state);
    let new = "a new staple horse\r";
    let (code, shown) = in_terminal_within(
        &command,
        &[
            ("Continue? [y/N]", "y\n"),
            ("Password: ", "wrong horse\r"),
            ("Choose an answer [1]:", "3\n"),
            ("Choose an answer [1]:", "2\n"),
            ("Continue? [y/N]", "y\n"),
            ("Password: ", new),
            ("Again: ", new),
        ],
        // Two setups, and the first one takes everything back.
        Duration::from_secs(240),
    );
    assert_eq!(code, 0, "{shown}");
    let mut asides: Vec<_> = fs::read_dir(&fixture.data_home)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path != &fixture.data_home.join("cortexkit"))
        .collect();
    assert_eq!(asides.len(), 1, "{asides:?}\n{shown}");
    let aside = asides.remove(0);
    assert!(shown.contains(aside.to_str().unwrap()), "{shown}");
    let stamp = aside.extension().unwrap().to_str().unwrap();
    let account_aside = account.with_file_name(format!("account.{stamp}"));
    assert!(!account.exists());
    assert!(account_aside.join("state.json").exists());
    let account_aside = account_aside.to_str().unwrap();
    assert_eq!(shown.matches(account_aside).count(), 2, "{shown}");
    let chosen = |folder: &Path| fs::read_to_string(folder.join("chosen")).unwrap();
    assert_eq!(chosen(&aside.join("claustrum")), PASSWORD);
    assert_eq!(chosen(&folder), "a new staple horse\n");
    assert!(fixture.home.join("stopped").exists(), "{shown}");
    let log = setup_logs(&state);
    assert!(
        log.contains(&format!("moves to {}", aside.display())),
        "{log}"
    );
    assert!(!log.contains("horse") && !shown.contains("horse"));
}

#[cfg(target_os = "linux")]
#[test]
fn a_kept_vault_stays_locked_without_a_person() {
    // Nothing is offered, neither an empty vault nor a fresh start.
    for never_used in ["true", "false"] {
        a_kept_vault_stays_locked(never_used);
    }
}

#[cfg(target_os = "linux")]
fn a_kept_vault_stays_locked(never_used: &str) {
    let fixture = SetupFixture::fresh("setup-kept-vault-nobody");
    let vault = Vault::with_password("setup-kept-vault-nobody-folder");
    fs::write(vault.0.join("never-used"), never_used).unwrap();
    let index = serve_signed_index(|base| fresh_setup_index(base, &fixture));
    let output = fixture
        .command(&index, &["setup", "--yes"])
        .env("CK_TEST_SETUP_RUNTIME_MISSING", "1")
        .env("CK_TEST_VAULT_PASSWORD", vault.0.path())
        .env("XDG_STATE_HOME", fixture._root.path().join("state"))
        .output()
        .unwrap();
    assert_exit(&output, 1);
    let shown = text(&output.stdout);
    assert!(
        shown.contains("Your vault from the earlier installation is locked. Run `ck setup` in a terminal and enter its password."),
        "{shown}"
    );
    for offer in ["Forgot it?", "start from the beginning"] {
        assert!(!shown.contains(offer), "{shown}");
    }
    assert_eq!(
        vault.read("calls"),
        "bootstrap --check --json\nkey status --json\n"
    );
}

/// `ck setup` and `ck upgrade` on an installation with a locked vault.
struct Locked {
    setup: SetupFixture,
    upgrade: UpgradeFixture,
    index: SignedIndex,
}

impl Locked {
    fn new() -> Self {
        let setup = SetupFixture::installed("vault-locked-setup");
        set_setup_managed_modes(&setup);
        Self {
            setup,
            upgrade: UpgradeFixture::new("vault-locked-upgrade"),
            index: serve_signed_index(|base| setup_index(base, None)),
        }
    }

    /// The command and the folder that it must leave as it is.
    fn command(&self, upgrade: bool, daemon: &ScriptedDaemon, vault: &Vault) -> (Command, PathBuf) {
        let (mut command, home) = if upgrade {
            let fixture = &self.upgrade;
            let mut command = fixture.command(&self.index, &["upgrade", "--no-backup"]);
            command
                .env("SUBC_CONNECTION_FILE", &daemon.connection_file_path)
                .env_remove("CK_TEST_SERVICE_WAIT_MS");
            // The fixture names its own connection file with --subc.
            fs::copy(&daemon.connection_file_path, &fixture.connection_file).unwrap();
            (command, fixture.home.clone())
        } else {
            let mut command = self.setup.command(&self.index, &["setup", "claustrum"]);
            command
                .env("SUBC_CONNECTION_FILE", &daemon.connection_file_path)
                .env_remove("CK_TEST_SERVICE_WAIT_MS");
            (command, self.setup.home.clone())
        };
        command
            .env("CK_TEST_VAULT_PASSWORD", vault.0.path())
            .env("XDG_STATE_HOME", vault.0.join("state"));
        (command, home)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_locked_vault_stops_setup_and_upgrade_without_a_person() {
    let fixtures = Locked::new();
    for upgrade in [false, true] {
        let mut daemon =
            ScriptedDaemon::start_sessions("vault-locked-nobody", vec![vault_health(true)]).await;
        let vault = Vault::with_password("vault-locked-nobody-folder");
        let (mut command, home) = fixtures.command(upgrade, &daemon, &vault);
        let before = files(&home);
        let output = command.output().unwrap();
        assert_exit(&output, 1);
        assert_eq!(text(&output.stderr), format!("{LOCKED}\n"));
        assert_eq!(files(&home), before, "nothing may change");
        assert_eq!(vault.read("calls"), "");
        daemon.assert_complete().await;
    }
    assert!(fixtures.index.requests.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_locked_vault_stops_the_setup_stream_with_a_code() {
    let fixtures = Locked::new();
    let mut daemon =
        ScriptedDaemon::start_sessions("vault-locked-stream", vec![vault_health(true)]).await;
    let mut command = fixtures
        .setup
        .command(&fixtures.index, &["setup", "claustrum", "--stream"]);
    command
        .env("SUBC_CONNECTION_FILE", &daemon.connection_file_path)
        .env_remove("CK_TEST_SERVICE_WAIT_MS")
        .env("XDG_STATE_HOME", fixtures.setup._root.path().join("state"));
    let events = setup_stream::SetupRun::new(&mut command).finish(1, None);
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(events[1]["type"], "error");
    assert_eq!(events[1]["code"], "vault_locked");
    // The app shows no backticks.
    assert_eq!(events[1]["sentence"], LOCKED.replace('`', ""));
    assert_eq!(events[1]["retry"], true);
    daemon.assert_complete().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_locked_vault_stops_an_update_from_the_app() {
    let install = upgrade_run::Install::new();
    let index = serve_signed_index(|base| upgrade_undo::release(base, true, true));
    let digest = install.digest(&index);
    let mut daemon = ScriptedDaemon::start_sessions_before_update_checks(
        "vault-locked-update",
        vec![vault_health(true)],
    )
    .await;
    fs::copy(
        &daemon.connection_file_path,
        &install.fixture.connection_file,
    )
    .unwrap();
    let before = files(&install.root.join("bin"));
    let output = install
        .stream(&index, &digest, "--no-backup")
        .output()
        .unwrap();
    assert_exit(&output, 2);
    let events = upgrade_run::lines(&output.stdout);
    assert_eq!(upgrade_run::error_codes(&events), ["vault_locked"]);
    let error = events
        .iter()
        .find(|event| event["type"] == "error")
        .unwrap();
    // The app shows no backticks.
    assert_eq!(error["sentence"], LOCKED.replace('`', ""));
    assert_eq!(files(&install.root.join("bin")), before);
    daemon.assert_complete().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_right_password_opens_a_locked_vault_and_the_run_goes_on() {
    let fixtures = Locked::new();
    loosen_setup_binary_mode(&fixtures.setup);
    for upgrade in [false, true] {
        // Still locked at the first look after the password.
        let mut daemon = ScriptedDaemon::start_sessions_without_modules(
            "vault-locked-open",
            vec![vault_health(true), vault_health(true), vault_health(false)],
            &["synapse"],
        )
        .await;
        let vault = Vault::with_password("vault-locked-open-folder");
        let (command, _) = fixtures.command(upgrade, &daemon, &vault);
        let mut answers = vec![
            ("Password: ", "wrong horse\r"),
            ("That's not the password.", "correct horse battery\r"),
        ];
        if upgrade {
            // Later questions don't belong to this test.
        } else {
            answers.push(("Continue? [y/N]", "n\n"));
        }
        let (code, shown) = in_terminal(&command, &answers);
        if !upgrade {
            assert_eq!(code, 0, "{shown}");
            assert!(shown.contains("Nothing was changed."), "{shown}");
            let (_, plan) = shown.split_once("CortexKit setup").unwrap();
            assert!(!plan.contains("Your vault is locked"), "{shown}");
        }
        assert!(
            shown.contains("Your vault is locked since this computer started. Enter its password."),
            "{shown}"
        );
        assert!(!shown.contains(LOCKED), "{shown}");
        assert_eq!(vault.read("entered"), format!("wrong horse\n{PASSWORD}\n"));
        vault.assert_kept(&shown);
        daemon.assert_complete().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_wrong_passwords_stop_setup_and_upgrade_before_any_change() {
    let fixtures = Locked::new();
    for upgrade in [false, true] {
        let mut daemon = ScriptedDaemon::start_sessions_without_modules(
            "vault-locked-wrong",
            vec![vault_health(true)],
            &["synapse"],
        )
        .await;
        let vault = Vault::with_password("vault-locked-wrong-folder");
        let (command, home) = fixtures.command(upgrade, &daemon, &vault);
        let before = files(&home);
        let (code, shown) = in_terminal(
            &command,
            &[
                ("Password: ", "first horse\r"),
                ("That's not the password.", "second horse\r"),
                ("That's not the password.", "third horse\r"),
            ],
        );
        assert_eq!(code, 1, "{shown}");
        assert!(
            shown.contains("That's not the password. Run `ck auth unlock`, then run this again."),
            "{shown}"
        );
        assert_eq!(files(&home), before, "nothing may change");
        assert_eq!(vault.read("entered").lines().count(), 3);
        vault.assert_kept(&shown);
        daemon.assert_complete().await;
    }
    assert!(fixtures.index.requests.lock().unwrap().is_empty());
}

/// An installed vault that runs has to stop before it can be replaced, and it
/// runs again afterwards.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_replaces_a_running_vault_that_was_never_used() {
    for holds_something in [false, true] {
        let fixtures = Locked::new();
        loosen_setup_binary_mode(&fixtures.setup);
        let looks = if holds_something {
            vec![vault_health(true)]
        } else {
            vec![vault_health(true), vault_health(false)]
        };
        let mut daemon = ScriptedDaemon::start_sessions_without_modules(
            "vault-locked-replace",
            looks,
            &["synapse"],
        )
        .await;
        let list = || {
            (
                json!({"op": "supervisor.list"}),
                json!({"op": "supervisor.list", "modules": []}),
            )
        };
        let mut stop_and_start = vec![setup_stream::no_module_approval()];
        for enabled in [false, true] {
            stop_and_start.extend([
                list(),
                (
                    json!({"op": "supervisor.set_enabled", "module_id": "claustrum", "enabled": enabled}),
                    json!({"op": "supervisor.ack", "module_id": "claustrum", "applied": true}),
                ),
                list(),
            ]);
        }
        let control =
            setup_stream::script_local_with_opening_reads(&daemon, vec![stop_and_start], true)
                .await;
        let vault = Vault::with_password("vault-locked-replace-folder");
        fs::write(vault.0.join("never-used"), "true").unwrap();
        if holds_something {
            fs::write(vault.0.join("holds-something"), "").unwrap();
        }
        let (_, home) = fixtures.command(false, &daemon, &vault);
        let mut command = fixtures.setup.command(&fixtures.index, &["setup"]);
        command
            .env("SUBC_CONNECTION_FILE", &daemon.connection_file_path)
            .env_remove("CK_TEST_SERVICE_WAIT_MS")
            .env("CK_TEST_VAULT_PASSWORD", vault.0.path())
            .env("XDG_STATE_HOME", vault.0.join("state"));
        let before = files(&home);
        let mut answers = vec![
            ("Password: ", "wrong horse\r"),
            ("Choose an answer [1]:", "2\n"),
            ("Password: ", "a new staple horse\r"),
            ("Again: ", "a new staple horse\r"),
        ];
        if holds_something {
            answers.extend([
                ("Password: ", "second horse\r"),
                // The question for a vault that holds something.
                ("I have neither: start from the beginning", "1\n"),
                ("Password: ", "\u{3}"),
            ]);
        } else {
            answers.push(("Continue? [y/N]", "n\n"));
        }
        let (code, shown) = in_terminal(&command, &answers);
        assert_eq!(code, 1, "{shown}");
        vault.assert_kept(&shown);
        if holds_something {
            assert!(shown.contains("  ck module stop claustrum"), "{shown}");
            assert_eq!(vault.read("chosen"), format!("{PASSWORD}\n"));
            assert_eq!(files(&home), before, "nothing may change");
        } else {
            assert!(
                shown.contains("Your vault is new and empty. Run `ck setup` again, so that your modules can use it."),
                "{shown}"
            );
            assert!(!shown.contains("Nothing was changed."), "{shown}");
            assert!(!shown.contains("is now in"), "{shown}");
            assert_eq!(vault.read("chosen"), "a new staple horse\n");
        }
        daemon.assert_complete().await;
        tokio::time::timeout(Duration::from_secs(10), control)
            .await
            .unwrap()
            .unwrap();
    }
}

/// Somebody who forgot the password must still be able to take CortexKit off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uninstall_works_without_the_password_of_a_locked_vault() {
    let fixtures = Locked::new();
    let daemon =
        ScriptedDaemon::start_sessions("vault-locked-uninstall", vec![vault_health(true)]).await;
    let program = fixtures.setup.data_home.join("cortexkit/bin/ck-auth");
    assert!(program.exists());
    let output = fixtures
        .setup
        .command(&fixtures.index, &["setup", "--uninstall", "--yes"])
        .env("SUBC_CONNECTION_FILE", &daemon.connection_file_path)
        .env_remove("CK_TEST_SERVICE_WAIT_MS")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert!(!program.exists());
}

/// Uninstalling keeps what modules stored. The vault's data can't be read without
/// the key beside it, so the two stay together.
#[test]
fn uninstall_keeps_the_vaults_data_and_its_key_together() {
    let fixture = SetupFixture::installed("vault-uninstall");
    set_setup_managed_modes(&fixture);
    let data = fixture.data_home.join("cortexkit");
    let kept = [
        data.join("claustrum/store.db"),
        data.join("claustrum-key/password"),
    ];
    for path in &kept {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "kept").unwrap();
    }
    let program = data.join("bin/ck-auth");
    assert!(program.exists());
    let index = serve_signed_index(|base| setup_index(base, None));
    let output = fixture
        .command(&index, &["setup", "--uninstall", "--yes"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert!(!program.exists());
    let shown = text(&output.stdout);
    let at = |line: &str| {
        shown
            .find(line)
            .unwrap_or_else(|| panic!("{line} is missing in:\n{shown}"))
    };
    let advice = at("Sign in to your services on another computer first if you still need them there, and remove this computer from your account with `ck account devices remove`.");
    assert!(advice < at("retained after uninstall:"), "{shown}");
    for (name, folder) in [
        ("Credential Vault", "claustrum"),
        ("key of the Credential Vault", "claustrum-key"),
    ] {
        at(&format!("  {name}: {}\n", data.join(folder).display()));
    }
    assert!(!shown.contains(data.join("stores").to_str().unwrap()));
    for path in &kept {
        assert_eq!(fs::read_to_string(path).unwrap(), "kept");
    }
}

#[test]
fn setup_uninstall_terminal_shows_kept_data_before_and_after_removal() {
    let fixture = SetupFixture::installed("uninstall-terminal-data");
    set_setup_managed_modes(&fixture);
    let data = fixture.data_home.join("cortexkit");
    fs::create_dir(data.join("claustrum-key")).unwrap();
    let key = data.join("claustrum-key/password");
    fs::write(&key, "kept").unwrap();
    let index = serve_signed_index(|base| setup_index(base, None));
    let mut command = fixture.command(&index, &["setup", "--uninstall"]);
    command
        .env("TERM", "xterm-256color")
        .env_remove("XDG_STATE_HOME");
    let (code, shown) = in_terminal(
        &command,
        &[("Remove CortexKit?", "\r"), ("Press Enter to close", "\r")],
    );
    assert_eq!(code, 0, "{shown}");
    let (on_screen, _) = shown.split_once("\x1b[?1049l").expect("full screen closed");
    let mut terminal = vt100::Parser::new(40, 200, 0);
    let mut before = None;
    let mut after = None;
    for frame in on_screen.split_inclusive("\x1b[?25l") {
        terminal.process(frame.as_bytes());
        let page = terminal.screen().contents();
        if page.contains("Remove CortexKit?") && page.contains("Cancel") {
            before = Some(page);
        } else if page.contains("parts were removed.") && page.contains("Press Enter to close") {
            after = Some(page);
        }
    }
    let before = before.expect("uninstall question page");
    let after = after.expect("uninstall summary page");
    let kept = "Your chats, settings and vault stay on this computer.";
    for line in ["will remove", kept] {
        assert!(before.contains(line), "missing {line}: {before}");
    }
    for line in [
        kept,
        "~/.local/share/cortexkit",
        "~/.config/cortexkit",
        "~/.local/state/cortexkit",
        "To delete them too, delete these folders. Your chats and every saved key go with them.",
    ] {
        assert!(after.contains(line), "missing {line}: {after}");
    }
    assert_eq!(fs::read_to_string(key).unwrap(), "kept");
}
