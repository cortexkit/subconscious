//! How `ck setup` offers the Alfonso app when the command line doesn't name it,
//! what a "No" does, and what the last page says is still missing.

use super::setup_desktop_app::{app_index, programs, APP};
use super::vault_password::in_terminal;
use super::*;

const QUESTION: &str = "Install the Alfonso app, too?";
const MISSING: &str = "Alfonso isn't installed. To install it, run `ck setup alfonso-desktop`.";
const CHOOSE: &str = "Choose an answer [1]: ";
const PLAN: &str = "Continue? [y/N]";

struct Install {
    fixture: SetupFixture,
    index: SignedIndex,
    desktop: &'static str,
    glibc: Option<&'static str>,
}

impl Install {
    fn new(name: &str) -> Self {
        Self::with_index(name, app_index())
    }

    fn with_index(name: &str, index: SignedIndex) -> Self {
        let fixture = SetupFixture::installed(name);
        set_setup_managed_modes(&fixture);
        Self {
            fixture,
            index,
            desktop: "present",
            glibc: None,
        }
    }

    fn on(mut self, desktop: &'static str) -> Self {
        self.desktop = desktop;
        self
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = self.fixture.command(&self.index, args);
        command
            .env("CK_TEST_DESKTOP_COMPUTER", self.desktop)
            .env("CK_TEST_MACOS_APP_FLOOR", "1.0.0")
            .env("XDG_STATE_HOME", self.fixture._root.path().join("state"));
        if let Some(glibc) = self.glibc {
            command.env("CK_TEST_GLIBC_VERSION", glibc);
        }
        command
    }

    /// Without a terminal.
    fn run(&self, args: &[&str]) -> String {
        let output = self.command(args).output().unwrap();
        assert_exit(&output, 0);
        text(&output.stdout)
    }

    fn at_terminal(&self, args: &[&str], answers: &[(&str, &str)]) -> String {
        let (code, shown) = in_terminal(&self.command(args), answers);
        assert_eq!(code, 0, "{shown}");
        shown.replace('\r', "")
    }

    fn app(&self) -> PathBuf {
        let folder = if cfg!(target_os = "macos") {
            self.fixture.home.join("Applications/Alfonso.app")
        } else {
            self.fixture.data_home.join("cortexkit/apps").join(APP)
        };
        folder.join(programs()[0])
    }

    fn rows(&self, kind: &str) -> Vec<Value> {
        let path = self
            .fixture
            .data_home
            .join("cortexkit/installer-manifest.json");
        let manifest: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        let rows = manifest["mutations"].as_array().unwrap().iter();
        rows.filter(|row| row["kind"] == kind).cloned().collect()
    }

    fn app_downloads(&self) -> usize {
        let requests = self.index.requests.lock().unwrap();
        requests
            .iter()
            .filter(|request| request.contains("alfonso.zip"))
            .count()
    }
}

#[test]
fn a_yes_makes_the_app_part_of_the_same_run() {
    let install = Install::new("app-offer-yes");
    // The empty answer takes the one that is preselected.
    let shown = install.at_terminal(&["setup"], &[(CHOOSE, "\n"), (PLAN, "y\n")]);
    let page = format!(
        "{QUESTION}\n\nIn Alfonso you talk to your Fonsos and answer their questions.\nThe download is about 1 MB.\n\n  1. Yes\n  2. No\n{CHOOSE}"
    );
    assert!(shown.contains(&page), "{shown}");
    let (before, after) = shown.split_once(PLAN).unwrap();
    assert!(before.find(QUESTION) < before.find("CortexKit setup\n"));
    assert!(before.contains("Alfonso"), "{shown}");
    assert!(
        after
            .lines()
            .any(|line| line.contains("Alfonso ") && line.ends_with("installed")),
        "{shown}"
    );
    assert!(!shown.contains(MISSING), "{shown}");
    assert!(install.app().is_file());

    // The app counts like every other part.
    let count = |shown: &str| -> usize {
        let (_, count) = shown.split_once(" of ").unwrap();
        count.split_once(" parts").unwrap().0.parse().unwrap()
    };
    let without = Install::new("app-offer-yes-without").run(&["setup"]);
    let summary = |shown: &str| {
        let line = shown.lines().rfind(|line| line.contains(" of ")).unwrap();
        count(line)
    };
    assert_eq!(summary(&shown), summary(&without) + 1, "{shown}\n{without}");

    // It is there now, so nobody asks again.
    let shown = install.at_terminal(&["setup"], &[]);
    assert!(
        !shown.contains(QUESTION) && !shown.contains(MISSING),
        "{shown}"
    );
}

#[test]
fn a_no_is_remembered_until_somebody_names_the_app() {
    let install = Install::new("app-offer-no");
    // Cancelling the plan changes nothing, so the "No" isn't kept either.
    loosen_setup_binary_mode(&install.fixture);
    let shown = install.at_terminal(&["setup"], &[(CHOOSE, "2\n"), (PLAN, "n\n")]);
    assert!(shown.contains("Nothing was changed."), "{shown}");
    assert!(install.rows("app-offer").is_empty());

    let shown = install.at_terminal(&["setup"], &[(CHOOSE, "2\n"), (PLAN, "y\n")]);
    assert!(shown.contains(MISSING), "{shown}");
    assert!(!install.app().exists());
    assert_eq!(install.rows("app-offer")[0]["declined"], true);

    let shown = install.at_terminal(&["setup"], &[]);
    assert!(!shown.contains(QUESTION), "{shown}");
    assert!(shown.contains(MISSING), "{shown}");
    assert!(!shown.contains("Still open:"), "{shown}");
    let shown = install.run(&["setup", "--yes"]);
    assert!(shown.contains(MISSING), "{shown}");
    assert_eq!(install.app_downloads(), 0);

    let shown = install.run(&["setup", APP, "--yes"]);
    assert!(!shown.contains(MISSING), "{shown}");
    assert!(install.app().is_file());
    assert!(install.rows("app-offer").is_empty());
}

#[test]
fn an_uninstall_forgets_the_no() {
    let install = Install::new("app-offer-uninstall");
    install.at_terminal(&["setup"], &[(CHOOSE, "2\n")]);
    assert_eq!(install.rows("app-offer").len(), 1);
    install.run(&["setup", "--uninstall", "--yes"]);
    assert!(install.rows("app-offer").is_empty());
}

#[test]
fn yes_includes_the_app_and_a_run_that_cannot_ask_leaves_it_out() {
    let install = Install::new("app-offer-nobody");
    let shown = install.run(&["setup"]);
    assert!(!shown.contains(QUESTION), "{shown}");
    assert!(shown.contains(MISSING), "{shown}");
    assert!(!install.app().exists());
    assert!(install.rows("app-offer").is_empty(), "nobody said no");

    // A preview asks nothing. With --yes it shows what that would do.
    let shown = install.at_terminal(&["setup", "--dry-run"], &[]);
    assert!(!shown.contains("Alfonso"), "{shown}");
    let shown = install.run(&["setup", "--dry-run", "--yes"]);
    assert!(
        shown
            .lines()
            .any(|line| line.contains("Alfonso ") && line.ends_with("would install")),
        "{shown}"
    );
    assert!(!install.app().exists());

    let shown = install.run(&["setup", "--yes"]);
    assert!(
        !shown.contains(QUESTION) && !shown.contains(MISSING),
        "{shown}"
    );
    assert!(install.app().is_file());
}

#[test]
fn a_named_part_is_never_joined_by_the_app() {
    let install = Install::new("app-offer-named");
    for args in [
        &["setup", "claustrum", "--yes"][..],
        &["setup", "--with", "insula", "--yes"],
    ] {
        let shown = install.run(args);
        assert!(shown.contains(MISSING), "{shown}");
        assert!(!install.app().exists());
    }
}

#[test]
fn a_computer_without_a_desktop_reads_nothing_about_the_app() {
    let install = Install::new("app-offer-headless").on("absent");
    for shown in [
        install.at_terminal(&["setup"], &[]),
        install.run(&["setup"]),
        install.run(&["setup", "--yes"]),
    ] {
        assert!(!shown.contains("Alfonso"), "{shown}");
    }
    assert!(!install.app().exists());

    // Where nothing says whether there is a desktop, setup only names the command.
    let install = Install::new("app-offer-unknown").on("unknown");
    for shown in [
        install.at_terminal(&["setup"], &[]),
        install.run(&["setup", "--yes"]),
    ] {
        assert!(!shown.contains(QUESTION), "{shown}");
        assert!(shown.contains(MISSING), "{shown}");
    }
    assert!(!install.app().exists());
}

#[test]
fn a_release_list_without_the_app_offers_nothing() {
    let index = serve_signed_index(|base| setup_index(base, None));
    let install = Install::with_index("app-offer-unlisted", index);
    for shown in [
        install.at_terminal(&["setup"], &[]),
        install.run(&["setup", "--yes"]),
    ] {
        assert!(!shown.contains("Alfonso"), "{shown}");
    }
}

#[test]
fn an_app_that_setup_did_not_install_stays_and_is_not_missing() {
    let install = Install::new("app-offer-foreign");
    fs::create_dir_all(install.app().parent().unwrap()).unwrap();
    fs::write(install.app(), "somebody's own build").unwrap();
    for shown in [
        install.at_terminal(&["setup"], &[]),
        install.run(&["setup", "--yes"]),
    ] {
        assert!(!shown.contains("Alfonso"), "{shown}");
    }
    assert_eq!(fs::read(install.app()).unwrap(), b"somebody's own build");
}

/// The need stands only in the app itself, so the first setup has to download it.
#[cfg(target_os = "linux")]
#[test]
fn a_system_that_is_too_old_is_asked_once_and_then_told_why() {
    let main = setup_desktop_app::elf_needing::elf_needing(&[("GLIBC_2.38", false)]);
    let archive = setup_desktop_app::app_archive_of("1.2.3", Some(&main));
    let index = serve_signed_index(|base| {
        let (mut document, mut assets) = setup_index(base, None);
        setup_desktop_app::add_app(&mut document, &mut assets, base, &archive);
        (document, assets)
    });
    let mut install = Install::with_index("app-offer-too-old", index);
    install.glibc = Some("2.35");
    let sentence = "Alfonso needs a newer Linux than this one (glibc 2.38 or newer, this computer has 2.35). CortexKit itself works here, and you can use Alfonso on another computer.";
    let shown = install.at_terminal(&["setup"], &[(CHOOSE, "\n"), (PLAN, "y\n")]);
    assert!(shown.contains(sentence), "{shown}");
    assert!(!shown.contains(MISSING), "{shown}");
    assert_eq!(install.app_downloads(), 1);
    for shown in [
        install.at_terminal(&["setup"], &[]),
        install.run(&["setup", "--yes"]),
    ] {
        assert!(shown.contains(sentence), "{shown}");
        assert!(
            !shown.contains(QUESTION) && !shown.contains(MISSING),
            "{shown}"
        );
    }
    assert_eq!(
        install.app_downloads(),
        1,
        "the need is known without the download"
    );

    // After an update of the system, the app works.
    install.glibc = Some("2.39");
    let shown = install.run(&["setup", "--yes"]);
    assert!(!shown.contains(sentence), "{shown}");
    assert!(install.app().is_file());
    assert!(install.rows("app-offer").is_empty());
}

/// The app starts this setup itself, so it neither asks nor speaks about it.
#[test]
fn the_setup_stream_says_nothing_about_a_missing_app() {
    let install = Install::new("app-offer-stream");
    loosen_setup_binary_mode(&install.fixture);
    let mut command = install.command(&["setup", "--stream"]);
    let mut run = setup_stream::SetupRun::new(&mut command);
    let question = run.question("confirm_plan");
    run.answer(&question, Some(1));
    let shown = json!(run.finish(0, None)).to_string();
    assert!(!shown.contains("Alfonso"), "{shown}");
}

#[test]
fn a_key_file_that_the_vault_refuses_is_named_with_the_reason() {
    let fixture = SetupFixture::fresh("setup-wrong-key-file");
    let index = serve_signed_index(|base| fresh_setup_index(base, &fixture));
    let key = fixture.home.join("wrong-key");
    fs::write(&key, "no key\n").unwrap();
    let output = fixture
        .command(
            &index,
            &["setup", "--yes", "--key-path", key.to_str().unwrap()],
        )
        .env("CK_TEST_SETUP_RUNTIME_MISSING", "1")
        .env("XDG_STATE_HOME", fixture._root.path().join("state"))
        .output()
        .unwrap();
    assert_exit(&output, 1);
    let shown = text(&output.stdout);
    assert!(
        shown.contains("The vault can't use the key file ~/wrong-key: expected 64 hex chars, got 6. If your vault has a key file already, name that one. Otherwise run ck setup again without a file, and CortexKit keeps the key safe by itself."),
        "{shown}"
    );
    assert!(!shown.contains("keyring"), "{shown}");
    assert_eq!(fs::read(&key).unwrap(), b"no key\n");
}

/// What the service answers to `ck setup claustrum`, and to its question about
/// the safety level at the end. `name` becomes part of a socket's path, which
/// macOS limits to 104 bytes.
async fn setup_with_safety(name: &str, safety: Vec<(Value, Value)>) -> String {
    let fixture = SetupFixture::installed(name);
    set_setup_managed_modes(&fixture);
    let index = serve_signed_index(|base| setup_index(base, None));
    let daemon = ScriptedDaemon::start_sessions(
        name,
        vec![
            vec![vault_is_open()],
            vec![setup_recovery_devices_read(no_hub_roster())],
            vec![
                read_no_hub(),
                hub_health(json!({"fed.hub_state":"not_set_up","fed.hub_never_linked":false})),
            ],
        ],
    )
    .await;
    let asked = setup_stream::script_local(
        &daemon,
        vec![
            vec![setup_stream::no_module_approval()],
            vec![protection_was_turned_off()],
            safety,
        ],
    )
    .await;
    let output = fixture
        .command(&index, &[])
        .args(["setup", "claustrum"])
        .env("SUBC_CONNECTION_FILE", &daemon.connection_file_path)
        .env_remove("CK_TEST_SERVICE_WAIT_MS")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    tokio::time::timeout(Duration::from_secs(5), asked)
        .await
        .expect("setup looked at the safety level")
        .unwrap();
    text(&output.stdout)
}

/// Setup looks at settings protection first, and leaves it off when somebody
/// turned it off.
fn protection_was_turned_off() -> (Value, Value) {
    (
        json!({"op":"config.status"}),
        json!({"op":"config.status","status":{"approval":{"on":false,"since_ms":1}}}),
    )
}

fn safety_levels(matches: Option<&str>) -> (Value, Value) {
    let entry = json!({
        "module_id":"daemon", "display_name":"CortexKit service", "path":"/settings_changes",
        "current":"no_prompt", "matched_levels":["open"], "levels":{},
    });
    (
        json!({"op":"config.safety_levels"}),
        json!({
            "op":"config.safety_levels", "stamped":false, "matches":matches,
            "nearest":"open", "differs":[], "entries":[entry],
        }),
    )
}

fn safety_question(asked: bool) -> [(Value, Value); 2] {
    [
        (
            json!({"op":"server.describe"}),
            json!({"op":"server.describe","subc_ops":["config.safety_question"]}),
        ),
        (
            json!({"op":"config.safety_question"}),
            json!({"op":"config.safety_question","asked":asked,"texts":{}}),
        ),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_safety_level_that_nobody_was_asked_for_is_named_at_the_end() {
    const SENTENCE: &str = "No safety level is chosen yet, so only each module's own settings limit what your Fonsos do. `ck safety set balanced` sets the recommended level.";
    let mut open = vec![safety_levels(None)];
    open.extend(safety_question(false));
    let shown = setup_with_safety("safe-1", open).await;
    assert!(shown.contains(SENTENCE), "{shown}");

    // Somebody was asked and left it open.
    let mut answered = vec![safety_levels(None)];
    answered.extend(safety_question(true));
    let shown = setup_with_safety("safe-2", answered).await;
    assert!(!shown.contains("safety level"), "{shown}");

    let shown = setup_with_safety("safe-3", vec![safety_levels(Some("careful"))]).await;
    assert!(!shown.contains("safety level"), "{shown}");
}
