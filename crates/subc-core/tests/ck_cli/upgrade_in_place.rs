//! An update that replaces the running service without stopping it, with the
//! real `ck`, a real service that runs from the installed program, and a
//! stand-in for the service manager that writes down what it was told.

use super::{
    upgrade_run::{error_codes, until},
    upgrade_run_service::{stream, Installed, Service, CORE},
    upgrade_undo::release,
    *,
};

/// The version of the service that is updated.
const OLD: &str = "0.0.1";

/// The service program as another release of it. Its trailer replaces members of
/// its build information.
fn build(trailer: Value) -> Vec<u8> {
    let folder = TempDir::new("service-program");
    let program = folder.path().join("ck-subc");
    // Without debug information the copies are quick to hash.
    let stripped = Command::new("strip")
        .arg("-g")
        .arg("-o")
        .arg(&program)
        .arg(common::ckdev_subc_under_test())
        .output()
        .unwrap();
    assert!(stripped.status.success(), "{stripped:?}");
    let mut program = fs::read(program).unwrap();
    program.extend_from_slice(format!("\nck-test-build:{trailer}").as_bytes());
    program
}

fn old() -> Vec<u8> {
    build(json!({"core_version": OLD}))
}

fn new() -> Vec<u8> {
    build(json!({"core_version": CORE}))
}

/// A release list whose only news are the service and one tool of its release.
/// Its service program carries `program`.
fn service_release(program: &[u8]) -> SignedIndex {
    service_release_with(program, None, None)
}

/// The same with a new version of the module or of the message bus, if there is one.
fn service_release_with(program: &[u8], module: Option<&[u8]>, bus: Option<&[u8]>) -> SignedIndex {
    let archive = stored_zip(&[("ck-subc", program)]);
    let digest = sha256_hex(program);
    serve_signed_index(|base| {
        let (mut document, mut assets) = release(base, true, true);
        document["components"]["core"]["version"] = json!(CORE);
        let core = &mut document["components"]["core"]["assets"][host_target()];
        for program in ["ck", "ck-subc-mcp"] {
            core[program]["reports"] = json!(CORE);
        }
        core["ck-subc"] = fixture_asset(
            format!("{base}/daemon.zip"),
            sha256_hex(&archive),
            archive.len() as u64,
            Some(CORE),
        );
        core["ck-subc"]["executable_sha256"] = json!(digest);
        assets.insert("/daemon.zip".into(), archive);
        if let Some(bus) = bus {
            let archive = stored_zip(&[("ck-bus", bus)]);
            core["ck-bus"] = fixture_asset(
                format!("{base}/new-bus.zip"),
                sha256_hex(&archive),
                archive.len() as u64,
                None,
            );
            core["ck-bus"]["executable_sha256"] = json!(sha256_hex(bus));
            assets.insert("/new-bus.zip".into(), archive);
            // `ck` itself comes last, so the release isn't complete without it.
            let ck = format!(
                "#!/bin/sh\nexec '{}' \"$@\"\n",
                env!("CARGO_BIN_EXE_ck-under-test")
            );
            let archive = stored_zip(&[("ck", ck.as_bytes())]);
            core["ck"] = fixture_asset(
                format!("{base}/new-ck.zip"),
                sha256_hex(&archive),
                archive.len() as u64,
                Some(CORE),
            );
            assets.insert("/new-ck.zip".into(), archive);
        }
        if let Some(module) = module {
            let archive = stored_zip(&[("ck-aft", module)]);
            let mut asset = fixture_asset(
                format!("{base}/aft.zip"),
                sha256_hex(&archive),
                archive.len() as u64,
                Some("1.0.0"),
            );
            asset["executable_sha256"] = json!(sha256_hex(module));
            document["components"]["aft"] =
                index_component("v1.0.0", Some("1.0.0"), &host_target(), [("ck-aft", asset)]);
            // The format stays, so the old version can go on with the data.
            document["components"]["aft"]["stores"] = json!({"state.sqlite": 1});
            assets.insert("/aft.zip".into(), archive);
        }
        (document, assets)
    })
}

/// Keep the list of the release before, which an earlier update brought.
fn keep_old_list(service: &Service, program: &[u8]) -> PathBuf {
    let bytes = serde_json::to_vec(&json!({
        "schema": 1, "channel": "alpha", "generated_at_ms": 1,
        "components": {"core": {
            "release": "core-old", "version": OLD, "min_version": OLD,
            "assets": {host_target(): {
                "ck-subc": {
                    "url": "https://example.invalid/old.zip", "sha256": "11".repeat(32),
                    "executable_sha256": sha256_hex(program),
                },
                "ck-bus": {
                    "url": "https://example.invalid/old-bus.zip", "sha256": "33".repeat(32),
                    "executable_sha256":
                        sha256_hex(&fs::read(service.install.root.join("bin/ck-bus")).unwrap()),
                },
            }},
        }, "aft": {
            "release": "aft-old", "version": "0.1.0", "min_version": "0.1.0",
            "assets": {host_target(): {"ck-aft": {
                "url": "https://example.invalid/old-aft.zip", "sha256": "22".repeat(32),
                "executable_sha256":
                    sha256_hex(&fs::read(service.install.root.join("bin/ck-aft")).unwrap()),
            }}},
        }},
    }))
    .unwrap();
    let signature = base64::engine::general_purpose::STANDARD
        .encode(SigningKey::from_bytes(&[0x42; 32]).sign(&bytes).to_bytes());
    let lists = service.install.root.join("release-index");
    cortexkit_release_index::kept::stage_generation(&lists, &bytes, &signature).unwrap()
}

fn start(program: &[u8], module: &str) -> Service {
    let installed = Installed {
        program,
        module,
        trusts_lists: true,
        bus: false,
    };
    Service::launch("", "", Some(installed))
}

impl Service {
    fn describe(&self, index: &SignedIndex) -> Value {
        self.json(index, &["--json", "daemon"])
    }

    /// The checksum of the program that runs. A service that has just started
    /// answers before it has read its own program, so this waits for the answer.
    fn running(&self, index: &SignedIndex) -> String {
        let mut digest = String::new();
        until("the service knows its own program", || {
            let described = self.describe(index);
            digest = described["counters"]["daemon_identity"]["executable_sha256"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            !digest.is_empty()
        });
        digest
    }

    fn until_runs(&self, index: &SignedIndex, program: &[u8]) {
        let digest = sha256_hex(program);
        until("the service runs the expected program", || {
            self.running(index) == digest
        });
    }

    fn plan(&self, index: &SignedIndex) -> String {
        let review = self.json(index, &["--json", "upgrade", "--dry-run"]);
        assert_eq!(
            review["plan"]["in_place"],
            true,
            "{review}\n{}",
            self.why(index)
        );
        assert_eq!(review["plan"]["asks"], false, "{review}");
        review["plan"]["digest"].as_str().unwrap().to_owned()
    }

    /// What `ck` notes for itself while it makes a plan.
    fn why(&self, index: &SignedIndex) -> String {
        let output = self
            .command(index, &["upgrade", "--dry-run"])
            .env("CK_LOG", "debug")
            .output()
            .unwrap();
        format!("{output:?}\n{}", self.log())
    }

    /// How often the service manager was told to start the service again.
    fn restarts(&self) -> usize {
        let manager = fs::read_to_string(self.folder.join("manager")).unwrap_or_default();
        manager
            .lines()
            .filter(|line| line.split_whitespace().nth(1) == Some("restart"))
            .count()
    }

    fn events(&self) -> String {
        fs::read_to_string(self.folder.join("aft.events")).unwrap_or_default()
    }

    /// Start a request in the module that ends only when the test lets it.
    fn hold_a_request(&self) -> std::thread::JoinHandle<()> {
        let connection = self.install.fixture.connection_file.clone();
        let call = std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                let consumer =
                    subc_client_rs::SubcConsumer::connect(&connection, Default::default())
                        .await
                        .unwrap();
                // The connection ends with the hand-over. The module's own
                // record says what became of the work.
                let _ = consumer
                    .call(
                        subc_protocol::RouteTarget::ToolProvider {
                            module_id: "aft".into(),
                        },
                        subc_protocol::BindIdentity::new("chat", "update"),
                        b"original-generation payload".to_vec(),
                        subc_client_rs::CallOptions {
                            timeout: Duration::from_secs(120),
                            ..Default::default()
                        },
                    )
                    .await;
            });
        });
        until("the module works on the request", || {
            self.events().contains("entered_barrier")
        });
        call
    }
}

/// The update and its undo go through while a module works on a request, which
/// it finishes afterwards. Nobody restarts anything.
#[test]
fn an_update_and_its_undo_replace_the_running_service_and_a_running_request_goes_on() {
    let (before, after) = (old(), new());
    let service = start(&before, "e2e-carry");
    let index = service_release(&after);
    keep_old_list(&service, &before);
    let (pid, module) = (service.pid(), service.module_pid());
    let call = service.hold_a_request();

    let digest = service.plan(&index);
    let said = stream(&service, &index, &digest, "--backup");
    let all = || service.story(&said);
    assert_eq!(
        said.last().unwrap()["upgrade"]["result"],
        "updated",
        "{}",
        all()
    );
    assert!(
        !said.iter().any(|line| line["type"] == "prompt"),
        "{}",
        all()
    );
    service.assert_no_journal(&said);
    assert_eq!(service.running(&index), sha256_hex(&after), "{}", all());
    assert_eq!(service.describe(&index)["pid"], pid, "{}", all());

    let undo = service.json(&index, &["--json", "upgrade", "--undo"]);
    assert!(undo["error"].is_null(), "{undo}\n{}", service.log());
    assert_eq!(service.running(&index), sha256_hex(&before), "{undo}");
    assert_eq!(service.describe(&index)["pid"], pid, "{undo}");

    assert_eq!(service.restarts(), 0, "{}", service.log());
    assert_eq!(service.module_pid(), module);
    assert!(!service.events().contains("finished_barrier"));
    fs::write(service.folder.join("release-handler"), b"").unwrap();
    until("the module finishes the request", || {
        service.events().contains("finished_barrier")
    });
    call.join().unwrap();
}

/// The service recognises its own companions by the list of their release. They
/// stay new when a later part gets its old version back, so that list stays, too.
/// The service still recognises the part that went back, by the older list.
#[test]
fn the_new_release_list_stays_when_a_part_goes_back_and_the_new_service_stays() {
    use cortexkit_release_index::kept;

    let (before, after) = (old(), new());
    let service = start(&before, "carry");
    let old_module = fs::read(service.install.root.join("bin/ck-aft")).unwrap();
    let broken =
        b"#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'ck-aft 1.0.0'; exit 0; fi\nexit 1\n";
    let index = service_release_with(&after, Some(broken), None);
    let lists = service.install.root.join("release-index");
    let older = keep_old_list(&service, &before);
    kept::swap_current(&lists, &older).unwrap();

    let digest = service.plan(&index);
    let said = stream(&service, &index, &digest, "--no-backup");
    let all = || service.story(&said);
    assert_eq!(
        said.last().unwrap()["upgrade"]["result"],
        "partly",
        "{}",
        all()
    );
    assert_eq!(service.running(&index), sha256_hex(&after), "{}", all());
    let program = fs::read(service.install.root.join("bin/ck-aft")).unwrap();
    assert_eq!(program, old_module, "{}", all());

    let (current, pair) = kept::read_current_with_next(&lists).unwrap();
    assert_ne!(current, older, "{}", all());
    let list: Value = serde_json::from_slice(&pair.primary.bytes).unwrap();
    assert_eq!(list["components"]["core"]["version"], CORE);
    // The older list wasn't cleaned up with the part that needs it.
    kept::read_generation_with_next(&lists, &older).unwrap();
    service.until_module_runs();
    let catalog = service.json(&index, &["--json", "catalog"]);
    let module = catalog
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["module_id"] == "aft")
        .unwrap();
    assert_eq!(module["origin"], "release", "{catalog}");
}

/// The same when the part that goes back belongs to the release of the service.
#[test]
fn the_new_release_list_stays_when_a_module_of_the_services_own_release_goes_back() {
    use cortexkit_release_index::kept;

    let (before, after) = (old(), new());
    let service = Service::launch(
        "",
        "",
        Some(Installed {
            program: &before,
            module: "carry",
            trusts_lists: true,
            bus: true,
        }),
    );
    let bus = service.install.root.join("bin/ck-bus");
    let registered = service.folder.join("ckbus.registered");
    until("the message bus runs", || registered.exists());
    let old_bus = fs::read(&bus).unwrap();
    let broken =
        b"#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'ck-bus 0.3.0'; exit 0; fi\nexit 1\n";
    let index = service_release_with(&after, None, Some(broken));
    let lists = service.install.root.join("release-index");
    let older = keep_old_list(&service, &before);
    kept::swap_current(&lists, &older).unwrap();

    let digest = service.plan(&index);
    let said = stream(&service, &index, &digest, "--backup");
    let all = || service.story(&said);
    assert_eq!(
        said.last().unwrap()["upgrade"]["result"],
        "partly",
        "{}",
        all()
    );
    let core = said
        .iter()
        .find(|line| line["component"] == "core" && line["state"] == "failed")
        .unwrap_or_else(|| panic!("{}", all()));
    assert_eq!(core["causes"][0]["code"], "core_update_incomplete");
    assert_eq!(service.running(&index), sha256_hex(&after), "{}", all());
    assert_eq!(service.restarts(), 0, "{}", all());
    assert_eq!(fs::read(&bus).unwrap(), old_bus, "{}", all());

    let (current, pair) = kept::read_current_with_next(&lists).unwrap();
    assert_ne!(current, older, "{}", all());
    let list: Value = serde_json::from_slice(&pair.primary.bytes).unwrap();
    assert_eq!(list["components"]["core"]["version"], CORE);
    kept::read_generation_with_next(&lists, &older).unwrap();
    let catalog = service.json(&index, &["--json", "catalog"]);
    let bus = catalog
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["module_id"] == "ckbus")
        .unwrap();
    assert_eq!(bus["origin"], "release", "{catalog}");
}

/// The new program can't read what the old one hands over. The service refuses
/// before anything happens, and is restarted once instead.
#[test]
fn an_update_restarts_the_service_once_when_the_hand_over_is_refused() {
    let before = old();
    let after = build(json!({"core_version": CORE, "handover_versions": [99]}));
    let service = start(&before, "carry");
    let index = service_release(&after);
    let pid = service.pid();
    let digest = service.plan(&index);
    let said = stream(&service, &index, &digest, "--no-backup");
    let all = || service.story(&said);
    assert_eq!(
        said.last().unwrap()["upgrade"]["result"],
        "updated",
        "{}",
        all()
    );
    assert!(all().contains("upgrade_target_incompatible"), "{}", all());
    assert_eq!(service.restarts(), 1, "{}", all());
    assert_ne!(service.pid(), pid);
    assert_eq!(service.running(&index), sha256_hex(&after), "{}", all());
}

/// No release list is valid for the service, so it can't know the new program.
/// It is restarted, and nobody is asked.
#[test]
fn an_update_the_service_does_not_know_restarts_it() {
    let (before, after) = (old(), new());
    let installed = Installed {
        program: &before,
        module: "carry",
        trusts_lists: false,
        bus: false,
    };
    let service = Service::launch("", "", Some(installed));
    let index = service_release(&after);
    let digest = service.plan(&index);
    let said = stream(&service, &index, &digest, "--no-backup");
    let all = || service.story(&said);
    assert_eq!(
        said.last().unwrap()["upgrade"]["result"],
        "updated",
        "{}",
        all()
    );
    assert!(all().contains("upgrade_release_refused"), "{}", all());
    assert_eq!(service.restarts(), 1, "{}", all());
    assert_eq!(service.running(&index), sha256_hex(&after), "{}", all());
}

/// The computer loses power after the new program is placed and before the
/// hand-over. The next start is the new program, and the next update ends with
/// it and without anything left open.
#[test]
fn power_lost_between_placing_and_handing_over_loses_nothing() {
    let (before, after) = (old(), new());
    let service = start(&before, "carry");
    let index = service_release(&after);
    let digest = service.plan(&index);
    let marker = service.folder.join("placed");
    let mut update = service
        .command(&index, &["upgrade", "--no-backup"])
        .env("CK_TEST_NO_KEEPER", "1")
        .env("CK_TEST_INSTALL_CRASH_POINT", "service-placed")
        .env("CK_TEST_INSTALL_CRASH_MARKER", &marker)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    until("the new program is placed", || marker.exists());
    assert_eq!(service.running(&index), sha256_hex(&before));
    update.kill().unwrap();
    update.wait().unwrap();
    let kill = |pid: i32| {
        let pid = rustix::process::Pid::from_raw(pid).unwrap();
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
    };
    let module = service.module_pid().unwrap();
    kill(service.pid());
    kill(module.trim().parse().unwrap());
    fs::remove_file(service.folder.join("aft.registered")).unwrap();

    assert!(Command::new(service.folder.join("start"))
        .status()
        .unwrap()
        .success());
    service.until_module_runs();
    service.until_runs(&index, &after);
    // The update that was cut off is undone first, and then done again.
    let review = service.json(&index, &["--json", "upgrade", "--dry-run"]);
    let known = review["error"]["plan_digest"].as_str().unwrap_or(&digest);
    let said = stream(&service, &index, known, "--no-backup");
    service.assert_no_journal(&said);
    let all = || service.story(&said);
    assert!(error_codes(&said).is_empty(), "{}", all());
    assert_eq!(
        said.last().unwrap()["upgrade"]["result"],
        "updated",
        "{}",
        all()
    );
    assert_eq!(service.running(&index), sha256_hex(&after), "{}", all());
}
