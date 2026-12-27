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
use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use subc_client_rs::{ConsumerOptions, SubcConsumer};
use subc_control::restore::*;

const LIMIT: Duration = Duration::from_secs(60);
const BACKUP: &str = "backup-1";

/// The modules whose data is in the backup, in the order in which they come back.
const PARTS: [&str; 4] = ["copier", "keeper", "mover", "talker"];
/// Installed too, but the backup has nothing of it.
const BYSTANDER: &str = "bystander";

fn rules(module: &str) -> Option<Value> {
    Some(match module {
        "copier" | BYSTANDER => json!({"how": "copy"}),
        "keeper" => json!({"how": "copy", "replaces": "entries", "aside": ["cache"]}),
        "mover" => json!({"how": "command", "after": ["copier"]}),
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
        };
        rig.write_programs();
        rig.write_old_data();
        rig.write_backup();
        fs::write(rig.root.join("operator"), "approve\n".repeat(400)).unwrap();
        rig
    }

    async fn start() -> Self {
        let mut rig = Self::install();
        rig.start_service().await;
        rig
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

    fn write_programs(&self) {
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
        for name in PARTS.iter().chain(&[BYSTANDER, "engram", "callosum"]) {
            place(fixture, name);
            let stands_in = matches!(*name, "engram" | "callosum");
            let mut entry = json!({"program": self.program(name), "args": [], "enabled": true});
            if stands_in {
                entry["reserved"] = true.into();
            }
            modules.insert((*name).into(), entry);
            if let Some(rules) = rules(name) {
                components.insert(
                    (*name).into(),
                    json!({"release": "v1.0.0", "version": "1.0.0", "restore": rules,
                        "stores": {"store.db": 2}, "formats": {},
                        "assets": {target: {*name: {"url": "https://example.invalid/a.zip",
                            "sha256": "0".repeat(64), "bytes": 1, "reports": null,
                            "executable_sha256": sha256}}}}),
                );
                mutations.push(json!({"kind": "managed-binary", "path": self.program(name),
                    "component": name, "sha256": sha256, "version": "1.0.0",
                    "stores": {"store.db": 2}, "formats": {}}));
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
        let service = self.service().await;
        let started = Instant::now();
        loop {
            let list = service.supervisor_list().await.unwrap().modules;
            let wrong: Vec<_> = list
                .iter()
                .filter(|module| module.live != expected(&module.module_id))
                .map(|module| (&module.module_id, module.live, &module.state))
                .collect();
            if wrong.is_empty() && list.len() == PARTS.len() + 3 {
                return;
            }
            assert!(started.elapsed() < LIMIT, "not as expected: {wrong:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn ck(&self, args: &[&str]) -> Output {
        let mut command = Command::new(self.program("ck"));
        self.isolate(&mut command);
        let output = command.arg("restore").args(args).output().unwrap();
        println!(
            "$ ck restore {}\n{}{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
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
        let shown = self.show(&["--backup", BACKUP]);
        let started = Instant::now();
        loop {
            let run = self.try_status().await.and_then(|status| status.run);
            if let Some(run) = run {
                let step = run.step.as_ref();
                if step.is_some_and(|step| {
                    step.module.as_deref() == Some(module) && step.phase == phase.as_str()
                }) {
                    return (shown, run.run);
                }
            }
            assert!(started.elapsed() < LIMIT, "{module} never got to {phase:?}");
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
        self.modules_run(|_| true).await;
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
                "it never ended: {:?}",
                self.try_status().await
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
        } else {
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
    let done = rig.status().await;
    assert_eq!(done.state, RestoreStatusState::Done);
    assert!(rig.ck(&["--undo", &done.run]).status.success());
    assert_eq!(rig.files(), taken_back(before));
    rig.modules_run(|_| true).await;
    rig.nothing_ran_at_once();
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
        let before = rig.files();
        let flag = if matches!(phase, Phase::Prepare | Phase::Start) {
            format!("stuck-{word}-{module}")
        } else {
            format!("slow-{word}-{module}")
        };
        rig.flag(&flag, "1500");
        let (_shown, run) = rig.begin_until(module, phase).await;
        assert!(rig.ck(&["--stop", &run]).status.success());
        rig.unflag(&flag);
        let stopped = rig.status().await;
        assert_eq!(stopped.state, RestoreStatusState::Stopped);
        let changed = matches!(phase, Phase::Check | Phase::Place | Phase::Start);
        // Only a module with half a restore stays down.
        let held = if phase == Phase::Place { "mover" } else { "" };
        rig.modules_run(|module| module != held).await;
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
    ] {
        for module in modules {
            cases.extend([(phase, *module, false), (phase, *module, true)]);
        }
    }
    each(cases, |(phase, module, undo)| async move {
        let mut rig = Rig::start().await;
        rig.case = format!("{module} refuses {phase}, take back: {undo}");
        let before = rig.files();
        let flag = if phase == "digest" {
            format!("bare-digest-{module}")
        } else {
            format!("refuse-{phase}-{module}")
        };
        rig.flag(&flag, "");
        assert!(rig.ck(&["--backup", BACKUP]).status.success());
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
        assert_eq!(rig.files(), files);
        if phase == "here" {
            assert_eq!(run.state, RestoreStatusState::Stopped);
            assert!(!run.changed);
            rig.modules_run(|_| true).await;
        } else {
            assert_eq!(run.state, RestoreStatusState::Partial);
            let row = run.modules.iter().find(|row| row.module == module).unwrap();
            let cause = &row.causes.as_ref().unwrap().as_slice()[0];
            let code = if phase == "digest" {
                "folder_unreadable"
            } else {
                "fixture_refused"
            };
            assert_eq!(cause.code, code);
            rig.modules_run(|part| part == "talker" || !left_out(part))
                .await;
        }
        if !undo {
            // The folder without a digest stays the confirmed one.
            if phase != "digest" {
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
        let flag = format!("slow-{}-mover", phase.as_str());
        if phase == Phase::Undo {
            assert!(rig.ck(&["--backup", BACKUP]).status.success());
        }
        rig.flag(&flag, "3000");
        let run = if phase == Phase::Place {
            rig.begin_until("mover", phase).await.1
        } else {
            let run = rig.status().await.run;
            let shown = rig.show(&["--undo", &run]);
            rig.until_undo_begins().await;
            drop(shown);
            run
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        rig.kill_worker(&run);
        rig.unflag(&flag);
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
fn a_stop_while_data_is_taken_back_leaves_both_ways_open() {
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
        rig.see_through(undo).await;
        let expected = if undo { taken_back(before) } else { restored() };
        assert_eq!(rig.files(), expected);
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_journal_moves_nothing_and_leaves_a_way_on() {
    let mut rig = Rig::start().await;
    assert!(rig.ck(&["--backup", BACKUP]).status.success());
    let run = rig.status().await.run;
    let journal = rig.install_folder().join(format!("restores/{run}.jsonl"));
    fs::remove_file(journal).unwrap();
    for _ in 0..2 {
        assert!(rig.ck(&["--undo", &run]).status.success());
        let status = rig.status().await;
        assert_eq!(status.state, RestoreStatusState::Stopped);
        let mover = status.modules.iter().find(|row| row.module == "mover");
        let cause = &mover.unwrap().causes.as_ref().unwrap().as_slice()[0];
        assert_eq!(cause.code, "restore_record_unreadable");
        assert_eq!(rig.files(), restored());
    }
    rig.see_through(false).await;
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
    rig.modules_run(|module| module != "copier").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_plan_is_shown_while_the_lost_computer_is_in_the_account() {
    let rig = Rig::start().await;
    rig.flag("lost-in-account", "");
    let plan = rig.ck(&["--plan", "--backup", BACKUP]);
    assert!(plan.status.success());
    let text = String::from_utf8_lossy(&plan.stdout).into_owned();
    assert!(text.contains(&"2".repeat(64)) && text.contains("Remove it under Computers first"));
    // Only starting needs the computer to be gone.
    assert!(!rig.ck(&["--backup", BACKUP]).status.success());
    assert!(rig.try_status().await.unwrap().run.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_that_stands_still_ends_by_itself() {
    let mut rig = Rig::install();
    rig.patience = Some(2000);
    rig.start_service().await;
    rig.flag("stuck-prepare-mover", "");
    assert!(rig.ck(&["--backup", BACKUP]).status.success());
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

        fn fired(&self) -> usize {
            let fired = fs::read_to_string(self.root.join("cuts/fired"));
            fired.unwrap_or_default().lines().count()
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
        let there = rig.points("worker");
        rig.cut("worker", back);
        rig.see_through(true).await;
        assert_eq!(rig.files(), taken_back(before), "{case}");
        // A second one has nobody left to cut when the first came right at the end.
        let lists = [forward, back, service];
        let first = lists.iter().filter(|cuts| !cuts.is_empty()).count();
        assert!(rig.fired() >= first, "{case}: a cut never came");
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
