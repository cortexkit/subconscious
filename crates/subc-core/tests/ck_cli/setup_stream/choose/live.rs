use super::*;
use common::kit::ShortRoot;

const CAPABILITIES: [&str; 2] = ["app-server/v1", "tool-display/v1"];

struct LiveDaemon {
    socket_root: ShortRoot,
    connection: PathBuf,
    child: Child,
    log: PathBuf,
    setup_logs: PathBuf,
}

impl LiveDaemon {
    fn start(fixture: &SetupFixture, index: &SignedIndex) -> Self {
        use std::os::unix::fs::PermissionsExt;

        // Keep the daemon's Unix socket within the platform's path-length limit.
        let socket_root = ShortRoot::create_short_socket_root();
        let runtime = fixture._root.path().join("runtime");
        fs::create_dir_all(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let connection = runtime.join(subc_transport::CONNECTION_FILE_NAME);
        let log = fixture._root.path().join("daemon.log");
        let output = fs::File::create(&log).unwrap();
        let child = fixture
            .command_from(
                cortexkit_test_support::dev_command(common::ckdev_subc()),
                index,
                &[],
            )
            .env("XDG_DATA_HOME", socket_root.path())
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("XDG_CONFIG_HOME", &fixture.config_home)
            .env("XDG_STATE_HOME", fixture._root.path().join("state"))
            .env("SUBC_CONNECTION_FILE", &connection)
            .env("SUBC_PORT", "0")
            .env("SUBC_CGROUP_PLACEMENT", "disabled")
            .env("TOKIO_WORKER_THREADS", "2")
            .env("CHANNEL_MODULE_ROOT", fixture._root.path())
            .env(
                "CHOOSE_CHANNEL_MODULE",
                env!("CARGO_BIN_EXE_channel-module-rs"),
            )
            .env_remove("CK_LOG")
            .stdin(Stdio::null())
            .stdout(Stdio::from(output.try_clone().unwrap()))
            .stderr(Stdio::from(output))
            .spawn()
            .unwrap();
        let mut daemon = Self {
            socket_root,
            connection,
            child,
            log,
            setup_logs: fixture._root.path().join("state/cortexkit/setup"),
        };
        let deadline = Instant::now() + TIMEOUT;
        while !daemon.connection.exists() {
            assert!(
                daemon.child.try_wait().unwrap().is_none(),
                "daemon exited: {}",
                daemon.log_text()
            );
            assert!(
                Instant::now() < deadline,
                "daemon did not start: {}",
                daemon.log_text()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        daemon
    }

    fn log_text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn command(&self, fixture: &SetupFixture, index: &SignedIndex, args: &[&str]) -> Command {
        let mut command = stream_command(fixture, index, args);
        command
            .env("SUBC_CONNECTION_FILE", &self.connection)
            .env_remove("CK_TEST_SERVICE_WAIT_MS")
            .env("CHOOSE_BUS_CLI", fixture.tools.join("ck-bus"))
            .env(
                "CHOOSE_CHANNEL_MODULE",
                env!("CARGO_BIN_EXE_channel-module-rs"),
            )
            .env_remove("CK_TEST_SETUP_CONTROL_OK")
            .env_remove("CK_TEST_SETUP_MODULES");
        command
    }

    fn modules(
        &self,
        fixture: &SetupFixture,
        index: &SignedIndex,
    ) -> BTreeMap<String, SupervisorEntry> {
        let output = self
            .command(fixture, index, &["--json", "module", "list"])
            .output()
            .unwrap();
        assert_exit(&output, 0);
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        serde_json::from_value::<Vec<SupervisorEntry>>(reply["modules"].clone())
            .unwrap()
            .into_iter()
            .map(|entry| (entry.module_id.clone(), entry))
            .collect()
    }
}

impl Drop for LiveDaemon {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("fixture daemon log:\n{}", self.log_text());
            for dir in [
                &self.setup_logs,
                &self.socket_root.join("cortexkit/run/logs"),
            ] {
                if let Ok(files) = fs::read_dir(dir) {
                    for file in files
                        .flatten()
                        .filter(|file| file.path().extension().is_some_and(|ext| ext == "log"))
                    {
                        if let Ok(log) = fs::read_to_string(file.path()) {
                            let start = log.lines().count().saturating_sub(15);
                            eprintln!(
                                "{}:\n{}",
                                file.path().display(),
                                log.lines().skip(start).collect::<Vec<_>>().join("\n")
                            );
                        }
                    }
                }
            }
        }
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        // Let the daemon reap its modules even if an assertion fails.
        let pid = rustix::process::Pid::from_raw(self.child.id().try_into().unwrap()).unwrap();
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn live_setup_fixture() -> SetupFixture {
    let fixture = installed("choose-live");
    let mut config = read_json(&settings(&fixture));
    config["storage"]["data_home"] = json!(fixture.data_home);
    config["modules"]["subc-mcp"]["registration_channel"] = json!(true);
    write_json(&settings(&fixture), &config);

    // Setup checks the vault and message bus before installing a part. Give
    // those entries live registrations without running an actual vault or bus.
    common::copy_executable(
        Path::new(env!("CARGO_BIN_EXE_vault-cli-fixture")),
        &fixture.tools.join("ck-bus"),
    );
    write_executable(
        &bin(&fixture, "ck-bus"),
        "#!/bin/sh\nif [ -n \"$SUBC_MODULE_ID\" ]; then exec \"$CHOOSE_CHANNEL_MODULE\" \"$@\"; fi\nexec \"$CHOOSE_BUS_CLI\" \"$@\"\n",
    );
    for program in [
        "ck-nats-server",
        "ck-claustrum",
        "ck-subc-mcp",
        "ck-aft",
        "ck-insula",
    ] {
        write_executable(
            &bin(&fixture, program),
            "#!/bin/sh\nexec \"$CHOOSE_CHANNEL_MODULE\" \"$@\"\n",
        );
    }
    fixture
}

fn release_index() -> SignedIndex {
    release_index_with_cingulate(None)
}

fn release_index_with_cingulate(cingulate: Option<&[u8]>) -> SignedIndex {
    let program = fs::read(env!("CARGO_BIN_EXE_channel-module-rs")).unwrap();
    serve_signed_index(|base| {
        let (mut index, mut assets) = setup_index(base, None);
        for (part, name) in [("occipital", "ck-occipital"), ("cingulate", "ck-cingulate")] {
            let payload = if part == "cingulate" {
                cingulate.unwrap_or(&program)
            } else {
                &program
            };
            let archive = stored_zip(&[(name, payload)]);
            let path = format!("/{name}.zip");
            let asset = fixture_asset(
                format!("{base}{path}"),
                sha256_hex(&archive),
                archive.len() as u64,
                Some("1.0.0"),
            );
            assets.insert(path, archive);
            index["components"][part] =
                index_component("v1.0.0", Some("1.0.0"), &host_target(), [(name, asset)]);
        }
        (index, assets)
    })
}

#[test]
fn setup_keeps_a_part_that_exits_before_hello_and_checks_it_again() {
    let fixture = live_setup_fixture();
    let crash = fixture._root.path().join("cingulate.exit-before-hello");
    fs::write(&crash, []).unwrap();
    let index = release_index();
    let daemon = LiveDaemon::start(&fixture, &index);
    wait_for_live_modules(
        &daemon,
        &fixture,
        &index,
        &["claustrum", "ckbus", "nats-server"],
    );

    let run = begin_change(
        &daemon,
        &fixture,
        &index,
        &["cingulate", "occipital"],
        &[],
        None,
    );
    let began = Instant::now();
    let events = run.finish(0, None);
    assert!(began.elapsed() < Duration::from_secs(60));
    assert_eq!(
        fs::read(bin(&fixture, "ck-cingulate")).unwrap(),
        fs::read(env!("CARGO_BIN_EXE_channel-module-rs")).unwrap(),
    );
    assert_occipital_config(&fixture, true);
    assert!(part_done(&events, "occipital"));
    let part = events
        .iter()
        .find(|row| {
            row["type"] == "part" && row["component"] == "cingulate" && row["state"] == "done"
        })
        .unwrap();
    assert_eq!(part["running"], false);
    assert_eq!(part["text"], "installed");
    let sentence = part["sentence"].as_str().unwrap();
    assert!(
        sentence.starts_with("Approvals isn't running. "),
        "{sentence}"
    );
    assert!(events
        .iter()
        .any(|row| row["type"] == "summary_note" && row["text"] == sentence));
    assert_eq!(
        events.last().unwrap()["installed_with_problems"],
        json!([
            {"component": "cingulate", "running": false, "sentence": sentence}
        ])
    );

    let checked = daemon
        .command(&fixture, &index, &["setup", "cingulate"])
        .output()
        .unwrap();
    assert_exit(&checked, 0);
    let terminal = text(&checked.stdout);
    assert!(terminal.contains(sentence), "{terminal}");
    // The targeted check also includes the locked parts. The fixture has no
    // Connected Devices module, so the service row is already limited.
    assert!(
        terminal.contains("2 of 4 parts are installed and healthy"),
        "{terminal}"
    );

    fs::remove_file(crash).unwrap();
    let restarted = daemon
        .command(&fixture, &index, &["module", "restart", "cingulate"])
        .output()
        .unwrap();
    assert_exit(&restarted, 0);
    wait_for_live_modules(&daemon, &fixture, &index, &["cingulate"]);
    let checked = daemon
        .command(&fixture, &index, &["setup", "cingulate"])
        .output()
        .unwrap();
    assert_exit(&checked, 0);
    assert!(!text(&checked.stdout).contains("isn't running."));
}

#[test]
fn setup_rolls_back_a_part_whose_program_fails_acceptance() {
    let fixture = live_setup_fixture();
    let index = release_index_with_cingulate(Some(b"#!/bin/sh\necho 'ck-cingulate 99.0.0'\n"));
    let daemon = LiveDaemon::start(&fixture, &index);
    wait_for_live_modules(
        &daemon,
        &fixture,
        &index,
        &["claustrum", "ckbus", "nats-server"],
    );

    let events = begin_change(
        &daemon,
        &fixture,
        &index,
        &["cingulate", "occipital"],
        &[],
        None,
    )
    .finish(0, None);
    assert!(events.iter().any(|row| row["type"] == "part"
        && row["component"] == "cingulate"
        && row["state"] == "failed"));
    assert!(!bin(&fixture, "ck-cingulate").exists());
    assert!(read_json(&settings(&fixture))["modules"]["cingulate"].is_null());
    assert_eq!(
        events.last().unwrap()["failed_parts"][0]["component"],
        "cingulate"
    );
    assert_occipital_config(&fixture, true);
}

fn begin_change(
    daemon: &LiveDaemon,
    fixture: &SetupFixture,
    index: &SignedIndex,
    add: &[&str],
    remove: &[&str],
    crash_marker: Option<&Path>,
) -> SetupRun {
    let mut command = daemon.command(fixture, index, &["setup", "--stream", "--choose"]);
    if let Some(marker) = crash_marker {
        command
            .env("CK_TEST_INSTALL_CRASH_POINT", "removal-rescanned")
            .env("CK_TEST_INSTALL_CRASH_MARKER", marker);
    }
    let mut run = SetupRun::new(&mut command);
    let question = run.question("components");
    answer(&mut run, &question, Some(chosen(&question, add, remove)));
    let plan = run.event("plan");
    let mut changes = plan_changes(&plan);
    changes.sort_unstable();
    let mut expected = add
        .iter()
        .map(|&name| (name, "install"))
        .chain(remove.iter().map(|&name| (name, "remove")))
        .collect::<Vec<_>>();
    expected.sort_unstable();
    assert_eq!(changes, expected);
    confirm(&mut run, !remove.is_empty());
    run
}

fn assert_occipital_config(fixture: &SetupFixture, installed: bool) {
    let (_, config) = subc_jsonc::read_document(&settings(fixture)).unwrap();
    let entry = config["modules"].get("occipital");
    if installed {
        let entry = entry.unwrap();
        assert_eq!(entry["reserved"], true);
        assert_eq!(entry["registration_channel"], true);
    } else {
        assert!(entry.is_none());
    }
    let owner = json!("occipital");
    for capability in CAPABILITIES {
        assert_eq!(
            config["reserved_capabilities"].get(capability),
            installed.then_some(&owner)
        );
    }
    assert_eq!(bin(fixture, "ck-occipital").is_file(), installed);
}

fn wait_for_live_modules(
    daemon: &LiveDaemon,
    fixture: &SetupFixture,
    index: &SignedIndex,
    ids: &[&str],
) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let modules = daemon.modules(fixture, index);
        if ids.iter().all(|id| {
            modules
                .get(*id)
                .is_some_and(|entry| entry.live && entry.protocol == ModuleProtocol::Subc)
        }) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{ids:?} did not register: {modules:?}\n{}",
            daemon.log_text()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Undo restores the previous running state, including a manual stop. A
/// committed removal ends that stop intent: re-adding starts a fresh install.
#[test]
fn live_daemon_removes_and_readds_reserved_occipital() {
    let fixture = live_setup_fixture();
    let index = release_index();
    let daemon = LiveDaemon::start(&fixture, &index);
    wait_for_live_modules(
        &daemon,
        &fixture,
        &index,
        &["claustrum", "ckbus", "nats-server"],
    );

    begin_change(
        &daemon,
        &fixture,
        &index,
        &["cingulate", "occipital"],
        &[],
        None,
    )
    .finish(0, None);
    wait_for_live_modules(&daemon, &fixture, &index, &["occipital", "cingulate"]);
    assert_occipital_config(&fixture, true);

    let store = fixture.data_home.join("cortexkit/occipital/store.db");
    fs::create_dir_all(store.parent().unwrap()).unwrap();
    rusqlite::Connection::open(&store)
        .unwrap()
        .execute_batch(
            "CREATE TABLE fixture (chat TEXT); INSERT INTO fixture VALUES ('kept chat');",
        )
        .unwrap();
    let stored_chat = fs::read(&store).unwrap();
    let assert_removed = || {
        let modules = daemon.modules(&fixture, &index);
        assert!(!modules.contains_key("occipital"));
        assert!(modules["cingulate"].live);
        assert_occipital_config(&fixture, false);
        assert_eq!(fs::read(&store).unwrap(), stored_chat);
    };

    for initially_stopped in [false, true] {
        if initially_stopped {
            let output = daemon
                .command(&fixture, &index, &["module", "stop", "occipital"])
                .output()
                .unwrap();
            assert_exit(&output, 0);
            let stopped = &daemon.modules(&fixture, &index)["occipital"];
            assert!(!stopped.enabled && !stopped.live);

            // Hold the CLI after the daemon has retired the module, so the
            // next run has to restore supervision as well as restore the files.
            let marker = fixture._root.path().join("removal-rescanned");
            let mut run = begin_change(
                &daemon,
                &fixture,
                &index,
                &[],
                &["occipital"],
                Some(&marker),
            );
            let deadline = Instant::now() + TIMEOUT;
            while !marker.is_file() {
                if run.child.try_wait().unwrap().is_some() {
                    run.finish(0, None);
                    panic!("removal finished before the crash hook");
                }
                assert!(
                    Instant::now() < deadline,
                    "removal did not reach the crash hook"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_removed();
            run.child.kill().unwrap();
            assert!(!run.child.wait().unwrap().success());
            drop(run);

            let mut recover = SetupRun::new(&mut daemon.command(
                &fixture,
                &index,
                &["setup", "--stream", "--choose"],
            ));
            let question = recover.question("components");
            assert_eq!(
                rows(&question)[row_index(&question, "occipital")]["installed"],
                true
            );
            answer(&mut recover, &question, None);
            recover.finish(0, None);
            let restored = &daemon.modules(&fixture, &index)["occipital"];
            assert!(
                !restored.enabled && !restored.live,
                "undo restarted Occipital: {restored:?}"
            );
            assert_occipital_config(&fixture, true);
        }

        let removed =
            begin_change(&daemon, &fixture, &index, &[], &["occipital"], None).finish(0, None);
        assert!(part_done(&removed, "occipital"));
        assert_removed();

        let readded =
            begin_change(&daemon, &fixture, &index, &["occipital"], &[], None).finish(0, None);
        assert!(part_done(&readded, "occipital"));
        wait_for_live_modules(&daemon, &fixture, &index, &["occipital", "cingulate"]);
        assert_occipital_config(&fixture, true);
        assert_eq!(fs::read(&store).unwrap(), stored_chat);
    }
}
