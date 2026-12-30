//! `ck setup` over an installation that is older than setup needs: it runs the
//! update first and then goes on by itself.

use super::{setup_desktop_app::install_with_ck, *};
use std::{
    collections::BTreeSet,
    io::{BufRead as _, BufReader, Write as _},
    process::Stdio,
};

const OLD_VAULT: &str = "0.4.0";
const CORE: &str = "0.17.9";
const PAGE: &str = "The Credential Vault on this computer has version 0.4.0. Setup updates it to 0.8.0 first, then goes on.";
const PREVIEW: &str = "The Credential Vault on this computer has version 0.4.0. Setup would update it to 0.8.0 first, then go on.";
const RUN_AGAIN: &str =
    "Setup itself hasn't changed anything. Run `ck setup` again when you want to go on.";

/// Everything that setup installed, as new as the release list, but the vault.
struct Old {
    fixture: SetupFixture,
    ck: PathBuf,
    index: SignedIndex,
}

/// The vault's program in another version.
fn vault(version: &str) -> Vec<u8> {
    if cfg!(unix) {
        let program = env!("CARGO_BIN_EXE_vault-cli-fixture");
        return format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'ck-auth {version}'; exit; fi\nexec '{program}' \"$@\"\n"
        )
        .into_bytes();
    }
    let mut image = fs::read(env!("CARGO_BIN_EXE_vault-cli-fixture")).unwrap();
    image.extend_from_slice(format!("\nck-auth-version:{version}").as_bytes());
    image
}

impl Old {
    fn new(name: &str) -> Self {
        Self::with_release(name, |_, _| {})
    }

    fn with_release(
        name: &str,
        change: impl FnOnce(&mut Value, &mut BTreeMap<String, Vec<u8>>),
    ) -> Self {
        let (fixture, ck, digest) = install_with_ck(name, |ck| ck);
        let index = serve_signed_index(|base| {
            let (mut document, mut assets) = setup_index(base, None);
            let archive = stored_zip(&[(&platform_binary("ck-auth"), &vault(VAULT_VERSION))]);
            document["components"]["claustrum"]["assets"][host_target()]["ck-auth"] = fixture_asset(
                format!("{base}/auth.zip"),
                sha256_hex(&archive),
                archive.len() as u64,
                Some(VAULT_VERSION),
            );
            assets.insert("/auth.zip".into(), archive);
            let mut own = fixture_asset(format!("{base}/ck.zip"), "44".repeat(32), 1, None);
            own["executable_sha256"] = json!(digest);
            document["components"]["core"]["assets"][host_target()]["ck"] = own;
            for name in ["aft", "insula"] {
                let program = format!("ck-{name}");
                document["components"][name] = index_component(
                    "v0.1.0",
                    Some("0.1.0"),
                    &host_target(),
                    [(
                        program.as_str(),
                        fixture_asset(format!("{base}/unused.zip"), "00".repeat(32), 1, None),
                    )],
                );
            }
            change(&mut document, &mut assets);
            (document, assets)
        });
        let old = Self { fixture, ck, index };
        old.write_programs();
        old
    }

    fn root(&self) -> PathBuf {
        self.fixture.data_home.join("cortexkit")
    }

    fn auth(&self) -> PathBuf {
        fixture_binary_path(&self.root().join("bin"), "ck-auth")
    }

    /// Programs that say their version, and a record of the releases they are from.
    fn write_programs(&self) {
        let bin = self.root().join("bin");
        for (name, version) in [
            ("ck-subc-mcp", CORE),
            ("ck-script-runner-bun", "0.1.0"),
            ("ck-script-runner-python", "0.1.0"),
            ("ck-nats-engine", "0.1.1"),
            ("ck-nats-server", "0.1.1"),
            ("ck-aft", "0.1.0"),
            ("ck-insula", "0.1.0"),
            ("ck-account", "0.1.0"),
            ("ck-claustrum", VAULT_VERSION),
        ] {
            write_executable(
                &fixture_binary_path(&bin, name),
                &format!("#!/bin/sh\necho '{name} {version}'\n"),
            );
        }
        write_fixture_daemon(&bin, CORE);
        fs::write(self.auth(), vault(OLD_VAULT)).unwrap();
        let index: Value = serde_json::from_slice(&self.index.body).unwrap();
        self.edit_manifest(|rows| {
            for row in rows {
                if row["kind"] != "managed-binary" {
                    continue;
                }
                let path = PathBuf::from(row["path"].as_str().unwrap());
                let mut name = path.file_stem().unwrap().to_str().unwrap().to_owned();
                if path == self.ck {
                    name = "ck".into();
                }
                let digest = index["components"]
                    .as_object()
                    .unwrap()
                    .values()
                    .find_map(|component| {
                        component["assets"][host_target()][&name]["sha256"].as_str()
                    })
                    .unwrap_or_else(|| panic!("{name} is in no release"));
                row["archive_sha256"] = json!(digest);
                if name == "ck-auth" {
                    row["archive_sha256"] = json!("01".repeat(32));
                }
            }
        });
    }

    fn edit_manifest(&self, edit: impl FnOnce(&mut Vec<Value>)) {
        let path = self.root().join("installer-manifest.json");
        let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        edit(manifest["mutations"].as_array_mut().unwrap());
        fs::write(path, manifest.to_string()).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = self
            .fixture
            .command_from(Command::new(&self.ck), &self.index, args);
        let scratch = self.fixture._root.path();
        command
            .env("XDG_STATE_HOME", scratch.join("state"))
            .env("CK_UPDATE_CACHE_PATH", scratch.join("update-metadata.json"))
            .env("CK_TEST_MACOS_APP_FLOOR", "1.0.0")
            .env("CK_TEST_CK_VERSION", CORE)
            .env("CK_TEST_SUBC_VERSION", CORE)
            .env("CK_TEST_SUBC_MCP_VERSION", CORE)
            .env("CK_TEST_SCRIPT_RUNNER_BUN_VERSION", "0.1.0")
            .env("CK_TEST_SCRIPT_RUNNER_PYTHON_VERSION", "0.1.0")
            .env("CK_TEST_NATS_ENGINE_VERSION", "0.1.1")
            .env("CK_TEST_NATS_SERVER_VERSION", "0.1.1")
            .env("CK_TEST_AFT_VERSION", "0.1.0")
            .env("CK_TEST_CLAUSTRUM_VERSION", VAULT_VERSION)
            .env("CK_TEST_UPGRADE_INITIAL_RUNNING", "1")
            .env("CK_TEST_UPGRADE_FREE_BYTES", (10_u64 << 30).to_string())
            .env("CK_TEST_UPGRADE_PROTECTION", "unstamped")
            .stdin(Stdio::null());
        command
    }

    fn vault_version(&self) -> String {
        let output = Command::new(self.auth()).arg("--version").output().unwrap();
        text(&output.stdout).trim().replace("ck-auth ", "")
    }
}

/// All that the person sees, first stdout and then stderr.
fn shown(output: &Output) -> String {
    format!("{}{}", text(&output.stdout), text(&output.stderr))
}

/// What setup installed and wrote, without its lock and its logs, which on
/// Windows are inside the installation.
fn installation(old: &Old) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = setup_desktop_app::snapshot(&old.fixture.home);
    files.retain(|path, _| {
        !path.ends_with("installer.lock") && path.extension().is_none_or(|kind| kind != "log")
    });
    files
}

fn assert_unchanged(old: &Old, before: &BTreeMap<PathBuf, Vec<u8>>) {
    let after = installation(old);
    let differs = |path: &&PathBuf| before.get(*path) != after.get(*path);
    let changed: BTreeSet<_> = before.keys().chain(after.keys()).filter(differs).collect();
    assert!(changed.is_empty(), "changed: {changed:?}");
}

/// Run a stream and answer each question with what `answer` returns for it. With
/// a `sample` name, a recording run also saves the lines under that name.
fn stream(
    mut command: Command,
    mut answer: impl FnMut(&Value) -> Value,
    sample: Option<&str>,
) -> (i32, Vec<Value>) {
    // Windows ends all processes of a job object together. An update must outlive
    // setup, so it leaves the job, and this puts the test into one that allows it.
    #[cfg(windows)]
    subc_jobobject::ensure_root_job().unwrap();
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut events: Vec<Value> = Vec::new();
    let mut recorded = String::new();
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        let event: Value = serde_json::from_str(&line).unwrap();
        recorded.push_str(&line);
        recorded.push('\n');
        if event["type"] == "question" {
            let mut reply = answer(&event);
            reply["type"] = json!("answer");
            reply["id"] = event["id"].clone();
            writeln!(input, "{reply}").unwrap();
        }
        assert_eq!(event["seq"], events.len() as u64 + 1);
        events.push(event);
    }
    let code = child.wait().unwrap().code().unwrap();
    assert_eq!(events[0]["type"], "start", "{events:?}");
    let end = events.last().unwrap();
    assert_eq!(
        (&end["type"], &end["exit_code"]),
        (&json!("end"), &json!(code))
    );
    for (kind, most) in [("start", 1), ("plan", 1), ("end", 1)] {
        assert!(kinds(&events, kind).count() <= most, "{events:?}");
    }
    if let Some(name) = sample {
        for event in &events {
            for (key, example) in [
                ("log_path", "/example/state/cortexkit/setup/setup.log"),
                ("settings_path", "/example/config/cortexkit/subc.jsonc"),
            ] {
                if let Some(path) = event[key].as_str() {
                    recorded = recorded.replace(path, example);
                }
            }
        }
        let file = format!("{name}.jsonl");
        if let Some(folder) = std::env::var_os("CK_RECORD_SETUP_STREAM") {
            fs::write(Path::new(&folder).join(file), recorded).unwrap();
        } else {
            let samples =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/ck-setup-stream-v1");
            assert_eq!(
                recorded,
                fs::read_to_string(samples.join(&file)).unwrap(),
                "{file}"
            );
        }
    }
    (code, events)
}

fn kinds<'a>(events: &'a [Value], kind: &'a str) -> impl Iterator<Item = &'a Value> {
    events.iter().filter(move |event| event["type"] == kind)
}

/// How a stream ended and what its log says, for a test that fails.
fn story(events: &[Value]) -> String {
    let log = events[0]["log_path"].as_str().map(fs::read_to_string);
    let last = events.iter().rev().take(8).rev();
    let last: Vec<_> = last.map(Value::to_string).collect();
    format!("{}\n{log:?}", last.join("\n"))
}

/// The states of a part in the order in which they came, without repetitions.
fn states<'a>(events: &'a [Value], component: &str) -> Vec<&'a str> {
    let mut states: Vec<_> = kinds(events, "part")
        .filter(|event| event["component"] == component)
        .map(|event| event["state"].as_str().unwrap())
        .collect();
    states.dedup();
    states
}

/// Agree to the plan and leave everything else.
fn agree(question: &Value) -> Value {
    json!({"choice": (question["kind"] == "confirm_plan").then_some(0)})
}

fn row<'a>(events: &'a [Value], component: &str) -> &'a Value {
    kinds(events, "plan").next().unwrap()["parts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["component"] == component)
        .unwrap_or_else(|| panic!("no {component} in {events:?}"))
}

#[test]
fn setup_without_a_terminal_updates_an_old_vault_first_and_goes_on() {
    let old = Old::new("old-unattended");
    let output = old.command(&["setup"]).output().unwrap();
    let shown = shown(&output);
    assert_exit(&output, 0);
    assert!(shown.starts_with(PAGE), "{shown}");
    let updated = shown.find("upgraded ck-auth 0.4.0 → 0.8.0").unwrap();
    assert!(!shown.contains("undo"), "{shown}");
    assert!(
        shown.find("CortexKit setup\n").unwrap() > updated,
        "{shown}"
    );
    assert_eq!(old.vault_version(), VAULT_VERSION);

    // Now nothing is in the way, and setup doesn't talk about an update.
    let again = old.command(&["setup"]).output().unwrap();
    assert_exit(&again, 0);
    assert!(!text(&again.stdout).contains("updates"), "{again:?}");
}

#[test]
fn setup_leaves_an_older_service_alone_when_nothing_needs_a_newer_one() {
    let old = Old::with_release("old-harmless", |document, _| {
        let core = &mut document["components"]["core"];
        core["version"] = json!("0.17.10");
        core["release"] = json!("subc-core-v0.17.10");
    });
    fs::write(old.auth(), vault(VAULT_VERSION)).unwrap();
    let output = old.command(&["setup"]).output().unwrap();
    let shown = shown(&output);
    assert_exit(&output, 0);
    assert!(shown.starts_with("CortexKit setup\n"), "{shown}");
    assert!(!old.root().join("updates").exists(), "an update ran");
}

#[test]
fn setup_never_updates_a_vault_that_it_did_not_install() {
    let old = Old::new("old-foreign");
    old.edit_manifest(|rows| {
        rows.retain(|row| Path::new(row["path"].as_str().unwrap()) != old.auth());
    });
    let before = installation(&old);
    let output = old.command(&["setup"]).output().unwrap();
    let shown = shown(&output);
    assert_exit(&output, 1);
    assert!(shown.contains("ck setup did not install"), "{shown}");
    assert!(!shown.contains("first, then goes on"), "{shown}");
    assert_eq!(old.vault_version(), OLD_VAULT);
    assert_unchanged(&old, &before);
}

#[test]
fn setup_ends_with_the_reason_of_an_update_that_failed() {
    let old = Old::with_release("old-failed", |_, assets| {
        assets.remove("/auth.zip").unwrap();
    });
    let before = fs::read(old.auth()).unwrap();
    let output = old.command(&["setup"]).output().unwrap();
    let shown = shown(&output);
    assert_ne!(output.status.code(), Some(0), "{shown}");
    let reason = shown.find("ck-auth").expect("the update says why");
    assert!(shown.trim_end().ends_with(RUN_AGAIN), "{shown}");
    assert!(reason < shown.find(RUN_AGAIN).unwrap(), "{shown}");
    assert!(!shown.contains("CortexKit setup\n"), "{shown}");
    assert_eq!(fs::read(old.auth()).unwrap(), before);

    let (code, events) = stream(
        old.command(&["setup", "--stream"]),
        agree,
        Some("update-first-failed"),
    );
    assert_eq!(code, 1, "{}", story(&events));
    let error = kinds(&events, "error").next().unwrap();
    assert_eq!(error["code"], "download_failed");
    assert_eq!(error["retry"], true);
    // The error says it, so nothing says it again.
    assert!(error["sentence"]
        .as_str()
        .unwrap()
        .contains("nothing was changed"));
    assert_eq!(kinds(&events, "notice").count(), 0);
    assert_eq!(states(&events, "core"), [""; 0], "setup began");
    assert_eq!(old.vault_version(), OLD_VAULT);
}

#[test]
fn setup_dry_run_says_that_an_update_comes_first_and_changes_nothing() {
    let old = Old::new("old-dry-run");
    let before = installation(&old);
    let output = old.command(&["setup", "--dry-run"]).output().unwrap();
    let shown = shown(&output);
    assert_exit(&output, 0);
    assert!(shown.starts_with(PREVIEW), "{shown}");
    assert!(
        shown
            .lines()
            .any(|line| line.contains("Credential Vault")
                && line.contains("would update 0.4.0 → 0.8.0")),
        "{shown}"
    );
    let (code, events) = stream(
        old.command(&["setup", "--stream", "--dry-run"]),
        |question| panic!("asked {question}"),
        Some("update-first-dry-run"),
    );
    assert_eq!(code, 0, "{}", story(&events));
    assert_eq!(kinds(&events, "notice").next().unwrap()["text"], PREVIEW);
    assert_eq!(row(&events, "claustrum")["action"], "update");
    assert_eq!(kinds(&events, "part").count(), 0, "{events:?}");
    assert_unchanged(&old, &before);
}

#[test]
fn setup_stream_updates_first_and_goes_on_in_the_same_stream() {
    let old = Old::new("old-stream");
    let mut asked = Vec::new();
    let (code, events) = stream(
        old.command(&["setup", "--stream"]),
        |question| {
            asked.push(question.clone());
            agree(question)
        },
        Some("update-first"),
    );
    assert_eq!(code, 0, "{}", story(&events));
    let confirmed: Vec<_> = asked
        .iter()
        .filter(|question| question["kind"] == "confirm_plan")
        .collect();
    assert_eq!(
        confirmed.len(),
        1,
        "one yes is for the whole run: {asked:?}"
    );
    assert_eq!(confirmed[0]["body"][0], PAGE);
    assert_eq!(confirmed[0]["choices"][0]["label"], "Continue");
    let vault = row(&events, "claustrum");
    assert_eq!(
        (&vault["action"], &vault["from_version"], &vault["version"]),
        (&json!("update"), &json!(OLD_VAULT), &json!(VAULT_VERSION))
    );
    assert!(vault["download_bytes"].as_u64().unwrap() > 0);
    // Only the event types that a setup without an update has as well.
    for event in &events {
        let known = [
            "start",
            "plan",
            "part",
            "question",
            "notice",
            "summary_note",
            "summary",
            "end",
        ];
        assert!(known.contains(&event["type"].as_str().unwrap()), "{event}");
    }
    assert_eq!(states(&events, "claustrum"), ["working", "done"]);
    assert_eq!(states(&events, "core").last(), Some(&"done"));
    // Every step comes once, in the form of setup's own lines, and the part ends
    // with what the update did.
    let mut said: Vec<_> = kinds(&events, "part")
        .filter(|part| part["component"] == "claustrum")
        .map(|part| part["text"].as_str().unwrap())
        .collect();
    said.dedup();
    let place = |text: &str| said.iter().position(|line| *line == text);
    assert!(
        said.iter().any(|line| line.starts_with("saving a backup")),
        "{said:?}"
    );
    assert!(place("installing").is_some(), "{said:?}");
    assert_eq!(place("Installing."), None, "{said:?}");
    assert_eq!(
        said.iter().filter(|line| **line == "installing").count(),
        1,
        "{said:?}"
    );
    assert_eq!(said.last(), Some(&"updated"), "{said:?}");
    assert_eq!(place("already current"), None, "{said:?}");
    assert_eq!(old.vault_version(), VAULT_VERSION);
}

#[test]
fn setup_stream_that_is_cancelled_updates_nothing() {
    let old = Old::new("old-stream-cancel");
    let before = installation(&old);
    let (code, events) = stream(
        old.command(&["setup", "--stream"]),
        |_| json!({"choice": 1}),
        None,
    );
    assert_eq!(code, 0, "{}", story(&events));
    assert_eq!(kinds(&events, "nothing_changed").count(), 1);
    assert_eq!(kinds(&events, "part").count(), 0);
    assert_unchanged(&old, &before);
}

#[cfg(unix)]
mod unix {
    use super::{super::vault_password::in_terminal, *};

    #[test]
    fn setup_in_a_terminal_asks_once_updates_and_shows_its_own_page() {
        let old = Old::new("old-terminal");
        let (code, shown) = in_terminal(
            &old.command(&["setup"]),
            &[
                ("2. Cancel", "1\n"),
                ("Back up before upgrading?", "\n"),
                ("Continue? [y/N]", "y\n"),
            ],
        );
        assert_eq!(code, 0, "{shown}");
        let page = shown.find("Update CortexKit first?").unwrap();
        assert!(shown[page..].replace("\r\n", " ").contains(PAGE), "{shown}");
        let updated = shown.find("upgraded ck-auth 0.4.0 → 0.8.0").unwrap();
        let setup = shown.find("CortexKit setup").unwrap();
        assert!(page < updated && updated < setup, "{shown}");
        assert_eq!(old.vault_version(), VAULT_VERSION);
    }

    #[test]
    fn setup_screen_makes_room_for_the_update_and_comes_back() {
        let old = Old::new("old-screen");
        let mut command = old.command(&["setup"]);
        command.env("TERM", "xterm-256color");
        let (code, shown) = in_terminal(
            &command,
            &[
                ("Cancel", "\r"),
                ("Back up before upgrading?", "\n"),
                ("Continue setup?", "\r"),
                ("Details:", "\r"),
            ],
        );
        assert_eq!(code, 0, "{shown}");
        assert!(shown.contains("upgraded ck-auth 0.4.0 → 0.8.0"), "{shown}");
        assert_eq!(old.vault_version(), VAULT_VERSION);
    }

    #[test]
    fn setup_in_a_terminal_that_is_cancelled_changes_nothing() {
        let old = Old::new("old-cancel");
        let before = installation(&old);
        let (code, shown) = in_terminal(&old.command(&["setup"]), &[("2. Cancel", "2\n")]);
        assert_eq!(code, 0, "{shown}");
        assert!(
            shown.contains(
                "Setup needs this update. Run `ck setup` again when you want to go on.\r\n\r\nNothing was changed."
            ),
            "{shown}"
        );
        assert!(!shown.contains("CortexKit setup"), "{shown}");
        assert_unchanged(&old, &before);
    }

    #[test]
    fn setup_with_yes_updates_in_a_terminal_without_a_question() {
        let old = Old::new("old-yes");
        let (code, shown) = in_terminal(&old.command(&["setup", "--yes"]), &[]);
        assert_eq!(code, 0, "{shown}");
        assert!(shown.replace("\r\n", " ").contains(PAGE), "{shown}");
        assert!(!shown.contains("undo"), "{shown}");
        assert_eq!(old.vault_version(), VAULT_VERSION);
    }
}

/// Only the folders of the installed service count. In another one, setup would
/// write settings that the service never reads, or begin a second installation.
#[cfg(unix)]
#[test]
fn setup_stops_when_the_terminal_names_other_folders_than_the_service_uses() {
    // An earlier version of setup didn't name the folders in the definition.
    for named in [false, true] {
        let fixture = SetupFixture::installed("ck-setup-other-folders");
        let usual = fixture.config_home.clone();
        let other = fixture.home.join("other");
        let definition = runtime_definition(&fixture.home);
        let mut used = usual.clone();
        if named {
            used = fixture.home.join("dotfiles");
            fs::create_dir_all(&used).unwrap();
            fs::rename(usual.join("cortexkit"), used.join("cortexkit")).unwrap();
            let folder = used.display();
            let (next, lines) = if cfg!(target_os = "macos") {
                (
                    "<key>RunAtLoad</key>",
                    format!("<key>AssociatedBundleIdentifiers</key><array><string>io.cortexkit.menu</string></array><key>ProcessType</key><string>Interactive</string><key>EnvironmentVariables</key><dict><key>XDG_CONFIG_HOME</key><string>{folder}</string></dict>"),
                )
            } else {
                (
                    "Restart=on-failure\n",
                    format!("Environment=\"XDG_CONFIG_HOME={folder}\"\n"),
                )
            };
            let text = fs::read_to_string(&definition).unwrap();
            assert!(text.contains(next), "{text}");
            fs::write(&definition, text.replace(next, &format!("{lines}{next}"))).unwrap();
        }
        let files = [
            used.join("cortexkit/subc.jsonc"),
            fixture.data_home.join("cortexkit/installer-manifest.json"),
            definition,
        ];
        let read = || files.each_ref().map(|path| fs::read(path).unwrap());
        let before = read();

        let archive = fixture_archive(
            fixture._root.path(),
            "ck-mc",
            "ck-mc ck-mc-alpha.22464bf2",
            0,
        );
        let index = serve_signed_index(|base| setup_index(base, Some(&archive)));
        let command = |args: &[&str]| {
            let mut command = fixture.command(&index, args);
            command.env("XDG_STATE_HOME", fixture._root.path().join("state"));
            command
        };
        let mut terminals = vec![("XDG_CONFIG_HOME", &other)];
        terminals.push(if named {
            ("XDG_CONFIG_HOME", &usual)
        } else {
            ("XDG_DATA_HOME", &other)
        });
        for (variable, folder) in terminals {
            for args in [&["setup", "mc", "--dry-run"][..], &["setup", "mc"]] {
                let output = command(args).env(variable, folder).output().unwrap();
                let shown = shown(&output);
                assert!(!output.status.success(), "{args:?}: {shown}");
                let said = shown.split_whitespace().collect::<Vec<_>>().join(" ");
                assert!(
                    said.contains(&format!("Remove {variable} from this terminal")),
                    "{args:?}: {shown}"
                );
                assert_eq!(read(), before, "{args:?}");
                assert!(!other.exists(), "{args:?}");
                assert!(!usual.join("cortexkit/subc.jsonc").exists() || !named);
            }
        }

        // Without the variable, setup finds the settings of the service.
        let output = command(&["setup", "mc", "--dry-run", "--verbose"])
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .unwrap();
        assert_exit(&output, 0);
        let place = if named { "~/dotfiles" } else { "~/.config" };
        let line = format!("would configure magic-context in {place}/cortexkit/subc.jsonc");
        let stdout = text(&output.stdout);
        assert!(stdout.contains(&line), "{stdout}");
    }
}

/// The service itself is replaced and restarted here, by a service manager that
/// only swaps the connection to another scripted service.
#[cfg(target_os = "linux")]
mod service {
    use super::*;
    use common::scripted_daemon::ScriptedDescribeDaemon;
    use subc_transport::connection_file::{write_atomic_with_local_endpoint, LocalEndpoint};

    fn build() -> Value {
        json!({
            "core_version": "0.17.10", "build_git_sha": "12".repeat(20),
            "build_lock_digest": "34".repeat(32),
        })
    }

    async fn daemon(name: &str, sha: &str, lock: &str) -> ScriptedDescribeDaemon {
        ScriptedDescribeDaemon::start(
            name,
            common::TEST_DAEMON_VER,
            json!({
                "op": "server.describe", "protocol_ver": PROTOCOL_VERSION,
                "build_git_sha": sha, "build_lock_digest": lock,
            }),
        )
        .await
    }

    struct Restarts {
        old: Old,
        connection: PathBuf,
        _previous: ScriptedDescribeDaemon,
        next: ScriptedDescribeDaemon,
        _owners: Vec<tokio::task::JoinHandle<()>>,
    }

    /// The endpoint that only the service's owner can use. It answers every
    /// request with an error, and the ones for module control with the codes in
    /// `module_control`, one after the other; the last one stays.
    /// `unknown_control_op` is what a service says that is older than this approval.
    fn serve_owner(
        daemon: &ScriptedDescribeDaemon,
        module_control: &'static [&'static str],
    ) -> tokio::task::JoinHandle<()> {
        let path = daemon.connection_file_path.with_file_name("o.sock");
        let owner = tokio::net::UnixListener::bind(&path).unwrap();
        let info = subc_transport::read_for_client(&daemon.connection_file_path).unwrap();
        write_atomic_with_local_endpoint(
            &daemon.connection_file_path,
            &info,
            Some(&LocalEndpoint::Unix { path }),
        )
        .unwrap();
        let (last, first) = module_control.split_last().unwrap();
        tokio::spawn(async move {
            let mut first = first.iter();
            while let Ok((mut stream, _)) = owner.accept().await {
                let known = subc_transport::authenticate_server(
                    &mut stream,
                    &info.key,
                    &info.daemon_id,
                    &info.daemon_ver,
                    READ_TIMEOUT,
                )
                .await;
                if known.is_err() {
                    continue;
                }
                while let Ok(Some(request)) = read_frame(&mut stream).await {
                    let body: Value = serde_json::from_slice(&request.body).unwrap();
                    let code = if body["op"] == "supervisor.authorize_module_control" {
                        first.next().unwrap_or(last)
                    } else {
                        "unknown_control_op"
                    };
                    let answer = Frame::build_with_version(
                        request.header.ver,
                        FrameType::Error,
                        Flags::new(false, Priority::Passive, false).with_daemon_origin(),
                        0,
                        0,
                        request.header.corr,
                        serde_json::to_vec(&json!({"code": code, "message": "not in this test"}))
                            .unwrap(),
                    )
                    .unwrap();
                    if write_frame(&mut stream, &answer).await.is_err() {
                        break;
                    }
                    let _ = stream.flush().await;
                }
            }
        })
    }

    impl Restarts {
        async fn new(name: &str) -> Self {
            Self::start(name, false).await
        }

        /// `declines`: the person says no to the update.
        async fn start(name: &str, declines: bool) -> Self {
            let old = old_core(name);
            let build = build();
            let text = |key: &str| build[key].as_str().unwrap().to_owned();
            let previous = daemon("old-core-before", &"ab".repeat(20), &"cd".repeat(32)).await;
            let next = daemon(
                "old-core-after",
                &text("build_git_sha"),
                &text("build_lock_digest"),
            )
            .await;
            let connection = old.fixture._root.path().join("connection.json");
            // The update connects to the new service's endpoint for its owner.
            let mut owners = vec![serve_owner(&next, &["unknown_control_op"])];
            if declines {
                // Setup asks for itself first, and then the update does.
                let answers = &["unknown_control_op", "operator_declined"];
                owners.push(serve_owner(&previous, answers));
            }
            fs::copy(&previous.connection_file_path, &connection).unwrap();
            write_executable(
                &old.fixture.tools.join("systemctl"),
                "#!/bin/sh\nif [ \"$2\" = restart ]; then exec cp \"$FIXTURE_NEW_CONNECTION\" \"$FIXTURE_CONNECTION\"; fi\nif [ \"$2\" = show ]; then echo \"FragmentPath=$XDG_CONFIG_HOME/systemd/user/cortexkit-subc.service\"; echo 'NeedDaemonReload=no'; fi\n",
            );
            Self {
                old,
                connection,
                _previous: previous,
                next,
                _owners: owners,
            }
        }

        fn command(&self, args: &[&str]) -> Command {
            let mut command = self.old.command(args);
            command
                .env("SUBC_CONNECTION_FILE", &self.connection)
                .env_remove("CK_TEST_SERVICE_WAIT_MS")
                .env("FIXTURE_CONNECTION", &self.connection)
                .env("FIXTURE_NEW_CONNECTION", &self.next.connection_file_path);
            command
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setup_updates_an_old_service_that_a_part_can_not_work_with() {
        let run = Restarts::new("old-core").await;
        let mut command = run.command(&["setup", "mc"]);
        let output = tokio::task::spawn_blocking(move || command.output().unwrap())
            .await
            .unwrap();
        let shown = shown(&output);
        assert_exit(&output, 0);
        assert!(
            shown.starts_with(
                "This computer has CortexKit 0.17.9. Setup updates it to 0.17.10 first, then goes on."
            ),
            "{shown}"
        );
        assert!(run.old.root().join("bin/ck-mc").is_file());
    }

    /// A "no" is no error, and setup doesn't go on without the update.
    #[tokio::test(flavor = "multi_thread")]
    async fn setup_stream_ends_quietly_when_the_update_is_not_approved() {
        let run = Restarts::start("old-declined", true).await;
        let service = fixture_binary_path(&run.old.root().join("bin"), "ck-subc");
        let before = fs::read(&service).unwrap();
        let command = run.command(&["setup", "mc", "--stream"]);
        let (code, events) = tokio::task::spawn_blocking(move || {
            stream(command, agree, Some("update-first-declined"))
        })
        .await
        .unwrap();
        assert_eq!(code, 0, "{}", story(&events));
        assert_eq!(kinds(&events, "error").count(), 0, "{events:?}");
        assert_eq!(kinds(&events, "nothing_changed").count(), 1, "{events:?}");
        let said: Vec<_> = kinds(&events, "notice")
            .map(|notice| notice["text"].as_str().unwrap())
            .collect();
        assert!(said.contains(&"The update wasn't approved."), "{said:?}");
        assert_eq!(states(&events, "mc"), [""; 0], "setup began");
        assert_eq!(fs::read(&service).unwrap(), before);
        assert!(!run.old.root().join("bin/ck-mc").exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setup_checklist_updates_first_and_then_adds_the_ticked_part() {
        let run = Restarts::new("old-choose").await;
        let command = run.command(&["setup", "--choose", "--stream"]);
        let (code, events, asked) = tokio::task::spawn_blocking(move || {
            let mut asked = Vec::new();
            let (code, events) = stream(
                command,
                |question| {
                    asked.push(question["kind"].as_str().unwrap().to_owned());
                    if question["kind"] != "components" {
                        return agree(question);
                    }
                    let choices = question["choices"].as_array().unwrap();
                    let ticked: Vec<_> = (0..choices.len())
                        .filter(|&at| {
                            choices[at]["ticked"] == true || choices[at]["component"] == "mc"
                        })
                        .collect();
                    json!({ "choices": ticked })
                },
                None,
            );
            (code, events, asked)
        })
        .await
        .unwrap();
        assert_eq!(code, 0, "{}", story(&events));
        assert_eq!(asked, ["components", "confirm_plan"]);
        assert_eq!(row(&events, "core")["action"], "update");
        assert_eq!(row(&events, "mc")["action"], "install");
        assert_eq!(states(&events, "mc").last(), Some(&"done"));
        assert!(run.old.root().join("bin/ck-mc").is_file());
    }

    /// The vault is current, but Magic Context needs a newer service.
    fn old_core(name: &str) -> Old {
        let mc = fixture_archive(Path::new("."), "ck-mc", "ck-mc-alpha.22464bf2", 0);
        let build = build();
        let program = format!(
            "#!/bin/sh\nif [ \"$1\" = --build-info ]; then echo '{build}'; else echo 'ck-subc 0.17.10'; fi\n"
        );
        let daemon = stored_zip(&[("ck-subc", program.as_bytes())]);
        let old = Old::with_release(name, |document, assets| {
            let base = document["components"]["claustrum"]["assets"][host_target()]["ck-auth"]
                ["url"]
                .as_str()
                .unwrap()
                .trim_end_matches("/auth.zip")
                .to_owned();
            let core = &mut document["components"]["core"];
            core["version"] = json!("0.17.10");
            core["release"] = json!("subc-core-v0.17.10");
            core["assets"][host_target()]["ck-subc"] = fixture_asset(
                format!("{base}/daemon.zip"),
                sha256_hex(&daemon),
                daemon.len() as u64,
                Some("0.17.10"),
            );
            assets.insert("/daemon.zip".into(), daemon);
            document["components"]["mc"] = index_component(
                "ck-mc-alpha.22464bf2",
                None,
                &host_target(),
                [(
                    "ck-mc",
                    fixture_asset(
                        format!("{base}/mc.zip"),
                        sha256_hex(&mc),
                        mc.len() as u64,
                        Some("ck-mc-alpha.22464bf2"),
                    ),
                )],
            );
            document["components"]["mc"]["requires_core"] = json!("0.17.10");
            assets.insert("/mc.zip".into(), mc);
        });
        fs::write(old.auth(), vault(VAULT_VERSION)).unwrap();
        let auth = old.auth();
        let index: Value = serde_json::from_slice(&old.index.body).unwrap();
        old.edit_manifest(|rows| {
            for row in rows {
                let path = PathBuf::from(row["path"].as_str().unwrap());
                if path == auth {
                    row["archive_sha256"] = index["components"]["claustrum"]["assets"]
                        [host_target()]["ck-auth"]["sha256"]
                        .clone();
                } else if path.ends_with("ck-subc") {
                    row["archive_sha256"] = json!("02".repeat(32));
                }
            }
        });
        // The scripted service has no modules, so nothing may wait for a running
        // message bus. The update adds one.
        old.edit_manifest(|rows| rows.retain(|row| row["kind"] != "bus-trust"));
        fs::remove_dir_all(old.root().join("nats")).unwrap();
        let config = old.fixture.config_home.join("cortexkit/subc.jsonc");
        let mut settings: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        let modules = settings["modules"].as_object_mut().unwrap();
        for module in ["ckbus", "nats-server"] {
            modules.remove(module).unwrap();
        }
        fs::write(&config, settings.to_string()).unwrap();
        old
    }
}
