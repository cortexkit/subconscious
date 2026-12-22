//! Continue after a first install: what setup keeps for it, and the command
//! that checks the installed app and opens it, run as real programs.

use super::*;
use std::{
    io::{BufRead as _, BufReader, Write as _},
    process::{Child, Stdio},
};

const ARCHIVE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CORE_VERSION: &str = env!("CARGO_PKG_VERSION");
const STARTS: &str = "count-app-starts";

/// A finished install whose `ck` is the one the release list names, so it
/// accepts the setup that the small Alfonso hands over to it.
struct FirstInstall {
    fixture: SetupFixture,
    index: SignedIndex,
    archive: Vec<u8>,
    ck: PathBuf,
}

/// Kills the process it holds, so a failed test leaves nothing running.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl FirstInstall {
    fn new(name: &str) -> Self {
        let fixture = SetupFixture::installed(name);
        #[cfg(unix)]
        set_setup_managed_modes(&fixture);
        let root = fixture.data_home.join("cortexkit");
        let ck = root.join("cmd").join(platform_binary("ck"));
        fs::create_dir_all(ck.parent().unwrap()).unwrap();
        common::copy_executable(Path::new(env!("CARGO_BIN_EXE_ck-under-test")), &ck);
        let digest = sha256_hex(&fs::read(&ck).unwrap());
        let manifest_path = root.join("installer-manifest.json");
        let mut manifest: Value =
            serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        manifest["mutations"].as_array_mut().unwrap().push(json!({
            "kind": "managed-binary", "path": ck, "component": "core",
            "sha256": digest, "archive_sha256": ARCHIVE, "version": CORE_VERSION,
        }));
        fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        fs::write(fixture.home.join(STARTS), b"").unwrap();

        let main = fs::read(env!("CARGO_BIN_EXE_parked-app-fixture")).unwrap();
        let archive = app_archive_with(Some(&main));
        let index = serve_signed_index(|base| {
            let (mut document, mut assets) = setup_index(base, None);
            add_app(&mut document, &mut assets, base, &archive);
            if !cfg!(target_os = "macos") {
                document["components"][APP]["assets"][host_target()][APP]["executable_sha256"] =
                    json!(sha256_hex(&main));
            }
            let core = &mut document["components"]["core"];
            core["version"] = json!(CORE_VERSION);
            core["release"] = json!(format!("subc-core-v{CORE_VERSION}"));
            core["assets"][host_target()]["ck"] = json!({
                "url": format!("{base}/ck.zip"), "sha256": ARCHIVE,
                "executable_sha256": digest, "bytes": 1,
            });
            (document, assets)
        });
        let install = Self {
            fixture,
            index,
            archive,
            ck,
        };
        // Finish the ordinary parts, so that only the app is left to do.
        assert_exit(&install.command(&["setup"]).output().unwrap(), 0);
        install
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = self
            .fixture
            .command_from(Command::new(&self.ck), &self.index, args);
        command.env("CK_TEST_MACOS_APP_FLOOR", "1.0.0");
        command
    }

    /// The setup that a first install runs, answering its one question. With a
    /// crash point it is killed there; otherwise this returns its last line.
    fn setup(&self, crash: Option<&str>) -> Value {
        let mut command =
            self.command(&["setup", "--stream", "--expect-bootstrap-archive", ARCHIVE]);
        let marker = crash.map(|point| self.fixture._root.path().join(point));
        if let (Some(point), Some(marker)) = (crash, &marker) {
            command
                .env("CK_TEST_INSTALL_CRASH_POINT", point)
                .env("CK_TEST_INSTALL_CRASH_MARKER", marker);
        }
        let mut child = Running(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut input = child.0.stdin.take();
        let mut lines = BufReader::new(child.0.stdout.take().unwrap()).lines();
        let mut events: Vec<Value> = Vec::new();
        for line in lines.by_ref() {
            let event: Value = serde_json::from_str(&line.unwrap()).unwrap();
            if event["type"] == "question" {
                assert_eq!(event["kind"], "confirm_plan", "{events:?}");
                let answer = json!({"type": "answer", "id": event["id"], "choice": 0});
                writeln!(input.as_ref().unwrap(), "{answer}").unwrap();
                events.push(event);
                break;
            }
            events.push(event);
        }
        // Later questions, such as the recovery key, are left open.
        drop(input.take());
        let Some(marker) = marker else {
            events.extend(lines.map(|line| serde_json::from_str(&line.unwrap()).unwrap()));
            assert_eq!(child.0.wait().unwrap().code(), Some(0), "{events:?}");
            let end = events.pop().unwrap();
            assert_eq!(end["type"], "end", "{events:?}");
            assert_eq!(end["exit_code"], 0, "{events:?}");
            assert!(events.iter().all(|event| event["installed_app"].is_null()));
            return end;
        };
        // Keep reading, so a full pipe can't stop setup before the point.
        let reader = std::thread::spawn(move || lines.map_while(Result::ok).collect::<Vec<_>>());
        let deadline = std::time::Instant::now() + Duration::from_secs(300);
        while !marker.exists() {
            let ended = child.0.try_wait().unwrap();
            assert!(ended.is_none(), "setup ended before {crash:?}");
            assert!(std::time::Instant::now() < deadline, "{crash:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(child);
        reader.join().unwrap();
        fs::remove_file(marker).unwrap();
        Value::Null
    }

    fn pair(&self) -> String {
        let signature = self.index.signature.as_bytes();
        cortexkit_release_index::kept::pair_digest(&self.index.body, signature)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn kept(&self) -> PathBuf {
        let root = self.fixture.data_home.join("cortexkit");
        root.join("setup/first-app").join(self.pair())
    }

    fn assert_kept(&self) {
        assert_eq!(fs::read(self.kept().join("app.zip")).unwrap(), self.archive);
        let record: Value =
            serde_json::from_slice(&fs::read(self.kept().join("app.json")).unwrap()).unwrap();
        assert_eq!(
            record,
            json!({
                "version": APP_VERSION, "target": host_target(),
                "archive_sha256": sha256_hex(&self.archive), "index_pair_sha256": self.pair(),
                "app_path": app_folder(&self.fixture).join(programs()[0]),
            })
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
            let folder = self.kept();
            for ancestor in folder.ancestors().take(3) {
                assert_eq!(mode(ancestor.to_owned()), 0o700, "{}", ancestor.display());
            }
            assert_eq!(mode(folder.join("app.zip")), 0o600);
        }
    }

    fn assert_nothing_kept(&self) {
        let root = self.fixture.data_home.join("cortexkit");
        for name in [
            "setup/first-app",
            "setup/.first-app-removing",
            "installer.journal",
        ] {
            assert!(!root.join(name).exists(), "{name} remains");
        }
        // Setup's own logs share this folder on Windows only.
        if !cfg!(windows) {
            assert!(!root.join("setup").exists());
        }
    }

    fn continue_command(&self) -> Command {
        let command = self.command(&["app", "open", APP, "--after-setup", &self.pair(), "--json"]);
        #[cfg(target_os = "macos")]
        let command = {
            let mut command = command;
            command
                .env("CK_TEST_MACOS_OPEN", self.recorder())
                .env("CK_TEST_MACOS_APPS_UNDER", self.fixture._root.path());
            command
        };
        command
    }

    /// Instead of opening the app, write down that it would have been.
    #[cfg(target_os = "macos")]
    fn recorder(&self) -> PathBuf {
        let program = self.fixture._root.path().join("record-open");
        let bundle = app_folder(&self.fixture);
        let starts = self.fixture.home.join(STARTS);
        let script = format!(
            "#!/bin/sh\n[ \"$*\" = '{}' ] && echo started >> '{}'\n",
            bundle.display(),
            starts.display()
        );
        write_executable(&program, &script);
        program
    }

    fn starts(&self) -> usize {
        let starts = fs::read_to_string(self.fixture.home.join(STARTS)).unwrap();
        starts.lines().count()
    }
}

fn answered(output: Output) -> Value {
    let answer: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {output:?}"));
    assert_eq!(answer["schema"], "ck.app.open_after_setup/v1");
    let opened = answer["opened"].as_bool().unwrap();
    assert_eq!(output.status.code(), Some(i32::from(!opened)), "{answer}");
    if !opened {
        eprintln!("{}: {}", answer["reason"], text(&output.stderr));
    }
    answer
}

#[test]
fn first_app_is_reported_kept_and_forgotten_by_later_commands() {
    let install = FirstInstall::new("first-app-kept");
    let end = install.setup(None);
    let app = json!({
        "app": APP, "version": APP_VERSION, "index_pair_sha256": install.pair(),
    });
    assert_eq!(end["installed_app"], app);
    assert_placed(&install.fixture);
    install.assert_kept();

    // A check changes nothing; anything that may change the install forgets.
    install.command(&["upgrade", "--check"]).output().unwrap();
    install.assert_kept();
    assert_exit(&install.command(&["setup"]).output().unwrap(), 0);
    install.assert_nothing_kept();

    // An app that was already there wasn't placed by this run.
    let end = install.setup(None);
    assert!(end.get("installed_app").is_none(), "{end}");
    install.assert_nothing_kept();

    // Only a first install keeps the download. A crash in the middle of
    // forgetting it leaves nothing that Continue would use.
    let main = app_folder(&install.fixture).join(programs()[0]);
    fs::write(&main, b"damaged").unwrap();
    assert_exit(&install.command(&["setup", APP]).output().unwrap(), 0);
    assert_placed(&install.fixture);
    install.assert_nothing_kept();
    fs::write(&main, b"damaged").unwrap();
    assert_eq!(install.setup(None)["installed_app"], app);
    install.assert_kept();
    let point = "first-app-moved-aside";
    install_crashes::kill_at(
        install.command(&["setup"]),
        &install.fixture._root.path().join(point),
        point,
    );
    let answer = answered(install.continue_command().output().unwrap());
    assert_eq!(answer["reason"], "download_missing");
    assert_exit(&install.command(&["setup"]).output().unwrap(), 0);
    install.assert_nothing_kept();

    fs::write(&main, b"damaged").unwrap();
    install.setup(None);
    install.assert_kept();
    let removed = install
        .command(&["setup", "--uninstall", "--yes"])
        .env("CK_TEST_SETUP_RUNTIME_MISSING", "1")
        .output()
        .unwrap();
    assert_exit(&removed, 0);
    assert_absent(&install.fixture);
    install.assert_nothing_kept();
}

#[test]
fn first_app_is_kept_completely_or_not_at_all_after_a_crash() {
    for (point, complete) in [
        ("directory-staged", false),
        ("directory-published", true),
        ("directory-done", true),
    ] {
        let install = FirstInstall::new("first-app-crash");
        install.setup(Some(point));
        // The app has its own transaction, which had finished.
        let main = app_folder(&install.fixture).join(programs()[0]);
        assert!(main.is_file(), "{point}");
        if complete {
            install.assert_kept();
        } else {
            assert!(!install.kept().exists(), "{point}");
        }
        assert_exit(&install.command(&["setup"]).output().unwrap(), 0);
        assert_placed(&install.fixture);
        install.assert_nothing_kept();
    }
}

/// A private daemon for the systems where only the service opens the app.
#[cfg(not(target_os = "macos"))]
struct Service {
    _child: Running,
    connection: PathBuf,
}

#[cfg(not(target_os = "macos"))]
impl Service {
    fn start(install: &FirstInstall) -> Self {
        let root = install.fixture._root.path();
        // Its own settings: the fixture's modules aren't real programs.
        let config = root.join("service-config");
        fs::create_dir_all(config.join("cortexkit")).unwrap();
        fs::write(
            config.join("cortexkit/subc.jsonc"),
            json!({"version": 1, "modules": {}}).to_string(),
        )
        .unwrap();
        let runtime = root.join("run");
        fs::create_dir_all(&runtime).unwrap();
        let log = fs::File::create(root.join("service.log")).unwrap();
        // The service's socket is in the data folder, and Linux allows only
        // 107 bytes for a socket's path.
        let data_home = install.fixture.data_home.clone();
        #[cfg(unix)]
        let data_home = {
            let short = root.join("d");
            std::os::unix::fs::symlink(&data_home, &short).unwrap();
            short
        };
        let child = cortexkit_test_support::dev_command(common::ckdev_subc())
            .env("HOME", &install.fixture.home)
            .env("USERPROFILE", &install.fixture.home)
            .env("LOCALAPPDATA", &data_home)
            .env("APPDATA", install.fixture.home.join("AppData/Roaming"))
            .env("XDG_DATA_HOME", &data_home)
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("SUBC_PORT", "0")
            .env("SUBC_CGROUP_PLACEMENT", "disabled")
            .env("CK_TEST_RELEASE_INDEX_PUBKEY", &install.index.public_key)
            .env("SUBC_TEST_LINUX_APP_ENABLED", "1")
            .env("SUBC_TEST_LINUX_APP_FLOOR", "1.0.0")
            .env("SUBC_TEST_WINDOWS_APP_ENABLED", "1")
            .env("SUBC_TEST_WINDOWS_APP_FLOOR", "1.0.0")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("CK_LOG")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let service = Self {
            _child: Running(child),
            connection: runtime.join(subc_transport::CONNECTION_FILE_NAME),
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !service.connection.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "{}",
                fs::read_to_string(root.join("service.log")).unwrap()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        service
    }
}

#[test]
fn first_app_continue_opens_the_installed_app_once() {
    let install = FirstInstall::new("fa");
    install.setup(None);

    // Without the service, nothing can open the app on Windows and Linux.
    #[cfg(not(target_os = "macos"))]
    {
        let answer = answered(install.continue_command().output().unwrap());
        assert_eq!(answer["reason"], "open_failed");
        install.assert_kept();
    }
    #[cfg(not(target_os = "macos"))]
    let service = Service::start(&install);
    let command = || {
        #[cfg_attr(target_os = "macos", allow(unused_mut))]
        let mut command = install.continue_command();
        #[cfg(not(target_os = "macos"))]
        command.env("SUBC_CONNECTION_FILE", &service.connection);
        command
    };

    // One changed byte in a helper.
    let helper = app_folder(&install.fixture).join(programs()[1]);
    let intact = fs::read(&helper).unwrap();
    let mut changed = intact.clone();
    *changed.last_mut().unwrap() ^= 1;
    fs::write(&helper, changed).unwrap();
    let answer = answered(command().output().unwrap());
    assert_eq!(answer["reason"], "files_differ");
    assert_eq!(answer["files"], json!([programs()[1]]));
    fs::write(&helper, intact).unwrap();
    #[cfg(target_os = "macos")]
    refuses_by_signature_and_other_copies(&install);
    install.assert_kept();
    assert_eq!(install.starts(), 0);

    // Two at the same time. The later one finds the app open. The macOS
    // recorder only pretends to open it, so there it says to do it by hand.
    let running = [command(), command()].map(|mut command| {
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    });
    let answers = running.map(|child| answered(child.wait_with_output().unwrap()));
    let opened = answers
        .iter()
        .filter(|answer| answer["opened"] == true)
        .count();
    if cfg!(target_os = "macos") {
        assert_eq!(opened, 1, "{answers:?}");
        assert!(
            answers
                .iter()
                .any(|answer| answer["reason"] == "already_opened"),
            "{answers:?}"
        );
    } else {
        assert_eq!(opened, 2, "{answers:?}");
    }
    assert!(!install.kept().join("app.zip").exists());
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while install.starts() == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the app never started"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(install.starts(), 1);

    // An answer that got lost: the app runs and the download is gone.
    #[cfg(target_os = "macos")]
    let _app = run_app(&install, &app_folder(&install.fixture));
    assert_eq!(answered(command().output().unwrap())["opened"], true);
}

/// The app is open but its download wasn't deleted yet when `ck` stopped. The
/// same command still works and finishes the job. The macOS recorder stands in
/// for the app here, so a second opening isn't answered by a running one.
#[cfg(target_os = "macos")]
#[test]
fn first_app_continue_can_repeat_after_it_stopped_before_deleting() {
    let install = FirstInstall::new("first-app-noted");
    install.setup(None);
    let point = "first-app-noted";
    install_crashes::kill_at(
        install.continue_command(),
        &install.fixture._root.path().join(point),
        point,
    );
    assert!(install.kept().join("app.zip").is_file());
    let again = answered(install.continue_command().output().unwrap());
    assert_eq!(again["opened"], true);
    assert!(!install.kept().join("app.zip").exists());
    let last = answered(install.continue_command().output().unwrap());
    assert_eq!(last["reason"], "already_opened");
}

#[cfg(target_os = "macos")]
fn run_app(install: &FirstInstall, bundle: &Path) -> Running {
    let program = bundle.join(programs()[0]);
    let child = Command::new(program)
        .env("HOME", install.fixture._root.path())
        .spawn()
        .unwrap();
    Running(child)
}

#[cfg(target_os = "macos")]
fn refuses_by_signature_and_other_copies(install: &FirstInstall) {
    let reason = |command: &mut Command| {
        let answer = answered(command.output().unwrap());
        answer["reason"].as_str().unwrap_or("opened").to_owned()
    };
    // The rule for a released Alfonso, then a version below the lowest trusted.
    let mut released = install.continue_command();
    released.env_remove("CK_TEST_MACOS_APP_FLOOR");
    assert_eq!(reason(&mut released), "signature_rejected");
    let mut old = install.continue_command();
    old.env("CK_TEST_MACOS_APP_FLOOR", "9.0.0");
    assert_eq!(reason(&mut old), "signature_rejected");

    let other = install.fixture._root.path().join("Other/Alfonso.app");
    fs::create_dir_all(other.parent().unwrap()).unwrap();
    let copied = Command::new("/usr/bin/ditto")
        .arg(app_folder(&install.fixture))
        .arg(&other)
        .output()
        .unwrap();
    assert_exit(&copied, 0);
    let _other = run_app(install, &other);
    assert_eq!(
        reason(&mut install.continue_command()),
        "other_copy_running"
    );
}

/// The small Alfonso's own `ck` hands over to the installed one, but only to
/// the program that the kept release list names.
#[test]
fn first_app_bundled_ck_hands_over_only_to_the_listed_installed_ck() {
    let install = FirstInstall::new("first-app-handover");
    install.setup(None);
    let bundled = |pair: &str| {
        let mut command = install.fixture.command(
            &install.index,
            &[
                "app",
                "open",
                APP,
                "--after-setup",
                pair,
                "--bootstrap-desktop",
                "--json",
            ],
        );
        let probe = install.fixture._root.path().join("probe");
        fs::create_dir_all(&probe).unwrap();
        command.env("CK_HANDOFF_PROBE_DIR", probe);
        answered(command.output().unwrap())
    };
    // A refusal that only the installed `ck` can give shows that it answered.
    let archive = install.kept().join("app.zip");
    fs::write(&archive, b"changed").unwrap();
    assert_eq!(bundled(&install.pair())["reason"], "download_changed");
    assert_eq!(bundled(&"0".repeat(64))["reason"], "not_this_install");

    // Move it aside first: Linux can't write to a program that still runs.
    fs::rename(&install.ck, install.ck.with_file_name("aside")).unwrap();
    common::copy_executable(
        Path::new(env!("CARGO_BIN_EXE_setup-handoff-probe")),
        &install.ck,
    );
    assert_eq!(bundled(&install.pair())["reason"], "not_this_install");
    let started = install.fixture._root.path().join("probe/started.json");
    assert!(!started.exists());
}

#[test]
fn first_app_arguments_are_exact() {
    let pair = "a".repeat(64);
    for args in [
        vec!["app", "open", APP, "--after-setup"],
        vec!["app", "open", APP, "--after-setup", "abc"],
        vec!["app", "open", APP, "--after-setup", &"A".repeat(64)],
        vec!["app", "open", "other", "--after-setup", &pair],
        vec!["app", "open", APP, "--after-setup", &pair, "--other"],
        vec!["app", "open", APP, "--bootstrap-desktop"],
    ] {
        let output = ck_command().args(&args).output().unwrap();
        assert_exit(&output, 2);
        assert!(output.stdout.is_empty(), "{args:?}");
    }
}
