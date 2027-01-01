#![cfg(any(target_os = "linux", target_os = "macos"))]
#![forbid(unsafe_code)]

//! What updating CortexKit does on a computer where a person approved its
//! settings ("stamped"): from then on the service runs only approved settings
//! and programs, and a changed file is a proposal.
//!
//! Every test starts the real service, runs the real `ck` against a private
//! release index and prints a transcript of what a person would see. A genuine
//! release needs no approval, and an update leaves running what the service
//! wouldn't start again. `ck setup` asks one question for everything it changes,
//! and turns settings protection on at the end of a standard installation.
//!
//! The tests need a service that accepts an unattested local program as the
//! desktop app, so they are ignored by default:
//!
//! ```sh
//! cargo build --locked -p mcp-stdio-adapter --bins
//! # A service that has no desktop app to approve anything:
//! cargo build --locked -p subc-core --bin ck-subc-under-test --features test-support
//! cp target/debug/ck-subc-under-test target/debug/service-without-desktop
//! UPDATES_WITHOUT_DESKTOP=$PWD/target/debug/service-without-desktop \
//! UPDATES_MCP_ADAPTER=$PWD/target/debug/ck-mcp-stdio-adapter \
//! cargo test --locked -p subc-core \
//!   --features test-support,subc-daemon/dev-desktop-approval \
//!   --test updates_with_settings_approval -- --ignored --nocapture --test-threads 2
//! ```
//!
//! Build from a clean checkout, untracked files included: a service built from
//! a changed one reports no usable commit, and `ck upgrade` refuses it.
//!
//! Three stand-ins remain. A shell script plays `systemctl --user`, or
//! `launchctl` on macOS, and starts the installed service, under the name `ckdev-subc` because the service
//! accepts scripted "Verify it's you" answers only under such a name. The
//! modules, the message bus and its server are `updates-module-fixture`. And
//! `ck stack stop` and `ck stack start` run without their own prompt, which
//! this computer has nobody to answer.

use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_release_index::kept;
use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use subc_client_rs::{CallOptions, ConsumerOptions, SubcConsumer};
use subc_core::{
    stack::{LoginStartPolicy, Stack, StopIntent},
    window::Windows,
};
use subc_daemon::config_gate::standard;
use subc_protocol::{BindIdentity, Flags, Frame, FrameType, Priority, RouteTarget};
use subc_transport::{
    authenticate_client_with_role, connection_file::read_with_local_endpoint, read_frame,
    write_frame, LocalEndpoint,
};
use tokio::net::UnixStream;

#[cfg(target_os = "linux")]
#[path = "updates_with_settings_approval/chrome_extension.rs"]
mod chrome_extension;
#[cfg(target_os = "macos")]
#[path = "updates_with_settings_approval/macos.rs"]
mod macos;
#[cfg(target_os = "linux")]
#[path = "updates_with_settings_approval/many_modules.rs"]
mod many_modules;
#[cfg(target_os = "linux")]
#[path = "updates_with_settings_approval/update_consent.rs"]
mod update_consent;

const LIMIT: Duration = Duration::from_secs(60);
const CORE: &str = env!("CARGO_PKG_VERSION");
const UNIT: &str = "cortexkit-subc.service";

/// The module id, component and program of every stand-in module.
const MODULES: [(&str, &str, &str); 8] = [
    ("subc-mcp", "core", "ck-subc-mcp"),
    ("aft", "aft", "ck-aft"),
    ("magic-context", "mc", "ck-mc"),
    ("insula", "insula", "ck-insula"),
    ("claustrum", "claustrum", "ck-claustrum"),
    ("ckbus", "core", "ck-bus"),
    ("nats-server", "core", "ck-nats-server"),
    ("nats-hub", "core", "ck-nats-server"),
];

/// Every program of the installation, with the component it belongs to.
const PROGRAMS: [(&str, &str); 14] = [
    ("core", "ck"),
    ("core", "ck-subc"),
    ("core", "ck-subc-mcp"),
    ("core", "ck-script-runner-bun"),
    ("core", "ck-script-runner-python"),
    ("core", "ck-nats-engine"),
    ("core", "ck-nats-server"),
    ("core", "ck-bus"),
    ("aft", "ck-aft"),
    ("mc", "ck-mc"),
    ("insula", "ck-insula"),
    ("claustrum", "ck-claustrum"),
    ("claustrum", "ck-auth"),
    ("account", "ck-account"),
];

/// The version each module starts with. A program of the core component must
/// not be newer than the core release, or `ck upgrade` leaves it alone.
fn installed(module: &str) -> &'static str {
    match MODULES.iter().find(|(id, ..)| *id == module) {
        Some((_, "core", _)) => "0.1.0",
        _ => "1.0.0",
    }
}

fn module_release(name: &str, version: &str, settings: &str) -> Vec<u8> {
    let release = json!({"name": name, "version": version, "settings": settings});
    #[cfg(target_os = "macos")]
    return macos::module_release(&release);
    #[cfg(not(target_os = "macos"))]
    {
        let mut program = fs::read(env!("CARGO_BIN_EXE_updates-module-fixture")).unwrap();
        program.extend_from_slice(format!("\n#updates-module {release}\n").as_bytes());
        program
    }
}

/// The release a module program carries, read from its file.
fn release_of(path: &Path) -> Value {
    let Ok(bytes) = fs::read(path) else {
        return Value::Null;
    };
    #[cfg(target_os = "macos")]
    let release = macos::release_in(&bytes);
    #[cfg(not(target_os = "macos"))]
    let release = {
        let tail = String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(4096)..]).into_owned();
        tail.rsplit_once("\n#updates-module ")
            .and_then(|(_, release)| serde_json::from_str::<Value>(release.trim()).ok())
    };
    release.map_or(Value::Null, |release| release["version"].clone())
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn executable(path: &Path, bytes: &[u8]) {
    // A child writes the program, so no other thread of this process can hold
    // it open for writing while it is started.
    // macOS remembers the signature of a file that ran, also for new content.
    let _ = fs::remove_file(path);
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$0\" && chmod 755 \"$0\""])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    assert!(child.wait().unwrap().success());
}

struct Release {
    binary: &'static str,
    version: String,
    program: Vec<u8>,
    /// The index names the program's own checksum. Without it the service
    /// can't tell that the file is a release.
    checked: bool,
}

fn update(binary: &'static str, version: &str, settings: &str) -> Release {
    Release {
        binary,
        version: version.into(),
        program: module_release(binary, version, settings),
        checked: true,
    }
}

/// An update whose program the service can't check.
fn unchecked(binary: &'static str, version: &str) -> Release {
    Release {
        checked: false,
        ..update(binary, version, "none")
    }
}

#[cfg(target_os = "linux")]
fn release(binary: &'static str, version: &str, program: Vec<u8>) -> Release {
    Release {
        binary,
        version: version.into(),
        program,
        checked: true,
    }
}

struct Rig {
    root: PathBuf,
    index: std::cell::RefCell<(String, String)>,
    /// The checksum of every program as it was installed first.
    installed: BTreeMap<&'static str, String>,
    prompts_seen: std::cell::Cell<usize>,
    /// `ready`, or what `CK_TEST_OPERATOR_PROMPT` calls the thing that's missing.
    can_ask: std::cell::RefCell<String>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.stop_service();
        if std::thread::panicking() {
            println!("--- service log\n{}", self.service_log());
        } else {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

#[derive(Default)]
struct Extra {
    script_module: bool,
    mcp: bool,
}

impl Rig {
    fn new(extra: &Extra) -> Self {
        let tmp = if cfg!(target_os = "macos") {
            // `/tmp` is a link there, and the service names files by their
            // real place.
            "/private/tmp"
        } else {
            "/tmp"
        };
        // The service's socket path must stay short. The name comes from a counter and not
        // from the clock: macOS's clock counts in microseconds, and two tests that start
        // together would get one folder and one service.
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let root = loop {
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            let root = PathBuf::from(format!("{tmp}/upd-{:x}-{number:x}", std::process::id()));
            match fs::create_dir(&root) {
                Ok(()) => break root,
                // Left behind by an earlier process with the same number.
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("{}: {error}", root.display()),
            }
        };
        for folder in [
            "home",
            "run",
            "tools",
            "systemd",
            "tmp",
            "data/cortexkit/bin",
            "data/cortexkit/nats",
            "config/cortexkit",
            "config/systemd/user",
        ] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        for private in ["", "run", "data", "data/cortexkit"] {
            fs::set_permissions(root.join(private), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut rig = Self {
            root,
            index: Default::default(),
            installed: BTreeMap::new(),
            prompts_seen: Default::default(),
            can_ask: std::cell::RefCell::new("ready".into()),
        };
        rig.write_programs();
        rig.installed = PROGRAMS
            .iter()
            .map(|(_, binary)| (*binary, sha256(&fs::read(rig.bin(binary)).unwrap())))
            .collect();
        rig.write_settings(extra);
        rig.write_service_manager();
        fs::write(rig.root.join("operator"), "approve\n".repeat(400)).unwrap();
        rig.keep_list(rig.publish(vec![]));
        rig
    }

    fn data(&self) -> PathBuf {
        self.root.join("data/cortexkit")
    }

    fn bin(&self, name: &str) -> PathBuf {
        #[cfg(target_os = "macos")]
        if name == "ck-subc" {
            return macos::service_program(&self.data());
        }
        self.data().join("bin").join(name)
    }

    fn write_programs(&self) {
        let mut mutations = Vec::new();
        for (component, binary) in PROGRAMS {
            let path = self.bin(binary);
            match binary {
                "ck" => executable(&path, &stripped(env!("CARGO_BIN_EXE_ck-under-test"))),
                #[cfg(target_os = "macos")]
                "ck-subc" => macos::write_service(&self.root, &self.data()),
                #[cfg(not(target_os = "macos"))]
                "ck-subc" => executable(&path, &stripped(env!("CARGO_BIN_EXE_ck-subc"))),
                "ck-auth" => executable(
                    &path,
                    &fs::read(env!("CARGO_BIN_EXE_vault-cli-fixture")).unwrap(),
                ),
                "ck-account"
                | "ck-script-runner-bun"
                | "ck-script-runner-python"
                | "ck-nats-engine" => executable(
                    &path,
                    format!("#!/bin/sh\necho '{binary} {CORE}'\n").as_bytes(),
                ),
                "ck-mc" => executable(&path, &module_release(binary, "1.0.0", "old")),
                // Like the real one it has settings, and it runs the code of
                // others, so the service treats it in a way of its own.
                "ck-subc-mcp" => executable(&path, &module_release(binary, "0.1.0", "old")),
                _ => {
                    let version = if component == "core" {
                        "0.1.0"
                    } else {
                        "1.0.0"
                    };
                    executable(&path, &module_release(binary, version, "none"));
                }
            }
            mutations.push(
                json!({"kind": "managed-binary", "path": path, "component": component,
                "sha256": sha256(&fs::read(&path).unwrap()),
                "archive_sha256": installed_archive(binary)}),
            );
        }
        #[cfg(target_os = "macos")]
        let unit = macos::definition(&self.root);
        #[cfg(not(target_os = "macos"))]
        let unit = self.write_unit();
        mutations.push(json!({"kind": "runtime-definition", "path": unit}));
        // A server.conf that setup didn't write makes setup and upgrade leave
        // the message bus settings alone.
        fs::write(self.data().join("nats/server.conf"), "# mine\n").unwrap();
        fs::write(
            self.data().join("installer-manifest.json"),
            json!({"schema_version": 1, "platform": target(), "mutations": mutations}).to_string(),
        )
        .unwrap();
    }

    #[cfg(not(target_os = "macos"))]
    fn write_unit(&self) -> PathBuf {
        let unit = self.root.join("config/systemd/user").join(UNIT);
        fs::write(
            &unit,
            format!(
                "[Unit]\nDescription=CortexKit subconscious daemon\n\n[Service]\nExecStart=\"{}\" --config-store-root \"{}\"\nEnvironment=\"XDG_DATA_HOME={}\"\nEnvironment=\"XDG_CONFIG_HOME={}\"\nRestart=on-failure\nDelegate=yes\nDelegateSubgroup=daemon\nKillMode=mixed\nTimeoutStopSec=35\n\n[Install]\nWantedBy=default.target\n",
                self.bin("ck-subc").display(),
                self.data().join("config-store").display(),
                self.root.join("data").display(),
                self.root.join("config").display()
            ),
        )
        .unwrap();
        unit
    }

    fn write_settings(&self, extra: &Extra) {
        // The entries `ck setup` writes, from the same table.
        let mut modules = serde_json::Map::new();
        let programs = self.data().join("bin");
        for (id, _, binary) in MODULES {
            let program = self.bin(binary);
            let server = |folder: &str| {
                let settings = self.data().join(folder).join("server.conf");
                standard::bus_server_entry(&program, &settings, &self.connection())
            };
            let entry = match id {
                standard::BUS => standard::bus_entry(
                    &program,
                    &json!({
                        "CKBUS_NATS_URL": "nats://127.0.0.1:14222",
                        "CKBUS_OPERATOR_JWT": self.data().join("nats/operator.jwt"),
                        "CKBUS_SYSTEM_ACCOUNT": format!("A{}", "B".repeat(55)),
                    }),
                ),
                standard::BUS_SERVER => {
                    let mut entry = server("nats");
                    entry["health"] = standard::bus_server_health();
                    entry
                }
                standard::BUS_HUB => server("nats-hub"),
                _ => Value::Object(
                    standard::module(id)
                        .unwrap()
                        .entry(standard::System::current(), &programs),
                ),
            };
            modules.insert(id.into(), entry);
        }
        if extra.script_module {
            let script = self.root.join("own-script.py");
            fs::write(
                &script,
                "import os,time\nopen(os.path.join(os.path.dirname(__file__),'script-starts'),'a').write(f'{os.getpid()}\\n')\ntime.sleep(3600)\n",
            )
            .unwrap();
            modules.insert(
                "own-script".into(),
                json!({"program": "/usr/bin/python3", "args": [script], "protocol": "none"}),
            );
        }
        if extra.mcp {
            let adapter = std::env::var_os("UPDATES_MCP_ADAPTER").expect("UPDATES_MCP_ADAPTER");
            let program = self.bin("ck-mcp-stdio-adapter");
            executable(&program, &stripped(adapter.to_str().unwrap()));
            modules.insert(
                "mcp-stdio-adapter".into(),
                json!({"program": program, "registration_channel": true, "reserved": true}),
            );
            let server = self.root.join("server.py");
            fs::write(&server, MCP_SERVER).unwrap();
            fs::write(
                self.root.join("config/cortexkit/mcp-servers.jsonc"),
                json!({"local": {"command": "/usr/bin/python3", "args": [server],
                    "access": "full", "folders": [], "env": {}}})
                .to_string(),
            )
            .unwrap();
        }
        fs::write(
            self.settings(),
            serde_json::to_vec_pretty(&json!({"version": 1,
                "storage": {"backend": "sqlite"}, "modules": modules}))
            .unwrap(),
        )
        .unwrap();
        fs::write(self.own_settings(), r#"{"limit": 5}"#).unwrap();
    }

    fn settings(&self) -> PathBuf {
        self.root.join("config/cortexkit/subc.jsonc")
    }

    /// A person's own settings of Context and Memory Manager.
    fn own_settings(&self) -> PathBuf {
        self.root.join("config/cortexkit/magic-context.jsonc")
    }

    /// Leaves only what `ck setup` installs.
    fn make_standard(&self) {
        fs::remove_file(self.own_settings()).unwrap();
    }

    fn write_service_manager(&self) {
        let place = |name: &str, script: &str| {
            let script = script.replace("@ROOT@", self.root.to_str().unwrap());
            executable(&self.root.join("tools").join(name), script.as_bytes());
        };
        #[cfg(target_os = "macos")]
        place("launchctl", macos::SERVICE_MANAGER);
        #[cfg(not(target_os = "macos"))]
        {
            place("loginctl", "#!/bin/sh\necho 'Linger=yes'\n");
            place("systemctl", SERVICE_MANAGER);
        }
    }

    fn isolate(&self, command: &mut Command) {
        let (url, key) = self.index.borrow().clone();
        command
            .env_clear()
            .env(
                "PATH",
                format!(
                    "{}:/usr/bin:/bin:/usr/sbin:/sbin",
                    self.root.join("tools").display()
                ),
            )
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_RUNTIME_DIR", self.root.join("run"))
            .env("SUBC_CONNECTION_FILE", self.connection())
            // Several services run at a time. A line in `subc.jsonc` wouldn't
            // be one of Setup's.
            .env("SUBC_PORT", "0")
            .env("SUBC_CGROUP_PLACEMENT", "disabled")
            .env("SUBC_TEST_UPDATE_STANDALONE", "1")
            .env("SUBC_TEST_CONFIG_GATE", "1")
            .env("SUBC_TEST_OPERATOR_SCRIPT", self.root.join("operator"))
            .env(
                "SUBC_TEST_OPERATOR_EVENTS",
                self.root.join("operator-events"),
            )
            .env("CK_RELEASE_INDEX_URL", url)
            .env("CK_TEST_RELEASE_INDEX_PUBKEY", key)
            .env("CK_UPDATE_CACHE_PATH", self.root.join("update-cache.json"))
            .env("CK_TEST_NO_DESKTOP_SESSION", "1")
            // Whether this computer can ask "Verify it's you" at all.
            .env("CK_TEST_OPERATOR_PROMPT", &*self.can_ask.borrow())
            // `ck upgrade --undo` asks for its own "Verify it's you".
            .env("CK_TEST_UPGRADE_UNDO_PRESENCE", "1")
            .stdin(Stdio::null());
    }

    fn connection(&self) -> PathBuf {
        self.root.join("run/subc-connection.json")
    }

    fn service_manager(&self, args: &[&str]) -> Output {
        let program = if cfg!(target_os = "macos") {
            "launchctl"
        } else {
            "systemctl"
        };
        let mut command = Command::new(self.root.join("tools").join(program));
        self.isolate(&mut command);
        command.args(args).output().unwrap()
    }

    fn start_service(&self) {
        let output = self.service_manager(if cfg!(target_os = "macos") {
            &["bootstrap", "gui/0", "definition"]
        } else {
            &["--user", "enable", "--now", UNIT]
        });
        assert!(output.status.success(), "{output:?}");
    }

    fn stop_service(&self) -> Output {
        self.service_manager(if cfg!(target_os = "macos") {
            &["bootout", "gui/0/cortexkit.subc"]
        } else {
            &["--user", "stop", UNIT]
        })
    }

    /// Serves a new release index, and returns it with its signature.
    fn publish(&self, updates: Vec<Release>) -> (Vec<u8>, String) {
        // `ck` reuses a recent answer of the index for a while.
        let _ = fs::remove_file(self.root.join("update-cache.json"));
        let (address, list) = serve_index(&self.root, &self.installed, updates);
        *self.index.borrow_mut() = address;
        list
    }

    /// `ck setup` keeps the list that the installed programs came from.
    fn keep_list(&self, (index, signature): (Vec<u8>, String)) {
        let root = self.data().join("release-index");
        let name = kept::stage_generation(&root, &index, &signature).unwrap();
        kept::swap_current(&root, &name).unwrap();
    }

    /// `ck` as a computer runs it that loses power at `point`.
    fn ck_cut_off(&self, args: &[&str], point: &str) {
        let output = self
            .command(args)
            .env("CK_TEST_UPGRADE_UNDO_EXIT_AT", point)
            .output()
            .unwrap();
        println!("\n$ ck {}   (cut off at {point})", args.join(" "));
        // The process that does the work ends there, and the one that asked says so.
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(
            said.contains("The undo ended before it was finished."),
            "{said}"
        );
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(self.bin("ck"));
        self.isolate(&mut command);
        command.args(args);
        command
    }

    /// Runs `ck` without printing.
    fn quiet(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Runs `ck` and prints what a person at the terminal sees, then the
    /// "Verify it's you" prompts the service showed meanwhile.
    fn ck(&self, args: &[&str]) -> (i32, String) {
        let started = Instant::now();
        let output = self.quiet(args);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let text = text.replace(self.root.to_str().unwrap(), "~");
        println!("\n$ ck {}\n{}", args.join(" "), text.trim_end());
        println!(
            "[exit {}, {:.1} s]",
            output.status.code().unwrap_or(-1),
            started.elapsed().as_secs_f64()
        );
        for prompt in self.new_prompts() {
            println!("[Verify it's you: {prompt}]");
        }
        (output.status.code().unwrap_or(-1), text)
    }

    fn new_prompts(&self) -> Vec<String> {
        let events = fs::read_to_string(self.root.join("operator-events")).unwrap_or_default();
        let lines: Vec<_> = events.lines().collect();
        let new = lines[self.prompts_seen.get().min(lines.len())..]
            .iter()
            .filter(|line| !line.contains("provider_returned"))
            .map(|line| line.replace(self.root.to_str().unwrap(), "~"))
            .collect();
        self.prompts_seen.set(lines.len());
        new
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut all = vec!["--json"];
        all.extend(args);
        serde_json::from_slice(&self.quiet(&all).stdout).unwrap_or(Value::Null)
    }

    fn row(&self, module: &str) -> Value {
        self.json(&["module", "list"])["modules"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|row| row["module_id"] == module)
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn pid(&self, module: &str) -> Option<u64> {
        self.json(&["provenance", module])["modules"][0]["daemon_observed"]["pid"].as_u64()
    }

    async fn call(&self, module: &str, body: &[u8]) -> Result<Value, String> {
        let client = SubcConsumer::connect(&self.connection(), ConsumerOptions::default())
            .await
            .map_err(|error| error.to_string())?;
        let reply = client
            .call(
                RouteTarget::ToolProvider {
                    module_id: module.into(),
                },
                BindIdentity::new("updates-test", "updates"),
                body.to_vec(),
                CallOptions {
                    timeout: Duration::from_secs(5),
                    ..CallOptions::default()
                },
            )
            .await;
        client.close().await;
        reply
            .map(|body| serde_json::from_slice(&body).unwrap())
            .map_err(|error| error.to_string())
    }

    /// Which release of a module is on disk, which one runs, and whether it
    /// answers a request.
    async fn facts(&self, module: &str) -> Value {
        let (_, _, binary) = MODULES.iter().find(|(id, ..)| *id == module).unwrap();
        // The call waits for a module that is just starting, so the rest comes after it.
        let answer = self.call(module, b"who").await;
        let row = self.row(module);
        let pid = self.pid(module);
        #[cfg(target_os = "macos")]
        // macOS has no path to the image of a process whose file was replaced.
        // The module read its release when it started.
        let running = pid.map(|_| {
            answer
                .as_ref()
                .map_or(Value::Null, |who| who["version"].clone())
        });
        #[cfg(not(target_os = "macos"))]
        let running = pid.map(|pid| release_of(Path::new(&format!("/proc/{pid}/exe"))));
        let facts = json!({
            "module": module,
            "on_disk": release_of(&self.bin(binary)),
            "running": running,
            "state": row["state"], "live": row["live"], "enabled": row["enabled"],
            "answer": answer.clone().unwrap_or(Value::Null),
            "error": answer.err(),
        });
        println!(
            "[facts {}]",
            facts.to_string().replace(self.root.to_str().unwrap(), "~")
        );
        facts
    }

    async fn wait_serving(&self, module: &str, version: &str) {
        let deadline = Instant::now() + LIMIT;
        loop {
            if self
                .call(module, b"who")
                .await
                .is_ok_and(|answer| answer["version"] == version)
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{module} {version} didn't answer: {}\n{:?}\n{:?}",
                self.row(module),
                self.quiet(&["module", "list"]),
                self.quiet(&["config", "status"])
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn start(&self) {
        self.start_service();
        self.wait_service().await;
        for (module, ..) in MODULES {
            self.wait_serving(module, installed(module)).await;
        }
    }

    async fn wait_service(&self) {
        let deadline = Instant::now() + LIMIT;
        while !self.quiet(&["--json", "daemon"]).status.success() {
            if Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            let processes = Command::new("ps")
                .args(["-eo", "pid,ppid,stat,args"])
                .output()
                .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
                .unwrap_or_default();
            let root = self.root.to_string_lossy();
            let ours: Vec<_> = processes
                .lines()
                .filter(|line| line.contains(&*root))
                .collect();
            panic!(
                "the service didn't start: {:?}\n{}\n{}",
                self.quiet(&["--json", "daemon"]),
                ours.join("\n"),
                self.service_log()
            );
        }
    }

    fn service_log(&self) -> String {
        let mut text =
            fs::read_to_string(self.root.join("systemd/service.log")).unwrap_or_default();
        let mut folders = vec![self.data().join("run/logs")];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    folders.push(entry.path());
                    continue;
                }
                let log = fs::read_to_string(entry.path()).unwrap_or_default();
                let lines: Vec<_> = log.lines().collect();
                text += &format!(
                    "\n{}:\n{}",
                    entry.path().display(),
                    lines[lines.len().saturating_sub(40)..].join("\n")
                );
            }
        }
        text
    }

    /// A request from the desktop app: the service these tests build accepts
    /// any local program of the same user in that role.
    async fn desktop(&self, request: Value) -> Value {
        let published = read_with_local_endpoint(self.connection()).unwrap();
        let Some(LocalEndpoint::Unix { path }) = published.local_endpoint else {
            panic!("the service has no local socket")
        };
        let mut stream = UnixStream::connect(path).await.unwrap();
        authenticate_client_with_role(&mut stream, &published.info, LIMIT, "desktop-app")
            .await
            .unwrap();
        // The review and its approval must come from one connection.
        let mut reply = send(&mut stream, &request).await;
        if let Some(digest) = reply["view"]["digest"].as_str().map(str::to_owned) {
            let changes = &reply["view"]["plan"]["changeset"];
            println!(
                "[desktop app: {} plan {}… launch_manifests={} fields={} refusals={}]",
                request["op"].as_str().unwrap(),
                &digest[..18.min(digest.len())],
                changes["launch_manifests"]
                    .as_object()
                    .map(|map| map.keys().cloned().collect::<Vec<_>>().join(","))
                    .unwrap_or_default(),
                changes["fields"],
                reply["view"]["refusals"],
            );
            reply = send(
                &mut stream,
                &json!({"op": "config.apply", "digest": digest}),
            )
            .await;
        }
        println!(
            "[desktop app: {} -> {}]",
            request["op"].as_str().unwrap(),
            reply.to_string().replace(self.root.to_str().unwrap(), "~")
        );
        self.new_prompts();
        reply
    }

    /// Whose program the service says that a module runs, as the vault and
    /// others read it.
    async fn recognition(&self, module: &str) -> (Value, Value) {
        let published = read_with_local_endpoint(self.connection()).unwrap();
        let Some(LocalEndpoint::Unix { path }) = published.local_endpoint else {
            panic!("the service has no local socket")
        };
        let mut stream = UnixStream::connect(path).await.unwrap();
        authenticate_client_with_role(&mut stream, &published.info, LIMIT, "client")
            .await
            .unwrap();
        let request = json!({"op": "catalog.list", "module_id": module});
        let entry = send(&mut stream, &request).await["modules"][0].take();
        (entry["origin"].clone(), entry["first_party"].clone())
    }

    /// Every stand-in is recognised as CortexKit's own once it is ready. The
    /// MCP gateway runs programs of others, so it never is.
    async fn wait_recognised(&self) {
        let deadline = Instant::now() + LIMIT;
        for (module, ..) in MODULES.iter().filter(|(id, ..)| *id != "subc-mcp") {
            loop {
                let found = self.recognition(module).await;
                if found == (json!("release"), json!(true)) {
                    break;
                }
                assert!(Instant::now() < deadline, "{module}: {found:?}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        let gateway = self.recognition("subc-mcp").await;
        assert_eq!(gateway, (json!("other"), json!(false)));
        println!("[CortexKit's own: every module but the MCP gateway]");
    }

    async fn stamp(&self) {
        let reply = self.desktop(json!({"op": "config.stamp"})).await;
        assert_eq!(reply["generation"], 1, "{reply}");
        for (module, ..) in MODULES {
            self.wait_serving(module, installed(module)).await;
        }
    }

    /// `ck stack stop` or `ck stack start` after its prompt was approved.
    fn stack(&self, action: &str) {
        let mut command = Command::new(std::env::current_exe().unwrap());
        self.isolate(&mut command);
        let output = command
            .args(["--exact", "approved_stack_command", "--ignored"])
            .arg("--nocapture")
            .env("UPDATES_STACK_ACTION", action)
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let text = text
            .split_once("<<<")
            .and_then(|(_, rest)| rest.split_once(">>>"))
            .map_or(&*text, |(text, _)| text);
        println!(
            "\n$ ck stack {action}   (its prompt approved)\n{}",
            text.trim().replace(self.root.to_str().unwrap(), "~")
        );
    }

    #[cfg(target_os = "linux")]
    fn pid_of_service(&self) -> u64 {
        read_with_local_endpoint(self.connection())
            .unwrap()
            .info
            .pid
            .into()
    }

    fn edit_settings(&self, edit: impl FnOnce(&mut serde_json::Map<String, Value>)) {
        let mut settings: Value =
            serde_json::from_slice(&fs::read(self.settings()).unwrap()).unwrap();
        edit(settings["modules"].as_object_mut().unwrap());
        fs::write(
            self.settings(),
            serde_json::to_vec_pretty(&settings).unwrap(),
        )
        .unwrap();
    }

    /// Makes the installation one that never had this program.
    fn forget_program(&self, binary: &str) {
        fs::remove_file(self.bin(binary)).unwrap();
        let path = self.data().join("installer-manifest.json");
        let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        manifest["mutations"]
            .as_array_mut()
            .unwrap()
            .retain(|row| row["path"] != json!(self.bin(binary)));
        fs::write(path, manifest.to_string()).unwrap();
    }

    /// Prepares a plan with `ck` and asks for its approval with `ck`. The plan
    /// itself is about a thousand lines of JSON, so it isn't printed.
    #[cfg(target_os = "linux")]
    fn apply_from_terminal(&self, plan: &[&str]) {
        let text = String::from_utf8(self.quiet(plan).stdout).unwrap();
        println!(
            "\n$ ck {}\n[{} lines of JSON]",
            plan.join(" "),
            text.lines().count()
        );
        let digest = text
            .split(|c: char| !c.is_ascii_hexdigit())
            .find(|word| word.len() == 64)
            .map(|hex| {
                if text.contains(&format!("sha256:{hex}")) {
                    format!("sha256:{hex}")
                } else {
                    hex.to_owned()
                }
            });
        if let Some(digest) = digest {
            self.ck(&["config", "apply", &digest]);
        }
    }

    async fn wait_mcp(&self) -> Value {
        let deadline = Instant::now() + LIMIT;
        loop {
            match self.mcp().await {
                Ok(reply) => return reply["payload"].clone(),
                Err(error) => assert!(Instant::now() < deadline, "{error}"),
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn mcp(&self) -> Result<Value, String> {
        let client = SubcConsumer::connect(&self.connection(), ConsumerOptions::default())
            .await
            .map_err(|error| error.to_string())?;
        let reply = client
            .call(
                RouteTarget::ManagementSurface {
                    module_id: "mcp-stdio-adapter".into(),
                },
                BindIdentity::new("updates-test", "updates"),
                json!({"server": "local", "op": "tools/call", "payload": {"method": "tools/call"}})
                    .to_string()
                    .into_bytes(),
                CallOptions {
                    timeout: Duration::from_secs(10),
                    ..CallOptions::default()
                },
            )
            .await;
        client.close().await;
        reply
            .map(|body| serde_json::from_slice(&body).unwrap())
            .map_err(|error| error.to_string())
    }
}

/// Run by [`Rig::stack`] in a process of its own, for its environment.
#[test]
#[ignore = "run by the other tests in an isolated environment"]
fn approved_stack_command() {
    let Some(action) = std::env::var_os("UPDATES_STACK_ACTION") else {
        return;
    };
    let stack = Stack::current(None).unwrap();
    let locked = stack.lock("ck stack").unwrap();
    let stopping = action == "stop";
    let result = if stopping {
        locked.stop(
            Duration::from_secs(70),
            StopIntent::Stop,
            LoginStartPolicy::Update,
        )
    } else {
        locked.start(Duration::from_secs(120), LoginStartPolicy::Update, || {
            Windows::discover(None).unwrap().stack_check(None)
        })
    };
    println!("<<<{}\n[exit {}]>>>", result.human(stopping), result.exit);
}

async fn send(stream: &mut UnixStream, request: &Value) -> Value {
    let frame = Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        1,
        request.to_string().into_bytes(),
    )
    .unwrap();
    write_frame(stream, &frame).await.unwrap();
    let reply = tokio::time::timeout(LIMIT, read_frame(stream))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_slice(&reply.body).unwrap()
}

fn target() -> String {
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    let system = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    format!("{system}-{arch}")
}

fn stripped(program: &str) -> Vec<u8> {
    if cfg!(target_os = "macos") {
        // Without its symbols the program's signature would be wrong.
        return fs::read(program).unwrap();
    }
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one_at_a_time = LOCK.lock().unwrap();
    let copy = std::env::temp_dir().join(format!("upd-strip-{}", std::process::id()));
    let status = Command::new("strip")
        .args(["-g", "-o"])
        .arg(&copy)
        .arg(program)
        .status()
        .unwrap();
    assert!(status.success());
    let bytes = fs::read(&copy).unwrap();
    fs::remove_file(copy).unwrap();
    bytes
}

/// The archive digest recorded for an installed program. An index that lists
/// the same digest offers no update for it.
fn installed_archive(binary: &str) -> String {
    sha256(format!("installed {binary}").as_bytes())
}

fn archive(root: &Path, name: &str, program: &[u8]) -> Vec<u8> {
    let input = root.join("tmp/archive-input");
    let output = root.join("tmp/archive.zip");
    fs::write(&input, program).unwrap();
    let status = Command::new("/usr/bin/python3")
        .args(["-c", "import sys,zipfile\nz=zipfile.ZipFile(sys.argv[2],'w')\ni=zipfile.ZipInfo(sys.argv[3]);i.external_attr=0o755<<16\nz.writestr(i,open(sys.argv[1],'rb').read())\nz.close()"])
        .args([&input, &output])
        .arg(name)
        .status()
        .unwrap();
    assert!(status.success());
    fs::read(output).unwrap()
}

type SignedList = (Vec<u8>, String);

fn serve_index(
    root: &Path,
    installed: &BTreeMap<&'static str, String>,
    updates: Vec<Release>,
) -> ((String, String), SignedList) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut files = BTreeMap::new();
    let mut components = serde_json::Map::new();
    let chrome_program = installed
        .contains_key("ck-cerebellum")
        .then_some(("cerebellum", "ck-cerebellum"));
    let programs = PROGRAMS.into_iter().chain(chrome_program);
    for (component, binary) in programs.clone() {
        let asset = if let Some(update) = updates.iter().find(|update| update.binary == binary) {
            let bytes = archive(root, binary, &update.program);
            let asset = json!({"url": format!("{base}/{binary}.zip"), "sha256": sha256(&bytes),
                "bytes": bytes.len(),
                "executable_sha256": update.checked.then(|| sha256(&update.program)),
                // The other core programs print a version of their own.
                "reports": (component != "core" || matches!(binary, "ck" | "ck-subc"))
                    .then_some(&update.version)});
            files.insert(format!("/{binary}.zip"), bytes);
            asset
        } else {
            json!({"url": format!("{base}/unchanged.zip"), "sha256": installed_archive(binary),
                "bytes": 1, "reports": null, "executable_sha256": installed[binary]})
        };
        let version = match component {
            "core" => CORE,
            _ => updates
                .iter()
                .find(|update| {
                    programs
                        .clone()
                        .any(|(owner, name)| owner == component && name == update.binary)
                })
                .map_or("1.0.0", |update| &update.version),
        };
        let entry = components
            .entry(component)
            .or_insert_with(|| json!({"release": format!("v{version}"), "version": version, "assets": {target(): {}}}));
        entry["assets"][target()][binary] = asset;
    }
    if let Some(extension) = updates
        .iter()
        .find(|update| update.binary == "ck-cerebellum-extension")
    {
        let bytes = archive(root, "manifest.json", &extension.program);
        let url = "/ck-cerebellum-extension.zip";
        components
            .get_mut("cerebellum")
            .expect("installed test module")["assets"][target()][extension.binary] = json!({
            "url": format!("{base}{url}"), "sha256": sha256(&bytes), "bytes": bytes.len(), "reports": null,
        });
        files.insert(url.into(), bytes);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let index = serde_json::to_vec(
        &json!({"schema": 1, "channel": "alpha", "generated_at_ms": now, "components": components}),
    )
    .unwrap();
    let key = SigningKey::from_bytes(&[0x42; 32]);
    let signature = STANDARD.encode(key.sign(&index).to_bytes());
    let list = (index.clone(), signature.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = [0; 4096];
            let read = stream.read(&mut request).unwrap_or(0);
            let request = String::from_utf8_lossy(&request[..read]).into_owned();
            let path = request.split_whitespace().nth(1).unwrap_or("/");
            let (status, body, header) = if path == "/index.json" {
                (
                    "200 OK",
                    &index[..],
                    format!("X-CortexKit-Signature-Ed25519: {signature}\r\n"),
                )
            } else if let Some(file) = files.get(path) {
                ("200 OK", &file[..], String::new())
            } else {
                ("404 Not Found", &b"not found"[..], String::new())
            };
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n{header}\r\n",
                    body.len()
                )
                .as_bytes(),
            );
            let _ = stream.write_all(body);
        }
    });
    (
        (
            format!("{base}/index.json"),
            STANDARD.encode(key.verifying_key().to_bytes()),
        ),
        list,
    )
}

#[cfg(not(target_os = "macos"))]
/// Plays the `systemctl --user` commands `ck` uses, for the one CortexKit unit.
const SERVICE_MANAGER: &str = r#"#!/bin/sh
root='@ROOT@'; state="$root/systemd"; bin="$root/data/cortexkit/bin"
echo "$*" >> "$state/calls"
[ "$1" = --user ] && shift
verb=$1; shift
alive() {
  [ -f "$state/pid" ] || return 1
  pid=$(cat "$state/pid")
  # One read only: a process that goes away between two looks isn't a running one.
  state_now=$(sed -n 's/^State:[[:space:]]*\(.\).*/\1/p' "/proc/$pid/status" 2>/dev/null)
  [ -n "$state_now" ] && [ "$state_now" != Z ]
}
start() {
  alive && return 0
  ln -f "$bin/ck-subc" "$bin/ckdev-subc" || return 1
  setsid nohup "$bin/ckdev-subc" --config-store-root "$root/data/cortexkit/config-store" \
    >> "$state/service.log" 2>&1 < /dev/null &
  echo $! > "$state/pid"
}
stop() {
  alive || return 0
  kill -TERM "$pid"
  i=0
  while alive; do
    i=$((i+1)); [ $i -gt 350 ] && kill -KILL "$pid"
    sleep 0.1
  done
  rm -f "$state/pid"
}
case "$verb" in
  start) start ;;
  stop) stop ;;
  restart) stop; start ;;
  enable) rm -f "$state/disabled"; [ "$1" = --now ] && start; exit 0 ;;
  disable) touch "$state/disabled"; [ "$1" = --now ] && stop; exit 0 ;;
  is-enabled) if [ -f "$state/disabled" ]; then echo disabled; exit 1; else echo enabled; fi ;;
  is-active) if alive; then echo active; else echo inactive; exit 3; fi ;;
  show)
    echo "FragmentPath=$root/config/systemd/user/cortexkit-subc.service"
    echo NeedDaemonReload=no; echo LoadState=loaded; echo KillMode=mixed
    if alive; then echo ActiveState=active; echo SubState=running
    else echo ActiveState=inactive; echo SubState=dead; fi
    echo ExecMainStatus=0; echo Result=success ;;
  daemon-reload|show-environment) ;;
  *) echo "unexpected systemctl $verb" >&2; exit 1 ;;
esac
"#;

const MCP_SERVER: &str = r#"import json, os, sys
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    if request["method"] == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                  "serverInfo": {"name": "local", "version": "1"}}
    else:
        result = {"pid": os.getpid(), "edited": False}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"#;

/// The module isn't running and answers nothing, with `on_disk` installed.
fn assert_down(facts: &Value, on_disk: &str) {
    assert_eq!(facts["on_disk"], on_disk, "{facts}");
    assert!(
        facts["running"].is_null() && facts["answer"].is_null(),
        "{facts}"
    );
}

/// The module runs the installed release and answers requests.
fn assert_serves(facts: &Value, version: &str) {
    assert_eq!(facts["on_disk"], version, "{facts}");
    assert_eq!(facts["running"], version, "{facts}");
    assert_eq!(facts["answer"]["version"], version, "{facts}");
}

/// The module still runs its approved program while another one waits on disk.
fn assert_serves_old(facts: &Value) {
    assert_eq!(facts["on_disk"], "1.1.0", "{facts}");
    assert_eq!(facts["running"], "1.0.0", "{facts}");
}

fn step(title: &str) {
    println!("\n=== {title}");
}

/// What a person can look at after an update.
fn look(rig: &Rig) {
    rig.ck(&["module", "list"]);
    rig.ck(&["health"]);
    let status = rig.json(&["config", "status"])["status"].clone();
    println!("\n$ ck config status   (shortened)");
    for field in [
        "state",
        "gated_modules",
        "pending_proposals",
        "declaration_pending",
        "missing_approval_surfaces",
        "warnings",
    ] {
        println!("  {field}: {}", status[field]);
    }
}

/// What the terminal says about a module that the service refused.
const NOT_CHECKED: &str = "the program file isn't a CortexKit release this computer can check";

/// Every place that shows a module's state says that it is stopped and why.
fn assert_says_why(rig: &Rig, module: &str, why: &str) {
    for args in [
        &["health"][..],
        &["module", "list"],
        &["module", "status", module],
        &["config", "status"],
        &["doctor"],
    ] {
        let (_, text) = rig.ck(args);
        assert!(text.contains(why), "{args:?}: {text}");
    }
    let row = rig.row(module);
    assert_eq!(row["state"], "failed", "older readers know this state");
    assert_ne!(row["health"], "ok", "{row}");
    assert!(row["stopped"]["code"].is_string(), "{row}");
}

/// Updates, undoes and updates again. The service needs no approval for a
/// release, and goes back one version.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn a_module_update_and_its_undo() {
    let rig = Rig::new(&Extra::default());
    rig.start().await;
    rig.wait_recognised().await;
    rig.stamp().await;
    rig.wait_recognised().await;
    let ok = |args: &[&str]| {
        let (exit, text) = rig.ck(args);
        assert_eq!(exit, 0, "{text}");
        text
    };
    rig.publish(vec![update("ck-aft", "1.1.0", "none")]);
    step("the update");
    ok(&["upgrade", "--check"]);
    ok(&["upgrade"]);
    assert_serves(&rig.facts("aft").await, "1.1.0");
    look(&rig);
    let (_, status) = rig.ck(&["config", "status"]);
    assert!(status.contains("Nothing waits for an approval"), "{status}");
    rig.wait_recognised().await;
    rig.ck(&["doctor"]);
    step("the undo");
    ok(&["upgrade", "--undo", "--list"]);
    ok(&["upgrade", "--undo"]);
    assert_serves(&rig.facts("aft").await, "1.0.0");
    let (_, status) = rig.ck(&["config", "status"]);
    assert!(status.contains("Nothing waits for an approval"), "{status}");
    rig.wait_recognised().await;
    step("the same update again");
    ok(&["upgrade"]);
    assert_serves(&rig.facts("aft").await, "1.1.0");
    step("the next update, and an undo that is cut off");
    rig.publish(vec![update("ck-aft", "1.2.0", "none")]);
    ok(&["upgrade"]);
    assert_serves(&rig.facts("aft").await, "1.2.0");
    rig.ck_cut_off(&["upgrade", "--undo"], "after-undo-mark");
    ok(&["upgrade", "--undo"]);
    // The undo that was cut off had stopped CortexKit, and the second one
    // leaves it as it found it.
    rig.stack("start");
    rig.wait_serving("aft", "1.1.0").await;
    look(&rig);
    step("one update further back");
    let (exit, text) = rig.ck(&["upgrade", "--undo"]);
    assert_eq!(exit, 2, "{text}");
    assert!(
        text.contains("can go back only to the version that the last update replaced"),
        "{text}"
    );
    assert_serves(&rig.facts("aft").await, "1.1.0");
}

/// Nobody runs a command after the update: the service looks how the new version
/// does and deletes the old one after a day.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn the_service_deletes_the_old_programs_of_an_update() {
    let rig = Rig::new(&Extra::default());
    rig.start().await;
    rig.wait_recognised().await;
    rig.stamp().await;
    rig.wait_recognised().await;
    rig.publish(vec![update("ck-aft", "1.1.0", "none")]);
    let (exit, text) = rig.ck(&["upgrade", "--backup"]);
    assert_eq!(exit, 0, "{text}");
    let update = fs::read_dir(rig.data().join("windows"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.join("saved").is_dir())
        .unwrap();
    let record = update.join("update.json");
    let read = || serde_json::from_slice::<Value>(&fs::read(&record).unwrap()).unwrap();
    let until = async |done: &dyn Fn() -> bool, what: &str| {
        let deadline = Instant::now() + LIMIT;
        while !done() {
            assert!(Instant::now() < deadline, "{what}: {}", read());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    // A login starts the service without `ck stack start`, which would hold the
    // install lock until everything runs.
    step("the service starts again, and looks");
    rig.stop_service();
    rig.start_service();
    until(&|| read()["seen_running_ms"].is_u64(), "nobody looked").await;
    assert!(update.join("saved").is_dir());
    step("the new version has run well for a day");
    rig.stop_service();
    let mut seen = read();
    seen["health"]["aft"]["healthy_ms"] = json!(24 * 60 * 60 * 1000);
    fs::write(&record, seen.to_string()).unwrap();
    rig.start_service();
    until(&|| !update.join("saved").exists(), "nobody cleaned up").await;
    assert_serves(&rig.facts("aft").await, "1.1.0");
    let (exit, text) = rig.ck(&["upgrade", "--undo"]);
    assert_eq!(exit, 2, "{text}");
    assert!(text.contains("has run well for a day, so CortexKit has deleted the old programs"));
}

/// `ck upgrade` asks the service before it stops anything. The module that the
/// service can't check keeps running, and the other one is updated.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn an_update_that_the_service_cant_check() {
    let rig = Rig::new(&Extra::default());
    rig.start().await;
    rig.stamp().await;
    rig.publish(vec![
        unchecked("ck-aft", "1.1.0"),
        update("ck-insula", "1.1.0", "none"),
    ]);
    step("the review");
    // The review answers from the list of the last check.
    rig.json(&["upgrade", "--check", "--report"]);
    let review = rig.json(&["upgrade", "--dry-run"]);
    assert!(review["plan"].is_object(), "{review}");
    assert_waits(&review["plan"], "aft", "won't be updated");
    let (exit, text) = rig.ck(&["upgrade", "--dry-run"]);
    assert_eq!(exit, 0, "{text}");
    assert!(text.contains(&left_out("won't be")), "{text}");
    step("the update");
    let running = rig.pid("aft").unwrap();
    let (exit, text) = rig.ck(&["upgrade"]);
    assert_eq!(exit, 0, "{text}");
    assert!(text.contains(&left_out("wasn't")), "{text}");
    assert_serves(&rig.facts("aft").await, "1.0.0");
    assert_eq!(rig.pid("aft"), Some(running), "it never stopped");
    assert_serves(&rig.facts("insula").await, "1.1.0");
    step("the same once more, with nothing else to update");
    let answer = rig.json(&["upgrade"]);
    assert_waits(&answer, "aft", "wasn't updated");
    assert_eq!(answer["backup"], false, "{answer}");
    let last = rig.json(&["upgrade", "--last"]);
    assert_eq!(last["run"]["reason"], "needs_approval", "{last}");
    assert_eq!(rig.pid("aft"), Some(running), "it never stopped");
    step("the undo of the other module's update");
    let (exit, text) = rig.ck(&["upgrade", "--undo"]);
    assert_eq!(exit, 0, "{text}");
    rig.wait_serving("insula", "1.0.0").await;
    rig.wait_serving("aft", "1.0.0").await;
    step("somebody puts the file there by hand, and restarts the module");
    let running = rig.pid("aft").unwrap();
    let next = rig.bin("ck-aft.new");
    executable(&next, &module_release("ck-aft", "1.1.0", "none"));
    fs::rename(next, rig.bin("ck-aft")).unwrap();
    let (exit, text) = rig.ck(&["module", "restart", "aft"]);
    assert_eq!(exit, 1, "{text}");
    assert!(
        text.contains("Agent Foundational Toolkit wasn't restarted, so it keeps running as it is.")
            && text.contains(NOT_CHECKED),
        "{text}"
    );
    assert_serves_old(&rig.facts("aft").await);
    assert_eq!(rig.pid("aft"), Some(running), "it never stopped");
    // It runs, so there is nothing to start.
    let (exit, text) = rig.ck(&["module", "start", "aft"]);
    assert_eq!(exit, 0, "{text}");
    step("the module is off, and its start says why it stays off");
    rig.ck(&["module", "stop", "aft"]);
    let (exit, text) = rig.ck(&["module", "start", "aft"]);
    assert_eq!(exit, 1, "{text}");
    assert!(text.contains(NOT_CHECKED), "{text}");
    step("the desktop app approves the file");
    rig.desktop(json!({"op": "config.plan"})).await;
    rig.ck(&["module", "start", "aft"]);
    rig.wait_serving("aft", "1.1.0").await;
    // Approved, but not CortexKit's own.
    let found = rig.recognition("aft").await;
    assert_eq!(found, (json!("other"), json!(false)));
    look(&rig);
}

/// What the terminal says about the module that an update leaves alone.
fn left_out(verb: &str) -> String {
    format!("Agent Foundational Toolkit {verb} updated. Settings protection is on, and the new file isn't a CortexKit release this computer can check. Run ck upgrade again later.")
}

fn assert_waits(answer: &Value, module: &str, words: &str) {
    let parts = &answer["needs_approval"];
    let rows = parts.as_array().unwrap_or_else(|| panic!("{answer}"));
    assert_eq!(rows.len(), 1, "{parts}");
    assert_eq!(rows[0]["module_id"], module, "{parts}");
    assert_eq!(rows[0]["code"], "needs_approval", "{parts}");
    assert!(
        rows[0]["sentence"].as_str().unwrap().contains(words),
        "{parts}"
    );
}

/// The message bus server can only be updated together with the service. If the
/// service can't check the new server, both keep running as they are.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn a_message_bus_server_that_the_service_cant_check() {
    let rig = Rig::new(&Extra::default());
    rig.start().await;
    rig.stamp().await;
    let mut service = fs::read(rig.bin("ck-subc")).unwrap();
    service.extend_from_slice(b"\nnew service\n");
    let engine = b"#!/bin/sh\necho 'ck-nats-engine 0.2.0'\n".to_vec();
    rig.publish(vec![
        release("ck-subc", CORE, service),
        release("ck-nats-engine", "0.2.0", engine),
        unchecked("ck-nats-server", "0.2.0"),
        update("ck-bus", "0.2.0", "none"),
        update("ck-aft", "1.1.0", "none"),
    ]);
    let before = rig.pid_of_service();
    let (exit, text) = rig.ck(&["upgrade"]);
    assert_eq!(exit, 0, "{text}");
    assert!(
        text.contains("CortexKit itself wasn't updated, because its Message Bus Server"),
        "{text}"
    );
    assert_eq!(rig.pid_of_service(), before, "the service never stopped");
    for module in ["ckbus", "nats-server", "nats-hub"] {
        assert_serves(&rig.facts(module).await, "0.1.0");
    }
    assert_serves(&rig.facts("aft").await, "1.1.0");
}

/// Nothing is there to roll back: the module that would fail never stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn a_module_update_that_rolls_back_when_it_fails() {
    let rig = Rig::new(&Extra::default());
    rig.start().await;
    rig.stamp().await;
    let running = rig.pid("aft");
    rig.publish(vec![unchecked("ck-aft", "1.1.0")]);
    let (exit, text) = rig.ck(&["upgrade"]);
    assert_eq!(exit, 0, "{text}");
    assert_serves(&rig.facts("aft").await, "1.0.0");
    assert_eq!(rig.pid("aft"), running, "it never stopped");
    look(&rig);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn an_undo_of_an_update_from_before_settings_approval() {
    let rig = Rig::new(&Extra::default());
    rig.start().await;
    rig.publish(vec![update("ck-aft", "1.1.0", "none")]);
    step("the update, before settings approval is on");
    rig.ck(&["upgrade", "--backup"]);
    rig.facts("aft").await;
    rig.ck(&["module", "stop", "insula"]);
    rig.ck(&["module", "list"]);
    let (_, health) = rig.ck(&["health"]);
    let insula = health
        .lines()
        .find(|line| line.starts_with("insula "))
        .unwrap();
    assert!(insula.contains("It's switched off."), "{health}");
    rig.ck(&["module", "start", "insula"]);
    let reply = rig.desktop(json!({"op": "config.stamp"})).await;
    assert_eq!(reply["generation"], 1, "{reply}");
    rig.wait_serving("aft", "1.1.0").await;
    step("undo with settings approval on");
    // Nobody approved 1.0.0, and no update replaced it since.
    let (exit, text) = rig.ck(&["upgrade", "--undo"]);
    assert_eq!(exit, 2, "{text}");
    assert!(text.contains("Nothing was changed."), "{text}");
    assert_serves(&rig.facts("aft").await, "1.1.0");
    step("another update, and its undo");
    rig.publish(vec![update("ck-aft", "1.2.0", "none")]);
    let (exit, text) = rig.ck(&["upgrade", "--backup"]);
    assert_eq!(exit, 0, "{text}");
    assert_serves(&rig.facts("aft").await, "1.2.0");
    let (exit, text) = rig.ck(&["upgrade", "--undo"]);
    assert_eq!(exit, 0, "{text}");
    assert_serves(&rig.facts("aft").await, "1.1.0");
}

/// A new version starts with the value of its new setting and keeps the
/// values from before. Nobody approves anything, and the undo brings back the
/// settings from before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn a_module_update_that_adds_a_setting() {
    let rig = Rig::new(&Extra::default());
    rig.start().await;
    rig.stamp().await;
    let before = json!({"limit": 5, "pace": 60});
    let after = json!({"limit": 5, "pace": 60, "added": "fresh"});
    let user_file = rig.own_settings();
    let file = fs::read(&user_file).unwrap();
    rig.publish(vec![update("ck-mc", "1.1.0", "new")]);
    step("before the update");
    let facts = rig.facts("magic-context").await;
    assert_eq!(facts["answer"]["settings"], before);
    step("the update");
    let (exit, text) = rig.ck(&["upgrade"]);
    assert_eq!(exit, 0, "{text}");
    let facts = rig.facts("magic-context").await;
    assert_serves(&facts, "1.1.0");
    assert_eq!(facts["answer"]["settings"], after);
    // The first values were complete, so nothing had to restart it again.
    assert_eq!(facts["answer"]["first_settings"], after);
    // The new settings count as taken before the module is recognised.
    rig.wait_recognised().await;
    assert_eq!(
        fs::read(&user_file).unwrap(),
        file,
        "the file isn't changed"
    );
    look(&rig);
    let (exit, text) = rig.ck(&["config", "show", "magic-context"]);
    assert_eq!(exit, 0, "{text}");
    for expected in [
        "/added = \"fresh\" (built in)\n      New in version 1.1.0.",
        "/limit = 5 (this computer)",
        "/pace = 60 (kept from an earlier version)\n      Version 1.1.0 suggests 30 instead of 60.",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    // `ck upgrade` adds `reserved` to module entries in subc.jsonc, and that
    // edit can need an approval of its own. So this looks only at the
    // settings of the updated module.
    let status = rig.json(&["config", "status"])["status"].clone();
    assert!(
        status["declaration_pending"]["magic-context"].is_null(),
        "{status}"
    );
    let notes = status["setting_notes"]["magic-context"].as_array().unwrap();
    assert_eq!(notes.len(), 1, "{status}");
    assert_eq!(notes[0]["code"], "kept", "{status}");
    let (_, status) = rig.ck(&["config", "status"]);
    assert!(status.contains("suggests 30 instead of 60"), "{status}");
    let history = rig.json(&["config", "history"]);
    let last = history["generations"].as_array().unwrap().last().unwrap();
    assert_eq!(last["approval_channel"], "release");
    let notes = &last["changeset"]["apply_plan"]["setting_notes"];
    assert!(
        notes.to_string().contains("New in version 1.1.0."),
        "{notes}"
    );

    step("the undo");
    let (exit, text) = rig.ck(&["upgrade", "--undo"]);
    assert_eq!(exit, 0, "{text}");
    let facts = rig.facts("magic-context").await;
    assert_serves(&facts, "1.0.0");
    assert_eq!(facts["answer"]["first_settings"], before);
    let (_, text) = rig.ck(&["config", "show", "magic-context"]);
    assert!(
        !text.contains("suggests") && !text.contains("New in"),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn config_approved_setting_stays_on_disk_when_a_module_schema_shrinks() {
    let rig = Rig::new(&Extra::default());
    let path = rig.own_settings();
    let approved = br#"{"limit":5,"pace":42}"#;
    fs::write(&path, approved).unwrap();
    rig.start().await;
    rig.stamp().await;
    assert_eq!(
        rig.facts("magic-context").await["answer"]["settings"],
        json!({"limit":5,"pace":42})
    );

    rig.publish(vec![update("ck-mc", "1.1.0", "small")]);
    let (exit, text) = rig.ck(&["upgrade"]);
    assert_eq!(exit, 0, "{text}");
    let facts = rig.facts("magic-context").await;
    assert_serves(&facts, "1.1.0");
    assert_eq!(facts["answer"]["first_settings"], json!({"limit":5}));
    let show = rig.json(&["config", "show", "magic-context"]);
    assert!(
        show["notes"].as_array().unwrap().iter().any(|note| {
            note["path"] == "/pace" && note["layer"] == "user" && note["code"] == "unknown"
        }),
        "{show}"
    );
    assert_eq!(fs::read(&path).unwrap(), approved);

    let (exit, text) = rig.ck(&["upgrade", "--undo"]);
    assert_eq!(exit, 0, "{text}");
    let facts = rig.facts("magic-context").await;
    assert_serves(&facts, "1.0.0");
    assert_eq!(
        facts["answer"]["first_settings"],
        json!({"limit":5,"pace":42})
    );
    assert_eq!(fs::read(&path).unwrap(), approved);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn updates_of_the_message_bus_and_ck() {
    let bus = ["ckbus", "nats-server", "nats-hub"];
    let rig = Rig::new(&Extra::default());
    // The update adds this line again, after it has replaced other programs.
    rig.edit_settings(|modules| {
        modules["aft"].as_object_mut().unwrap().remove("reserved");
    });
    rig.start().await;
    rig.stamp().await;
    // `ck upgrade` takes a new message server only with its engine and the
    // service.
    step("the service, the message server with its engine, and the message bus");
    let mut service = fs::read(rig.bin("ck-subc")).unwrap();
    service.extend_from_slice(b"\nnew service\n");
    let engine = b"#!/bin/sh\necho 'ck-nats-engine 0.2.0'\n".to_vec();
    rig.publish(vec![
        release("ck-subc", CORE, service),
        release("ck-nats-engine", "0.2.0", engine),
        update("ck-nats-server", "0.2.0", "none"),
        update("ck-bus", "0.2.0", "none"),
        update("ck-aft", "1.1.0", "none"),
    ]);
    rig.ck(&["upgrade", "--check"]);
    let (exit, text) = rig.ck(&["upgrade"]);
    assert_eq!(exit, 0, "{text}");
    assert!(!text.contains("wait for your approval"), "{text}");
    for module in bus {
        assert_serves(&rig.facts(module).await, "0.2.0");
    }
    assert_serves(&rig.facts("aft").await, "1.1.0");
    let settings: Value = serde_json::from_slice(&fs::read(rig.settings()).unwrap()).unwrap();
    assert_eq!(settings["modules"]["aft"]["reserved"], true);
    rig.nothing_waits().await;
    look(&rig);
    drop(rig);

    let rig = Rig::new(&Extra::default());
    rig.start().await;
    rig.stamp().await;
    step("the message bus alone");
    rig.publish(vec![update("ck-bus", "0.2.0", "none")]);
    let (exit, text) = rig.ck(&["upgrade"]);
    assert_eq!(exit, 0, "{text}");
    assert_serves(&rig.facts("ckbus").await, "0.2.0");
    look(&rig);
    println!("[{:?}]", rig.call("ckbus", b"crash").await);
    rig.wait_serving("ckbus", "0.2.0").await;
    drop(rig);

    let rig = Rig::new(&Extra::default());
    rig.start().await;
    rig.stamp().await;
    step("ck itself");
    let mut ck = fs::read(rig.bin("ck")).unwrap();
    ck.extend_from_slice(b"\nnew ck\n");
    rig.publish(vec![release("ck", CORE, ck)]);
    let (exit, text) = rig.ck(&["upgrade"]);
    assert_eq!(exit, 0, "{text}");
    assert!(fs::read(rig.bin("ck")).unwrap().ends_with(b"\nnew ck\n"));
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn an_update_of_the_service_alone() {
    let rig = Rig::new(&Extra::default());
    rig.start().await;
    rig.stamp().await;
    let mut daemon = fs::read(rig.bin("ck-subc")).unwrap();
    daemon.extend_from_slice(b"\nnew service\n");
    let before = rig.pid_of_service();
    step("ck daemon upgrade --in-place");
    executable(&rig.bin("ckdev-subc.new"), &daemon);
    fs::rename(rig.bin("ckdev-subc.new"), rig.bin("ckdev-subc")).unwrap();
    for _ in 0..100 {
        let output = rig.quiet(&["--json", "daemon", "upgrade", "--in-place"]);
        if !String::from_utf8_lossy(&output.stdout).contains("upgrade_busy") {
            println!(
                "\n$ ck --json daemon upgrade --in-place\n{}[exit {}]",
                String::from_utf8_lossy(&output.stdout),
                output.status.code().unwrap_or(-1)
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let after = rig.pid_of_service();
    println!(
        "[service process {before} -> {after}, runs the new program: {}]",
        fs::read(format!("/proc/{after}/exe"))
            .unwrap_or_default()
            .ends_with(b"\nnew service\n")
    );
    for (module, ..) in MODULES {
        assert_serves(&rig.facts(module).await, installed(module));
    }
    rig.wait_recognised().await;

    step("in place again, after aft's program was replaced on disk");
    let next = rig.bin("ck-aft.new");
    executable(&next, &module_release("ck-aft", "1.1.0", "none"));
    fs::rename(next, rig.bin("ck-aft")).unwrap();
    rig.ck(&["daemon", "upgrade", "--in-place"]);
    assert_down(&rig.facts("aft").await, "1.1.0");
    assert_serves(&rig.facts("insula").await, "1.0.0");
    assert_says_why(&rig, "aft", NOT_CHECKED);
    step("ck upgrade of the service");
    let mut daemon = fs::read(rig.bin("ck-subc")).unwrap();
    daemon.extend_from_slice(b"\nnewer service\n");
    rig.publish(vec![release("ck-subc", CORE, daemon)]);
    rig.ck(&["upgrade"]);
    let restarted = rig.pid_of_service();
    println!(
        "[service process {after} -> {restarted}, runs the new program: {}]",
        fs::read(format!("/proc/{restarted}/exe"))
            .unwrap_or_default()
            .ends_with(b"\nnewer service\n")
    );
    for (module, ..) in MODULES {
        rig.facts(module).await;
    }
    look(&rig);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn a_script_module_and_a_local_mcp_server() {
    let rig = Rig::new(&Extra {
        script_module: true,
        mcp: true,
    });
    rig.start().await;
    let starts = || {
        fs::read_to_string(rig.root.join("script-starts"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    tokio::time::sleep(Duration::from_secs(3)).await;
    println!("[script starts before approval: {}]", starts());
    println!("[MCP server before approval: {}]", rig.wait_mcp().await);
    step("turning settings approval on with the script module enabled");
    let reply = rig.desktop(json!({"op": "config.stamp"})).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(reply["code"], "program_refused", "{reply}");
    println!(
        "[script starts: {}, {}]",
        starts(),
        rig.row("own-script")["state"]
    );
    println!("[MCP server: {}]", rig.wait_mcp().await);
    look(&rig);
    step("again without it");
    rig.edit_settings(|modules| {
        modules.remove("own-script");
    });
    let reply = rig.desktop(json!({"op": "config.stamp"})).await;
    assert_eq!(reply["generation"], 1, "{reply}");
    tokio::time::sleep(Duration::from_secs(5)).await;
    look(&rig);
    println!("[MCP server: {}]", rig.wait_mcp().await);
    step("the MCP server's own file changes, and its connector restarts");
    fs::write(
        rig.root.join("server.py"),
        MCP_SERVER.replace("\"edited\": False", "\"edited\": True"),
    )
    .unwrap();
    rig.ck(&["module", "restart", "mcp-stdio-adapter"]);
    tokio::time::sleep(Duration::from_secs(5)).await;
    let server = rig.wait_mcp().await;
    println!("[MCP server: {server}]");
    assert_eq!(
        server["edited"], true,
        "the service doesn't check the script"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn a_crash_and_a_restart_after_a_program_was_replaced() {
    let rig = Rig::new(&Extra::default());
    rig.start().await;
    rig.stamp().await;
    step("aft's program is replaced on disk while it runs, and nothing restarts it");
    let next = rig.bin("ck-aft.new");
    executable(&next, &module_release("ck-aft", "1.1.0", "none"));
    fs::rename(next, rig.bin("ck-aft")).unwrap();
    let (_, status) = rig.ck(&["config", "status"]);
    assert!(status.contains("1 change waits"), "{status}");
    assert_serves_old(&rig.facts("aft").await);
    step("aft crashes");
    println!("[{:?}]", rig.call("aft", b"crash").await);
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_down(&rig.facts("aft").await, "1.1.0");
    assert_serves(&rig.facts("insula").await, "1.0.0");
    assert_says_why(&rig, "aft", NOT_CHECKED);
    step("insula crashes with its approved program in place");
    println!("[{:?}]", rig.call("insula", b"crash").await);
    tokio::time::sleep(Duration::from_secs(3)).await;
    rig.wait_serving("insula", "1.0.0").await;
    rig.facts("insula").await;
    step("the whole service stops and starts");
    rig.ck(&["stack", "stop"]);
    rig.stack("stop");
    rig.stack("start");
    for (module, ..) in MODULES {
        let facts = rig.facts(module).await;
        if module == "aft" {
            assert_down(&facts, "1.1.0");
        } else {
            assert_serves(&facts, installed(module));
        }
    }
    look(&rig);
    step("the approved program is put back by hand");
    let old = rig.bin("ck-aft.old");
    executable(&old, &module_release("ck-aft", "1.0.0", "none"));
    fs::rename(old, rig.bin("ck-aft")).unwrap();
    // The copy is another file with the approved bytes. The service sees it
    // and starts the module by itself.
    rig.wait_serving("aft", "1.0.0").await;
    look(&rig);
}

/// The modules that these tests take out and let setup add again.
const ADDED: [(&str, &str, &str); 3] = [
    ("aft", "aft", "ck-aft"),
    ("magic-context", "mc", "ck-mc"),
    ("insula", "insula", "ck-insula"),
];

impl Rig {
    /// Installs the service that takes no local program for the desktop app, so that
    /// `ck` gets the questions that a person at a terminal gets. Call it before the
    /// first start.
    #[cfg(target_os = "linux")]
    fn install_service_without_desktop(&mut self) {
        let service = std::env::var("UPDATES_WITHOUT_DESKTOP").expect("UPDATES_WITHOUT_DESKTOP");
        let path = self.bin("ck-subc");
        executable(&path, &stripped(&service));
        let digest = sha256(&fs::read(&path).unwrap());
        let manifest = self.data().join("installer-manifest.json");
        let text = fs::read_to_string(&manifest).unwrap();
        let old = self.installed.insert("ck-subc", digest.clone()).unwrap();
        fs::write(&manifest, text.replace(&old, &digest)).unwrap();
        self.keep_list(self.publish(vec![]));
    }

    /// Makes the installation one that never had these modules, and starts it.
    async fn start_without(&self, modules: &[&str]) {
        self.edit_settings(|entries| {
            for module in modules {
                entries.remove(*module);
            }
        });
        if modules.contains(&"magic-context") {
            self.make_standard();
        }
        for (module, _, binary) in ADDED {
            if modules.contains(&module) {
                self.forget_program(binary);
            }
        }
        self.start_service();
        self.wait_service().await;
        for (module, ..) in MODULES {
            if !modules.contains(&module) {
                self.wait_serving(module, installed(module)).await;
            }
        }
    }

    async fn stamp_without(&self, modules: &[&str]) {
        let reply = self.desktop(json!({"op": "config.stamp"})).await;
        assert_eq!(reply["generation"], 1, "{reply}");
        for (module, ..) in MODULES {
            if !modules.contains(&module) {
                self.wait_serving(module, installed(module)).await;
            }
        }
    }

    /// The person's answers, in the order of the questions. The service reads
    /// them when it starts, and after these the answer is always yes.
    fn answers(&self, first: &[&str]) {
        let rest = std::iter::repeat_n("approve", 400);
        let lines: Vec<_> = first.iter().copied().chain(rest).collect();
        fs::write(self.root.join("operator"), lines.join("\n") + "\n").unwrap();
    }

    /// Runs `ck` like [`Rig::ck`] and returns the questions it led to, too.
    fn asked(&self, args: &[&str]) -> (i32, String, Vec<String>) {
        self.asked_with(args, &[])
    }

    /// The same in a terminal that has these variables.
    fn asked_with(&self, args: &[&str], variables: &[(&str, &str)]) -> (i32, String, Vec<String>) {
        self.new_prompts();
        let mut command = self.command(args);
        let output = command.envs(variables.iter().copied()).output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .replace(self.root.to_str().unwrap(), "~");
        let prompts = self.new_prompts();
        println!(
            "\n$ ck {}\n{}\n{prompts:?}",
            args.join(" "),
            text.trim_end()
        );
        (output.status.code().unwrap_or(-1), text, prompts)
    }

    /// Fails if a settings file holds something that isn't approved. This asks
    /// for a new plan, which compares the files with the approved settings,
    /// because `config.status` can still count a change that setup has put back.
    async fn nothing_waits(&self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let plan = self.json(&["config", "plan"]);
            let changes = &plan["view"]["plan"]["changeset"];
            let same = |member: &str| match &changes[member] {
                Value::Array(rows) => rows.is_empty(),
                Value::Object(rows) => rows.is_empty(),
                _ => false,
            };
            if same("fields") && same("launch_manifests") && same("policy_changes") {
                let (_, text) = self.ck(&["config", "status"]);
                assert!(text.contains("Nothing waits for an approval"), "{text}");
                return;
            }
            assert!(Instant::now() < deadline, "still waiting: {plan:#}");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    fn protection(&self) -> Value {
        self.json(&["config", "status"])["status"]["approval"]["on"].clone()
    }

    fn pids(&self) -> BTreeMap<&'static str, Option<u64>> {
        MODULES
            .iter()
            .map(|(module, ..)| (*module, self.pid(module)))
            .collect()
    }

    /// Unticks parts in the checklist that Alfonso shows, and confirms.
    fn choose_without(&self, parts: &[&str]) -> (i32, String) {
        let mut child = self
            .command(&["setup", "--choose", "--stream"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut text = String::new();
        let output = std::io::BufReader::new(child.stdout.take().unwrap());
        for line in std::io::BufRead::lines(output) {
            let line = line.unwrap();
            let event: Value = serde_json::from_str(&line).unwrap();
            text += &format!("{line}\n");
            let answer = match event["kind"].as_str() {
                Some("components") => {
                    let kept: Vec<_> = event["choices"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .enumerate()
                        .filter(|(_, part)| {
                            part["ticked"] == true
                                && !parts.contains(&part["component"].as_str().unwrap())
                        })
                        .map(|(at, _)| at)
                        .collect();
                    json!({"type": "answer", "id": event["id"], "choices": kept})
                }
                Some("confirm_plan") => {
                    json!({"type": "answer", "id": event["id"], "choice": 0})
                }
                _ => continue,
            };
            writeln!(input, "{answer}").unwrap();
        }
        println!("\n$ ck setup --choose --stream   (without {parts:?})\n{text}");
        (child.wait().unwrap().code().unwrap_or(-1), text)
    }
}

/// Running setup again changes nothing, and when an entry got lost it puts that
/// back without stopping the module, which is approved and works.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn setup_again() {
    let rig = Rig::new(&Extra::default());
    // The answers to turning protection on, to the first repair of aft's entry
    // and to its second repair.
    rig.answers(&["approve", "approve", "decline"]);
    rig.start().await;
    rig.stamp().await;
    step("setup run again");
    let settings = fs::read(rig.settings()).unwrap();
    let running = rig.pids();
    let (exit, text, prompts) = rig.asked(&["setup"]);
    assert_eq!((exit, prompts.len()), (0, 0), "{text}");
    assert_eq!(fs::read(rig.settings()).unwrap(), settings);
    assert_eq!(rig.pids(), running);
    step("setup run again when it has a module entry to repair");
    rig.edit_settings(|modules| {
        modules.remove("aft");
    });
    let (exit, text, prompts) = rig.asked(&["setup"]);
    assert_eq!(exit, 0, "{text}");
    assert!(prompts.len() <= 1, "{prompts:?}");
    assert!(fs::read_to_string(rig.settings())
        .unwrap()
        .contains("\"aft\""));
    assert_serves(&rig.facts("aft").await, "1.0.0");
    assert_eq!(rig.pids(), running, "nothing stopped");
    rig.nothing_waits().await;
    step("the same again, and the person says no");
    rig.edit_settings(|modules| {
        modules.remove("aft");
    });
    let without = fs::read(rig.settings()).unwrap();
    let (exit, text, prompts) = rig.asked(&["setup"]);
    if prompts.is_empty() {
        assert_eq!(exit, 0, "{text}");
    } else {
        assert_eq!(exit, 1, "{text}");
        assert!(text.contains("Nothing was changed."), "{text}");
        assert_eq!(fs::read(rig.settings()).unwrap(), without);
    }
    assert_eq!(rig.pids(), running, "a no stops nothing");
    assert_serves(&rig.facts("aft").await, "1.0.0");
}

/// One question for one module.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn setup_adding_a_component() {
    let rig = Rig::new(&Extra::default());
    let missing = ["magic-context"];
    // Turning settings protection on needs no answer here, because nothing in
    // this installation differs from what setup writes.
    rig.answers(&["decline", "unavailable", "approve"]);
    rig.start_without(&missing).await;
    rig.stamp_without(&missing).await;
    rig.publish(vec![update("ck-mc", "1.0.0", "old")]);
    step("the person says no");
    let before = fs::read(rig.settings()).unwrap();
    let running = rig.pids();
    let (exit, text, prompts) = rig.asked(&["setup", "mc"]);
    assert_eq!((exit, prompts.len()), (1, 1), "{text}");
    assert!(text.contains("Nothing was changed."), "{text}");
    assert!(!rig.bin("ck-mc").exists());
    assert_eq!(fs::read(rig.settings()).unwrap(), before);
    assert_eq!(rig.pids(), running, "a no stops nothing");
    rig.nothing_waits().await;
    step("nobody can be asked just then");
    let (exit, text, _) = rig.asked(&["setup", "mc"]);
    assert_eq!(exit, 1, "{text}");
    assert!(!rig.bin("ck-mc").exists());
    assert_eq!(fs::read(rig.settings()).unwrap(), before);
    step("the person says yes");
    let (exit, text, prompts) = rig.asked(&["setup", "mc"]);
    assert_eq!((exit, prompts.len()), (0, 1), "{text}");
    assert!(
        text.contains("Verify it's you to add Context and Memory Manager to CortexKit."),
        "{text}"
    );
    rig.wait_serving("magic-context", "1.0.0").await;
    for (module, pid) in running {
        assert!(
            module == "magic-context" || rig.pid(module) == pid,
            "{module}"
        );
    }
    rig.nothing_waits().await;
    look(&rig);
}

#[cfg(target_os = "linux")]
const PROXY: [(&str, &str); 2] = [
    ("HTTPS_PROXY", "http://proxy.test:8080"),
    ("NO_PROXY", "intranet.test"),
];

/// The proxy that Setup's terminal has is part of Setup's one question.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn setup_adding_a_component_and_a_proxy() {
    let mut rig = Rig::new(&Extra::default());
    rig.install_service_without_desktop();
    rig.answers(&["decline", "approve"]);
    rig.start_without(&["magic-context"]).await;
    let (exit, text, prompts) = rig.asked(&["config", "protect", "on"]);
    assert_eq!((exit, prompts.len()), (0, 0), "{text}");
    rig.publish(vec![update("ck-mc", "1.0.0", "old")]);
    let file = rig.root.join("config/cortexkit/daemon.jsonc");
    let before = fs::read(&file).ok();
    let whole = "and use the proxy http://proxy.test:8080 (not for intranet.test)";
    step("the person says no");
    let (exit, text, prompts) = rig.asked_with(&["setup", "mc"], &PROXY);
    assert_eq!((exit, prompts.len()), (1, 1), "{text}");
    assert!(prompts[0].contains(whole), "{prompts:?}");
    assert_eq!(fs::read(&file).ok(), before);
    assert!(!text.contains("CortexKit's parts use the proxy"), "{text}");
    rig.nothing_waits().await;
    step("the person says yes");
    let service = rig.pid_of_service();
    let (exit, text, prompts) = rig.asked_with(&["setup", "mc"], &PROXY);
    assert_eq!((exit, prompts.len()), (0, 1), "{text}");
    assert!(prompts[0].contains(whole), "{prompts:?}");
    let said = "CortexKit's parts use the proxy http://proxy.test:8080, as this terminal does.";
    assert_eq!(text.matches(said).count(), 1, "{text}");
    rig.wait_serving("magic-context", "1.0.0").await;
    assert_ne!(rig.pid_of_service(), service, "every part starts again");
    let (exit, shown, _) = rig.asked(&["config", "show", "daemon"]);
    assert_eq!(exit, 0, "{shown}");
    assert!(shown.contains("http://proxy.test:8080"), "{shown}");
    // `config.status` keeps counting an approved change of the service's own settings
    // as waiting. A new plan compares the files with what is approved.
    let plan = rig.json(&["config", "plan"]);
    let fields = &plan["view"]["plan"]["changeset"]["fields"];
    assert_eq!(fields, &json!([]), "nothing waits");
}

/// Nobody has seen the proxy yet, so protection doesn't go on by itself.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn protection_with_a_proxy_goes_on_with_one_question() {
    let mut rig = Rig::new(&Extra::default());
    rig.install_service_without_desktop();
    rig.make_standard();
    rig.start().await;
    let (exit, text, prompts) = rig.asked_with(&["setup"], &PROXY);
    assert_eq!((exit, prompts.len()), (0, 0), "{text}");
    assert!(
        text.contains("Settings protection is off. Turn it on with ck config protect on."),
        "{text}"
    );
    assert_eq!(rig.protection(), false);
    let (exit, text, prompts) = rig.asked(&["config", "protect", "on"]);
    assert_eq!((exit, prompts.len()), (0, 1), "{text}");
    assert!(
        prompts[0].contains("Turn on Settings protection, and use the proxy http://proxy.test:8080 (not for intranet.test)"),
        "{prompts:?}"
    );
    assert_eq!(rig.protection(), true);
}

/// One question for all of them. One doesn't work: it keeps its entry and its
/// program, setup names it and goes on, and the next setup needs no question for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn setup_adding_three_components_of_which_one_fails() {
    const DOWN: &str = "Usage Limits isn't running. Its process exited with code 1.";
    let rig = Rig::new(&Extra::default());
    let missing = ["aft", "magic-context", "insula"];
    rig.start_without(&missing).await;
    rig.stamp_without(&missing).await;
    rig.publish(vec![
        update("ck-aft", "1.0.0", "none"),
        update("ck-mc", "1.0.0", "old"),
        update("ck-insula", "1.0.0", "broken"),
    ]);
    let args = ["setup", "--with", "aft,mc,insula"];
    let (exit, text, prompts) = rig.asked(&args);
    assert_eq!((exit, prompts.len()), (0, 1), "{text}");
    assert!(text.contains(DOWN), "{text}");
    rig.wait_serving("aft", "1.0.0").await;
    rig.wait_serving("magic-context", "1.0.0").await;
    assert!(rig.bin("ck-insula").exists());
    assert!(fs::read_to_string(rig.settings())
        .unwrap()
        .contains("\"insula\""));
    assert_ne!(rig.row("insula")["enabled"], false);
    rig.nothing_waits().await;
    step("the next setup tries it again without a question");
    let (exit, text, prompts) = rig.asked(&args);
    assert_eq!((exit, prompts.len()), (0, 0), "{text}");
    assert!(text.contains(DOWN), "{text}");
    assert_serves(&rig.facts("aft").await, "1.0.0");
}

/// A settings file from an earlier installation. The module that setup adds
/// starts with its built-in settings, and the old line waits for the person.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn setup_adding_a_component_with_an_old_settings_file() {
    let rig = Rig::new(&Extra::default());
    let missing = ["magic-context"];
    rig.start_without(&missing).await;
    rig.stamp_without(&missing).await;
    fs::write(rig.own_settings(), r#"{"limit": 5}"#).unwrap();
    rig.publish(vec![update("ck-mc", "1.0.0", "old")]);
    let (exit, text, prompts) = rig.asked(&["setup", "mc"]);
    assert_eq!((exit, prompts.len()), (0, 1), "{text}");
    rig.wait_serving("magic-context", "1.0.0").await;
    let facts = rig.facts("magic-context").await;
    assert_eq!(
        facts["answer"]["first_settings"],
        json!({"limit": 1, "pace": 60}),
        "{facts}"
    );
    let (_, status) = rig.ck(&["config", "status"]);
    assert!(status.contains("1 change waits"), "{status}");
    assert_eq!(
        fs::read_to_string(rig.own_settings()).unwrap(),
        r#"{"limit": 5}"#,
        "setup leaves the person's file alone"
    );
}

/// Taking a module out asks once, removes the entry first and the program
/// after it, and a "no" leaves everything as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn setup_removing_a_component() {
    let rig = Rig::new(&Extra::default());
    rig.answers(&["approve", "decline", "approve"]);
    rig.start().await;
    rig.stamp().await;
    let before = fs::read(rig.settings()).unwrap();
    let running = rig.pids();
    step("the person says no");
    rig.new_prompts();
    let (exit, text) = rig.choose_without(&["insula"]);
    assert_eq!(exit, 1, "{text}");
    assert_eq!(rig.new_prompts().len(), 1);
    assert_eq!(fs::read(rig.settings()).unwrap(), before);
    assert_eq!(rig.pids(), running, "a no stops nothing");
    step("the person says yes");
    let (exit, text) = rig.choose_without(&["insula"]);
    assert_eq!(exit, 0, "{text}");
    assert_eq!(rig.new_prompts().len(), 1);
    assert!(!rig.bin("ck-insula").exists());
    assert!(!fs::read_to_string(rig.settings())
        .unwrap()
        .contains("\"insula\""));
    assert_eq!(rig.row("insula"), Value::Null);
    assert_serves(&rig.facts("aft").await, "1.0.0");
    rig.nothing_waits().await;
}

/// An update adds a line to an entry. That's part of the release, so nobody is
/// asked and nothing waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn an_update_that_adds_a_line_to_an_entry() {
    let rig = Rig::new(&Extra::default());
    rig.edit_settings(|modules| {
        modules["aft"].as_object_mut().unwrap().remove("reserved");
    });
    rig.start().await;
    rig.stamp().await;
    rig.publish(vec![update("ck-aft", "1.1.0", "none")]);
    let (exit, text, prompts) = rig.asked(&["upgrade"]);
    assert_eq!((exit, prompts.len()), (0, 0), "{text}");
    assert_serves(&rig.facts("aft").await, "1.1.0");
    let settings: Value = serde_json::from_slice(&fs::read(rig.settings()).unwrap()).unwrap();
    assert_eq!(settings["modules"]["aft"]["reserved"], true);
    rig.nothing_waits().await;
    step("the undo");
    let (exit, text, _) = rig.asked(&["upgrade", "--undo"]);
    assert_eq!(exit, 0, "{text}");
    assert_serves(&rig.facts("aft").await, "1.0.0");
}

const PROTECTED: &str = "Settings protection is on: when a program or a Fonso changes CortexKit's settings, the change waits for your approval.";

/// The end of a setup turns protection on, without a question. A person who
/// turns it off keeps it off, whatever runs later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn a_standard_installation_ends_with_protection_on() {
    let rig = Rig::new(&Extra::default());
    rig.make_standard();
    rig.start().await;
    step("nobody can be asked on this computer");
    *rig.can_ask.borrow_mut() = "polkit".into();
    let (exit, text, _) = rig.asked(&["setup"]);
    assert_eq!(exit, 0, "{text}");
    assert!(
        text.contains("Settings protection is off for now. "),
        "{text}"
    );
    assert_eq!(rig.protection(), false);
    step("setup");
    *rig.can_ask.borrow_mut() = "ready".into();
    let (exit, text, prompts) = rig.asked(&["setup"]);
    assert_eq!((exit, prompts.len()), (0, 0), "{text}");
    assert!(text.contains(PROTECTED), "{text}");
    assert_eq!(rig.protection(), true);
    for (module, ..) in MODULES {
        rig.wait_serving(module, installed(module)).await;
    }
    rig.nothing_waits().await;
    step("the person turns it off");
    let (exit, text, prompts) = rig.asked(&["config", "protect", "off"]);
    assert_eq!((exit, prompts.len()), (0, 1), "{text}");
    assert_eq!(rig.protection(), false);
    for args in [&["setup"][..], &["upgrade"]] {
        let (exit, text, _) = rig.asked(args);
        assert_eq!(exit, 0, "{text}");
        assert!(!text.contains("Settings protection"), "{text}");
        assert_eq!(rig.protection(), false, "it stays off after {args:?}");
    }
    let (_, text) = rig.ck(&["doctor", "--verbose"]);
    assert!(!text.contains("Settings protection"), "{text}");
}

/// A line that somebody added by hand keeps protection off, and every place
/// that says so names the reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn an_installation_that_is_not_standard_stays_unprotected() {
    let rig = Rig::new(&Extra::default());
    rig.make_standard();
    rig.edit_settings(|modules| {
        modules["insula"]["args"] = json!(["--by-hand"]);
    });
    rig.start().await;
    let (exit, text, prompts) = rig.asked(&["setup"]);
    assert_eq!((exit, prompts.len()), (0, 0), "{text}");
    assert!(
        text.contains(
            "Settings protection is off. Turn it on with ck config protect on. Usage Limits starts with other options than Setup writes.\n"
        ),
        "{text}"
    );
    assert_eq!(rig.protection(), false);
    step("an update says nothing about it");
    rig.publish(vec![update("ck-aft", "1.1.0", "none")]);
    let (exit, text, _) = rig.asked(&["upgrade"]);
    assert_eq!(exit, 0, "{text}");
    assert!(!text.contains("Settings protection"), "{text}");
    step("the doctor does");
    let (_, text) = rig.ck(&["doctor", "--verbose"]);
    assert!(text.contains("Settings protection is off."), "{text}");
}

/// An installation from before this feature: the first update that ends well
/// turns protection on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn an_update_turns_protection_on() {
    let rig = Rig::new(&Extra::default());
    rig.make_standard();
    rig.start().await;
    rig.publish(vec![update("ck-aft", "1.1.0", "none")]);
    let (exit, text, prompts) = rig.asked(&["upgrade"]);
    assert_eq!((exit, prompts.len()), (0, 0), "{text}");
    assert_eq!(text.matches(PROTECTED).count(), 1, "{text}");
    assert_eq!(rig.protection(), true);
    rig.wait_serving("aft", "1.1.0").await;
    rig.nothing_waits().await;
    step("the next one says nothing");
    let (exit, text, _) = rig.asked(&["upgrade"]);
    assert_eq!(exit, 0, "{text}");
    assert!(!text.contains(PROTECTED), "{text}");
    step("taking back the update that turned it on");
    // The service never saw which version this update replaced.
    let (exit, text, _) = rig.asked(&["upgrade", "--undo"]);
    assert_eq!(exit, 2, "{text}");
    assert!(
        text.contains("Nothing was changed.") && text.contains("run ck config protect off"),
        "{text}"
    );
    assert_serves(&rig.facts("aft").await, "1.1.0");
    let (exit, text, _) = rig.asked(&["config", "protect", "off"]);
    assert_eq!(exit, 0, "{text}");
    let (exit, text, _) = rig.asked(&["upgrade", "--undo"]);
    assert_eq!(exit, 0, "{text}");
    assert_serves(&rig.facts("aft").await, "1.0.0");
}

/// Which approvals work without the desktop app. The approved settings come
/// from the service that accepts one; the service here doesn't.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs dev-desktop-approval; see the top of this file"]
async fn the_way_out_without_a_desktop_app() {
    let rig = Rig::new(&Extra::default());
    rig.start().await;
    rig.stamp().await;
    let output = rig.stop_service();
    assert!(output.status.success());
    let service = std::env::var("UPDATES_WITHOUT_DESKTOP").expect("UPDATES_WITHOUT_DESKTOP");
    let next = rig.bin("ck-subc.new");
    executable(&next, &stripped(&service));
    fs::rename(next, rig.bin("ck-subc")).unwrap();
    rig.start().await;
    rig.ck(&["config", "status"]);
    step("one setting alone is a small change");
    let user_file = rig.own_settings();
    fs::write(&user_file, r#"{"limit": 7}"#).unwrap();
    rig.apply_from_terminal(&["config", "plan"]);
    rig.facts("magic-context").await;
    rig.publish(vec![update("ck-aft", "1.1.0", "none")]);
    step("the update");
    let (exit, text) = rig.ck(&["upgrade"]);
    assert_eq!(exit, 0, "{text}");
    assert_serves(&rig.facts("aft").await, "1.1.0");
    step("a program that isn't a release");
    let next = rig.bin("ck-aft.new");
    executable(&next, &module_release("ck-aft", "1.1.1", "none"));
    fs::rename(next, rig.bin("ck-aft")).unwrap();
    let (exit, text) = rig.ck(&["module", "restart", "aft"]);
    assert_eq!(exit, 1, "{text}");
    assert!(text.contains(NOT_CHECKED), "{text}");
    let facts = rig.facts("aft").await;
    assert_eq!(facts["on_disk"], "1.1.1", "{facts}");
    assert_eq!(facts["running"], "1.1.0", "{facts}");
    rig.apply_from_terminal(&["config", "plan"]);
    step("other ways");
    rig.apply_from_terminal(&["config", "unstamp"]);
    rig.apply_from_terminal(&["config", "rollback", "1"]);
    rig.ck(&["upgrade", "--undo"]);
    rig.ck(&["module", "rescan"]);
    step("one setting while a program waits for approval");
    fs::write(&user_file, r#"{"limit": 6}"#).unwrap();
    rig.apply_from_terminal(&["config", "plan"]);
    step("the release is put back by hand");
    let release = rig.bin("ck-aft.release");
    executable(&release, &module_release("ck-aft", "1.1.0", "none"));
    fs::rename(release, rig.bin("ck-aft")).unwrap();
    rig.wait_serving("aft", "1.1.0").await;
    rig.apply_from_terminal(&["config", "plan"]);
    rig.ck(&["config", "status"]);
}
