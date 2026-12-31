//! An update that restarts the real service, on a computer that asks "Verify
//! it's you" before a module stops. A stand-in for the service manager really
//! ends the service and starts it again.

use super::{
    upgrade_run::{assert_texts_are_for_people, error_codes, lines, phases, types, Install},
    upgrade_undo::release,
    *,
};
use common::kit::ShortRoot;
use rusqlite::Connection;
use std::process::Stdio;

/// The service of an install, run from the program that the tests build.
pub(super) struct Service {
    pub(super) folder: ShortRoot,
    pub(super) install: Install,
    /// How long an update waits for a module that it started.
    module_wait_ms: std::cell::Cell<u32>,
}

/// A service that runs from the installed program, as on a person's computer.
pub(super) struct Installed<'a> {
    pub(super) program: &'a [u8],
    /// How its module behaves; see the module fixture.
    pub(super) module: &'a str,
    /// Whether it accepts the signature of the release lists that `ck` keeps.
    pub(super) trusts_lists: bool,
    /// Whether it also runs the message bus, a module of its own release.
    pub(super) bus: bool,
}

/// The version that the new service reports. `ck` and `ck-subc-mcp` belong to
/// the same release component, so the release list names it for them too.
pub(super) const CORE: &str = env!("CARGO_PKG_VERSION");
const OLD_MODULE: &[u8] = b"\nck-test-release:old";
const NEW_MODULE: &[u8] = b"\nck-test-release:new";

/// A module program. Its trailer tells its versions apart.
fn module(trailer: &[u8]) -> Vec<u8> {
    let mut image = fs::read(env!("CARGO_BIN_EXE_channel-module-rs")).unwrap();
    image.extend_from_slice(trailer);
    image
}

impl Service {
    /// `first` and `second` are the person's answers before and after the
    /// service has restarted.
    fn start(first: &str, second: &str) -> Self {
        Self::launch(first, second, None)
    }

    pub(super) fn launch(first: &str, second: &str, installed: Option<Installed<'_>>) -> Self {
        let confirm = installed.is_none();
        Self::launch_with_confirmation(first, second, installed, confirm)
    }

    fn launch_with_confirmation(
        first: &str,
        second: &str,
        installed: Option<Installed<'_>>,
        confirm: bool,
    ) -> Self {
        let build = Command::new(common::ckdev_subc_under_test())
            .arg("--build-info")
            .output()
            .unwrap();
        let build: Value = serde_json::from_slice(&build.stdout).unwrap();
        assert!(
            build["build_git_sha"].is_string(),
            "An update proves that the new service runs by the commit it was built from, and a \
             build with uncommitted changes names none. Commit, then run this test again: {build}"
        );
        let mut install = Install::new();
        let folder = ShortRoot::create_short_socket_root();
        // The service publishes it only in a folder that is private to it.
        install.fixture.connection_file = folder.join("runtime/subc-connection.json");
        let home = &install.fixture.home;
        SetupFixture::write_runtime_definition_at(home, &install.root, false);
        write_program(&install.root.join("bin/ck-aft"), &module(OLD_MODULE));
        record_module(&install.root);
        let config = home.join(".config/cortexkit");
        let (_, mut settings) = subc_jsonc::read_document(&config.join("subc.jsonc")).unwrap();
        settings["version"] = json!(1);
        settings["modules"]["aft"] = json!({
            "program": install.root.join("bin/ck-aft"),
            "registration_channel": true,
            "reserved": installed.is_some(),
            "restart": {"max_restarts": 0},
            "drain_timeout_ms": 900,
            "env": {
                "CHANNEL_MODULE_ROOT": folder.path(),
                "CHANNEL_MODULE_UPGRADE_FIXTURE":
                    installed.as_ref().map_or("plain", |installed| installed.module),
            },
        });
        if installed.as_ref().is_some_and(|installed| installed.bus) {
            let program = install.root.join("bin/ck-bus");
            write_program(&program, &module(b"\nck-test-release:old-bus"));
            let mut bus = settings["modules"]["aft"].clone();
            bus["program"] = json!(program);
            settings["modules"]["ckbus"] = bus;
        }
        fs::write(config.join("subc.jsonc"), settings.to_string()).unwrap();
        fs::write(
            config.join("daemon.jsonc"),
            json!({"confirm_module_control": confirm}).to_string(),
        )
        .unwrap();
        fs::write(folder.join("answers"), first).unwrap();
        fs::write(folder.join("answers.next"), second).unwrap();
        let own_data = installed.is_none().then_some("data");
        for name in own_data.into_iter().chain(["runtime", "tools"]) {
            subc_os::create_private_directory_exclusive(&folder.join(name)).unwrap();
        }
        let (program, port) = match &installed {
            None => (common::ckdev_subc_under_test(), 0),
            Some(installed) => {
                let program = install.root.join("bin/ck-subc");
                write_program(&program, installed.program);
                // Exactly what this version of `ck` writes. The service has to
                // be restarted for anything else.
                let unit = format!(
                    "[Unit]\nDescription=CortexKit subconscious daemon\n\n[Service]\n\
                     ExecStart=\"{}\" --config-store-root \"{}\"\nRestart=on-failure\n\
                     Delegate=yes\nDelegateSubgroup=daemon\nKillMode=mixed\n\
                     TimeoutStopSec=35\n\n[Install]\nWantedBy=default.target\n",
                    program.display(),
                    install.root.join("config-store").display(),
                );
                fs::write(runtime_definition(home), unit).unwrap();
                // As on a person's computer, the service keeps its data in the
                // folder of the installation. The path has to be short for
                // its socket.
                let data = install.root.parent().unwrap();
                std::os::unix::fs::symlink(data, folder.join("data")).unwrap();
                let port = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
                (program, port.local_addr().unwrap().port())
            }
        };
        let trusted = installed.as_ref().is_none_or(|it| it.trusts_lists);
        let signer = if trusted { 0x42 } else { 0x43 };
        let key = base64::engine::general_purpose::STANDARD
            .encode(SigningKey::from_bytes(&[signer; 32]).verifying_key());
        let short = folder.path().display();
        let connection = install.fixture.connection_file.display();
        write_executable(
            &folder.join("start"),
            &format!(
                "#!/bin/sh
cd /
rm -f '{connection}'
setsid env -i PATH=/usr/bin:/bin HOME='{home}' \
XDG_CONFIG_HOME='{home}/.config' XDG_DATA_HOME='{short}/data' XDG_RUNTIME_DIR='{short}/runtime' \
SUBC_CONNECTION_FILE='{connection}' SUBC_PORT={port} CK_TEST_RELEASE_INDEX_PUBKEY='{key}' SUBC_CGROUP_PLACEMENT=disabled \
SUBC_TEST_CONFIG_GATE=1 SUBC_TEST_OPERATOR_SCRIPT='{short}/answers' \
'{program}' --config-store-root '{short}/authority' </dev/null >>'{short}/service.log' 2>&1 &
echo $! > '{short}/pid'
",
                home = home.display(),
                program = program.display(),
            ),
        );
        // The run file is copied when the service is told to stop, so a test can
        // see what the app knew by then.
        write_executable(
            &folder.join("tools/systemctl"),
            &format!(
                "#!/bin/sh
echo \"$*\" >> '{short}/manager'
case \"$2\" in
  show) echo \"FragmentPath={definition}\"; echo 'NeedDaemonReload=no' ;;
  is-enabled) echo enabled ;;
  is-active)
    if grep -q '^State:.[^Z]' \"/proc/$(cat '{short}/pid')/status\"; then echo active
    else echo inactive; exit 3; fi ;;
  stop)
    old=$(cat '{short}/pid')
    kill -TERM \"$old\"
    while [ -d \"/proc/$old\" ] && ! grep -q '^State:.Z' \"/proc/$old/status\"; do sleep 0.05; done ;;
  start) '{short}/start' ;;
  restart)
    cat '{updates}'/*.jsonl > '{short}/at-restart'
    old=$(cat '{short}/pid')
    kill -TERM \"$old\"
    while [ -d \"/proc/$old\" ] && ! grep -q '^State:.Z' \"/proc/$old/status\"; do sleep 0.05; done
    mv '{short}/answers.next' '{short}/answers'
    '{short}/start' ;;
esac
",
                definition = runtime_definition(home).display(),
                updates = install.root.join("updates").display(),
            ),
        );
        let service = Self {
            folder,
            install,
            // A module that doesn't start never gets ready.
            module_wait_ms: 15_000.into(),
        };
        assert!(Command::new(service.folder.join("start"))
            .status()
            .unwrap()
            .success());
        service.until_module_runs();
        service
    }

    pub(super) fn command(&self, index: &SignedIndex, args: &[&str]) -> Command {
        let mut command = self.install.command(index, args);
        let path = std::env::join_paths(
            std::iter::once(self.folder.join("tools"))
                .chain(std::env::split_paths(&system_path_only())),
        )
        .unwrap();
        command
            .env("PATH", path)
            .env("CK_TEST_CK_VERSION", CORE)
            .env(
                "CK_TEST_MODULE_RESTART_WAIT_MS",
                self.module_wait_ms.get().to_string(),
            )
            .env_remove("CK_TEST_SERVICE_WAIT_MS")
            .env("CK_TEST_SUBC_MCP_VERSION", CORE)
            .env_remove("CK_TEST_SETUP_MODULES");
        command
    }

    pub(super) fn json(&self, index: &SignedIndex, args: &[&str]) -> Value {
        let output = self.command(index, args).output().unwrap();
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("{error}: {output:?}\n{}", self.log()))
    }

    pub(super) fn pid(&self) -> i32 {
        let text = fs::read_to_string(self.folder.join("pid")).unwrap();
        text.trim().parse().unwrap()
    }

    pub(super) fn module_pid(&self) -> Option<String> {
        fs::read_to_string(self.folder.join("aft.registered")).ok()
    }

    pub(super) fn until_module_runs(&self) {
        // The service publishes its connection file after it has begun to start
        // its modules.
        let connection = &self.install.fixture.connection_file;
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !(connection.exists() && self.module_pid().is_some()) {
            assert!(
                std::time::Instant::now() < deadline,
                "connection file: {}, module: {:?}\n{}",
                connection.exists(),
                self.module_pid(),
                self.log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub(super) fn log(&self) -> String {
        let read = |name: &str| fs::read_to_string(self.folder.join(name)).unwrap_or_default();
        // `ck` asks for the state again and again.
        let manager = read("manager");
        let manager: Vec<_> = manager
            .lines()
            .filter(|line| !line.contains(" is-"))
            .collect();
        let mut log = format!("{}\n{}", manager.join("\n"), read("service.log"));
        let mut folders = vec![self.folder.join("data/cortexkit/run/logs")];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
                if entry.path().is_dir() {
                    folders.push(entry.path());
                } else {
                    log += &fs::read_to_string(entry.path()).unwrap_or_default();
                }
            }
        }
        log
    }

    /// The run is over: this version of the module is installed and runs, and
    /// nothing is left to recover.
    fn assert_module(&self, trailer: &[u8], said: &[Value]) {
        self.assert_no_journal(said);
        let program = self.install.root.join("bin/ck-aft");
        assert!(
            fs::read(&program).unwrap().ends_with(trailer),
            "another version is installed\n{}",
            self.story(said)
        );
        let pid = self.module_pid().unwrap();
        let running = fs::read(format!("/proc/{}/exe", pid.trim())).unwrap();
        assert!(
            running.ends_with(trailer),
            "another version runs\n{}",
            self.story(said)
        );
    }

    pub(super) fn assert_no_journal(&self, said: &[Value]) {
        assert!(
            !self.install.root.join("installer.journal").exists(),
            "an install journal is open\n{}",
            self.story(said)
        );
    }

    /// What the run said, its log and what the service says.
    pub(super) fn story(&self, said: &[Value]) -> String {
        let said: Vec<_> = said.iter().map(Value::to_string).collect();
        let log = lines(said[0].as_bytes())[0]["log_path"].clone();
        let log = fs::read_to_string(log.as_str().unwrap_or_default()).unwrap_or_default();
        format!(
            "{}\n--- log\n{log}\n--- service\n{}",
            said.join("\n"),
            self.log()
        )
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        if let Some(pid) = rustix::process::Pid::from_raw(self.pid()) {
            // Its modules end with it.
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
            for _ in 0..100 {
                let state = fs::read_to_string(format!("/proc/{}/status", self.pid()));
                if state.map_or(true, |state| state.contains("State:\tZ")) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    }
}

fn write_program(path: &Path, bytes: &[u8]) {
    use std::os::unix::fs::PermissionsExt as _;
    let staged = path.with_extension("staged");
    fs::write(&staged, bytes).unwrap();
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).unwrap();
    fs::rename(staged, path).unwrap();
}

/// The module's database, which has format 1 so far.
fn record_module(root: &Path) {
    let manifest = root.join("installer-manifest.json");
    let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let row = inventory["mutations"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| Path::new(row["path"].as_str().unwrap()).ends_with("ck-aft"))
        .unwrap();
    row["stores"] = json!({"state.sqlite": 1});
    fs::write(&manifest, inventory.to_string()).unwrap();
}

fn database(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let database = Connection::open(path).unwrap();
    database
        .execute_batch("CREATE TABLE notes (value TEXT NOT NULL)")
        .unwrap();
    database
        .execute("INSERT INTO notes VALUES (?1)", [content])
        .unwrap();
}

fn content(path: &Path) -> String {
    Connection::open(path)
        .unwrap()
        .query_row("SELECT value FROM notes", [], |row| row.get(0))
        .unwrap()
}

/// A new service and a new version of the module that it runs, which has the
/// database format `format`. `None` means that the list doesn't tell.
fn service_release(module: &[u8], format: impl Into<Option<u64>>) -> SignedIndex {
    service_release_with_ck(module, format.into(), None)
}

fn service_release_with_ck(module: &[u8], format: Option<u64>, ck: Option<&[u8]>) -> SignedIndex {
    let service = format!(
        "#!/bin/sh\n# the new version\nexec '{}' \"$@\"\n",
        common::ckdev_subc_under_test().display()
    );
    let service = stored_zip(&[("ck-subc", service.as_bytes())]);
    let module = stored_zip(&[("ck-aft", module)]);
    serve_signed_index(|base| {
        let (mut document, mut assets) = release(base, true, true);
        document["components"]["core"]["version"] = json!(CORE);
        for program in ["ck", "ck-subc-mcp"] {
            document["components"]["core"]["assets"][host_target()][program]["reports"] =
                json!(CORE);
        }
        if let Some(ck) = ck {
            let archive = stored_zip(&[("ck", ck)]);
            document["components"]["core"]["assets"][host_target()]["ck"] = fixture_asset(
                format!("{base}/ck.zip"),
                sha256_hex(&archive),
                archive.len() as u64,
                Some(CORE),
            );
            assets.insert("/ck.zip".into(), archive);
        }
        document["components"]["core"]["assets"][host_target()]["ck-subc"] = fixture_asset(
            format!("{base}/daemon.zip"),
            sha256_hex(&service),
            service.len() as u64,
            Some(CORE),
        );
        document["components"]["aft"] = index_component(
            "v1.0.0",
            Some("1.0.0"),
            &host_target(),
            [(
                "ck-aft",
                fixture_asset(
                    format!("{base}/aft.zip"),
                    sha256_hex(&module),
                    module.len() as u64,
                    Some("1.0.0"),
                ),
            )],
        );
        if let Some(format) = format {
            document["components"]["aft"]["stores"] = json!({"state.sqlite": format});
        }
        assets.insert("/daemon.zip".into(), service);
        assets.insert("/aft.zip".into(), module);
        (document, assets)
    })
}

/// A module that changes its database and then ends. As modules do, it writes
/// down which format a program has to read from now on.
fn broken_module(service: &Service, store: &Path) -> String {
    let updated = service.folder.join("updated.sqlite");
    database(&updated, "new");
    format!(
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'ck-aft 1.0.0'; exit 0; fi\n\
         cp '{}' '{}'\necho '{{\"floors\":{{\"state.sqlite\":2}}}}' > '{}'\nexit 1\n",
        updated.display(),
        store.display(),
        store.with_file_name("format-floor.json").display(),
    )
}

pub(super) fn stream(
    service: &Service,
    index: &SignedIndex,
    digest: &str,
    backup: &str,
) -> Vec<Value> {
    let output = service
        .command(index, &["upgrade", "--stream", "--plan", digest, backup])
        .output()
        .unwrap();
    let said = lines(&output.stdout);
    assert_texts_are_for_people(&said);
    said
}

fn update(service: &Service, index: &SignedIndex, backup: &str) -> (Option<i32>, Vec<Value>) {
    let review = service.json(index, &["--json", "upgrade", "--dry-run"]);
    assert_eq!(review["plan"]["asks"], true, "{review}");
    assert_eq!(review["plan"]["asks_again"], true, "{review}");
    let digest = review["plan"]["digest"].as_str().unwrap();
    let before = service.pid();
    let output = service
        .command(index, &["upgrade", "--stream", "--plan", digest, backup])
        .output()
        .unwrap();
    let said = lines(&output.stdout);
    let all = || format!("{}\n{}", text(&output.stdout), service.log());
    assert_ne!(service.pid(), before, "{}", all());
    assert_texts_are_for_people(&said);

    // Everything was downloaded before the first change, and the person was
    // asked before that.
    assert_eq!(
        types(&said)[..5],
        ["start", "plan", "prompt", "prompt_end", "phase"],
        "{}",
        all()
    );
    assert_eq!(phases(&said)[0], "download");
    // The restart was announced before the service went down, and it was the
    // last word until then.
    let known = lines(&fs::read(service.folder.join("at-restart")).unwrap());
    assert_eq!(known.last().unwrap()["phase"], "restart", "{}", all());
    let prompts: Vec<_> = said
        .iter()
        .filter(|line| line["type"] == "prompt")
        .collect();
    assert_eq!(prompts.len(), 2, "{}", all());
    assert_eq!(
        prompts[1]["sentence"],
        "CortexKit restarted during the update. Verify it's you once more to finish it."
    );
    assert!(prompts[1]["seq"].as_u64() > known.last().unwrap()["seq"].as_u64());
    (output.status.code(), said)
}

#[test]
fn upgrade_run_survives_the_restart_of_the_service_and_asks_once_more() {
    let service = Service::start("approve\n", "approve\n");
    let index = service_release(&module(NEW_MODULE), 1);
    let (code, said) = update(&service, &index, "--no-backup");
    let end = said.last().unwrap();
    assert_eq!(code, Some(0), "{}", service.story(&said));
    assert_eq!(end["upgrade"]["result"], "updated");
    service.assert_module(NEW_MODULE, &said);
}

#[test]
fn keeper_finishes_keep_new_but_leaves_a_part_that_needs_approval() {
    use super::upgrade_run::keeper::{crashed, keeper_ended, keeper_pid};

    for asking in [false, true] {
        let answers = "approve\n".repeat(20);
        let service = Service::launch_with_confirmation(&answers, &answers, None, asking);
        let index = service_release(&module(NEW_MODULE), 1);
        let marker = service.folder.join("cut-off");
        let pid_marker = service.folder.join("keeper-pid");
        let mut ck = service
            .command(&index, &["upgrade", "--no-backup"])
            .env("CK_TEST_KEEPER_PID", &pid_marker)
            .env("CK_TEST_INSTALL_CRASH_POINT", "upgrade-module-placed")
            .env("CK_TEST_INSTALL_CRASH_MARKER", &marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        super::upgrade_run::until("the new module was placed", || {
            assert!(ck.try_wait().unwrap().is_none(), "{}", service.log());
            marker.exists()
        });
        let journal = service.install.root.join("installer.journal");
        let before = fs::read(&journal).unwrap();
        assert!(text(&before).contains("keep-new"));
        let old_pid = service.module_pid().unwrap();
        crashed(&mut ck, &marker);
        keeper_ended(keeper_pid(&pid_marker));
        if asking {
            assert_eq!(fs::read(&journal).unwrap(), before, "{}", service.log());
            assert_eq!(service.module_pid().as_deref(), Some(old_pid.as_str()));
        } else {
            super::upgrade_run::until("the module registered again", || {
                service.module_pid().is_some_and(|pid| pid != old_pid)
            });
            let run = subc_daemon::update_runs::newest(&service.install.root)
                .unwrap()
                .unwrap()
                .run;
            let record = fs::read(subc_daemon::update_runs::file(
                &service.install.root,
                &run.run_id,
            ))
            .unwrap();
            service.assert_module(NEW_MODULE, &lines(&record));
        }
    }
}

/// The person says no after the service has restarted, or can't be asked. What
/// is updated stays, the rest goes on with its old version, and nothing is left
/// stopped.
#[test]
fn upgrade_run_ends_partly_when_the_second_question_gets_no_yes() {
    for answer in ["decline\n", "unavailable\n"] {
        let service = Service::start("approve\n", answer);
        let index = service_release(&module(NEW_MODULE), 1);
        let (code, said) = update(&service, &index, "--no-backup");
        assert_eq!(code, Some(1), "{}", service.story(&said));
        assert_eq!(error_codes(&said), ["partly_updated"]);
        let error = said.iter().find(|line| line["type"] == "error").unwrap();
        let sentence = error["sentence"].as_str().unwrap();
        assert!(sentence.starts_with("CortexKit is updated."), "{sentence}");
        assert!(
            sentence.contains("Start the update again to finish it."),
            "{sentence}"
        );
        let end = said.last().unwrap();
        assert_eq!(end["upgrade"]["result"], "partly");
        service.until_module_runs();
        service.assert_module(OLD_MODULE, &said);
    }
}

#[test]
fn upgrade_run_leaves_ck_old_when_the_second_question_gets_no_yes() {
    let service = Service::start("approve\n", "decline\n");
    let manifest = service.install.root.join("installer-manifest.json");
    let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let ck = json!(service.install.root.join("bin/ck"));
    let row = inventory["mutations"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["path"] == ck)
        .unwrap();
    // The usual fixture has a current ck. Give it an old archive receipt so
    // this plan will replace ck after updating the service and its modules.
    let old_archive = json!("51".repeat(32));
    row["archive_sha256"] = old_archive.clone();
    fs::write(&manifest, inventory.to_string()).unwrap();

    let new_ck = format!(
        "#!/bin/sh\nexec '{}' \"$@\"\n",
        env!("CARGO_BIN_EXE_ck-under-test")
    );
    let index = service_release_with_ck(&module(NEW_MODULE), Some(1), Some(new_ck.as_bytes()));
    let (code, said) = update(&service, &index, "--no-backup");
    assert_eq!(code, Some(1), "{}", service.story(&said));
    assert_eq!(error_codes(&said), ["partly_updated"]);
    let core = said
        .iter()
        .find(|line| line["component"] == "core" && line["state"] == "failed")
        .unwrap();
    assert_eq!(core["causes"][0]["code"], "core_update_incomplete");
    let error = said.iter().find(|line| line["type"] == "error").unwrap();
    assert_eq!(error["sentence"], "The CortexKit service is updated, but the update isn't finished: the ck command and Agent Foundational Toolkit still have the old version. Start the update again to finish it.");
    assert_eq!(error["causes"][0]["code"], "core_update_incomplete");
    assert!(error["causes"][0]["values"]["updated"].is_null(), "{error}");
    assert_eq!(
        error["causes"][0]["values"]["not_updated"]["names"],
        json!(["the ck command", "Agent Foundational Toolkit"])
    );
    assert_eq!(error["retry"], true);
    assert_eq!(said.last().unwrap()["upgrade"]["result"], "partly");
    let last = service.json(&index, &["--json", "upgrade", "--last"]);
    assert_eq!(last["run"]["error"]["causes"], error["causes"]);
    assert_eq!(last["run"]["result"], "partly");
    let inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let row = inventory["mutations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["path"] == ck)
        .unwrap();
    assert_eq!(row["archive_sha256"], old_archive);
    service.until_module_runs();
    service.assert_module(OLD_MODULE, &said);
}

#[test]
fn edited_service_definition_refuses_before_download_or_approval() {
    let service = Service::start("approve\n", "approve\n");
    let index = service_release(&module(NEW_MODULE), 1);
    let preview = service.json(&index, &["--json", "upgrade", "--dry-run"]);
    let digest = preview["plan"]["digest"]
        .as_str()
        .unwrap_or_else(|| panic!("{preview}"));
    let path = runtime_definition(&service.install.fixture.home);
    let edited = fs::read_to_string(&path)
        .unwrap()
        .replace("Restart=on-failure", "Restart=always");
    assert!(edited.contains("Restart=always"));
    fs::write(&path, &edited).unwrap();
    let manifest = service.install.root.join("installer-manifest.json");
    let before = fs::read(&manifest).unwrap();

    let output = service
        .command(&index, &["upgrade", "--backup"])
        .output()
        .unwrap();
    assert_exit(&output, 1);
    let sentence = format!("Somebody changed the CortexKit service definition: {}. Nothing was changed. No update files were downloaded.", path.display());
    assert!(text(&output.stdout).contains(&sentence), "{output:?}");
    let output = service
        .command(
            &index,
            &["upgrade", "--stream", "--plan", digest, "--backup"],
        )
        .output()
        .unwrap();
    assert_exit(&output, 2);
    let said = lines(&output.stdout);
    assert_eq!(
        error_codes(&said),
        ["service_definition_edited"],
        "{said:?}"
    );
    assert!(
        said.iter().any(|line| line["sentence"]
            .as_str()
            .is_some_and(|text| text.starts_with(&sentence))),
        "{said:?}"
    );
    assert!(phases(&said).is_empty(), "{said:?}");

    let requests = index.requests.lock().unwrap();
    assert!(
        requests.iter().all(|request| request == "/index.json"),
        "{requests:?}"
    );
    assert_eq!(
        fs::read_to_string(service.folder.join("answers")).unwrap(),
        "approve\n"
    );
    assert_eq!(fs::read(&manifest).unwrap(), before);
    assert_eq!(fs::read_to_string(&path).unwrap(), edited);
    let updates = fs::read_dir(service.install.root.join("updates")).unwrap();
    for update in updates
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl"))
    {
        let run = lines(&fs::read(update.path()).unwrap());
        assert!(run.iter().all(|line| line["type"] != "prompt"), "{run:?}");
    }
}

/// The new version of the module changes its database and then ends. The old one
/// runs again only where it finds the data that it knows.
#[test]
fn upgrade_run_puts_a_part_back_only_together_with_its_data() {
    for (backup, format, put_back) in [
        ("--backup", 2, true),
        ("--no-backup", 2, false),
        // The same format, so the old version can use what the new one wrote.
        ("--no-backup", 1, true),
    ] {
        let service = Service::start("approve\n", "approve\n");
        let store = service.install.root.join("aft/state.sqlite");
        database(&store, "old");
        let broken = broken_module(&service, &store);
        let index = service_release(broken.as_bytes(), format);
        let (code, said) = update(&service, &index, backup);
        let all = || format!("{backup} {format}: {}", service.story(&said));
        assert_eq!(code, Some(1), "{}", all());
        assert_eq!(said.last().unwrap()["upgrade"]["result"], "partly");
        let failed: Vec<_> = said
            .iter()
            .filter(|line| line["component"] == "aft" && line["state"] == "failed")
            .map(|line| line["text"].as_str().unwrap())
            .collect();
        assert_eq!(failed.len(), 1, "{}", all());
        let data = if put_back && format == 2 {
            "old"
        } else {
            "new"
        };
        assert_eq!(content(&store), data, "{}", all());
        if put_back {
            assert!(
                failed[0].contains("the old version runs again"),
                "{}",
                all()
            );
            service.until_module_runs();
            service.assert_module(OLD_MODULE, &said);
        } else {
            assert!(failed[0].contains("can't use the data"), "{}", all());
            let program = fs::read(service.install.root.join("bin/ck-aft")).unwrap();
            assert_eq!(program, broken.as_bytes());
        }
        // Also where the new version stays, nothing is left to decide.
        assert!(
            !service.install.root.join("installer.journal").exists(),
            "{}",
            all()
        );
    }
}

/// Without a copy of the data the new version stays, and the next run goes on with
/// the other parts, although it still doesn't work. A repaired release replaces it, and undo
/// can't bring an old version back either.
#[test]
fn upgrade_run_never_starts_an_old_version_on_data_that_a_newer_one_updated() {
    let answers = "approve\n".repeat(20);
    for (streamed, backup, format) in [
        (true, "--no-backup", Some(2)),
        (false, "--no-backup", Some(2)),
        // The list doesn't name the databases, so the backup has no copy.
        (true, "--backup", None),
    ] {
        let service = Service::start(&answers, &answers);
        let store = service.install.root.join("aft/state.sqlite");
        database(&store, "old");
        let program = service.install.root.join("bin/ck-aft");
        let first = service_release(&module(b"\nck-test-release:first"), 1);
        let (code, said) = update(&service, &first, "--backup");
        assert_eq!(code, Some(0), "{}", service.story(&said));

        let broken = broken_module(&service, &store);
        let index = service_release(broken.as_bytes(), format);
        let ran = service.module_pid();
        let digest = |index: &SignedIndex| {
            let review = service.json(index, &["--json", "upgrade", "--dry-run"]);
            let known = &review["plan"]["digest"];
            let interrupted = &review["error"]["plan_digest"];
            let digest = known.as_str().or(interrupted.as_str());
            digest.unwrap_or_else(|| panic!("{review}")).to_owned()
        };
        let run = |index: &SignedIndex, story: &mut String| {
            if streamed {
                let mut said = stream(&service, index, &digest(index), backup);
                if error_codes(&said) == ["plan_stale"] {
                    // The review still had the list from before. The next one
                    // has the new list.
                    said = stream(&service, index, &digest(index), backup);
                }
                *story += &service.story(&said);
                said
            } else {
                let output = service
                    .command(index, &["upgrade", backup])
                    .output()
                    .unwrap();
                *story += &format!("{output:?}\n{}", service.log());
                Vec::new()
            }
        };
        let kept = |story: &str| {
            assert_eq!(fs::read(&program).unwrap(), broken.as_bytes(), "{story}");
            assert_eq!(content(&store), "new", "{story}");
            // Every version of the module except the broken one registers.
            assert_eq!(
                service.module_pid(),
                ran,
                "an old version was started\n{story}"
            );
        };
        let journal = service.install.root.join("installer.journal");
        let mut story = String::new();
        // No module gets ready in the next two runs, so waiting longer for one
        // only takes time.
        let usual = service.module_wait_ms.replace(6_000);
        run(&index, &mut story);
        assert!(!journal.exists(), "{story}");
        // The next run updates what is left. The new version still doesn't work.
        let second = run(&index, &mut story);
        kept(&story);
        assert!(!journal.exists(), "{story}");
        if streamed {
            assert_ne!(error_codes(&second), ["recovery_failed"], "{story}");
        }

        let undo = service
            .command(&index, &["--json", "upgrade", "--undo"])
            .output()
            .unwrap();
        assert!(!undo.status.success(), "{undo:?}");
        let undo: Value = serde_json::from_slice(&undo.stdout).unwrap();
        if backup == "--backup" {
            let cause = undo["error"]["message"].as_str().unwrap();
            assert!(
                cause.contains("state.sqlite floor 2, restored image reads 1"),
                "{undo}"
            );
        } else {
            // An update without a backup ends the undo copies before it.
            assert_eq!(undo["error"]["code"], "none_open", "{undo}");
        }
        kept(&undo.to_string());

        let repaired = service_release(&module(NEW_MODULE), format);
        service.module_wait_ms.set(usual);
        run(&repaired, &mut story);
        service.until_module_runs();
        assert!(fs::read(&program).unwrap().ends_with(NEW_MODULE), "{story}");
        assert_ne!(service.module_pid(), ran, "{story}");
        assert_eq!(content(&store), "new");
    }
}
