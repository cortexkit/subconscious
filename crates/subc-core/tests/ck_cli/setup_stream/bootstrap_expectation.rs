use super::*;
use std::os::unix::fs::PermissionsExt;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const ARCHIVE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER_ARCHIVE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct AdoptedCk {
    fixture: SetupFixture,
    ck: PathBuf,
    manifest: PathBuf,
    journal: PathBuf,
    digest: String,
}

impl AdoptedCk {
    fn new(name: &str) -> Self {
        let fixture = installed(name);
        let root = fixture.data_home.join("cortexkit");
        let ck = root.join("cmd/ck");
        let temp = fixture._root.path().join("extraction-root");
        let staging = temp.join("private");
        fs::create_dir_all(&staging).unwrap();
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();
        let extracted = staging.join("ck");
        common::copy_executable(Path::new(env!("CARGO_BIN_EXE_ck-under-test")), &extracted);
        let index = serve_signed_index(|base| setup_index(base, None));
        let placed = fixture
            .command_from(
                Command::new(extracted),
                &index,
                &["__install-bootstrap", ARCHIVE, VERSION],
            )
            .env("TMPDIR", &temp)
            .output()
            .unwrap();
        assert_exit(&placed, 0);

        let mut adopt = fixture.command_from(Command::new(&ck), &index, &["setup", "--stream"]);
        adopt
            .env(
                "XDG_STATE_HOME",
                fixture._root.path().join("adoption-state"),
            )
            .env_remove("CK_BOOTSTRAP_PROFILE");
        let mut run = SetupRun::new(&mut adopt);
        run.input.take();
        run.finish(0, None);

        let manifest = root.join("installer-manifest.json");
        let journal = root.join("installer.journal");
        let digest = image_digest(&ck);
        let inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        let row = inventory["mutations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["path"] == ck.to_str().unwrap() && row["kind"] == "managed-binary")
            .expect("ordinary setup adopted the placed ck");
        assert_eq!(row["archive_sha256"], ARCHIVE);
        assert_eq!(row["sha256"], digest);
        assert_eq!(row["version"], VERSION);
        assert!(!journal.exists());
        Self {
            fixture,
            ck,
            manifest,
            journal,
            digest,
        }
    }

    fn command(&self, index: &SignedIndex, archive: &str) -> Command {
        let mut command = self.fixture.command_from(
            Command::new(&self.ck),
            index,
            &["setup", "--stream", "--expect-bootstrap-archive", archive],
        );
        command
            .env(
                "XDG_STATE_HOME",
                self.fixture._root.path().join("handoff-state"),
            )
            .env_remove("CK_BOOTSTRAP_PROFILE");
        command
    }

    fn index(&self, edit: impl FnOnce(&mut Value)) -> SignedIndex {
        serve_signed_index(|base| {
            let (mut document, assets) = self.release(base);
            edit(&mut document);
            (document, assets)
        })
    }

    fn release(&self, base: &str) -> (Value, BTreeMap<String, Vec<u8>>) {
        let (mut document, assets) = setup_index(base, None);
        let core = &mut document["components"]["core"];
        core["version"] = json!(VERSION);
        core["release"] = json!(format!("subc-core-v{VERSION}"));
        core["assets"][host_target()]["ck"] = json!({
            "url": format!("{base}/ck.zip"),
            "sha256": ARCHIVE,
            "executable_sha256": self.digest,
            "bytes": 1,
        });
        (document, assets)
    }

    fn change_archive_receipt(&self) -> Vec<u8> {
        self.change_receipt_field("archive_sha256", OTHER_ARCHIVE)
    }

    fn change_receipt_field(&self, field: &str, value: &str) -> Vec<u8> {
        let mut inventory: Value =
            serde_json::from_slice(&fs::read(&self.manifest).unwrap()).unwrap();
        let row = inventory["mutations"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|row| row["path"] == self.ck.to_str().unwrap() && row["kind"] == "managed-binary")
            .unwrap();
        row[field] = json!(value);
        let bytes = serde_json::to_vec(&inventory).unwrap();
        fs::write(&self.manifest, &bytes).unwrap();
        bytes
    }
}

fn image_digest(path: &Path) -> String {
    let mut digest = Sha256::new();
    std::io::copy(&mut fs::File::open(path).unwrap(), &mut digest).unwrap();
    format!("{:x}", digest.finalize())
}

fn assert_refusal(events: &[Value]) {
    let errors: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "error")
        .collect();
    assert_eq!(errors.len(), 1, "{events:?}");
    assert_eq!(
        errors[0]["code"], "bootstrap_release_mismatch",
        "{events:?}"
    );
    assert_eq!(errors[0]["retry"], false, "{events:?}");
}

#[test]
fn setup_stream_bootstrap_expectation_refuses_bad_argv_without_opening_setup() {
    for extra in [
        vec!["--expect-bootstrap-archive"],
        vec!["--expect-bootstrap-archive", &"A".repeat(64)],
        vec!["--expect-bootstrap-archive", &"g".repeat(64)],
        vec!["--expect-bootstrap-archive", &ARCHIVE[..63]],
        vec![
            "--expect-bootstrap-archive",
            ARCHIVE,
            "--expect-bootstrap-archive",
            ARCHIVE,
        ],
        vec!["--expect-bootstrap-archive", ARCHIVE, "--dry-run"],
        vec!["--expect-bootstrap-archive", ARCHIVE, "--choose"],
        vec![
            "--expect-bootstrap-archive",
            ARCHIVE,
            "--parent-window",
            "42",
        ],
        vec!["--expect-bootstrap-archive", ARCHIVE, "mc"],
    ] {
        let events = SetupRun::new(direct_ck_command().args(["setup", "--stream"]).args(extra))
            .finish(2, None);
        assert_eq!(events.len(), 3);
        assert_eq!(events[1]["code"], "bad_args");
        assert!(events[0]["log_path"].is_null());
    }
    let terminal = direct_ck_command()
        .args(["setup", "--expect-bootstrap-archive", ARCHIVE, "--help"])
        .output()
        .unwrap();
    assert_exit(&terminal, 2);
    assert!(terminal.stdout.is_empty());
    assert!(text(&terminal.stderr).contains("requires --stream"));
}

#[test]
fn setup_stream_bootstrap_expectation_refuses_inconsistent_releases_before_recovery() {
    let adopted = AdoptedCk::new("handoff-expectation-mismatch");
    let index = adopted.index(|_| {});
    let mut accepted = SetupRun::new(&mut adopted.command(&index, ARCHIVE));
    accepted.input.take();
    let events = accepted.finish(0, None);
    assert_eq!(events[0]["version"], VERSION);
    assert_eq!(*index.requests.lock().unwrap(), ["/index.json"]);

    let index = adopted.index(|_| {});
    let events = SetupRun::new(&mut adopted.fixture.command(
        &index,
        &["setup", "--stream", "--expect-bootstrap-archive", ARCHIVE],
    ))
    .finish(2, None);
    assert_refusal(&events);
    assert_eq!(events.len(), 3);
    assert_eq!(*index.requests.lock().unwrap(), ["/index.json"]);

    let manifest = fs::read(&adopted.manifest).unwrap();
    let profile = adopted.fixture.home.join(".profile");
    fs::write(&profile, b"# user-owned profile\n").unwrap();
    // Recovery would discard an empty journal. A refused expectation must not.
    fs::write(&adopted.journal, []).unwrap();
    for case in [
        "newer",
        "older",
        "archive",
        "release",
        "inventory",
        "running",
        "missing",
        "signature",
        "stale",
    ] {
        let mut index = adopted.index(|document| {
            let core = &mut document["components"]["core"];
            match case {
                "newer" => {
                    core["version"] = json!("9999.0.0");
                    core["release"] = json!("subc-core-v9999.0.0");
                }
                "older" => {
                    core["version"] = json!("0.0.1");
                    core["release"] = json!("subc-core-v0.0.1");
                }
                "archive" | "inventory" => {
                    core["assets"][host_target()]["ck"]["sha256"] = json!(OTHER_ARCHIVE)
                }
                "release" => core["release"] = json!("v0-invalid-tag"),
                "running" => {
                    core["assets"][host_target()]["ck"]["executable_sha256"] = json!(OTHER_ARCHIVE)
                }
                "missing" => {
                    core["assets"][host_target()]["ck"]
                        .as_object_mut()
                        .unwrap()
                        .remove("executable_sha256");
                }
                "stale" => document["generated_at_ms"] = json!(1),
                "signature" => {}
                _ => unreachable!(),
            }
        });
        if case == "signature" {
            index.public_key = base64::engine::general_purpose::STANDARD
                .encode(SigningKey::from_bytes(&[3; 32]).verifying_key());
        }
        let argument = if case == "inventory" {
            OTHER_ARCHIVE
        } else {
            ARCHIVE
        };
        let mut command = adopted.command(&index, argument);
        command
            .env("CK_BOOTSTRAP_PROFILE", &profile)
            .env("CK_BOOTSTRAP_PROFILE_KIND", "posix");
        let events = SetupRun::new(&mut command).finish(2, None);
        assert_refusal(&events);
        assert_eq!(events.len(), 3, "{case}: {events:?}");
        assert!(events[0]["log_path"].is_null(), "{case}: {events:?}");
        assert_eq!(*index.requests.lock().unwrap(), ["/index.json"], "{case}");
        assert_eq!(fs::read(&adopted.manifest).unwrap(), manifest, "{case}");
        assert_eq!(fs::read(&adopted.journal).unwrap(), b"", "{case}");
        assert_eq!(
            fs::read(&profile).unwrap(),
            b"# user-owned profile\n",
            "{case}"
        );
    }
    assert_eq!(image_digest(&adopted.ck), adopted.digest);
}

#[test]
fn setup_stream_bootstrap_expectation_refuses_stale_inventory_executable_digest() {
    assert_stale_receipt_refused(
        "handoff-expectation-receipt-digest",
        "sha256",
        OTHER_ARCHIVE,
    );
}

#[test]
fn setup_stream_bootstrap_expectation_refuses_stale_inventory_version() {
    assert_stale_receipt_refused("handoff-expectation-receipt-version", "version", "0.0.1");
}

fn assert_stale_receipt_refused(name: &str, field: &str, value: &str) {
    let adopted = AdoptedCk::new(name);
    let index = adopted.index(|_| {});
    let mut accepted = SetupRun::new(&mut adopted.command(&index, ARCHIVE));
    accepted.input.take();
    assert_eq!(accepted.finish(0, None)[0]["version"], VERSION);

    // Keep the signed index, argument and executable fixed. Only one field
    // of the adopted receipt changes; its archive digest still matches.
    let stale = adopted.change_receipt_field(field, value);
    fs::write(&adopted.journal, []).unwrap();
    fs::set_permissions(&adopted.journal, fs::Permissions::from_mode(0o600)).unwrap();
    let profile = adopted.fixture.home.join(".profile");
    let profile_bytes = b"# user-owned profile\n";
    fs::write(&profile, profile_bytes).unwrap();
    let mut command = adopted.command(&index, ARCHIVE);
    command
        .env("CK_BOOTSTRAP_PROFILE", &profile)
        .env("CK_BOOTSTRAP_PROFILE_KIND", "posix");
    let mut run = SetupRun::new(&mut command);
    run.input.take();
    let events = run.finish(2, None);
    assert_refusal(&events);
    assert_eq!(events.len(), 3);
    assert!(events[0]["log_path"].is_null());
    assert_eq!(
        *index.requests.lock().unwrap(),
        ["/index.json", "/index.json"]
    );
    assert_eq!(fs::read(&adopted.manifest).unwrap(), stale);
    assert_eq!(fs::read(&adopted.journal).unwrap(), b"");
    assert_eq!(fs::read(profile).unwrap(), profile_bytes);
    assert_eq!(image_digest(&adopted.ck), adopted.digest);
}

#[cfg(target_os = "linux")]
#[test]
fn setup_stream_bootstrap_expectation_rereads_inventory_after_waiting_for_install_lock() {
    let adopted = AdoptedCk::new("handoff-expectation-lock");
    let index = adopted.index(|_| {});
    let lock_path = adopted
        .manifest
        .with_file_name("installer.lock")
        .canonicalize()
        .unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    lock.lock().unwrap();
    let run = SetupRun::new(&mut adopted.command(&index, ARCHIVE));
    let fds = PathBuf::from(format!("/proc/{}/fd", run.child.id()));
    let deadline = std::time::Instant::now() + TIMEOUT;
    loop {
        // Opening the persistent lock cannot happen until the read-only
        // preflight passes. Holding it keeps the child out of its recheck.
        if fs::read_dir(&fds)
            .unwrap()
            .flatten()
            .any(|entry| fs::read_link(entry.path()).is_ok_and(|path| path == lock_path))
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "ck never attempted to lock the install"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!adopted.fixture._root.path().join("handoff-state").exists());
    let changed = adopted.change_archive_receipt();
    lock.unlock().unwrap();
    let events = run.finish(2, None);
    assert_refusal(&events);
    assert_eq!(events.len(), 3);
    assert!(events[0]["log_path"].is_null());
    assert_eq!(fs::read(&adopted.manifest).unwrap(), changed);
    assert!(!adopted.journal.exists());
    assert_eq!(*index.requests.lock().unwrap(), ["/index.json"]);
}

#[test]
fn setup_stream_bootstrap_expectation_keeps_one_release_through_confirmation() {
    let adopted = AdoptedCk::new("handoff-expectation-snapshot");
    let bin = adopted.fixture.data_home.join("cortexkit/bin");
    let runner = fixture_binary_path(&bin, "ck-script-runner-bun");
    fs::remove_file(&runner).unwrap();
    let (mut second, _) = adopted.release("http://127.0.0.1:1");
    second["components"]["core"]["version"] = json!("9999.0.0");
    second["components"]["core"]["release"] = json!("subc-core-v9999.0.0");
    let index = serve_signed_index_versions(
        Duration::ZERO,
        |base| {
            let (mut first, mut assets) = adopted.release(base);
            let zip = fixture_archive(
                adopted.fixture._root.path(),
                "ck-script-runner-bun",
                "ck-script-runner-bun 0.1.0 (Bun 1.4.4)",
                0,
            );
            first["components"]["core"]["assets"][host_target()]["ck-script-runner-bun"] =
                fixture_asset(
                    format!("{base}/pinned-bun.zip"),
                    sha256_hex(&zip),
                    zip.len() as u64,
                    None,
                );
            assets.insert("/pinned-bun.zip".into(), zip);
            (first, assets)
        },
        Some(second),
    );
    let mut run = SetupRun::new(&mut adopted.command(&index, ARCHIVE));
    assert_eq!(run.next()["version"], VERSION);
    let question = run.question("confirm_plan");
    run.answer(&question, Some(0));
    run.input.take();
    run.finish(0, None);
    let requests = index.requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|path| *path == "/index.json")
            .count(),
        1,
        "{requests:?}"
    );
    assert!(
        requests.iter().any(|path| path == "/pinned-bun.zip"),
        "{requests:?}"
    );
    assert!(runner.is_file());
}

/// Only a run that placed the app names it, and only in the last line.
#[test]
fn setup_stream_bootstrap_expectation_names_the_app_it_placed() {
    let adopted = AdoptedCk::new("handoff-expectation-app");
    let archive = setup_desktop_app::app_archive();
    let index = serve_signed_index(|base| {
        let (mut document, mut assets) = adopted.release(base);
        setup_desktop_app::add_app(&mut document, &mut assets, base, &archive);
        (document, assets)
    });
    let mut run = SetupRun::new(&mut adopted.command(&index, ARCHIVE));
    let question = run.question("confirm_plan");
    run.answer(&question, Some(0));
    run.input.take();
    let events = run.finish(0, Some("first-install-app-alfonso"));
    let (end, before) = events.split_last().unwrap();
    assert_eq!(end["installed_app"]["app"], setup_desktop_app::APP);
    assert_installed_app_index(end, &index);
    assert_eq!(
        end["installed_app"]["version"],
        setup_desktop_app::APP_VERSION
    );
    assert!(before.iter().all(|event| event["installed_app"].is_null()));
    let app = before
        .iter()
        .filter_map(|event| event["parts"].as_array())
        .flatten()
        .find(|part| part["component"] == setup_desktop_app::APP)
        .unwrap();
    assert_eq!(app["name"], "Alfonso");

    // Nothing was left to place, so there is nothing to name.
    let mut run = SetupRun::new(&mut adopted.command(&index, ARCHIVE));
    run.input.take();
    let events = run.finish(0, None);
    assert!(events.iter().all(|event| event["installed_app"].is_null()));
}

/// A handover opens its log after its first checks. One that fails in them, here
/// because nobody is signed in at the desktop, still has to name a log.
#[cfg(target_os = "macos")]
#[test]
fn setup_stream_bootstrap_expectation_names_the_log_of_an_early_failure() {
    let adopted = AdoptedCk::new("handoff-early-failure");
    let index = adopted.index(|_| {});
    write_executable(
        &adopted.fixture.tools.join("launchctl"),
        "#!/bin/sh\nexit 113\n",
    );
    let mut command = adopted.command(&index, ARCHIVE);
    command.env_remove("CK_TEST_SETUP_CONTROL_OK");
    let events = SetupRun::new(&mut command).finish(1, None);
    let log = events[0]["log_path"].as_str().expect("the log's path");
    let log = fs::read_to_string(log).unwrap();
    assert!(log.contains("desktop"), "{log}");
}

/// The setup that the small app starts on an existing installation. A part
/// fails first, then the app is placed, then it is already there.
#[test]
fn setup_stream_continued_first_install_records_its_samples() {
    let adopted = AdoptedCk::new("handoff-continued");
    let archive = setup_desktop_app::app_archive();
    let index = |sound: bool| {
        serve_signed_index(|base| {
            let (mut document, mut assets) = adopted.release(base);
            setup_desktop_app::add_app(&mut document, &mut assets, base, &archive);
            if !sound {
                let app = setup_desktop_app::APP;
                document["components"][app]["assets"][host_target()][app]["sha256"] =
                    json!("0".repeat(64));
            }
            (document, assets)
        })
    };
    let (failing, sound) = (index(false), index(true));
    for (index, installed, sample) in [
        (&failing, false, "continued-failed-part"),
        (&sound, true, "continued-first-install"),
        (&sound, true, "continued-app-in-place"),
    ] {
        let mut command = adopted.fixture.command_from(
            Command::new(&adopted.ck),
            index,
            &["setup", "--stream", "--continue-desktop-setup"],
        );
        command
            .env(
                "XDG_STATE_HOME",
                adopted.fixture._root.path().join("handoff-state"),
            )
            .env_remove("CK_BOOTSTRAP_PROFILE");
        let mut run = SetupRun::new(&mut command);
        let question = run.question("confirm_plan");
        run.answer(&question, Some(0));
        run.input.take();
        let events = run.finish(0, Some(sample));
        let end = events.last().unwrap();
        assert_eq!(end["installed_app"].is_object(), installed, "{sample}");
        if installed {
            assert_installed_app_index(end, index);
        }
        assert!(events[0]["log_path"].is_string(), "{sample}");
    }
}

fn assert_installed_app_index(end: &Value, index: &SignedIndex) {
    let pair = cortexkit_release_index::kept::pair_digest(&index.body, index.signature.as_bytes());
    let digest: String = pair.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(end["installed_app"]["index_pair_sha256"], digest, "{end}");
}

#[test]
fn setup_stream_bootstrap_expectation_refuses_inventory_changed_during_confirmation() {
    let adopted = AdoptedCk::new("handoff-expectation-approval-race");
    let runner = fixture_binary_path(
        &adopted.fixture.data_home.join("cortexkit/bin"),
        "ck-script-runner-bun",
    );
    fs::remove_file(&runner).unwrap();
    let index = adopted.index(|_| {});
    let mut run = SetupRun::new(&mut adopted.command(&index, ARCHIVE));
    let question = run.question("confirm_plan");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(adopted.manifest.with_file_name("installer.lock"))
        .unwrap();
    lock.try_lock()
        .expect("approval must not hold the installer lock");
    let changed = adopted.change_archive_receipt();
    lock.unlock().unwrap();
    run.answer(&question, Some(0));
    run.input.take();
    let events = run.finish(2, None);
    assert_refusal(&events);
    assert_eq!(fs::read(&adopted.manifest).unwrap(), changed);
    assert!(!adopted.journal.exists());
    assert!(!runner.exists());
    assert_eq!(*index.requests.lock().unwrap(), ["/index.json"]);
}

/// The installer leaves its transaction open for the Setup that it starts.
#[test]
fn the_installer_s_own_step_is_no_setup_that_was_cut_off() {
    for installed_before in [false, true] {
        let fixture = if installed_before {
            installed("installer-over-an-installation")
        } else {
            SetupFixture::fresh("installer-on-a-new-computer")
        };
        let temp = fixture._root.path().join("extraction-root");
        let staging = temp.join("private");
        fs::create_dir_all(&staging).unwrap();
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();
        let extracted = staging.join("ck");
        common::copy_executable(Path::new(env!("CARGO_BIN_EXE_ck-under-test")), &extracted);
        let index = serve_signed_index(|base| setup_index(base, None));
        let placed = fixture
            .command_from(
                Command::new(extracted),
                &index,
                &["__install-bootstrap", ARCHIVE, VERSION],
            )
            .env("TMPDIR", &temp)
            .output()
            .unwrap();
        assert_exit(&placed, 0);
        let root = fixture.data_home.join("cortexkit");
        assert!(root.join("installer.journal").exists());

        let args: &[&str] = if installed_before {
            &["setup", "--yes"]
        } else {
            &["setup"]
        };
        let mut setup = fixture.command_from(Command::new(root.join("cmd/ck")), &index, args);
        setup
            .env("XDG_STATE_HOME", fixture._root.path().join("state"))
            .env_remove("CK_BOOTSTRAP_PROFILE");
        let shown = if installed_before {
            let output = setup.output().unwrap();
            assert_exit(&output, 0);
            text(&output.stdout) + &text(&output.stderr)
        } else {
            // The plan is the first thing that a new computer is asked about.
            super::super::vault_password::in_terminal(&setup, &[("Continue? [y/N]", "n\n")]).1
        };
        for wrong in ["cut off", "unfinished install transaction"] {
            assert!(!shown.contains(wrong), "{shown}");
        }
        assert!(
            installed_before || !shown.contains("CortexKit is installed"),
            "{shown}"
        );
    }
}
