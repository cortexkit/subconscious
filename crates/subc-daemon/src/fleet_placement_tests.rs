use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::Write as _,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use cortexkit_test_support::{cargo_profile_bin, ScratchDir};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{run_with_config, BootstrapConfig};

const MODULE: &str = "placement-fixture";
const COMMIT: &str = "1234567890abcdef1234567890abcdef12345678";
const MARKER: &str = "fleet-fixture-new-program";
const CONTROL: &str = "fleet-fixture-common-control";
const BUDGET: Duration = Duration::from_secs(15);

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        use rustix::process::{kill_process, Pid, Signal};

        if self.0.try_wait().ok().flatten().is_some() {
            return;
        }
        let _ = kill_process(Pid::from_child(&self.0), Signal::TERM);
        let deadline = Instant::now() + BUDGET;
        while Instant::now() < deadline {
            if self.0.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Rig(ScratchDir);

impl Rig {
    fn new() -> Self {
        let rig = Self(ScratchDir::new("fleet-placement"));
        for dir in [
            "home",
            "data",
            "run",
            "config/cortexkit",
            "bin",
            "staging",
            "tmp",
        ] {
            fs::create_dir_all(rig.0.join(dir)).unwrap();
        }
        fs::set_permissions(rig.0.join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            rig.0.join("config/cortexkit/subc.jsonc"),
            json!({"version": 1, "port": 0, "modules": {
                (MODULE): {
                    "program": rig.0.join("bin/ck-placement-fixture"),
                    "registration_channel": true,
                    "drain_timeout_ms": 0
                }
            }})
            .to_string(),
        )
        .unwrap();
        // Check the placement record at the actual restart request, then let
        // the real CLI and daemon do the restart instead of simulating it.
        // No service manager started this daemon, so the real CLI would call it
        // stopped, and the script places nothing on a stopped installation.
        let ck = rig.0.join("bin/ck");
        fs::write(
            &ck,
            r#"#!/usr/bin/env bash
if [[ "$1 $2" = "module restart" ]]; then
    case "$EXPECT_RECORD" in
        present) [[ -f "$RECORD" ]] || { echo 'placement record missing before restart' >&2; exit 1; } ;;
        absent) [[ ! -e "$RECORD" ]] || { echo 'placement record still present before restart' >&2; exit 1; } ;;
        *) exit 64 ;;
    esac
fi
if [[ "$1 $2" = "stack status" ]]; then
    echo '{"schema":"ck.stack.status/v1","manager":"running"}'
    exit 0
fi
exec "$REAL_CK" "$@"
"#,
        )
        .unwrap();
        fs::set_permissions(ck, fs::Permissions::from_mode(0o700)).unwrap();
        rig
    }

    fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("HOME", self.0.join("home"))
            .env("XDG_DATA_HOME", self.0.join("data"))
            .env("XDG_RUNTIME_DIR", self.0.join("run"))
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("TMPDIR", self.0.join("tmp"))
            .env("CK_STAGING", self.0.join("staging"))
            .env("CK_BIN_DIR", self.0.join("bin"));
        command
    }

    fn start_daemon(&self) -> Daemon {
        let exe = std::env::current_exe().unwrap();
        let log = File::create(self.0.join("daemon.log")).unwrap();
        let (_, suite) = module_path!().split_once("::").unwrap();
        Daemon(
            self.command(exe)
                .args(["--ignored", "--nocapture", "--exact"])
                .arg(format!("{suite}::fleet_placement_daemon_child"))
                .stdin(Stdio::null())
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .unwrap(),
        )
    }

    fn record(&self) -> PathBuf {
        self.0
            .join("data/cortexkit/run/dev-origin/placement-fixture.json")
    }

    fn place(&self, args: &[&OsStr], expect_record: &str) -> Output {
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/fleet/place-module.sh");
        let mut paths = vec![self.0.join("bin")];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        self.command("bash")
            .arg(script)
            .args(["--module", MODULE, "--tool-defs", "none"])
            .args(args)
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("EXPECT_RECORD", expect_record)
            .env("RECORD", self.record())
            .env("REAL_CK", cargo_profile_bin("ck"))
            .output()
            .unwrap()
    }

    fn ck_json(&self, args: &[&str]) -> Option<Value> {
        let output = self
            .command(cargo_profile_bin("ck"))
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        output
            .status
            .success()
            .then(|| serde_json::from_slice(&output.stdout).unwrap())
    }

    fn wait_for_origin(&self, daemon: &mut Daemon, previous_spawn: u64, origin: &str) -> u64 {
        let deadline = Instant::now() + BUDGET;
        loop {
            let exited = daemon.0.try_wait().unwrap();
            let catalog = self.ck_json(&["catalog", MODULE]);
            let spawn = catalog
                .as_ref()
                .and_then(|entries| entries.get(0))
                .filter(|entry| entry["origin"] == origin && entry["ready"].as_bool() == Some(true))
                .and_then(|entry| entry["spawn"].as_u64());
            if let Some(spawn) = spawn.filter(|n| *n > previous_spawn) {
                return spawn;
            }
            assert!(
                exited.is_none() && Instant::now() < deadline,
                "expected new process with origin {origin}; exit={exited:?}; catalog={catalog:?}\n{}",
                fs::read_to_string(self.0.join("daemon.log")).unwrap()
            );
            thread::sleep(Duration::from_millis(25));
        }
    }
}

#[tokio::test]
#[ignore = "started by the fleet placement test with isolated XDG paths"]
async fn fleet_placement_daemon_child() {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();
    let runtime_dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
    let config = BootstrapConfig::from_env_for_daemon_binary()
        .unwrap()
        .with_local_listener_socket_dir(runtime_dir.join("s"))
        .with_config_store_root(runtime_dir.join("authority"))
        .unwrap();
    run_with_config(config).await.unwrap();
}

fn assert_placed(output: Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "place-module exited {}:\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    stdout.into_owned()
}

#[test]
fn fleet_placement_record_is_accepted_before_restart_and_removed_before_rollback() {
    let rig = Rig::new();
    let installed = rig.0.join("bin/ck-placement-fixture");
    let staged = rig.0.join("staging/candidate");
    let fixture = cargo_profile_bin("placement-module-fixture");
    // Distinct ELF contents exercise the real marker gate without recompiling
    // a second fixture. Linux ignores trailers after the executable image.
    for (path, tail) in [
        (&installed, CONTROL),
        (&staged, &format!("{CONTROL}\n{MARKER}")),
    ] {
        fs::copy(&fixture, path).unwrap();
        writeln!(
            OpenOptions::new().append(true).open(path).unwrap(),
            "\n{tail}"
        )
        .unwrap();
    }
    let old_hash = format!("{:x}", Sha256::digest(fs::read(&installed).unwrap()));
    let new_hash = format!("{:x}", Sha256::digest(fs::read(&staged).unwrap()));
    fs::write(
        rig.0.join("staging/candidate.sha256"),
        format!("{new_hash}  candidate\n"),
    )
    .unwrap();
    let declaration = rig.0.join("staging/placement-fixture.current");
    fs::write(
        &declaration,
        format!("stage=candidate\nrevision={COMMIT}\n"),
    )
    .unwrap();

    let record = rig.record();
    let mut daemon = rig.start_daemon();
    let old_spawn = rig.wait_for_origin(&mut daemon, 0, "other");
    let forward = [
        OsStr::new("--staged"),
        staged.as_os_str(),
        OsStr::new("--marker"),
        OsStr::new(MARKER),
        OsStr::new("--control"),
        OsStr::new(CONTROL),
        OsStr::new("--allow-unstripped"),
    ];
    let dry_run = assert_placed(rig.place(&forward, "absent"));
    assert!(
        dry_run.contains("NOTHING placed and NOTHING restarted"),
        "{dry_run}"
    );
    assert!(!record.exists());
    let place = [forward.as_slice(), &[OsStr::new("--place")]].concat();
    assert_placed(rig.place(&place, "present"));
    let placed_spawn = rig.wait_for_origin(&mut daemon, old_spawn, "development");
    assert_eq!(
        fs::metadata(&record).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let record_bytes = fs::read_to_string(&record).unwrap();
    assert_eq!(
        record_bytes,
        format!(
            r#"{{"schema":1,"module_id":"{MODULE}","program_sha256":"{new_hash}","published_commit":"{COMMIT}"}}"#
        )
    );
    assert!(!rig
        .0
        .join("home/.local/share/cortexkit/run/dev-origin")
        .exists());

    let snapshot = fs::read_dir(rig.0.join("staging"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .find_map(|name| {
            name.strip_prefix("ck-placement-fixture.rollback-")
                .filter(|stamp| stamp.len() == 16)
                .map(str::to_owned)
        })
        .expect("the forward placement must retain a rollback snapshot");
    // The rollback also snapshots the outgoing binary; it must use a later
    // UTC second so that snapshot cannot overwrite the one being restored.
    thread::sleep(Duration::from_secs(1));
    let rollback = [
        OsStr::new("--place"),
        OsStr::new("--rollback"),
        OsStr::new(&snapshot),
    ];
    assert_placed(rig.place(&rollback, "absent"));
    let rolled_back_spawn = rig.wait_for_origin(&mut daemon, placed_spawn, "other");
    assert!(!record.exists());
    assert_eq!(
        format!("{:x}", Sha256::digest(fs::read(&installed).unwrap())),
        old_hash
    );

    fs::write(&record, record_bytes).unwrap();
    fs::write(&declaration, "stage=candidate\nrevision=ffffffff\n").unwrap();
    let override_args = [place.as_slice(), &[OsStr::new("--allow-unstamped")]].concat();
    let unverified = assert_placed(rig.place(&override_args, "absent"));
    assert!(unverified.contains("revision mismatch allowed by --allow-unstamped; the module will run without the development first-party mark"), "{unverified}");
    rig.wait_for_origin(&mut daemon, rolled_back_spawn, "other");
    assert!(!record.exists());
}
