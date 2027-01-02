#![forbid(unsafe_code)]

//! A whole restore with both of its real halves: the service decides each step
//! and the worker of `ck` does it. Only the parts around them are stand-ins
//! (`fixtures/restore-part.rs`): Backup and Restore, the account's list of
//! computers, and one module for each way of taking data back.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_release_index::{current_target, kept};
use cortexkit_restore::folder::UNDONE_NAME;
use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use subc_client_rs::{ConsumerOptions, SubcConsumer};
use subc_control::restore::*;

// Most steps start a program. A busy Windows server of GitHub once needed more than a
// minute to get to the third part.
const LIMIT: Duration = Duration::from_secs(if cfg!(windows) { 180 } else { 60 });
const BACKUP: &str = "backup-1";

#[cfg(unix)]
#[path = "common/redirected_terminal.rs"]
#[allow(dead_code)]
mod recovery_terminal;

#[path = "restore_run/app_keys.rs"]
mod app_keys;

/// The modules whose data is in the backup, in the order in which they come back.
const PARTS: [&str; 4] = ["copier", "keeper", "mover", "talker"];
/// Installed too, but the backup has nothing of it.
const BYSTANDER: &str = "bystander";

fn rules(module: &str) -> Option<Value> {
    Some(match module {
        "copier" | BYSTANDER => json!({"how": "copy"}),
        "keeper" => json!({"how": "copy", "replaces": "entries", "aside": ["cache"]}),
        "mover" => json!({"how": "command", "after": ["copier"]}),
        "claustrum" => json!({"how": "running"}),
        "talker" => json!({"how": "running"}),
        _ => return None,
    })
}

fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// `ck`, the service and the stand-in. The service and `ck` read each of them
/// again and again to compare its digest, and most of a test build is debug
/// information, so on Linux that is left out.
fn programs() -> &'static [PathBuf; 3] {
    static PROGRAMS: std::sync::OnceLock<[PathBuf; 3]> = std::sync::OnceLock::new();
    PROGRAMS.get_or_init(|| {
        [
            env!("CARGO_BIN_EXE_ck-under-test"),
            env!("CARGO_BIN_EXE_ck-subc-under-test"),
            env!("CARGO_BIN_EXE_restore-part-fixture"),
        ]
        .map(|built| {
            let small = PathBuf::from(format!("{built}.small"));
            let changed = |path: &Path| fs::metadata(path).and_then(|file| file.modified()).ok();
            if changed(&small) >= changed(Path::new(built)) {
                return small;
            }
            let making = PathBuf::from(format!("{built}.making-{}", std::process::id()));
            let mut strip = Command::new("strip");
            strip.arg("--strip-debug").arg("-o").arg(&making).arg(built);
            let made = cfg!(target_os = "linux")
                && strip.status().is_ok_and(|status| status.success())
                && fs::rename(&making, &small).is_ok();
            if made {
                small
            } else {
                built.into()
            }
        })
    })
}

type Files = BTreeMap<String, String>;

struct Rig {
    root: PathBuf,
    service: Option<Child>,
    /// What this test is about, for a failure that is one of many.
    case: String,
    /// How long `ck` waits for something that doesn't move, in milliseconds.
    patience: Option<u64>,
    /// The recovery key of the backup for a real vault. It holds the key only in its
    /// memory, so after each cut a person has to type it again.
    recovery_words: Option<PathBuf>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.kill_service();
        if std::thread::panicking() {
            println!("=== failed: {}", self.case);
            let journals = fs::read_dir(self.root.join("data/cortexkit/restores"));
            let journals = journals.into_iter().flatten().flatten();
            let journals = journals.map(|file| file.path().display().to_string());
            let names = ["service.log", "ck.log", "fixture/log"].map(String::from);
            for name in names.into_iter().chain(journals) {
                let text = fs::read_to_string(self.root.join(&name)).unwrap_or_default();
                let from = text.len().saturating_sub(6000);
                println!(
                    "--- {name}\n{}",
                    String::from_utf8_lossy(&text.as_bytes()[from..])
                );
            }
        } else {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

impl Rig {
    /// An installation whose modules have data of their own, with a backup of
    /// another computer in the account. The service isn't started yet.
    fn install() -> Self {
        Self::install_with_vault(false)
    }

    fn install_with_vault(vault: bool) -> Self {
        Self::install_with_rules(vault, false)
    }

    fn install_with_rules(vault: bool, check_first: bool) -> Self {
        // A socket path must be short, and macOS's `/tmp` is a link.
        let base = if cfg!(target_os = "macos") {
            PathBuf::from("/private/tmp")
        } else if cfg!(windows) {
            cortexkit_test_support::scratch_root()
        } else {
            PathBuf::from("/tmp")
        };
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let root = loop {
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            let root = base.join(format!("rst-{:x}-{number:x}", std::process::id()));
            match subc_os::create_private_directory_exclusive(&root) {
                Ok(()) => break root,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(error) => panic!("{}: {error}", root.display()),
            }
        };
        for folder in ["run", "data", "data/cortexkit", "data/cortexkit/bin"] {
            subc_os::create_private_directory_exclusive(&root.join(folder)).unwrap();
        }
        for folder in ["home", "config/cortexkit", "fixture", "cuts"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        let rig = Self {
            root,
            service: None,
            case: String::new(),
            patience: None,
            recovery_words: None,
        };
        rig.write_programs(vault, check_first);
        rig.write_old_data();
        rig.write_backup();
        if vault {
            let folder = rig.data("claustrum");
            subc_os::create_private_directory_exclusive(&folder).unwrap();
            fs::write(folder.join("store.db"), "vault old store").unwrap();
        }
        fs::write(rig.root.join("operator"), "approve\n".repeat(400)).unwrap();
        rig
    }

    async fn start() -> Self {
        let mut rig = Self::install();
        rig.start_service().await;
        rig
    }

    async fn ready_for_restore(&self) {
        // The socket answers before the backup and plan queries can reach the
        // stand-ins. Account facts arrive on a separate connection after registration.
        self.modules_run(|_| true).await;
        self.wait_for_fixture_output("fixture/log", r#""at":"one""#)
            .await;
    }

    /// Steer a stand-in, see `fixtures/restore-part.rs`.
    fn flag(&self, name: &str, text: &str) {
        fs::write(self.root.join("fixture").join(name), text).unwrap();
    }

    fn unflag(&self, name: &str) {
        fs::remove_file(self.root.join("fixture").join(name)).unwrap();
    }

    fn install_folder(&self) -> PathBuf {
        self.root.join("data/cortexkit")
    }

    fn data(&self, module: &str) -> PathBuf {
        self.install_folder().join(module)
    }

    fn program(&self, name: &str) -> PathBuf {
        self.install_folder().join("bin").join(exe(name))
    }

    fn write_programs(&self, vault: bool, check_first: bool) {
        // A link needs no room and is as good as a copy, except on macOS, which
        // remembers a program's signature by its file.
        let place = |from: &Path, name: &str| {
            let to = self.program(name);
            if cfg!(target_os = "macos") || fs::hard_link(from, &to).is_err() {
                fs::copy(from, &to).unwrap();
            }
        };
        let [ck, service, fixture] = programs();
        place(ck, "ck");
        // Only under such a name does the service take its answers from a file.
        place(service, "ckdev-subc");
        let mut modules = serde_json::Map::new();
        let mut components = serde_json::Map::new();
        let mut mutations = Vec::new();
        let target = current_target().unwrap();
        let sha256 = format!("{:x}", Sha256::digest(fs::read(fixture).unwrap()));
        for name in PARTS
            .iter()
            .chain(&[BYSTANDER, "engram", "callosum"])
            .chain(vault.then_some(&"claustrum"))
        {
            let binary = if *name == "claustrum" {
                "ck-claustrum"
            } else {
                *name
            };
            place(fixture, binary);
            let stands_in = matches!(*name, "engram" | "callosum");
            let mut entry = json!({"program": self.program(binary), "args": [], "enabled": true});
            if *name == "claustrum" {
                entry["health"] = json!({"cadence_ms": 250});
            }
            if ["copier", "keeper"].contains(name) {
                // As Setup writes it. Their second connection then proves itself.
                entry["registration_channel"] = true.into();
            }
            if stands_in {
                entry["reserved"] = true.into();
            }
            modules.insert((*name).into(), entry);
            if let Some(mut rules) = rules(name) {
                if check_first && *name == "mover" {
                    rules["check_first"] = true.into();
                }
                components.insert(
                    (*name).into(),
                    json!({"release": "v1.0.0", "version": "1.0.0", "restore": rules,
                        "stores": {"store.db": 2}, "formats": {},
                        "assets": {target: {binary: {"url": "https://example.invalid/a.zip",
                            "sha256": "0".repeat(64), "bytes": 1, "reports": null,
                            "executable_sha256": sha256}}}}),
                );
                mutations.push(
                    json!({"kind": "managed-binary", "path": self.program(binary),
                    "component": name, "sha256": sha256, "version": "1.0.0",
                    "stores": {"store.db": 2}, "formats": {}}),
                );
            }
        }
        let config = json!({"version": 1, "modules": modules,
            "storage": {"backend": "sqlite", "data_home": self.root.join("data")}});
        fs::write(
            self.root.join("config/cortexkit/subc.jsonc"),
            config.to_string(),
        )
        .unwrap();
        self.write_lists(target, components, mutations);
    }

    fn install_recovery_vault(&self) {
        fs::copy(&programs()[2], self.program("ck-claustrum")).unwrap();
        let path = self.root.join("config/cortexkit/subc.jsonc");
        let mut settings: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        settings["modules"]["claustrum"] = json!({
            "program": self.program("ck-claustrum"), "args": [], "enabled": false, "reserved": true,
            "env": {"FIXTURE_VAULT_ENV": "from the service settings"},
        });
        fs::write(path, settings.to_string()).unwrap();
    }

    fn recovery_log(&self) -> Vec<String> {
        fs::read_to_string(self.root.join("fixture/log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let event: Value = serde_json::from_str(line).unwrap();
                let what = event["what"].as_str()?;
                let at = event["at"].as_str()?;
                matches!(
                    at,
                    "needs_key" | "has_key" | "wrong" | "accepted" | "other" | "forgot" | "skipped"
                )
                .then(|| format!("{what}:{at}"))
            })
            .collect()
    }

    #[cfg(unix)]
    fn recovery_tty(&self, args: &[&str]) -> recovery_terminal::Tty {
        // Check the terminal mode from the same slave after `ck` has exited.
        let mut command = Command::new("/bin/sh");
        self.isolate(&mut command);
        command
            .current_dir(&self.root)
            .env("TERM", "xterm-256color")
            .args([
                "-c",
                "trap '' TERM; \"$@\"; code=$?; stty -a >&2; exit \"$code\"",
                "restore-test",
            ])
            .arg(self.program("ck"))
            .arg("restore")
            .args(args);
        recovery_terminal::Tty::start(&command)
    }

    /// What `ck` knows about the installed programs: its own record, and the
    /// signed list of the release they come from.
    fn write_lists(
        &self,
        target: &str,
        components: serde_json::Map<String, Value>,
        mutations: Vec<Value>,
    ) {
        fs::write(
            self.install_folder().join("installer-manifest.json"),
            json!({"schema_version": 1, "platform": target, "mutations": mutations}).to_string(),
        )
        .unwrap();
        let index = serde_json::to_vec(&json!({"schema": 1, "channel": "alpha",
            "generated_at_ms": now_ms(), "components": components}))
        .unwrap();
        let signature = STANDARD.encode(key().sign(&index).to_bytes());
        let lists = self.install_folder().join("release-index");
        let name = kept::stage_generation(&lists, &index, &signature).unwrap();
        kept::swap_current(&lists, &name).unwrap();
    }

    fn write_old_data(&self) {
        for module in PARTS.iter().chain(&[BYSTANDER]) {
            let data = self.data(module);
            subc_os::create_private_directory_exclusive(&data).unwrap();
            fs::write(data.join("store.db"), format!("{module} old store")).unwrap();
        }
        fs::write(self.data("copier").join("store.db-wal"), "old wal").unwrap();
        let keeper = self.data("keeper");
        fs::write(keeper.join("store.db-wal"), "old wal").unwrap();
        fs::write(keeper.join("neighbour"), "never touched").unwrap();
        for folder in ["notes", "cache"] {
            fs::create_dir(keeper.join(folder)).unwrap();
            fs::write(keeper.join(folder).join("one"), format!("old {folder}")).unwrap();
        }
    }

    fn write_backup(&self) {
        let entries: Vec<_> = PARTS
            .iter()
            .flat_map(|module| {
                let names: &[&str] = if *module == "keeper" {
                    &["store", "notes"]
                } else {
                    &["store"]
                };
                names.iter().map(move |name| {
                    json!({"id": format!("{module}/{name}"), "module": module, "version": "1.0.0",
                        "download_bytes": 30, "disk_bytes": 30,
                        "comes_back": [{"what": "chats", "count": 2}]})
                })
            })
            .collect();
        let identity = json!({"account_id": "01JTESTACCT00000000000000N", "manifest_id": BACKUP,
            "commit_hash": "3".repeat(64), "made_at_ms": 1_798_286_400_000u64});
        let mut newest = identity.clone();
        newest["download_bytes"] = 150.into();
        let mut backup = identity;
        backup["device"] = "device-1".into();
        fs::write(
            self.root.join("fixture/backup"),
            json!({
                "source": {"name": "Study", "device": "device-1",
                    "account_device": "2".repeat(64), "newest": newest},
                "inventory": {"backup": backup, "entries": entries,
                    "download_bytes": 150, "disk_bytes": 150},
            })
            .to_string(),
        )
        .unwrap();
    }

    fn backup_computer(&self, machine_id: &str, fingerprint: char) {
        let path = self.root.join("fixture/backup");
        let mut backup: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        backup["machine_id"] = machine_id.into();
        backup["fingerprint"] = fingerprint.to_string().repeat(32).into();
        fs::write(path, backup.to_string()).unwrap();
    }

    fn backup_vault_without_recovery(&self) {
        let path = self.root.join("fixture/backup");
        let mut backup: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let inventory = &mut backup["inventory"];
        let entries = inventory["entries"].as_array_mut().unwrap();
        entries.push(
            json!({"id": "claustrum/store", "module": "claustrum", "version": "1.0.0",
            "download_bytes": 30, "disk_bytes": 30}),
        );
        let bytes = 30 * entries.len() as u64;
        inventory["disk_bytes"] = bytes.into();
        inventory["download_bytes"] = bytes.into();
        backup["source"]["newest"]["download_bytes"] = bytes.into();
        fs::write(path, backup.to_string()).unwrap();
    }

    /// The plan for the backup with the vault's part in it, before every other part.
    /// `ck` checks a minimum version of the vault, and none has been approved for a
    /// restore yet. So a test gives the service this plan itself.
    fn plan_with_vault(&self) -> cortexkit_restore::plan::Plan {
        let output = self.ck(&["--plan", "--backup", BACKUP, "--json"]);
        assert!(output.status.success());
        let event: Value =
            serde_json::from_slice(output.stdout.split(|byte| *byte == b'\n').next().unwrap())
                .unwrap();
        let mut plan: cortexkit_restore::plan::Plan =
            serde_json::from_value(event["plan"].clone()).unwrap();
        let row = json!({
            "module":"claustrum", "version":"1.0.0", "how":"running", "after":[],
            "bytes":30, "replaces":"folder", "entries":["claustrum/store"], "comes_back":[], "lost_here":[],
        });
        plan.modules.insert(0, serde_json::from_value(row).unwrap());
        plan
    }

    async fn wait_for_fixture_output(&self, path: &str, text: &str) {
        let deadline = Instant::now() + LIMIT;
        while !fs::read_to_string(self.root.join(path)).is_ok_and(|log| log.contains(text)) {
            assert!(Instant::now() < deadline, "{path} never said {text}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn questions(&self) -> Vec<String> {
        fs::read_to_string(self.root.join("questions"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let event: Value = serde_json::from_str(line).unwrap();
                (event["event"] == "prompt_shown")
                    .then(|| event["text"].as_str().unwrap().to_owned())
            })
            .collect()
    }

    fn isolate(&self, command: &mut Command) {
        for (name, folder) in [
            ("HOME", "home"),
            ("USERPROFILE", "home"),
            ("LOCALAPPDATA", "data"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_RUNTIME_DIR", "run"),
        ] {
            command.env(name, self.root.join(folder));
        }
        command
            .env_remove("SUBC_MODULE_ID")
            .env_remove("SUBC_LAUNCH_NONCE")
            .env_remove("SUBC_CONNECTION_FILE")
            .env("SUBC_PORT", "0")
            // Many computers run at once here, on servers with many processors.
            .env("TOKIO_WORKER_THREADS", "2")
            .env("SUBC_CGROUP_PLACEMENT", "disabled")
            .env("SUBC_TEST_CONFIG_GATE", "1")
            .env("SUBC_TEST_OPERATOR_SCRIPT", self.root.join("operator"))
            .env("SUBC_TEST_OPERATOR_EVENTS", self.root.join("questions"))
            .env(
                "CK_TEST_RELEASE_INDEX_PUBKEY",
                STANDARD.encode(key().verifying_key().to_bytes()),
            )
            .env("CK_TEST_NO_DESKTOP_SESSION", "1")
            .env("CK_TEST_RESTORE_CUTS", self.root.join("cuts"))
            .stdin(Stdio::null());
        if let Some(ms) = self.patience {
            command.env("CK_TEST_RESTORE_WAIT_MS", ms.to_string());
        }
    }

    fn connection(&self) -> PathBuf {
        self.root.join("run/subc-connection.json")
    }

    async fn start_service(&mut self) {
        let _ = fs::remove_file(self.connection());
        self.service = Some(self.spawn_service());
        let started = Instant::now();
        while SubcConsumer::connect_local(&self.connection(), ConsumerOptions::default())
            .await
            .is_err()
        {
            assert!(started.elapsed() < LIMIT, "the service didn't start");
            tokio::time::sleep(Duration::from_millis(20)).await;
            let service = self.service.as_mut().unwrap();
            if service.try_wait().unwrap().is_some() {
                // A cut can come before it has finished starting.
                self.service = Some(self.spawn_service());
            }
        }
    }

    fn spawn_service(&self) -> Child {
        let mut command = Command::new(self.program("ckdev-subc"));
        self.isolate(&mut command);
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("service.log"))
            .unwrap();
        command
            .arg("--config-store-root")
            .arg(self.root.join("store"))
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap()
    }

    fn kill_service(&mut self) {
        if let Some(mut service) = self.service.take() {
            let _ = service.kill();
            let _ = service.wait();
        }
    }

    async fn service(&self) -> SubcConsumer {
        SubcConsumer::connect_local(&self.connection(), ConsumerOptions::default())
            .await
            .unwrap()
    }

    /// Wait until every module is as it's expected: running, or held by a restore.
    async fn modules_run(&self, expected: impl Fn(&str) -> bool) {
        self.wait_for_modules(
            &expected,
            Instant::now() + LIMIT,
            ConsumerOptions::default(),
        )
        .await
        .unwrap();
    }

    async fn wait_for_modules(
        &self,
        expected: &impl Fn(&str) -> bool,
        deadline: Instant,
        options: ConsumerOptions,
    ) -> Result<(), String> {
        let service = SubcConsumer::connect_local(&self.connection(), options)
            .await
            .map_err(|error| error.to_string())?;
        loop {
            let list = service
                .supervisor_list()
                .await
                .map_err(|error| error.to_string())?
                .modules;
            let wrong: Vec<_> = list
                .iter()
                .filter(|module| module.live != expected(&module.module_id))
                .map(|module| (&module.module_id, module.live, &module.state))
                .collect();
            if wrong.is_empty() && list.len() == PARTS.len() + 3 {
                return Ok(());
            }
            assert!(Instant::now() < deadline, "not as expected: {wrong:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn ck(&self, args: &[&str]) -> Output {
        use std::io::Write as _;

        let mut command = Command::new(self.program("ck"));
        self.isolate(&mut command);
        let output = command.arg("restore").args(args).output().unwrap();
        let trace = format!(
            "{}\n$ ck restore {} ({})\n{}{}\n",
            self.case,
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("ck.log"))
            .unwrap()
            .write_all(trace.as_bytes())
            .unwrap();
        print!("{trace}");
        output
    }

    async fn status(&self) -> RestoreRunStatus {
        self.try_status().await.unwrap().run.expect("a restore")
    }

    /// None while the service doesn't answer.
    async fn try_status(&self) -> Option<RestoreStatus> {
        let service = SubcConsumer::connect_local(&self.connection(), ConsumerOptions::default())
            .await
            .ok()?;
        serde_json::from_value(service.restore_status().await.ok()?).ok()
    }

    /// Start a restore and return as soon as the run is in this step.
    async fn begin_until(&self, module: &str, phase: Phase) -> (Shown, String) {
        // Keep one service connection for status reads so the test doesn't
        // compete with the stand-ins for the next Windows pipe instance.
        let service = self.service().await;
        let mut shown = self.show(&["--backup", BACKUP]);
        let started = Instant::now();
        loop {
            let run = service
                .restore_status()
                .await
                .ok()
                .and_then(|value| serde_json::from_value::<RestoreStatus>(value).ok())
                .and_then(|status| status.run);
            if let Some(run) = &run {
                let step = run.step.as_ref();
                if step.is_some_and(|step| {
                    step.module.as_deref() == Some(module) && step.phase == phase.as_str()
                }) {
                    return (shown, run.run.clone());
                }
            }
            assert!(
                started.elapsed() < LIMIT && !shown.ended(),
                "{}: {module} never got to {phase:?}; last run status: {run:?}",
                self.case
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Wait until the run is in this step. None if it ended without it.
    async fn wait_for_step(&self, module: &str, phase: Phase) -> Option<String> {
        let started = Instant::now();
        loop {
            let run = self.try_status().await.and_then(|status| status.run);
            if let Some(run) = run {
                if run.state == RestoreStatusState::Done {
                    return None;
                }
                let step = run.step.as_ref();
                if step.is_some_and(|step| {
                    step.module.as_deref() == Some(module) && step.phase == phase.as_str()
                }) {
                    return Some(run.run);
                }
            }
            assert!(
                started.elapsed() < LIMIT * 3,
                "{module} never got to {phase:?}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Wait until the program of `mover` has begun to take its data back.
    async fn until_undo_begins(&self) {
        let started = Instant::now();
        let begun = || {
            let log = fs::read_to_string(self.root.join("fixture/log")).unwrap();
            log.contains(r#""what":"undo""#)
        };
        while !begun() {
            assert!(started.elapsed() < LIMIT, "nothing was taken back");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The last lines that the `ck` of [`Self::show`] wrote.
    fn ck_log_end(&self) -> String {
        let log = fs::read_to_string(self.root.join("ck.log")).unwrap_or_default();
        let lines: Vec<_> = log.lines().collect();
        lines[lines.len().saturating_sub(40)..].join("\n")
    }

    /// Run `ck` beside the test, as in a terminal that somebody may close.
    fn show(&self, args: &[&str]) -> Shown {
        let mut command = Command::new(self.program("ck"));
        self.isolate(&mut command);
        let log = |_| {
            let mut log = fs::OpenOptions::new();
            log.create(true).append(true);
            log.open(self.root.join("ck.log")).unwrap()
        };
        command.stdout(log(())).stderr(log(()));
        Shown(command.arg("restore").args(args).spawn().unwrap())
    }

    /// [`Self::end`] with the stand-ins, whose data and log say more.
    async fn see_through(&mut self, undo: bool) {
        self.end(undo).await;
        // The outcome can be visible just before a cut in starting the last
        // module. Restart the service before judging the modules' final state.
        let deadline = Instant::now() + LIMIT;
        let options = ConsumerOptions {
            call_timeout: Duration::from_secs(1),
            ..Default::default()
        };
        while let Err(error) = self
            .wait_for_modules(&|_| true, deadline, options.clone())
            .await
        {
            assert!(
                Instant::now() < deadline,
                "could not see the final module states: {error}"
            );
            if self.service.as_mut().unwrap().try_wait().unwrap().is_some() {
                self.start_service().await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.nothing_ran_at_once();
        for entry in fs::read_dir(self.install_folder()).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(
                !name.to_string_lossy().starts_with(".ck-restore"),
                "{name:?}"
            );
        }
    }

    /// Bring a restore to its end, or to where it was before, whatever cuts it on
    /// the way. Does what a person can do: wait, start the computer again, ask
    /// for the same again.
    async fn end(&mut self, undo: bool) {
        let started = Instant::now();
        // Each real part needs some seconds to start again after its turn.
        let limit = if self.patience.is_some() {
            LIMIT * 10
        } else {
            LIMIT * 2
        };
        let mut shown: Option<Shown> = None;
        let mut idle = Instant::now();
        let mut asked = false;
        loop {
            assert!(
                started.elapsed() < limit,
                "it never ended: {:?}\n{}",
                self.try_status().await,
                self.ck_log_end()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
            let service = self.service.as_mut().unwrap();
            if service.try_wait().unwrap().is_some() {
                self.start_service().await;
                idle = Instant::now();
            }
            let Some(status) = self.try_status().await else {
                continue;
            };
            let run = status.run.as_ref();
            let state = run.map(|run| &run.state);
            if state == Some(&RestoreStatusState::Running) && run.unwrap().alive {
                idle = Instant::now();
                continue;
            }
            let over = if undo {
                run.is_none()
            } else {
                state == Some(&RestoreStatusState::Done)
            };
            if over {
                break;
            }
            // Give a worker that the service starts by itself a moment.
            let waiting = asked && state == Some(&RestoreStatusState::Running);
            let answered = shown.as_mut().is_none_or(Shown::ended);
            if (waiting || !answered) && idle.elapsed() < Duration::from_secs(2) {
                continue;
            }
            let id = run.map(|run| run.run.clone());
            if !undo {
                self.give_recovery_key();
            }
            shown = Some(match (undo, id) {
                (true, Some(id)) => self.show(&["--undo", &id]),
                (true, None) => unreachable!(),
                (false, Some(id)) => self.show(&["--continue", &id]),
                (false, None) => self.show(&["--backup", BACKUP]),
            });
            asked = true;
            idle = Instant::now();
        }
    }

    /// Hand the recovery key to a real vault, as `ck` does after a person typed it.
    /// The vault asks the stand-in for Backup and Restore whether it opens the backup.
    fn give_recovery_key(&self) -> bool {
        let Some(words) = &self.recovery_words else {
            return true;
        };
        let mut helper = Command::new(self.program("ck-claustrum"));
        self.isolate(&mut helper);
        let said = helper
            .env(
                "SUBC_CONNECTION_FILE",
                self.root.join("run/subc-connection.json"),
            )
            .args(["restore-key", "--stdin"])
            .stdin(fs::File::open(words).unwrap())
            .output()
            .unwrap();
        println!(
            "$ ck-claustrum restore-key: {:?} {}{}",
            said.status.code(),
            String::from_utf8_lossy(&said.stdout),
            String::from_utf8_lossy(&said.stderr)
        );
        said.status.success()
    }

    /// Whether two programs that change data were ever at work together, or a
    /// module ran while its own data was exchanged.
    fn nothing_ran_at_once(&self) {
        let log = fs::read_to_string(self.root.join("fixture/log")).unwrap_or_default();
        let mut open: Option<Value> = None;
        for line in log.lines() {
            let row: Value = serde_json::from_str(line).unwrap();
            let changes = matches!(row["what"].as_str(), Some("place" | "undo"));
            match (&open, row["at"] == "begin") {
                (Some(at_work), true)
                    if changes
                        || (row["module"] == at_work["module"] && row["module"] != "talker") =>
                {
                    panic!("two at once: {at_work} and {row}")
                }
                (None, true) if changes => open = Some(row),
                (Some(at_work), false) if row["pid"] == at_work["pid"] => open = None,
                _ => (),
            }
        }
        assert_eq!(open, None, "a program never ended");
    }

    /// End the worker of this run at once, and nothing that it started.
    #[cfg(unix)]
    fn kill_worker(&self, run: &str) {
        let output = Command::new("pkill")
            .args(["-KILL", "-f", &format!("restore --worker {run}")])
            .output();
        assert!(output.unwrap().status.success(), "no worker to end");
    }

    /// What lies in the modules' folders, apart from what `bystander` has.
    fn files(&self) -> Files {
        let mut files = Files::new();
        for module in PARTS.iter().chain(&[BYSTANDER]) {
            collect(&self.install_folder(), &self.data(module), &mut files);
        }
        files
    }
}

/// A `ck` that shows a restore. Ending it changes nothing about the restore.
struct Shown(Child);

impl Shown {
    fn ended(&mut self) -> bool {
        self.0.try_wait().unwrap().is_some()
    }
}

impl Drop for Shown {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn collect(root: &Path, folder: &Path, files: &mut Files) {
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect(root, &path, files);
        // A started module soon deletes this one, and it's no data.
        } else if !path.ends_with(UNDONE_NAME) {
            let name = path.strip_prefix(root).unwrap().to_string_lossy();
            files.insert(name.replace('\\', "/"), fs::read_to_string(&path).unwrap());
        }
    }
}

fn key() -> SigningKey {
    SigningKey::from_bytes(&[0x42; 32])
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// The modules' folders once everything is back.
fn restored() -> Files {
    let mut files: Files = PARTS[..3]
        .iter()
        .map(|module| {
            (
                format!("{module}/store.db"),
                format!("{module} store source from the backup"),
            )
        })
        .collect();
    for file in ["one", "two"] {
        files.insert(
            format!("keeper/notes/{file}"),
            format!("keeper notes {file} from the backup"),
        );
    }
    for (name, text) in [
        ("keeper/neighbour", "never touched"),
        ("talker/store.db", "talker old store"),
        (
            "talker/keys/talker-store",
            "talker store source from the backup",
        ),
        ("bystander/store.db", "bystander old store"),
    ] {
        files.insert(name.into(), text.into());
    }
    files
}

/// `before`, and what a running module was given, which stays there.
fn taken_back(mut before: Files) -> Files {
    let kept = "talker/keys/talker-store";
    before.insert(kept.into(), restored()[kept].clone());
    before
}

/// Do the same with many computers at once, each in a folder of its own.
fn each<T: Send, F: std::future::Future<Output = ()>>(
    cases: impl IntoIterator<Item = T>,
    work: impl Fn(T) -> F + Sync,
) {
    let cases = std::sync::Mutex::new(cases.into_iter().collect::<Vec<_>>().into_iter());
    let at_once = std::thread::available_parallelism().map_or(2, |cpus| cpus.get().min(8));
    std::thread::scope(|scope| {
        for _ in 0..at_once {
            scope.spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                loop {
                    let Some(case) = cases.lock().unwrap().next() else {
                        break;
                    };
                    runtime.block_on(work(case));
                }
            });
        }
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_comes_back_and_can_be_taken_back() {
    let rig = Rig::start().await;
    rig.modules_run(|_| true).await;
    let before = rig.files();
    assert!(rig.ck(&["--backup", BACKUP]).status.success());
    assert_eq!(rig.files(), restored());
    rig.modules_run(|_| true).await;
    // A part looks for both after the service has already seen it start. The lines are
    // read as JSON, because the order of their members depends on how serde_json was built.
    let written = |part: &str, at: &str| {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(30) {
            let log = fs::read_to_string(rig.root.join("fixture/log")).unwrap();
            // The last line may still be half written.
            let mut lines = log
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok());
            if lines.any(|line| line["module"] == part && line["at"] == at) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    };
    for part in ["copier", "keeper"] {
        assert!(
            written(part, &format!("{part} old store")),
            "{part} finds what was here before"
        );
        assert!(written(part, "start"), "{part} may read the confirmed plan");
    }
    let done = rig.status().await;
    assert_eq!(done.state, RestoreStatusState::Done);
    assert!(rig.ck(&["--undo", &done.run]).status.success());
    assert_eq!(rig.files(), taken_back(before));
    rig.modules_run(|_| true).await;
    rig.nothing_ran_at_once();
    for part in ["copier", "keeper"] {
        assert!(written(part, &done.run), "{part} is told of the undo");
    }
    // Nothing is left to take back, so nothing is announced either.
    let again = rig.ck(&["--undo", &done.run]);
    assert!(!again.status.success());
    let shown = String::from_utf8_lossy(&again.stdout);
    assert!(!shown.contains("is taken back, too"), "{shown}");
}

#[test]
fn a_stop_in_any_phase_can_be_continued_and_taken_back() {
    let phases = [
        ("here", Phase::Here),
        ("prepare", Phase::Prepare),
        ("check", Phase::Check),
        ("place", Phase::Place),
        ("start", Phase::Start),
    ];
    let cases = phases
        .into_iter()
        .flat_map(|phase| [(phase, false), (phase, true)]);
    each(cases, |((word, phase), undo)| async move {
        // `mover` takes its data over in its own program, `copier` at its start.
        let module = if phase == Phase::Start {
            "copier"
        } else {
            "mover"
        };
        let mut rig = Rig::start().await;
        rig.case = format!("stop in {word}, take back: {undo}");
        rig.ready_for_restore().await;
        let before = rig.files();
        // Status polling can miss a short-lived phase on a busy runner. Keep
        // the fixture in this phase until the test asks the service to stop.
        let park = matches!(phase, Phase::Here | Phase::Check | Phase::Place);
        let flag = format!("{}-{word}-{module}", if park { "park" } else { "stuck" });
        rig.flag(&flag, "");
        let (_shown, run) = rig.begin_until(module, phase).await;
        if park {
            rig.wait_for_fixture_output(&format!("fixture/parked-{word}-{module}"), "ready")
                .await;
        }
        assert!(rig.ck(&["--stop", &run]).status.success());
        rig.unflag(&flag);
        let stopped = rig.status().await;
        assert_eq!(stopped.state, RestoreStatusState::Stopped);
        let changed = matches!(phase, Phase::Check | Phase::Place | Phase::Start);
        // A stopped placement is taken back before the module runs again.
        rig.modules_run(|_| true).await;
        if phase == Phase::Start {
            // It was put back before the restore stopped.
            assert_eq!(rig.files(), before);
        }
        assert_eq!(stopped.changed, changed && phase != Phase::Start);
        if !undo {
            rig.see_through(false).await;
            assert_eq!(rig.files(), restored());
        } else if stopped.can.contains(&RestoreAction::Undo) {
            rig.see_through(true).await;
            assert_eq!(rig.files(), before);
        } else {
            assert_eq!(rig.files(), before);
            assert!(rig.ck(&["--dismiss", &run]).status.success());
        }
    });
}

#[test]
fn a_refusal_in_any_phase_leaves_that_module_as_it_was() {
    let mut cases = Vec::new();
    for (phase, modules) in [
        // `ck` moves the files of `copier` itself.
        ("here", &["mover", "talker"][..]),
        ("prepare", &["copier", "mover", "talker"]),
        ("check", &["mover", "talker"]),
        ("place", &["mover", "talker"]),
        ("start", &["copier", "keeper", "mover"]),
        // A folder that `ck` can't verify is its own refusal.
        ("digest", &["copier", "mover", "talker"]),
        ("source", &["copier", "mover", "talker"]),
    ] {
        for module in modules {
            cases.extend([(phase, *module, false), (phase, *module, true)]);
        }
    }
    each(cases, |(phase, module, undo)| async move {
        let mut rig = Rig::start().await;
        rig.case = format!("{module} refuses {phase}, take back: {undo}");
        rig.ready_for_restore().await;
        let before = rig.files();
        let flag = match phase {
            "digest" => format!("bare-digest-{module}"),
            "source" => format!("wrong-source-{module}"),
            _ => format!("refuse-{phase}-{module}"),
        };
        rig.flag(&flag, "");
        let refused = rig.ck(&["--backup", BACKUP]);
        assert_eq!(refused.status.code(), Some(1));
        let stdout = String::from_utf8_lossy(&refused.stdout);
        // Exit 1 alone also means that planning or confirmation failed before a run existed.
        assert!(
            stdout.contains("CortexKit is bringing the backup back."),
            "{}: restore did not start: {}",
            rig.case,
            String::from_utf8_lossy(&refused.stderr)
        );
        if phase == "source" {
            assert!(stdout.contains(&format!(
                "\n  {module}: CortexKit could not verify the prepared backup files"
            )));
        }
        // `mover` comes after `copier`. A refused first look at this computer ends it all.
        assert_eq!(
            stdout.contains("\n  Not tried because of that: mover.\n"),
            module == "copier",
            "{}: {stdout}",
            rig.case
        );
        rig.unflag(&flag);
        let run = rig.status().await;
        let left_out = |part: &str| {
            phase == "here" || part == module || (module == "copier" && part == "mover")
        };
        let expected = |file: &str| {
            let part = file.split('/').next().unwrap();
            part == BYSTANDER || left_out(part)
        };
        // What failed is as it was, and everything else has come back.
        let mut files: Files = before
            .iter()
            .filter(|(file, _)| expected(file))
            .chain(restored().iter().filter(|(file, _)| !expected(file)))
            .map(|(file, text)| (file.clone(), text.clone()))
            .collect();
        assert_eq!(
            rig.files(),
            files,
            "{}: {:?}\nModule rows (with causes): {:#?}\nWorker journal:\n{}",
            rig.case,
            run.state,
            run.modules,
            fs::read_to_string(
                rig.install_folder()
                    .join(format!("restores/{}.jsonl", run.run))
            )
            .unwrap_or_else(|error| format!("Could not read the worker journal: {error}")),
        );
        if phase == "here" {
            assert_eq!(run.state, RestoreStatusState::Stopped);
            assert!(!run.changed);
            rig.modules_run(|_| true).await;
        } else {
            assert_eq!(run.state, RestoreStatusState::Partial);
            let row = run.modules.iter().find(|row| row.module == module).unwrap();
            let cause = &row.causes.as_ref().unwrap().as_slice()[0];
            let code = if matches!(phase, "digest" | "source") {
                "folder_unreadable"
            } else {
                "fixture_refused"
            };
            assert_eq!(cause.code, code);
            if phase == "start" {
                // What the start wrote beside its code arrives, and a cause without
                // an owner is the part's own.
                assert_eq!(cause.module.as_deref(), Some(module));
                assert_eq!(json!(cause.values), json!({"needs_bytes": 4096}));
                let other = &row.causes.as_ref().unwrap().as_slice()[1];
                assert_eq!(other.module.as_deref(), Some("claustrum"));
            }
            rig.modules_run(|part| part == "talker" || !left_out(part))
                .await;
        }
        if !undo {
            // The folder without a digest stays the confirmed one.
            if !matches!(phase, "digest" | "source") {
                rig.see_through(false).await;
                assert_eq!(rig.files(), restored());
            }
        } else if phase == "here" {
            assert!(rig.ck(&["--dismiss", &run.run]).status.success());
        } else {
            rig.see_through(true).await;
            files = before;
            if module != "talker" {
                files = taken_back(files);
            }
            assert_eq!(rig.files(), files);
        }
    });
}

/// The plan says what a restore would delete for good, so without that answer there
/// is no plan.
#[tokio::test(flavor = "multi_thread")]
async fn a_part_that_cannot_say_what_is_here_ends_the_plan() {
    let rig = Rig::start().await;
    rig.modules_run(|_| true).await;
    let plan = ["--plan", "--backup", BACKUP];
    // Nobody calls a program that has no restore command.
    rig.flag("refuse-plan-copier", "");
    // This one's running module says it, not its program.
    rig.flag("refuse-plan-mover", "");
    assert!(rig.ck(&plan).status.success());
    rig.flag("refuse-plan-talker", "");
    let refused = rig.ck(&plan);
    assert!(!refused.status.success());
    let shown = String::from_utf8_lossy(&refused.stderr);
    assert!(shown.contains("talker"), "{shown}");
}

#[tokio::test(flavor = "multi_thread")]
async fn restore_here_shows_the_refusal_sentence_from_a_reply_a_route_error_or_a_program() {
    let rig = Rig::start().await;
    rig.ready_for_restore().await;
    let sentence = "Hub residence has not caught up.";
    for (flag, module) in [
        ("sentence-here-reply-mover", "mover"),
        ("sentence-here-route-mover", "mover"),
        ("sentence-plan-talker", "talker"),
    ] {
        rig.flag(flag, " \nHub residence\u{7} has\r\nnot caught up.  ");
        let output = rig.ck(&["--plan", "--backup", BACKUP]);
        assert_eq!(output.status.code(), Some(1));
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(text.contains(&format!("CortexKit could not check what would be lost on this computer. Nothing has changed. {module} says: {sentence}")), "{flag}: {text}");
        let output = rig.ck(&["--plan", "--backup", BACKUP, "--json"]);
        assert_eq!(output.status.code(), Some(1));
        let event: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(event["code"], "connect_first", "{flag}: {event}");
        assert_eq!(event["sentence"], sentence, "{flag}: {event}");
        assert_eq!(
            event["causes"][0]["code"], "connect_first",
            "{flag}: {event}"
        );
        assert_eq!(event["causes"][0]["module"], module, "{flag}: {event}");
        rig.unflag(flag);
    }
    assert!(rig.try_status().await.unwrap().run.is_none());
    assert!(rig.questions().is_empty());
}

async fn start_with_check_first() -> Rig {
    let mut rig = Rig::install_with_rules(false, true);
    rig.start_service().await;
    rig.ready_for_restore().await;
    rig
}

fn fixture_steps(rig: &Rig, module: &str, phase: &str, at: &str) -> usize {
    fs::read_to_string(rig.root.join("fixture/log"))
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|row| row["module"] == module && row["what"] == phase && row["at"] == at)
        .count()
}

async fn check_first_sentence(sent: &str, expected: &str) {
    let mut rig = start_with_check_first().await;
    let before = rig.files();
    rig.flag("sentence-check-mover", sent);
    let output = rig.ck(&["--backup", BACKUP]);
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("The restore stopped. Nothing changed."),
        "{stdout}"
    );
    assert_eq!(stdout.matches(expected).count(), 1, "{stdout}");
    assert!(!stdout.contains("gave a reason: connect_first"), "{stdout}");
    assert!(!stdout.contains('\u{1b}'), "{stdout}");
    assert_eq!(rig.files(), before);
    assert_eq!(fixture_steps(&rig, "engram", "prepare", "copier"), 0);
    rig.modules_run(|_| true).await;

    // The part's own words are stored, not just sent to the watching terminal.
    rig.kill_service();
    rig.start_service().await;
    let status = rig.service().await.restore_status().await.unwrap();
    let run = &status["run"];
    assert_eq!(run["state"], "stopped");
    assert_eq!(run["sentence"], expected);
    assert_eq!(run["causes"][0]["code"], "connect_first");
    let row = run["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["module"] == "mover")
        .unwrap();
    assert_eq!(row["sentence"], expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn check_first_refusal_sentence_reaches_ck_and_restore_status() {
    let sentence = "First connect this computer with ‹Fern Study›. Then start the restore again.";
    check_first_sentence(&format!("  {sentence}\n"), sentence).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn check_first_hostile_sentence_is_one_bounded_paragraph() {
    let text = format!(" \nFirst\0\u{1b}\r\n connect.\t{}\u{7}", "é".repeat(10_000));
    let expected = format!("First connect. {}", "é".repeat(585));
    assert_eq!(expected.chars().count(), 600);
    check_first_sentence(&text, &expected).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn check_first_is_not_repeated_after_the_service_restarts() {
    let mut rig = start_with_check_first().await;
    rig.flag("stuck-prepare-copier", "");
    let shown = rig.show(&["--backup", BACKUP]);
    let run = rig.wait_for_step("copier", Phase::Prepare).await.unwrap();
    assert_eq!(fixture_steps(&rig, "mover", "check", "end"), 1);
    rig.kill_service();
    drop(shown);
    rig.start_service().await;
    rig.unflag("stuck-prepare-copier");
    let output = rig.ck(&["--continue", &run]);
    assert!(output.status.success());
    assert_eq!(rig.files(), restored());
    assert_eq!(fixture_steps(&rig, "mover", "check", "end"), 2);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn check_first_is_retried_by_continue_after_the_driver_ends_mid_check() {
    let rig = start_with_check_first().await;
    rig.flag("park-check-mover", "");
    let (shown, run) = rig.begin_until("mover", Phase::Check).await;
    let timeout = tokio::time::timeout(LIMIT, async {
        while !rig.root.join("fixture/parked-check-mover").is_file() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    timeout.await.expect("the part reached its first check");
    assert_eq!(fixture_steps(&rig, "engram", "prepare", "copier"), 0);
    rig.kill_worker(&run);
    drop(shown);
    let _continuing = rig.show(&["--continue", &run]);
    rig.wait_for_fixture_output("ck.log", "The restore goes on.")
        .await;
    rig.unflag("park-check-mover");
    tokio::time::timeout(LIMIT, async {
        while rig.status().await.state != RestoreStatusState::Done {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the continued restore finished");
    assert_eq!(fixture_steps(&rig, "mover", "check", "begin"), 3);
    assert_eq!(rig.files(), restored());
}

/// A part that ends as soon as it starts keeps the data that it had.
#[tokio::test(flavor = "multi_thread")]
async fn a_part_that_does_not_start_keeps_its_data() {
    let mut rig = Rig::install();
    rig.start_service().await;
    rig.modules_run(|_| true).await;
    rig.flag("dead-program-copier", "");
    let of_the_part = |files: Files| -> Files {
        files
            .into_iter()
            .filter(|(path, _)| path.starts_with("copier/"))
            .collect()
    };
    let before = of_the_part(rig.files());
    rig.ck(&["--backup", BACKUP]);
    let run = rig.status().await;
    assert_eq!(run.state, RestoreStatusState::Partial);
    let row = run.modules.iter().find(|row| row.module == "copier");
    let causes = row.and_then(|row| row.causes.as_ref()).unwrap().as_slice();
    assert_eq!(causes[0].code, "module_start_failed");
    assert_eq!(of_the_part(rig.files()), before);
}

/// On Windows such a program always ends with its worker.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_outlives_its_worker_is_waited_for() {
    for phase in [Phase::Place, Phase::Undo] {
        let mut rig = Rig::start().await;
        let before = rig.files();
        let flag = format!("park-{}-mover", phase.as_str());
        if phase == Phase::Undo {
            assert!(rig.ck(&["--backup", BACKUP]).status.success());
        }
        rig.flag(&flag, "wait");
        let run = if phase == Phase::Place {
            rig.begin_until("mover", phase).await.1
        } else {
            let run = rig.status().await.run;
            let shown = rig.show(&["--undo", &run]);
            rig.until_undo_begins().await;
            drop(shown);
            run
        };
        let parked = rig
            .root
            .join("fixture")
            .join(format!("parked-{}-mover", phase.as_str()));
        let waited = tokio::time::timeout(LIMIT, async {
            while !parked.is_file() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        if waited.is_err() {
            rig.unflag(&flag);
            panic!("the module's command didn't reach the barrier");
        }
        let held = rig.files();
        rig.kill_worker(&run);
        let observed = tokio::time::timeout(LIMIT, async {
            loop {
                if rig.try_status().await.and_then(|status| status.run).and_then(|run| run.summary)
                    .is_some_and(|summary| summary == "The restore command for mover is still running. Nothing goes on until it ends.") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await;
        let while_locked = rig.files();
        rig.unflag(&flag);
        assert!(
            observed.is_ok(),
            "the replacement worker didn't report the lock wait"
        );
        assert_eq!(
            while_locked, held,
            "no data is moved until the earlier command is done"
        );
        rig.see_through(phase == Phase::Undo).await;
        let expected = if phase == Phase::Place {
            restored()
        } else {
            taken_back(before)
        };
        assert_eq!(rig.files(), expected);
    }
}

#[test]
fn a_stop_while_data_is_taken_back_can_only_continue_the_undo() {
    each([true, false], |undo| async move {
        let mut rig = Rig::start().await;
        rig.case = format!("stop an undo, then go on with it: {undo}");
        let before = rig.files();
        assert!(rig.ck(&["--backup", BACKUP]).status.success());
        let run = rig.status().await.run;
        rig.flag("slow-undo-mover", "1500");
        let _shown = rig.show(&["--undo", &run]);
        rig.until_undo_begins().await;
        assert!(rig.ck(&["--stop", &run]).status.success());
        rig.unflag("slow-undo-mover");
        assert_eq!(rig.status().await.state, RestoreStatusState::Stopped);
        // Some have their old data again and some don't, so none of them runs.
        rig.modules_run(|module| !PARTS[..3].contains(&module))
            .await;
        let resume = if undo { "--undo" } else { "--continue" };
        assert!(rig.ck(&[resume, &run]).status.success());
        assert!(rig.try_status().await.unwrap().run.is_none());
        rig.modules_run(|_| true).await;
        rig.nothing_ran_at_once();
        assert_eq!(rig.files(), taken_back(before));
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_truncated_journal_stays_lost_when_the_next_worker_is_cut() {
    let rig = Rig::start().await;
    assert!(rig.ck(&["--backup", BACKUP]).status.success());
    let status = rig.status().await;
    assert_eq!(status.state, RestoreStatusState::Done, "{status:?}");
    let run = status.run;
    let journal = rig.install_folder().join(format!("restores/{run}.jsonl"));
    let open = |path: &Path| {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap()
    };
    let lock = open(&journal.with_extension("lock"));
    tokio::time::timeout(LIMIT, async {
        while lock.try_lock().is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the finished worker releases its journal");
    let bytes = fs::read(&journal).unwrap();
    let first = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .expect("complete first row");
    let record = open(&journal);
    record.set_len((first + 1) as u64).unwrap();
    record.sync_all().unwrap();
    drop((record, lock));
    // The first worker is cut after writing its start, but before asking for
    // an opening. A later worker must not mistake that start for recovery.
    #[cfg(target_os = "linux")]
    fs::write(rig.root.join("cuts/worker"), "4\n").unwrap();
    for _ in 0..2 {
        assert_eq!(rig.ck(&["--undo", &run]).status.code(), Some(1));
        let status = rig.status().await;
        assert_eq!(status.state, RestoreStatusState::Stopped);
        let mover = status.modules.iter().find(|row| row.module == "mover");
        let cause = &mover.unwrap().causes.as_ref().unwrap().as_slice()[0];
        assert_eq!(cause.code, "record_lost");
        assert_eq!(rig.files(), restored());
    }
    #[cfg(target_os = "linux")]
    assert_eq!(
        fs::read_to_string(rig.root.join("cuts/fired")).unwrap(),
        "worker\n"
    );
    assert_eq!(rig.ck(&["--continue", &run]).status.code(), Some(1));
    assert_eq!(rig.status().await.state, RestoreStatusState::Stopped);
    assert_eq!(rig.files(), restored());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_restore_ends_the_way_back_of_the_first() {
    let rig = Rig::start().await;
    assert!(rig.ck(&["--backup", BACKUP]).status.success());
    let first = rig.status().await.run;
    assert!(rig.ck(&["--backup", BACKUP]).status.success());
    let second = rig.status().await;
    assert_ne!(second.run, first);
    assert_eq!(second.state, RestoreStatusState::Done);
    assert!(!rig.ck(&["--undo", &first]).status.success());
    // It goes back to what the first one brought, and no further.
    assert!(rig.ck(&["--undo", &second.run]).status.success());
    assert_eq!(rig.files(), restored());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_module_that_was_switched_off_gets_its_data_and_stays_off() {
    let mut rig = Rig::install();
    let settings = rig.root.join("config/cortexkit/subc.jsonc");
    let mut config: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    config["modules"]["copier"]["enabled"] = false.into();
    fs::write(&settings, config.to_string()).unwrap();
    rig.start_service().await;
    let before = rig.files();
    assert!(rig.ck(&["--backup", BACKUP]).status.success());
    rig.modules_run(|module| module != "copier").await;
    let done = rig.status().await;
    assert_eq!(done.state, RestoreStatusState::Done);
    let mut expected = restored();
    let marker = rig.data("copier").join("restored.json");
    // It takes its data over whenever the person switches it on.
    expected.insert(
        "copier/restored.json".into(),
        fs::read_to_string(marker).unwrap(),
    );
    assert_eq!(rig.files(), expected);
    assert!(rig.ck(&["--undo", &done.run]).status.success());
    assert_eq!(rig.files(), taken_back(before));
    // It never ran on the backup's data, so nothing due can have been done there.
    assert!(!rig.data("copier").join(UNDONE_NAME).exists());
    rig.modules_run(|module| module != "copier").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_plan_names_the_lost_computer_and_the_restore_works_after_it_is_removed() {
    let mut rig = Rig::install();
    rig.flag("lost-in-account", "");
    rig.backup_computer("22222222222222222222222222222222", '2');
    rig.start_service().await;
    let plan = rig.ck(&["--plan", "--backup", BACKUP]);
    assert!(plan.status.success());
    let instruction = "Study is still in your account. Remove it before you start: in Alfonso under Computers, or with `ck account devices remove 'Study'`.";
    assert!(String::from_utf8_lossy(&plan.stdout).contains(instruction));
    assert!(!String::from_utf8_lossy(&plan.stdout).contains("leaves your account"));
    let refused = rig.ck(&["--backup", BACKUP]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains(instruction));
    assert!(rig.try_status().await.unwrap().run.is_none());
    assert!(rig.questions().is_empty());

    rig.unflag("lost-in-account");
    rig.wait_for_fixture_output("fixture/log", r#""at":"one""#)
        .await;
    let started = rig.ck(&["--backup", BACKUP]);
    assert!(started.status.success());
    let text = String::from_utf8_lossy(&started.stdout);
    assert!(text.contains("Study isn't in your account any more."));
    assert!(!text.contains("Nobody knows which computer"));
    let questions = rig.questions();
    assert_eq!(questions.len(), 1);
    assert!(questions[0].starts_with("Bring back the backup of "));
    assert!(questions[0].contains("? 4 parts come back."));
    assert!(!questions[0].contains("Study"));
    rig.see_through(false).await;
    assert_eq!(rig.files(), restored());
}

#[tokio::test(flavor = "multi_thread")]
async fn restore_undo_names_the_backup_without_using_its_unconfirmed_name_in_the_start_question() {
    let mut rig = Rig::install();
    rig.backup_computer("22222222222222222222222222222222", '2');
    rig.start_service().await;
    rig.ready_for_restore().await;
    let started = rig.ck(&["--backup", BACKUP]);
    assert!(started.status.success());
    let status = rig.status().await;
    assert_eq!(status.lost.name, "Study");
    assert!(!status.lost_removed);
    let question = &rig.questions()[0];
    assert!(!question.contains("Study"));
    // The terminal says the name instead, at the top of the plan and right above the question.
    let when = question
        .strip_prefix("Bring back the backup of ")
        .and_then(|rest| rest.split_once(", onto this computer? "))
        .unwrap()
        .0;
    let text = String::from_utf8_lossy(&started.stdout);
    assert!(text.starts_with(&format!(
        "Bring back the backup of Study from {when}, onto this computer\n"
    )));
    let (plan, _) = text
        .split_once("CortexKit is bringing the backup back.")
        .unwrap();
    assert!(
        plan.ends_with(&format!(
            "\nNext, confirm that the backup of Study from {when}, comes back onto this computer.\n"
        )),
        "{text}"
    );
    assert!(rig.ck(&["--undo", &status.run]).status.success());
    assert!(rig.questions()[1].starts_with("Take back the restore of “Study” from "));
}

#[tokio::test(flavor = "multi_thread")]
async fn ck_waits_for_the_list_and_brings_back_this_computer() {
    let mut rig = Rig::install();
    rig.flag("wait-computers", "");
    rig.start_service().await;
    let machine_id = rig
        .service()
        .await
        .server_describe()
        .await
        .unwrap()
        .machine_id
        .unwrap();
    rig.backup_computer(&machine_id, '1');
    let mut shown = rig.show(&["--backup", BACKUP]);
    rig.wait_for_fixture_output("ck.log", "Waiting for CortexKit to confirm")
        .await;
    assert!(rig.try_status().await.unwrap().run.is_none());
    assert!(rig.questions().is_empty());

    rig.unflag("wait-computers");
    rig.wait_for_fixture_output("ck.log", "Bring back this computer")
        .await;
    assert!(shown.0.wait().unwrap().success());
    // An hour before the backup began.
    let plan = fs::read_to_string(rig.root.join("ck.log")).unwrap();
    assert!(plan.contains("Begun after 1798282800000"), "{plan}");
    let questions = rig.questions();
    assert_eq!(questions.len(), 1);
    assert!(questions[0].starts_with("Bring back this computer from its backup of "));
    let log = fs::read_to_string(rig.root.join("fixture/log")).unwrap();
    assert!(
        log.lines()
            .filter(|line| line.contains(r#""what":"inventory""#))
            .count()
            > 1
    );
    rig.see_through(false).await;
    assert_eq!(rig.files(), restored());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_backup_part_blocks_a_new_plan_but_not_undo() {
    let mut rig = Rig::start().await;
    let before = rig.files();
    rig.see_through(false).await;
    let done = rig.status().await;
    assert_eq!(rig.files(), restored());

    rig.flag("version-engram", "0.1.99");
    let client = rig.service().await;
    client.supervisor_restart("engram", None).await.unwrap();
    let deadline = Instant::now() + LIMIT;
    loop {
        let catalog = client.catalog_snapshot(Some("engram")).await.unwrap();
        if catalog
            .modules
            .iter()
            .any(|row| row.ready && row.module_version.as_deref() == Some("0.1.99"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the older backup part did not start"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let refused = rig.ck(&["--backup", BACKUP]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains(
        "Update these parts first: Backup and Restore. Run ck upgrade, then start this again."
    ));
    assert_eq!(rig.status().await.run, done.run);

    assert!(rig.ck(&["--undo", &done.run]).status.success());
    rig.see_through(true).await;
    assert_eq!(rig.files(), taken_back(before));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_that_stands_still_ends_by_itself() {
    let mut rig = Rig::install();
    rig.patience = Some(2000);
    rig.start_service().await;
    rig.flag("stuck-prepare-mover", "");
    assert_eq!(rig.ck(&["--backup", BACKUP]).status.code(), Some(1));
    let run = rig.status().await;
    assert_eq!(run.state, RestoreStatusState::Partial);
    let row = run
        .modules
        .iter()
        .find(|row| row.module == "mover")
        .unwrap();
    let cause = &row.causes.as_ref().unwrap().as_slice()[0];
    assert_eq!(cause.code, "download_timed_out");
}

#[tokio::test(flavor = "multi_thread")]
async fn restore_prepare_checks_before_starting_any_download_for_that_module() {
    let rig = Rig::start().await;
    rig.flag("omit-prepared-bytes-mover", "");
    assert_eq!(rig.ck(&["--backup", BACKUP]).status.code(), Some(1));
    let log = fs::read_to_string(rig.root.join("fixture/log")).unwrap();
    let calls: Vec<_> = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["module"] == "engram" && row["at"] == "mover")
        .collect();
    assert!(!calls.is_empty());
    assert!(
        calls.iter().all(|call| call["what"] == "check_only"),
        "{calls:?}"
    );
    let run = rig.status().await;
    let mover = run
        .modules
        .iter()
        .find(|row| row.module == "mover")
        .unwrap();
    assert_eq!(
        mover.causes.as_ref().unwrap().as_slice()[0].code,
        "backup_unreadable"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn restore_marker_cleanup_failure_does_not_repeat_the_modules_undo() {
    let rig = Rig::start().await;
    assert_eq!(rig.ck(&["--backup", BACKUP]).status.code(), Some(0));
    let run = rig.status().await.run;
    rig.flag("block-cleanup-mover", "");
    assert_eq!(rig.ck(&["--undo", &run]).status.code(), Some(1));
    assert_eq!(rig.status().await.state, RestoreStatusState::Stopped);
    let taken = rig.install_folder().join(format!(
        "restores/{run}/undo/mover/taken-back/restored-progress.json"
    ));
    assert_eq!(fs::read(&taken).unwrap(), b"occupied");
    fs::remove_file(&taken).unwrap();
    rig.unflag("block-cleanup-mover");
    assert_eq!(rig.ck(&["--undo", &run]).status.code(), Some(0));
    assert_eq!(fs::read(taken).unwrap(), b"last attempt");
    let log = fs::read_to_string(rig.root.join("fixture/log")).unwrap();
    assert_eq!(
        log.lines()
            .filter(|line| line.contains(r#""what":"undo""#) && line.contains(r#""at":"begin""#))
            .count(),
        1
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn restore_accepts_a_link_above_the_installation_and_module_data() {
    let mut rig = Rig::install();
    let data = rig.root.join("data");
    let actual = rig.root.join("actual-data");
    fs::rename(&data, &actual).unwrap();
    std::os::unix::fs::symlink(&actual, &data).unwrap();
    rig.start_service().await;
    assert_eq!(rig.ck(&["--backup", BACKUP]).status.code(), Some(0));
    let run = rig.status().await.run;
    assert_eq!(rig.ck(&["--undo", &run]).status.code(), Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn restore_blocks_upgrade_and_undo_before_questions_and_uninstall_names_stop() {
    let rig = Rig::start().await;
    rig.flag("stuck-prepare-copier", "");
    let (_shown, run) = rig.begin_until("copier", Phase::Prepare).await;
    for (args, expected) in [
        (&["upgrade"][..], "then update.".to_owned()),
        (&["upgrade", "--undo"][..], "then update.".to_owned()),
        (
            &["setup", "--uninstall"][..],
            format!("ck restore --stop {run}"),
        ),
    ] {
        let mut command = Command::new(rig.program("ck"));
        rig.isolate(&mut command);
        let output = command.args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(text.contains(&expected), "{args:?}: {text}");
        assert!(!text.contains("Verify it's you"), "{args:?}: {text}");
    }
    assert_eq!(rig.ck(&["--stop", &run]).status.code(), Some(0));
}

const RECOVERY_QUESTION: &str = "Type the 24 words of your recovery key.";

const VAULT_WAIT: &str = "The Credential Vault is locked. Enter its password with `ck auth unlock`. The restore then goes on by itself.";

async fn vault_run_status(rig: &Rig, ready: impl Fn(&Value) -> bool) -> Value {
    let service = rig.service().await;
    let deadline = Instant::now() + LIMIT;
    loop {
        let run = service.restore_status().await.unwrap()["run"].clone();
        if ready(&run) {
            return run;
        }
        assert!(
            run.is_null() || run["state"] == "running",
            "unexpected outcome: {run}"
        );
        assert!(Instant::now() < deadline, "last run status: {run}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn vault_health_is(rig: &Rig, reason: Option<&str>) {
    let service = rig.service().await;
    let deadline = Instant::now() + LIMIT;
    loop {
        let reports = service.supervisor_health_reports().await.unwrap();
        if reports.into_modules().iter().any(|module| {
            let entry = module.entry();
            entry.module_id == "claustrum"
                && entry.last_probe_ms.is_some()
                && entry
                    .metrics
                    .as_ref()
                    .and_then(|metrics| metrics["locked"].as_str())
                    == reason
        }) {
            return;
        }
        assert!(Instant::now() < deadline, "vault never reported {reason:?}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn waiting_for_vault(run: &Value) -> bool {
    run["notice"] == WAITING_FOR_VAULT
}

fn assert_no_restore_refusal(run: &Value) {
    assert!(run["causes"].as_array().is_none_or(Vec::is_empty), "{run}");
    for module in run["modules"].as_array().unwrap() {
        assert!(
            module["causes"].as_array().is_none_or(Vec::is_empty),
            "{module}"
        );
    }
}

#[tokio::test]
async fn restore_waits_for_vault_past_silence_and_a_service_restart() {
    let mut rig = Rig::install_with_vault(true);
    let silence_ms = 3000;
    rig.patience = Some(silence_ms);
    rig.flag("locked-health-claustrum", "password_needed");
    let before = rig.files();
    rig.start_service().await;
    vault_health_is(&rig, Some("password_needed")).await;
    let _shown = rig.show(&["--backup", BACKUP]);
    let wait = vault_run_status(&rig, waiting_for_vault).await;
    assert_eq!(wait["summary"], VAULT_WAIT);
    assert!(wait["step"].is_null(), "no step was opened: {wait}");
    rig.wait_for_fixture_output("ck.log", VAULT_WAIT).await;
    tokio::time::sleep(Duration::from_millis(silence_ms + 500)).await;
    let status = rig.service().await.restore_status().await.unwrap();
    assert!(waiting_for_vault(&status["run"]));
    assert_eq!(status["run"]["alive"], true);
    assert_eq!(rig.files(), before);

    rig.kill_service();
    rig.start_service().await;
    let after_boot = vault_run_status(&rig, waiting_for_vault).await;
    assert_eq!(after_boot["run"], wait["run"]);
    assert_eq!(rig.files(), before);
    rig.unflag("locked-health-claustrum");
    let done = vault_run_status(&rig, |run| run["state"] == "done").await;
    assert_no_restore_refusal(&done);
    assert_eq!(rig.files(), restored());
}

#[tokio::test]
async fn restore_waits_for_vault_but_can_stop_while_the_login_keyring_is_locked() {
    let mut rig = Rig::install_with_vault(true);
    rig.flag("locked-health-claustrum", "keyring_locked");
    let before = rig.files();
    rig.start_service().await;
    vault_health_is(&rig, Some("keyring_locked")).await;
    let _shown = rig.show(&["--backup", BACKUP]);
    let wait = vault_run_status(&rig, waiting_for_vault).await;
    assert_eq!(
        wait["summary"],
        "The login keyring isn't open yet. The restore goes on by itself when the vault is open."
    );
    let id = wait["run"].as_str().unwrap();
    let stop = rig.ck(&["--stop", id]);
    assert!(stop.status.success());
    assert!(String::from_utf8_lossy(&stop.stdout)
        .contains("The restore stopped while the Credential Vault was locked."));
    let stopped = vault_run_status(&rig, |run| run["state"] == "stopped").await;
    assert_no_restore_refusal(&stopped);
    assert_eq!(rig.files(), before);
}

#[tokio::test]
async fn restore_waits_for_vault_and_retries_a_refused_start() {
    let mut rig = Rig::install_with_vault(true);
    rig.flag("park-start-copier", "");
    rig.start_service().await;
    let (_shown, run) = rig.begin_until("copier", Phase::Start).await;
    rig.wait_for_fixture_output("fixture/log", r#""at":"parked""#)
        .await;
    rig.flag("locked-health-claustrum", "password_needed");
    vault_health_is(&rig, Some("password_needed")).await;
    rig.unflag("park-start-copier");
    rig.wait_for_fixture_output("fixture/log", r#""at":"vault-locked""#)
        .await;
    let wait = vault_run_status(&rig, waiting_for_vault).await;
    assert_eq!(wait["run"], run);
    assert_no_restore_refusal(&wait);
    assert!(rig
        .data("copier")
        .join(cortexkit_restore::folder::REFUSED_NAME)
        .is_file());

    rig.unflag("locked-health-claustrum");
    let done = vault_run_status(&rig, |run| run["state"] == "done").await;
    assert_no_restore_refusal(&done);
    assert_eq!(rig.files(), restored());
    assert_eq!(fixture_steps(&rig, "copier", "run", "begin"), 3);
    assert_eq!(fixture_steps(&rig, "copier", "taken-over", "end"), 1);
}

#[tokio::test]
async fn restore_waits_for_vault_before_releasing_an_open_start_at_boot() {
    let mut rig = Rig::install_with_vault(true);
    rig.flag("park-start-copier", "");
    rig.start_service().await;
    let (_shown, id) = rig.begin_until("copier", Phase::Start).await;
    rig.wait_for_fixture_output("fixture/log", r#""at":"parked""#)
        .await;
    assert_eq!(fixture_steps(&rig, "copier", "run", "begin"), 2);
    rig.kill_service();
    rig.flag("locked-health-claustrum", "password_needed");
    rig.unflag("park-start-copier");
    rig.start_service().await;

    let wait = vault_run_status(&rig, waiting_for_vault).await;
    assert_eq!(wait["run"], id);
    assert_no_restore_refusal(&wait);
    assert_eq!(fixture_steps(&rig, "copier", "run", "begin"), 2);
    rig.unflag("locked-health-claustrum");
    let done = vault_run_status(&rig, |run| run["state"] == "done").await;
    assert_no_restore_refusal(&done);
    assert_eq!(rig.files(), restored());
    assert_eq!(fixture_steps(&rig, "copier", "run", "begin"), 3);
}

#[tokio::test]
async fn restore_waits_for_vault_only_on_forward_steps_not_undo() {
    let mut rig = Rig::install_with_vault(true);
    let before = rig.files();
    rig.start_service().await;
    vault_health_is(&rig, None).await;
    assert!(rig.ck(&["--backup", BACKUP]).status.success());
    let done = rig.status().await;
    rig.flag("locked-health-claustrum", "password_needed");
    vault_health_is(&rig, Some("password_needed")).await;
    assert!(rig.ck(&["--undo", &done.run]).status.success());
    assert_eq!(rig.files(), taken_back(before));
    assert_eq!(fixture_steps(&rig, "copier", "start", "vault-locked"), 0);
}

#[tokio::test]
async fn restore_waits_for_vault_does_not_hide_a_start_failure_with_an_open_vault() {
    let mut rig = Rig::install_with_vault(true);
    rig.flag("refuse-start-copier", "");
    rig.start_service().await;
    vault_health_is(&rig, None).await;
    let output = rig.ck(&["--backup", BACKUP]);
    assert_eq!(output.status.code(), Some(1));
    let run = rig.status().await;
    assert_eq!(run.state, RestoreStatusState::Partial);
    let copier = run
        .modules
        .iter()
        .find(|row| row.module == "copier")
        .unwrap();
    assert!(copier
        .causes
        .as_ref()
        .unwrap()
        .as_slice()
        .iter()
        .any(|cause| cause.code == "fixture_refused"));
    assert_eq!(fixture_steps(&rig, "copier", "taken-over", "end"), 0);
}

#[tokio::test]
async fn restore_vault_without_recovery_has_no_line_and_later_parts_finish() {
    restore_vault_without_recovery(false).await;
}

#[tokio::test]
async fn restore_vault_without_recovery_shows_its_todo_sentence_until_undo() {
    restore_vault_without_recovery(true).await;
}

async fn restore_vault_without_recovery(todo: bool) {
    const WARNING: &str = "This backup has no recovery key, so your saved sign-ins and keys can't be brought back, nor chats that ran on Model Runner. You sign in again afterwards. Everything else comes back.";
    const NOTE: &str = "The sign-ins and keys in this backup can't come back. The computer it is from had no recovery key.";
    let mut rig = Rig::install_with_vault(true);
    rig.start_service().await;
    let mut plan = rig.plan_with_vault();
    plan.modules[0].extra.insert(
        "warning".into(),
        json!({"code":"no_recovery_key", "sentence":WARNING}),
    );
    rig.backup_vault_without_recovery();

    rig.flag("needs-key-inventory-engram", "code");
    let output = rig.ck(&["--plan", "--backup", BACKUP, "--json"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["causes"][0]["code"],
        "needs_recovery_key"
    );
    rig.unflag("needs-key-inventory-engram");

    if todo {
        rig.flag("todo-place-claustrum", "");
        rig.flag("park-check-talker", "");
    }
    rig.flag("park-check-claustrum", "");
    let digest = plan.canonical_digest().unwrap();
    let begun = rig
        .service()
        .await
        .restore_begin(&RestoreBeginRequest::new(plan))
        .await
        .unwrap();
    assert_eq!(begun.plan_sha256, digest);
    let mut shown = rig.show(&["--continue", &begun.run]);
    rig.wait_for_fixture_output("ck.log", "The restore goes on.")
        .await;
    rig.unflag("park-check-claustrum");
    if todo {
        rig.wait_for_fixture_output("ck.log", NOTE).await;
        rig.unflag("park-check-talker");
    }
    let deadline = Instant::now() + LIMIT;
    while !shown.ended() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(shown.0.try_wait().unwrap().unwrap().success());
    let output = fs::read_to_string(rig.root.join("ck.log")).unwrap();
    assert!(!output.contains(RECOVERY_QUESTION));
    assert!(!output.contains("Credential Vault is back."));
    assert_eq!(output.matches(NOTE).count(), if todo { 2 } else { 0 });
    assert_eq!(rig.status().await.state, RestoreStatusState::Done);
    assert_eq!(
        fs::read_to_string(rig.data("claustrum").join("store.db")).unwrap(),
        "vault old store"
    );
    assert_eq!(rig.files(), restored());

    let events: Vec<Value> = fs::read_to_string(rig.root.join("fixture/log"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let event = |module: &str, what: &str, at: &str| {
        events
            .iter()
            .position(|row| row["module"] == module && row["what"] == what && row["at"] == at)
            .unwrap()
    };
    let accepted = event("claustrum", "confirmed_warning", "no_recovery_key");
    let check = event("claustrum", "check", "nothing");
    let place = event("claustrum", "place", "nothing");
    let after = event("talker", "place", "end");
    assert!(accepted < check && check < place && place < after);
    if todo {
        let output = rig.ck(&["--status", &begun.run]);
        assert!(String::from_utf8_lossy(&output.stdout).contains(NOTE));
        let output = rig.ck(&["--undo", &begun.run]);
        assert!(output.status.success());
        assert!(!String::from_utf8_lossy(&output.stdout).contains(NOTE));
        let output = rig.ck(&["--status", &begun.run]);
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("CortexKit put back what was on this computer."));
        assert!(!stdout.contains(NOTE));
    }
}

#[tokio::test]
async fn restore_status_shows_empty_running_stopped_and_finished_without_changing_the_run() {
    let mut rig = Rig::install();
    rig.flag("park-check-mover", "");
    rig.start_service().await;
    let check = |args: &[&str]| {
        let output = rig.ck(args);
        assert_eq!(output.status.code(), Some(0));
        assert!(output.stderr.is_empty());
        String::from_utf8(output.stdout).unwrap()
    };
    assert!(check(&["--help"]).contains("--status"));
    assert_eq!(check(&["--status"]), "No restore on this computer.\n");
    assert_eq!(
        serde_json::from_str::<Value>(&check(&["--status", "--json"])).unwrap(),
        json!({"run":null,"recent":[]})
    );
    assert_eq!(rig.ck(&["--status", "unknown"]).status.code(), Some(1));

    let (mut shown, run) = rig.begin_until("mover", Phase::Check).await;
    let running = check(&["--status", &run]);
    assert!(running.contains("Current part:"));
    assert!(running.contains(&format!("ck restore --stop {run}")));
    let json: Value = serde_json::from_str(&check(&["--status", &run, "--json"])).unwrap();
    assert_eq!(json["run"]["step"]["module"], "mover");
    assert_eq!(json["run"]["state"], "running");
    rig.wait_for_fixture_output("fixture/parked-check-mover", "ready")
        .await;
    rig.flag("refuse-check-mover", "");
    rig.unflag("park-check-mover");
    let deadline = Instant::now() + LIMIT;
    while !shown.ended() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let stopped = check(&["--status"]);
    assert!(stopped.contains("  mover: The test asked for this refusal.\n"));
    assert!(!stopped.contains("fixture_refused"));
    assert!(stopped.contains(&format!("ck restore --continue {run}")));
    assert!(stopped.contains(&format!("ck restore --undo {run}")));
    assert_eq!(rig.questions().len(), 1);
    rig.unflag("refuse-check-mover");
    assert!(rig.ck(&["--continue", &run]).status.success());
    assert!(check(&["--status"]).contains("Your backup is back."));
    assert!(check(&["--status", &run]).contains("Your backup is back."));
    assert_eq!(rig.questions().len(), 1);
}

#[tokio::test]
async fn recovery_key_nonterminal_and_stream_preserve_refusals() {
    let mut rig = Rig::install();
    rig.install_recovery_vault();
    rig.flag("needs-key-sources-engram", "code");
    rig.start_service().await;
    for args in [&["--list"][..], &["--list", "--json"]] {
        let output = rig.ck(args);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).trim(),
            "This needs your recovery key. Run ck restore in a terminal."
        );
    }

    for (flag, code) in [
        ("code", "needs_recovery_key"),
        ("nested", "recovery_key_wrong"),
    ] {
        rig.flag("needs-key-sources-engram", flag);
        let output = rig.ck(&["--plan", "--backup", BACKUP, "--stream"]);
        assert_eq!(output.status.code(), Some(1));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(RECOVERY_QUESTION));
        let ended: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(ended["type"], "ended");
        assert_eq!(ended["changed"], false);
        assert_eq!(ended["causes"][0]["code"], code);
    }
    assert_eq!(rig.recovery_log(), ["sources:needs_key"; 4]);
}

#[tokio::test]
async fn restore_follow_without_a_terminal_ends_at_the_first_key_stop() {
    let mut rig = Rig::install();
    rig.install_recovery_vault();
    rig.flag("needs-key-ready-engram", "code");
    rig.start_service().await;
    let output = rig.ck(&["--backup", BACKUP]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stderr.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("To go on with it: ck restore --continue")
    );
    assert_eq!(rig.recovery_log(), ["ready:needs_key"]);
}

#[cfg(unix)]
mod recovery_key_pty {
    use super::*;

    const WORDS: &str = include_str!("fixtures/restore-words.txt");
    const WRONG_KEY: &str = "That isn't your account's recovery key.";
    const STOPPED: &str =
        "Nothing was changed. Run this command again when you have your recovery key.";

    fn assert_hidden_and_restored(stdout: &str, dialogue: &str) {
        for text in [stdout, dialogue] {
            assert!(!text.contains("beech cedar"));
            assert!(!text.contains("fixture vault output"));
        }
        let modes = dialogue.split(|ch: char| !ch.is_ascii_alphabetic() && ch != '-');
        assert!(!modes.clone().any(|mode| mode == "-echo"), "{dialogue}");
        assert!(modes.into_iter().any(|mode| mode == "echo"), "{dialogue}");
    }

    #[tokio::test]
    async fn whole_restore_retries_inventory_once_after_two_wrong_keys() {
        let mut rig = Rig::install();
        rig.install_recovery_vault();
        rig.flag("needs-key-inventory-engram", "nested");
        rig.start_service().await;
        let mut tty = rig.recovery_tty(&["--backup", BACKUP]);
        let wrong = WORDS.replacen("Amber", "incorrect", 1);
        for count in 1..=2 {
            tty.expect(RECOVERY_QUESTION, count);
            tty.send(&wrong);
            tty.expect(WRONG_KEY, count);
        }
        tty.expect(RECOVERY_QUESTION, 3);
        // A pasted line break doesn't submit a partial answer or change the word boundaries.
        let pasted = WORDS
            .trim_end()
            .replacen("clover dahlia", "clover\ndahlia", 1);
        tty.send(&format!("\x1b[200~{pasted}\x1b[201~\n"));
        let (stdout, dialogue) = tty.finish(0);
        assert_hidden_and_restored(&stdout, &dialogue);
        assert!(!dialogue.contains("A recovery key has 24."));
        assert_eq!(
            rig.recovery_log(),
            [
                "inventory:needs_key",
                "recovery_key:wrong",
                "recovery_key:wrong",
                "recovery_key:accepted",
                "inventory:has_key"
            ]
        );
        assert_eq!(rig.status().await.state, RestoreStatusState::Done);
        assert_eq!(rig.files(), restored());
    }

    #[tokio::test]
    async fn nobody_types_the_key_on_a_computer_without_a_sign_in() {
        let mut rig = Rig::install();
        rig.install_recovery_vault();
        rig.flag("needs-key-sources-engram", "code");
        rig.start_service().await;
        for (state, says) in [
            ("not_enrolled", "Sign in first with ck account login."),
            ("waiting_for_approval", "still waits for approval."),
        ] {
            rig.flag("sign-in-callosum", state);
            let (_, dialogue) = rig.recovery_tty(&["--list"]).finish(1);
            assert!(dialogue.contains(says), "{dialogue}");
            assert!(!dialogue.contains(RECOVERY_QUESTION), "{dialogue}");
        }
        assert_eq!(rig.recovery_log(), ["sources:needs_key"; 2]);

        rig.flag("sign-in-callosum", "connected");
        let mut tty = rig.recovery_tty(&["--list"]);
        tty.expect(RECOVERY_QUESTION, 1);
        tty.send(WORDS);
        tty.finish(0);
    }

    #[tokio::test]
    async fn three_wrong_keys_stop_without_a_fourth_question() {
        let mut rig = Rig::install();
        rig.install_recovery_vault();
        rig.flag("needs-key-sources-engram", "code");
        rig.start_service().await;
        let mut tty = rig.recovery_tty(&["--list"]);
        let wrong = WORDS.replacen("Amber", "incorrect", 1);
        tty.expect(RECOVERY_QUESTION, 1);
        tty.send(&format!("extra {wrong}"));
        tty.expect("That's 25 words. A recovery key has 24.", 1);
        for count in 1..=3 {
            tty.expect(RECOVERY_QUESTION, count);
            tty.send(&wrong);
        }
        let (stdout, dialogue) = tty.finish(1);
        assert_hidden_and_restored(&stdout, &dialogue);
        assert!(dialogue.contains(STOPPED));
        assert_eq!(dialogue.matches(RECOVERY_QUESTION).count(), 3);
        assert_eq!(dialogue.matches(WRONG_KEY).count(), 3);
        assert_eq!(
            rig.recovery_log(),
            [
                "sources:needs_key",
                "recovery_key:wrong",
                "recovery_key:wrong",
                "recovery_key:wrong"
            ]
        );
    }

    #[tokio::test]
    async fn source_retry_uses_the_same_call_and_never_asks_twice() {
        let mut rig = Rig::install();
        rig.install_recovery_vault();
        rig.flag("needs-key-sources-engram", "always");
        rig.start_service().await;
        let mut tty = rig.recovery_tty(&["--list"]);
        tty.expect(RECOVERY_QUESTION, 1);
        tty.send(&WORDS.replace("thyme willow", "thyme\nwillow"));
        tty.expect("That's 23 words. A recovery key has 24.", 1);
        let (stdout, dialogue) = tty.finish(1);
        assert_hidden_and_restored(&stdout, &dialogue);
        assert_eq!(dialogue.matches(RECOVERY_QUESTION).count(), 1);
        assert_eq!(
            rig.recovery_log(),
            [
                "sources:needs_key",
                "recovery_key:accepted",
                "sources:needs_key"
            ]
        );
    }

    #[tokio::test]
    async fn machine_output_flags_do_not_prompt_even_with_a_terminal() {
        let mut rig = Rig::install();
        rig.install_recovery_vault();
        rig.flag("needs-key-sources-engram", "code");
        rig.start_service().await;
        let (stdout, dialogue) = rig.recovery_tty(&["--list", "--json"]).finish(1);
        assert!(stdout.is_empty());
        assert!(dialogue.contains("Run ck restore in a terminal."));
        assert!(!dialogue.contains(RECOVERY_QUESTION));
        let (stdout, dialogue) = rig
            .recovery_tty(&["--plan", "--backup", BACKUP, "--stream"])
            .finish(1);
        let ended: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(ended["causes"][0]["code"], "needs_recovery_key");
        assert!(!dialogue.contains(RECOVERY_QUESTION));
        assert_eq!(rig.recovery_log(), ["sources:needs_key"; 2]);
    }

    #[tokio::test]
    async fn continue_asks_before_the_worker_and_does_not_resume_after_stop() {
        let mut rig = Rig::install();
        rig.install_recovery_vault();
        rig.flag("needs-key-ready-engram", "nested");
        rig.start_service().await;
        let _ = rig.ck(&["--backup", BACKUP]);
        let run = rig.status().await;
        assert!(run
            .causes
            .iter()
            .any(|cause| cause.code == "recovery_key_wrong"));
        assert_eq!(rig.recovery_log(), ["ready:needs_key"]);

        for stop in ["\n", "\x03", "signal"] {
            let mut tty = rig.recovery_tty(&["--continue", &run.run]);
            tty.expect(RECOVERY_QUESTION, 1);
            if stop == "signal" {
                use rustix::process::{kill_process_group, Pid, Signal};
                let group = Pid::from_raw(tty.foreground().unwrap().try_into().unwrap()).unwrap();
                kill_process_group(group, Signal::TERM).unwrap();
            } else {
                tty.send(stop);
            }
            let (stdout, dialogue) = tty.finish(1);
            assert_hidden_and_restored(&stdout, &dialogue);
            assert!(dialogue.contains(STOPPED));
            assert_eq!(rig.recovery_log(), ["ready:needs_key"]);
        }

        let mut tty = rig.recovery_tty(&["--continue", &run.run]);
        tty.expect(RECOVERY_QUESTION, 1);
        tty.send(WORDS);
        let (stdout, dialogue) = tty.finish(0);
        assert_hidden_and_restored(&stdout, &dialogue);
        assert_eq!(
            rig.recovery_log(),
            ["ready:needs_key", "recovery_key:accepted", "ready:has_key"]
        );
        assert_eq!(rig.status().await.state, RestoreStatusState::Done);
    }

    #[tokio::test]
    async fn start_follow_asks_and_retries_a_wrong_key() {
        let mut rig = Rig::install();
        rig.install_recovery_vault();
        rig.flag("needs-key-ready-engram", "nested");
        rig.start_service().await;
        let mut tty = rig.recovery_tty(&["--backup", BACKUP]);
        tty.expect(RECOVERY_QUESTION, 1);
        tty.send(&WORDS.replacen("Amber", "incorrect", 1));
        tty.expect(WRONG_KEY, 1);
        tty.expect(RECOVERY_QUESTION, 2);
        tty.send(WORDS);
        let (stdout, dialogue) = tty.finish(0);
        assert_hidden_and_restored(&stdout, &dialogue);
        assert!(stdout.contains("The restore goes on."));
        assert!(stdout.contains("Your backup is back."));
        assert_eq!(
            rig.recovery_log(),
            [
                "ready:needs_key",
                "recovery_key:wrong",
                "recovery_key:accepted",
                "ready:has_key"
            ]
        );
    }

    #[tokio::test]
    async fn continue_follow_asks_if_the_key_is_only_needed_after_resuming() {
        let mut rig = Rig::install();
        rig.install_recovery_vault();
        rig.flag("refuse-ready-engram", "");
        rig.start_service().await;
        assert_eq!(rig.ck(&["--backup", BACKUP]).status.code(), Some(1));
        let stopped = rig.status().await;
        assert!(stopped
            .causes
            .iter()
            .any(|cause| cause.code == "fixture_refused"));
        rig.unflag("refuse-ready-engram");
        rig.flag("needs-key-ready-engram", "code");

        let mut tty = rig.recovery_tty(&["--continue", &stopped.run]);
        tty.expect(RECOVERY_QUESTION, 1);
        tty.send(WORDS);
        let (stdout, dialogue) = tty.finish(0);
        assert_hidden_and_restored(&stdout, &dialogue);
        assert_eq!(stdout.matches("The restore goes on.").count(), 2);
        assert_eq!(
            rig.recovery_log(),
            ["ready:needs_key", "recovery_key:accepted", "ready:has_key"]
        );
    }

    #[tokio::test]
    async fn follow_cancelled_key_question_shows_the_stopped_run() {
        let mut rig = Rig::install();
        rig.install_recovery_vault();
        rig.flag("needs-key-ready-engram", "code");
        rig.start_service().await;
        for stop in ["\n", "\x03", "signal"] {
            // End the old run to make room for a new Start, which asks while following.
            if let Some(run) = rig.try_status().await.unwrap().run {
                rig.service().await.restore_dismiss(&run.run).await.unwrap();
            }
            let mut tty = rig.recovery_tty(&["--backup", BACKUP]);
            tty.expect(RECOVERY_QUESTION, 1);
            if stop == "signal" {
                use rustix::process::{kill_process_group, Signal};
                assert_eq!(tty.foreground(), Some(tty.pid().as_raw_pid() as u32));
                kill_process_group(tty.pid(), Signal::TERM).unwrap();
            } else {
                tty.send(stop);
            }
            let (stdout, dialogue) = tty.finish(1);
            assert_hidden_and_restored(&stdout, &dialogue);
            assert!(dialogue.contains(STOPPED));
            assert_eq!(dialogue.matches(RECOVERY_QUESTION).count(), 1);
            let run = rig.status().await;
            assert!(stdout.contains("The restore stopped. Nothing changed."));
            assert!(stdout.contains(&format!(
                "To go on with it: ck restore --continue {}",
                run.run
            )));
            assert_eq!(run.state, RestoreStatusState::Stopped);
        }
        assert_eq!(rig.recovery_log(), ["ready:needs_key"; 3]);
    }

    #[tokio::test]
    async fn follow_stops_after_the_vault_forgets_two_accepted_keys() {
        for continuing in [false, true] {
            let mut rig = Rig::install();
            rig.install_recovery_vault();
            rig.flag("needs-key-ready-engram", "always");
            rig.start_service().await;
            let mut tty = if continuing {
                assert_eq!(rig.ck(&["--backup", BACKUP]).status.code(), Some(1));
                rig.recovery_tty(&["--continue", &rig.status().await.run])
            } else {
                rig.recovery_tty(&["--backup", BACKUP])
            };
            for count in 1..=2 {
                tty.expect(RECOVERY_QUESTION, count);
                tty.send(WORDS);
            }
            let (stdout, dialogue) = tty.finish(1);
            assert_eq!(dialogue.matches(RECOVERY_QUESTION).count(), 2);
            assert!(stdout.contains("To go on with it: ck restore --continue"));
            assert_eq!(
                rig.recovery_log(),
                [
                    "ready:needs_key",
                    "recovery_key:accepted",
                    "ready:needs_key",
                    "recovery_key:accepted",
                    "ready:needs_key"
                ]
            );
        }
    }

    #[tokio::test]
    async fn follow_does_not_ask_if_continue_requires_a_new_plan() {
        let mut rig = Rig::install();
        rig.install_recovery_vault();
        rig.flag("needs-key-ready-engram", "outdated");
        rig.start_service().await;
        let (stdout, dialogue) = rig.recovery_tty(&["--backup", BACKUP]).finish(1);
        assert!(stdout.contains("The restore stopped. Nothing changed."));
        assert!(!dialogue.contains(RECOVERY_QUESTION));
        let run = rig.status().await;
        let codes: Vec<_> = run.causes.iter().map(|cause| cause.code.as_str()).collect();
        assert_eq!(codes, ["needs_recovery_key", "loss_changed"]);
        let (_, dialogue) = rig.recovery_tty(&["--continue", &run.run]).finish(1);
        assert!(dialogue.contains("Make a new restore plan"));
        assert!(!dialogue.contains(RECOVERY_QUESTION));
    }

    #[tokio::test]
    async fn continue_follow_asks_if_an_undo_stops_for_the_key() {
        let mut rig = Rig::install();
        rig.install_recovery_vault();
        rig.start_service().await;
        assert!(rig.ck(&["--backup", BACKUP]).status.success());
        let run = rig.status().await.run;
        rig.flag("refuse-undo-mover", "");
        assert_eq!(rig.ck(&["--undo", &run]).status.code(), Some(1));
        assert!(rig.status().await.undoing);
        rig.unflag("refuse-undo-mover");
        rig.flag("needs-key-undo-mover", "");
        let mut tty = rig.recovery_tty(&["--continue", &run]);
        tty.expect(RECOVERY_QUESTION, 1);
        tty.send(WORDS);
        let (stdout, _) = tty.finish(0);
        assert!(stdout.contains("CortexKit put back what was on this computer."));
        let status = rig.try_status().await.unwrap();
        assert!(status
            .recent
            .iter()
            .any(|past| past.run == run && past.state == RestoreStatusState::Undone));
        assert_eq!(
            rig.recovery_log(),
            ["undo:needs_key", "recovery_key:accepted"]
        );
    }
}

#[path = "restore_run/earlier_key.rs"]
mod earlier_key;
#[path = "restore_run/real_parts.rs"]
mod real_parts;

/// The power goes at every point of a restore. Points are counted by
/// `subc_daemon::restore_cut`.
#[cfg(target_os = "linux")]
mod cuts {
    use super::*;

    impl Rig {
        fn cut(&self, who: &str, points: &[u64]) {
            let lines: String = points.iter().map(|point| format!("{point}\n")).collect();
            fs::write(self.root.join("cuts").join(who), lines).unwrap();
        }

        fn points(&self, who: &str) -> u64 {
            let points = self.root.join("cuts").join(format!("{who}-points"));
            fs::read_to_string(points).unwrap().parse().unwrap()
        }

        fn fired(&self, who: &str) -> usize {
            let fired = fs::read_to_string(self.root.join("cuts/fired"));
            fired
                .unwrap_or_default()
                .lines()
                .filter(|line| *line == who)
                .count()
        }

        async fn wait_for_worker_cuts(&self) {
            // The service records the outcome before the worker gets the reply
            // and adds its last journal entry. The worker holds this lock for both.
            let lock = fs::File::open(self.install_folder().join("installer.lock")).unwrap();
            let deadline = Instant::now() + LIMIT;
            loop {
                match lock.try_lock_shared() {
                    Ok(()) => return,
                    Err(fs::TryLockError::WouldBlock) => (),
                    Err(error) => panic!("{}: cannot check the worker lock: {error}", self.case),
                }
                assert!(
                    Instant::now() < deadline,
                    "{}: the worker kept its lock",
                    self.case
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }

    /// A whole restore and its way back, with these cuts. Says how many points the
    /// worker passed forward and back, and the service up to the end.
    async fn cut_run(case: &str, forward: &[u64], back: &[u64], service: &[u64]) -> [u64; 3] {
        let mut rig = Rig::install();
        rig.case = case.into();
        rig.cut("worker", forward);
        rig.cut("service", service);
        rig.start_service().await;
        let before = rig.files();
        rig.see_through(false).await;
        assert_eq!(rig.files(), restored(), "{case}");
        rig.wait_for_worker_cuts().await;
        let there = rig.points("worker");
        let there_fired = rig.fired("worker");
        // A second cut has nobody left to cut if the first came at the end.
        assert!(
            forward.is_empty() || there_fired > 0,
            "{case}: a forward cut never came"
        );
        rig.cut("worker", back);
        rig.see_through(true).await;
        assert_eq!(rig.files(), taken_back(before), "{case}");
        rig.wait_for_worker_cuts().await;
        assert!(
            back.is_empty() || rig.fired("worker") > there_fired,
            "{case}: a cut back never came"
        );
        assert!(
            service.is_empty() || rig.fired("service") > 0,
            "{case}: a service cut never came"
        );
        [there, rig.points("worker"), rig.points("service")]
    }

    /// How many points the two halves pass when nothing cuts them.
    fn count_points() -> [u64; 3] {
        let points = std::sync::Mutex::new([0; 3]);
        each([()], |()| async {
            let counted = cut_run("no cut", &[], &[], &[]).await;
            *points.lock().unwrap() = counted;
        });
        let [forward, back, service] = points.into_inner().unwrap();
        println!(
            "the worker passes {forward} points forward and {back} back, the service {service}"
        );
        [forward, back, service]
    }

    /// The second cut meets the next process while it puts things in order, each
    /// time at another point.
    fn cuts(at: u64, twice: bool) -> Vec<u64> {
        let mut cuts = vec![at];
        cuts.extend(twice.then_some(at % 17 + 1));
        cuts
    }

    fn cut_the_worker(twice: bool) {
        let [forward, back, _] = count_points();
        each(1..=forward.max(back), |at| async move {
            // Both ways in one case: each is cut at every point it has.
            let forward = cuts((at - 1) % forward + 1, twice);
            let back = cuts((at - 1) % back + 1, twice);
            let case = format!("worker cut at {forward:?} forward, {back:?} back");
            cut_run(&case, &forward, &back, &[]).await;
        });
    }

    fn cut_the_service(twice: bool) {
        let [_, _, service] = count_points();
        each(1..=service, |at| async move {
            let cuts = cuts(at, twice);
            cut_run(&format!("service cut at {cuts:?}"), &[], &[], &cuts).await;
        });
    }

    #[test]
    fn no_cut_of_the_worker_loses_a_file_or_holds_a_module() {
        cut_the_worker(false);
    }

    #[test]
    fn no_two_cuts_of_the_worker_lose_a_file_or_hold_a_module() {
        cut_the_worker(true);
    }

    #[test]
    fn no_cut_of_the_service_loses_a_file_or_holds_a_module() {
        cut_the_service(false);
    }

    #[test]
    fn no_two_cuts_of_the_service_lose_a_file_or_hold_a_module() {
        cut_the_service(true);
    }
}
