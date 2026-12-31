//! The small Alfonso's `ck setup --stream --bootstrap-desktop` on a computer
//! where our installer has already been.

use super::{
    super::waiting_app::{app_lock, OpenApp},
    *,
};

const ENTRY: [&str; 3] = ["setup", "--stream", "--bootstrap-desktop"];

/// Run a setup stream, answering only the question about the plan.
fn stream(mut command: Command) -> (i32, Vec<Value>) {
    let mut child = Running(
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut input = child.0.stdin.take();
    let mut events: Vec<Value> = Vec::new();
    for line in BufReader::new(child.0.stdout.take().unwrap()).lines() {
        let event: Value = serde_json::from_str(&line.unwrap()).unwrap();
        if event["type"] == "question" && event["kind"] == "confirm_plan" {
            let answer = json!({"type": "answer", "id": event["id"], "choice": 0});
            writeln!(input.take().unwrap(), "{answer}").unwrap();
        }
        events.push(event);
    }
    let code = child.0.wait().unwrap().code().unwrap();
    // Lines about the download come first, when `ck` itself had to be fetched again.
    let first = events
        .iter()
        .position(|event| event["type"] != "download")
        .unwrap();
    events.drain(..first);
    let count = |kind| events.iter().filter(|event| event["type"] == kind).count();
    assert_eq!((count("start"), count("end")), (1, 1), "{events:?}");
    assert_eq!(events[0]["type"], "start", "{events:?}");
    let end = events.last().unwrap();
    assert_eq!(end["type"], "end", "{events:?}");
    assert_eq!(end["exit_code"], code, "{events:?}");
    (code, events)
}

/// The file that a failed setup sends its reader to.
fn kept_log(events: &[Value]) -> String {
    let path = events[0]["log_path"].as_str().unwrap_or_default();
    fs::read_to_string(path).unwrap_or_else(|error| format!("no log at {path:?}: {error}"))
}

impl FirstInstall {
    fn root(&self) -> PathBuf {
        self.fixture.data_home.join("cortexkit")
    }

    /// The small app's own `ck`, which isn't the installed one.
    fn small_app(&self) -> Command {
        let mut command = self.fixture.command(&self.index, &ENTRY);
        command
            .env("CK_TEST_MACOS_APP_FLOOR", "1.0.0")
            .env("XDG_STATE_HOME", self.state());
        command
    }

    fn state(&self) -> PathBuf {
        self.fixture._root.path().join("state")
    }

    /// Continue the setup and check what an uninterrupted one would have left.
    fn continue_setup(&self) -> Vec<Value> {
        let (code, events) = stream(self.small_app());
        assert_eq!(code, 0, "{events:?}\n{}", kept_log(&events));
        assert_eq!(
            events.last().unwrap()["installed_app"],
            json!({
                "app": APP, "version": self.version, "index_pair_sha256": self.pair(),
            }),
            "{events:?}"
        );
        let log = fs::read_to_string(events[0]["log_path"].as_str().unwrap()).unwrap();
        assert!(!log.is_empty());
        assert_placed_version(&self.fixture, self.version);
        self.assert_kept();
        assert!(!self.root().join("setup/app-next").exists());
        assert!(!self.root().join("installer.journal").exists());
        events
    }

    /// Continue in the small app gets past every check of the installed app.
    /// Without a service only macOS can open it in this test.
    fn assert_small_app_can_open(&self) {
        let mut command = self.continue_command();
        let small = self.fixture.command(&self.index, &[]);
        let mut bundled = Command::new(small.get_program());
        bundled.args(command.get_args()).arg("--bootstrap-desktop");
        for (name, value) in command.get_envs() {
            match value {
                Some(value) => bundled.env(name, value),
                None => bundled.env_remove(name),
            };
        }
        command = bundled;
        let answer = answered(command.output().unwrap());
        if cfg!(target_os = "macos") {
            assert_eq!(answer["opened"], true, "{answer}");
        } else {
            assert_eq!(answer["reason"], "open_failed", "{answer}");
        }
    }

    /// A newer release list with another version of the app.
    fn publish(&mut self, version: &'static str) {
        let main = fs::read(env!("CARGO_BIN_EXE_parked-app-fixture")).unwrap();
        self.version = version;
        self.archive = app_archive_of(version, Some(&main));
        let digest = sha256_hex(&fs::read(&self.ck).unwrap());
        self.index = index_with_ck(version, &self.archive, &digest);
    }

    /// Continue while something may use the app's files: setup ends well, says
    /// `note` and keeps the listed version for later.
    fn continue_beside_the_app(&self, note: &str) {
        let before = snapshot(&app_folder(&self.fixture));
        let (code, events) = stream(self.small_app());
        assert_eq!(code, 0, "{events:?}\n{}", kept_log(&events));
        assert!(
            events.last().unwrap()["installed_app"].is_null(),
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "summary_note" && event["text"] == note),
            "{events:?}"
        );
        let part = events
            .iter()
            .rfind(|event| event["type"] == "part" && event["component"] == APP)
            .unwrap();
        assert_eq!(
            (&part["state"], &part["text"]),
            (&json!("done"), &json!("not changed"))
        );
        assert!(
            snapshot(&app_folder(&self.fixture)) == before,
            "the app's files changed"
        );
        let waiting = self.root().join("setup/app-next");
        let waiting = fs::read_dir(waiting)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        let [waiting] = &waiting[..] else {
            panic!("{waiting:?}");
        };
        assert_eq!(fs::read(waiting.join("app.zip")).unwrap(), self.archive);
        assert!(waiting.join("app.json").is_file());
        assert!(!self.root().join("setup/first-app").exists());
        assert!(!self.root().join("installer.journal").exists());
    }

    fn downloads(&self) -> usize {
        let requests = self.index.requests.lock().unwrap();
        requests
            .iter()
            .filter(|path| *path == "/alfonso.zip")
            .count()
    }

    fn edit_manifest(&self, edit: impl FnOnce(&mut Vec<Value>)) {
        let path = self.root().join("installer-manifest.json");
        let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        edit(manifest["mutations"].as_array_mut().unwrap());
        fs::write(path, manifest.to_string()).unwrap();
    }
}

/// CortexKit came from the terminal, so everything but the app is installed.
/// The fixture's service is older than the release list and stays as it is.
#[test]
fn continued_setup_adds_the_app_to_an_installation_from_the_terminal() {
    let install = FirstInstall::new("continued-terminal");
    fs::write(install.root().join("config-store.lock"), b"").unwrap();
    assert_absent(&install.fixture);
    let before = manifest_rows(&install.fixture, "managed-binary");
    install.continue_setup();
    let after = manifest_rows(&install.fixture, "managed-binary");
    assert!(before.iter().all(|row| after.contains(row)), "{after:?}");
    install.assert_small_app_can_open();
}

/// A part needs a newer service than the installed one. The person sees the
/// update in the plan and agrees to both. This release can't be downloaded, so
/// setup ends with the reason and hasn't begun.
#[cfg(not(windows))]
#[test]
fn continued_setup_updates_an_older_service_before_it_adds_the_parts() {
    let mc = fixture_archive(Path::new("."), "ck-mc", "ck-mc-alpha.22464bf2", 0);
    let mut install = FirstInstall::new("continued-old-service");
    // Setup asks the installed service for its version.
    write_fixture_daemon(&install.root().join("bin"), "0.17.9");
    let archive = install.archive.clone();
    let digest = sha256_hex(&fs::read(&install.ck).unwrap());
    install.index = serve_signed_index(|base| {
        let (mut document, mut assets) = setup_index(base, Some(&mc));
        add_app(&mut document, &mut assets, base, &archive);
        document["components"]["mc"]["requires_core"] = json!("9000.0.0");
        let core = &mut document["components"]["core"];
        core["version"] = json!("9999.0.0");
        core["release"] = json!("subc-core-v9999.0.0");
        core["assets"][host_target()]["ck"] = json!({
            "url": format!("{base}/ck.zip"), "sha256": CK_ARCHIVE,
            "executable_sha256": digest, "bytes": 1,
        });
        (document, assets)
    });
    let (code, events) = stream(install.small_app());
    assert_ne!(code, 0, "{events:?}");
    let question = events
        .iter()
        .find(|event| event["type"] == "question")
        .unwrap_or_else(|| panic!("{events:?}"));
    assert_eq!(
        question["body"][0],
        "This computer has CortexKit 0.17.9. Setup updates it to 9999.0.0 first, then goes on."
    );
    assert!(
        events.iter().any(|event| event["type"] == "error"),
        "{events:?}"
    );
    assert!(!install.root().join("bin/ck-mc").exists());
}

/// Nothing is left to do, but the person still has to get into the app.
#[test]
fn continued_setup_names_an_app_that_is_already_in_place() {
    let install = FirstInstall::new("continued-complete");
    install.setup(None);
    let downloads = install.downloads();
    install.continue_setup();
    assert_eq!(
        install.downloads(),
        downloads,
        "the kept download is enough"
    );

    // Without the download, Continue could not check the app.
    fs::remove_file(install.kept().join("app.zip")).unwrap();
    install.continue_setup();
    assert_eq!(install.downloads(), downloads + 1);

    // An app from another release can't be compared with this list's download.
    let main = app_folder(&install.fixture).join(programs()[0]);
    install.edit_manifest(|rows| {
        let row = rows
            .iter_mut()
            .find(|row| Path::new(row["path"].as_str().unwrap()) == main)
            .unwrap();
        row["archive_sha256"] = json!("b".repeat(64));
        row["version"] = json!("0.0.1");
    });
    install.continue_setup();
    install.assert_small_app_can_open();
}

/// The list names a newer app while the person has the installed one open. It
/// stays, and the newer one waits until it is closed.
#[test]
fn continued_setup_leaves_an_open_app_and_keeps_the_listed_one_for_later() {
    let mut install = FirstInstall::new("ca-open");
    install.setup(None);
    install.publish("1.3.0");
    let ready = "Alfonso 1.3.0 is ready. It is installed as soon as you close Alfonso.";
    let open = format!("Alfonso is open, so setup didn't change it. {ready}");

    let app = OpenApp::of(&install.fixture.home);
    install.continue_beside_the_app(&open);
    // The version that waits isn't downloaded again.
    install.continue_beside_the_app(&open);
    assert_eq!(install.downloads(), 1);
    // A newer one takes its place.
    install.publish("1.4.0");
    install.continue_beside_the_app(&open.replace("1.3.0", "1.4.0"));
    app.close();

    // Nobody can tell whether the app is open.
    let lock = app_lock(&install.fixture.home);
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    install.continue_beside_the_app("Alfonso 1.4.0 is ready. CortexKit couldn't tell whether Alfonso is open, so it didn't install the new version. The next update tries again.");
    fs::remove_dir(&lock).unwrap();

    // Now setup first installs the version that waits, and Continue gets a
    // download to compare it with.
    install.continue_setup();
    install.assert_small_app_can_open();
}

/// One of the app's helper programs still runs after the app was closed.
#[test]
fn continued_setup_leaves_an_app_whose_helper_runs() {
    let mut install = FirstInstall::new("ca-helper");
    install.setup(None);
    install.publish("1.3.0");
    let program = app_folder(&install.fixture).join(programs().last().unwrap());
    let helper = Running(
        Command::new(program)
            .env("HOME", install.fixture._root.path())
            .env("USERPROFILE", install.fixture._root.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    install.continue_beside_the_app("Alfonso is open, so setup didn't change it. Alfonso 1.3.0 is ready. It is installed as soon as you close Alfonso.");
    drop(helper);
    install.continue_setup();
}

/// An older version still waits when the list has moved on. Setup installs it
/// first and then the listed one.
#[test]
fn continued_setup_ends_with_the_listed_app_when_another_version_waited() {
    let mut install = FirstInstall::new("ca-moved-on");
    install.setup(None);
    install.publish("1.3.0");
    let app = OpenApp::of(&install.fixture.home);
    install.continue_beside_the_app("Alfonso is open, so setup didn't change it. Alfonso 1.3.0 is ready. It is installed as soon as you close Alfonso.");
    app.close();
    install.publish("1.4.0");
    install.continue_setup();
    install.assert_small_app_can_open();
}

/// A broken app is repaired even while it runs. The older version that still
/// waited must not replace the repaired app later.
#[test]
fn continued_setup_repairs_an_open_app_and_forgets_the_version_that_waited() {
    let mut install = FirstInstall::new("ca-repair");
    install.setup(None);
    install.publish("1.3.0");
    let app = OpenApp::of(&install.fixture.home);
    install.continue_beside_the_app("Alfonso is open, so setup didn't change it. Alfonso 1.3.0 is ready. It is installed as soon as you close Alfonso.");
    install.publish("1.4.0");
    let helper = app_folder(&install.fixture).join(programs()[1]);
    fs::write(&helper, b"damaged").unwrap();
    install.continue_setup();
    app.close();
    assert_exit(&install.command(&["setup"]).output().unwrap(), 0);
    assert_placed_version(&install.fixture, "1.4.0");
}

/// The app is placed, and its download only half kept, when the first run is
/// killed. Its transaction is still open and ordinary setup closes it.
#[test]
fn continued_setup_finishes_after_it_was_killed_behind_the_app() {
    for point in ["directory-staged", "directory-published"] {
        let install = FirstInstall::new("continued-app");
        install.setup(Some(point));
        assert!(install.root().join("installer.journal").exists(), "{point}");
        install.continue_setup();
    }
}

/// The list moved on after the installed `ck` was placed.
#[test]
fn continued_setup_opens_the_app_with_a_ck_that_the_list_no_longer_names() {
    let mut install = FirstInstall::new("continued-newer-list");
    let archive = install.archive.clone();
    install.index = serve_signed_index(|base| {
        let (mut document, mut assets) = setup_index(base, None);
        add_app(&mut document, &mut assets, base, &archive);
        let core = &mut document["components"]["core"];
        core["version"] = json!("9999.0.0");
        core["release"] = json!("subc-core-v9999.0.0");
        core["assets"][host_target()]["ck"] = json!({
            "url": format!("{base}/ck.zip"), "sha256": "c".repeat(64),
            "executable_sha256": "d".repeat(64), "bytes": 1,
        });
        (document, assets)
    });
    let ck = fs::read(&install.ck).unwrap();
    install.continue_setup();
    assert_eq!(fs::read(&install.ck).unwrap(), ck);
    install.assert_small_app_can_open();
}

/// Killed inside a module, with other modules done and the app still missing.
/// The fixture's modules are scripts, which Windows can't start.
#[cfg(not(windows))]
#[test]
fn continued_setup_finishes_after_it_was_killed_inside_a_module() {
    let mc = fixture_archive(Path::new("."), "ck-mc", "ck-mc-alpha.22464bf2", 0);
    for point in ["file-write-ahead", "file-act"] {
        let install = FirstInstall::with_modules("continued-module", Some(&mc));
        let module = install.root().join("bin/ck-mc");
        install.edit_manifest(|rows| {
            rows.retain(|row| Path::new(row["path"].as_str().unwrap()) != module);
        });
        fs::remove_file(&module).unwrap();
        install.setup(Some(point));
        assert!(install.root().join("installer.journal").exists(), "{point}");
        assert_absent(&install.fixture);
        install.continue_setup();
        assert!(module.is_file(), "{point}");
    }
}

/// A failed part leaves an answer that leads to its cause, and trying again
/// continues once the cause is gone.
#[cfg(not(windows))]
#[test]
fn continued_setup_names_the_log_of_a_failed_part_and_works_afterwards() {
    let install = FirstInstall::new("continued-failed-part");
    let good = install.index.url.clone();
    let failing = serve_signed_index(|base| {
        let (mut document, mut assets) = setup_index(base, None);
        add_app(&mut document, &mut assets, base, &install.archive);
        document["components"][APP]["assets"][host_target()][APP]["sha256"] = json!("0".repeat(64));
        let core = &mut document["components"]["core"];
        core["version"] = json!(CORE_VERSION);
        core["release"] = json!(format!("subc-core-v{CORE_VERSION}"));
        (document, assets)
    });
    let mut command = install.small_app();
    command
        .env("CK_RELEASE_INDEX_URL", &failing.url)
        .env("CK_TEST_RELEASE_INDEX_PUBKEY", &failing.public_key);
    let (code, events) = stream(command);
    assert_eq!(code, 0, "{events:?}");
    let failed = events
        .iter()
        .find(|event| event["state"] == "failed")
        .unwrap_or_else(|| panic!("{events:?}"));
    assert_eq!(failed["component"], APP);
    let summary = events
        .iter()
        .find(|event| event["type"] == "summary")
        .unwrap();
    let path = events[0]["log_path"].as_str().unwrap();
    assert_eq!(summary["log_path"], path);
    let log = fs::read_to_string(path).unwrap();
    assert!(log.contains("digest mismatch"), "{log}");
    assert!(events.last().unwrap()["installed_app"].is_null());

    assert_eq!(install.index.url, good);
    install.continue_setup();
}

/// Another installer holds the lock longer than setup waits.
#[test]
fn continued_setup_reports_another_running_installer() {
    let install = FirstInstall::new("continued-running");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(install.root().join("installer.lock"))
        .unwrap();
    lock.lock().unwrap();
    let (code, events) = stream(install.small_app());
    lock.unlock().unwrap();
    assert_eq!(code, 2, "{events:?}");
    let error = events
        .iter()
        .find(|event| event["type"] == "error")
        .unwrap();
    assert_eq!(error["code"], "setup_running");
    assert_eq!(error["retry"], true);
    assert_absent(&install.fixture);
}

#[test]
fn continued_setup_arguments_are_exact() {
    const CONTINUE: &str = "--continue-desktop-setup";
    for extra in [
        vec![CONTINUE, CONTINUE],
        vec![CONTINUE, "--expect-bootstrap-archive", ARCHIVE],
        vec![CONTINUE, "--dry-run"],
        vec![CONTINUE, "--choose"],
        vec![CONTINUE, "--uninstall"],
        vec![CONTINUE, "mc"],
        vec!["--bootstrap-desktop", CONTINUE],
    ] {
        let mut command = ck_command();
        command.args(["setup", "--stream"]).args(&extra);
        let (code, events) = stream(command);
        assert_eq!(code, 2, "{extra:?}");
        assert_eq!(events[1]["code"], "bad_args", "{extra:?}");
    }
    let output = ck_command()
        .args(["setup", CONTINUE, "--help"])
        .output()
        .unwrap();
    assert_exit(&output, 2);
    assert!(output.stdout.is_empty());
    assert!(text(&output.stderr).contains("requires --stream"));
}
