#![cfg(all(target_os = "linux", feature = "test-support"))]

use std::{
    ffi::OsString,
    fs::{self, File},
    io::Write as _,
    os::unix::{
        fs::{symlink, MetadataExt, PermissionsExt},
        net::UnixListener,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::OnceLock,
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_release_index::{
    kept::{stage_generation, swap_current},
    linux::LINUX_APP_ID,
};
use cortexkit_test_support::ScratchDir;
use ed25519_dalek::{Signer as _, SigningKey};
use rustix::process::{Pid, Signal};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_protocol::{Flags, Frame, FrameType, Priority};
use subc_transport::{
    authenticate_client_with_role, connection_file::read_with_local_endpoint, read_frame,
    write_frame, LocalEndpoint,
};
use tokio::{
    net::UnixStream,
    time::{sleep, timeout},
};

const BUDGET: Duration = Duration::from_secs(12);
const SCREEN: &str = "wayland-test";
const POISON: &[&str] = &[
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "GCONV_PATH",
    "VK_ICD_FILENAMES",
    "GTK_MODULES",
    "GIO_EXTRA_MODULES",
    "FOO_PATH",
    "GTK_IM_MODULE",
    "QT_IM_MODULE",
    "XDG_CONFIG_DIRS",
    "XDG_DATA_DIRS",
];

// The C fixture sees exec's SIGPIPE disposition before a language runtime
// can change it. It also starts the isolated daemon with a blocked signal.
const PROBE: &str = r#"
#define _GNU_SOURCE
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static void json_string(FILE *out, const char *s) {
    fputc('"', out);
    for (const unsigned char *p = (const unsigned char *)s; *p; ++p) {
        if (*p == '"' || *p == '\\') fputc('\\', out);
        if (*p < 32) fprintf(out, "\\u%04x", (unsigned)*p);
        else fputc(*p, out);
    }
    fputc('"', out);
}

static int image_digest(char digest[65]) {
    int exe = open("/proc/self/exe", O_RDONLY | O_CLOEXEC);
    int result[2];
    if (exe < 0 || pipe2(result, O_CLOEXEC) < 0) return 1;
    pid_t pid = fork();
    if (pid < 0) return 1;
    if (pid == 0) {
        if (dup2(exe, STDIN_FILENO) < 0 || dup2(result[1], STDOUT_FILENO) < 0) _exit(1);
        execl("/usr/bin/sha256sum", "sha256sum", NULL);
        _exit(1);
    }
    close(exe);
    close(result[1]);
    FILE *sum = fdopen(result[0], "r");
    if (!sum) return 1;
    int fields = fscanf(sum, "%64[0-9a-f]", digest);
    int status;
    fclose(sum);
    return waitpid(pid, &status, 0) != pid || !WIFEXITED(status) || WEXITSTATUS(status)
        || fields != 1 || strlen(digest) != 64;
}

int main(int argc, char **argv, char **envp) {
    sigset_t mask;
    if (argc > 2 && !strcmp(argv[1], "daemon")) {
        sigemptyset(&mask);
        sigaddset(&mask, SIGUSR1);
        if (signal(SIGPIPE, SIG_IGN) == SIG_ERR || sigprocmask(SIG_BLOCK, &mask, NULL)) return 1;
        execv(argv[2], &argv[2]);
        return 2;
    }
    if (argc != 1) return 3;
    struct sigaction action;
    if (sigaction(SIGPIPE, NULL, &action) || sigprocmask(SIG_SETMASK, NULL, &mask)) return 4;
    int blocked = 0;
    for (int i = 1; i < NSIG; ++i) if (sigismember(&mask, i) == 1) ++blocked;
    char image[512], digest[65];
    ssize_t n = readlink("/proc/self/exe", image, sizeof(image) - 1);
    if (n < 0 || image_digest(digest)) return 6;
    image[n] = '\0';
    const char *dir = getenv("XDG_RUNTIME_DIR");
    if (!dir || chdir(dir)) return 7;
    FILE *out = fopen("alfonso-test-report.tmp", "w");
    if (!out) return 8;
    fprintf(out, "{\"pid\":%d,\"group\":%d,\"sigpipe_default\":%d,\"masked\":%d,\"exe\":",
        getpid(), getpgrp(), action.sa_handler == SIG_DFL, blocked);
    json_string(out, image);
    fprintf(out, ",\"sha256\":\"%s\",\"env\":[", digest);
    for (char **entry = envp; *entry; ++entry) {
        if (entry != envp) fputc(',', out);
        json_string(out, *entry);
    }
    fputs("]}\n", out);
    if (fclose(out) || rename("alfonso-test-report.tmp", "alfonso-test-report.json")) return 9;
    alarm(45);
    for (;;) pause();
}
"#;

fn probe() -> &'static [u8] {
    static PROBE_IMAGE: OnceLock<Vec<u8>> = OnceLock::new();
    PROBE_IMAGE.get_or_init(|| compile(PROBE))
}

fn compile(source: &str) -> Vec<u8> {
    let dir = ScratchDir::new("linux-app-probe");
    let out = dir.join("probe");
    let mut compiler = Command::new("cc")
        .args(["-Wall", "-Wextra", "-Werror", "-x", "c", "-o"])
        .arg(&out)
        .arg("-")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    compiler
        .stdin
        .take()
        .unwrap()
        .write_all(source.as_bytes())
        .unwrap();
    assert!(compiler.wait().unwrap().success());
    fs::read(out).unwrap()
}

fn signing_key() -> SigningKey {
    let seed = STANDARD
        .decode(
            include_str!("../../cortexkit-release-index/tests/fixtures/index-signing-seed.b64")
                .trim(),
        )
        .unwrap();
    SigningKey::from_bytes(&seed.try_into().unwrap())
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Clone, Debug)]
enum Placement {
    MissingBus,
    UnreachableBus,
    Scope(OsString),
}

fn placements() -> Vec<Placement> {
    let mut styles = vec![Placement::MissingBus, Placement::UnreachableBus];
    let Some(address) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS") else {
        eprintln!("skipping scope cases: no DBUS_SESSION_BUS_ADDRESS for a user manager");
        return styles;
    };
    let busctl = ["/usr/bin/busctl", "/bin/busctl"]
        .into_iter()
        .find_map(|candidate| {
            let resolved = fs::canonicalize(candidate).ok()?;
            let trusted = resolved.is_file()
                && resolved.ancestors().all(|path| {
                    path.metadata()
                        .is_ok_and(|meta| meta.uid() == 0 && meta.mode() & 0o022 == 0)
                });
            trusted.then_some(resolved)
        });
    let Some(busctl) = busctl else {
        eprintln!("skipping scope cases: no root-owned busctl");
        return styles;
    };
    if Command::new(busctl)
        .args([
            "--user",
            "--timeout=2s",
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.DBus.Peer",
            "Ping",
        ])
        .env_clear()
        .env("DBUS_SESSION_BUS_ADDRESS", &address)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
    {
        styles.push(Placement::Scope(address));
    } else {
        eprintln!("skipping scope cases: systemd user manager is not reachable");
    }
    styles
}

/// The folder of one test, and the display server that its app may use.
struct Rig(ScratchDir, #[allow(dead_code)] UnixListener);

fn desktop_component(version: Option<&str>, digest: Option<&str>, asset: bool) -> Value {
    let mut entry = json!({"url":"https://invalid.example/app.zip", "sha256":"archive"});
    if let Some(digest) = digest {
        entry["executable_sha256"] = json!(digest);
    }
    let assets = if asset {
        json!({"linux-x64": {LINUX_APP_ID: entry}, "linux-arm64": {LINUX_APP_ID: entry}})
    } else {
        json!({})
    };
    json!({"version":version,"release":"test","assets":assets})
}

impl Rig {
    fn new() -> Self {
        let folder = ScratchDir::new("linux-app");
        fs::create_dir(folder.join("run")).unwrap();
        let screen = UnixListener::bind(folder.join("run").join(SCREEN)).unwrap();
        let rig = Self(folder, screen);
        for dir in [
            "home",
            "xdg-data/cortexkit/apps/alfonso-desktop",
            "config/cortexkit",
            "run",
            "path",
        ] {
            fs::create_dir_all(rig.path(dir)).unwrap();
        }
        fs::set_permissions(rig.path("run"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            rig.path("config/cortexkit/subc.jsonc"),
            r#"{"version":1,"port":0,"modules":{}}"#,
        )
        .unwrap();
        for program in ["systemd-run", "busctl", "sh"] {
            let fake = rig.path("path").join(program);
            fs::write(
                &fake,
                format!(
                    "#!/bin/sh\ntouch '{}'\nexit 1\n",
                    rig.path("fake-ran").display()
                ),
            )
            .unwrap();
            fs::set_permissions(fake, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let executable = rig.path("probe");
        fs::write(&executable, probe()).unwrap();
        fs::set_permissions(executable, fs::Permissions::from_mode(0o755)).unwrap();
        rig
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn app(&self) -> PathBuf {
        self.path("xdg-data/cortexkit/apps/alfonso-desktop/alfonso-desktop")
    }

    fn pause(&self) -> PathBuf {
        self.path("pause.pid")
    }

    fn report(&self) -> PathBuf {
        self.path("run/alfonso-test-report.json")
    }

    fn index(&self, version: Option<&str>, digest: Option<&str>, asset: bool, trusted: bool) {
        self.publish_index(
            json!({LINUX_APP_ID: desktop_component(version, digest, asset)}),
            trusted,
        );
    }

    fn publish_index(&self, components: Value, trusted: bool) {
        let root = self.path("xdg-data/cortexkit/release-index");
        let bytes = serde_json::to_vec(&json!({"schema":1,"channel":"test","generated_at_ms":0,
            "components":components
        }))
        .unwrap();
        let sign = if trusted {
            signing_key()
        } else {
            SigningKey::from_bytes(&[0; 32])
        };
        let signature = STANDARD.encode(sign.sign(&bytes).to_bytes());
        let generation = stage_generation(&root, &bytes, &signature).unwrap();
        swap_current(&root, &generation).unwrap();
    }

    fn install(&self, bytes: &[u8]) -> String {
        fs::write(self.app(), bytes).unwrap();
        let digest = sha256(bytes);
        self.index(Some("0.2.1"), Some(&digest), true, true);
        digest
    }

    fn start(&self, placement: &Placement, pause: bool, mutate: bool) -> (Daemon, Vec<String>) {
        let log = File::create(self.path("daemon.log")).unwrap();
        let keep = [
            ("HOME", self.path("home").into_os_string()),
            ("XDG_DATA_HOME", self.path("xdg-data").into_os_string()),
            ("XDG_RUNTIME_DIR", self.path("run").into_os_string()),
            ("XDG_CONFIG_HOME", self.path("config").into_os_string()),
            (
                "PATH",
                OsString::from(format!("{}:/usr/bin:/bin", self.path("path").display())),
            ),
            ("USER", "launch-test".into()),
            ("LANG", "C".into()),
            ("LC_ALL", "C".into()),
            ("XMODIFIERS", "@im=launch-test".into()),
            ("RUNE_LINUX_FRAME", "fixture".into()),
            ("WAYLAND_DISPLAY", SCREEN.into()),
        ];
        let mut command = Command::new(self.path("probe"));
        command
            .arg("daemon")
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "isolated_daemon", "--ignored", "--nocapture"])
            .env_clear()
            .envs(keep.iter().map(|(key, value)| (*key, value)))
            .env("SUBC_APP_TEST_ROOT", self.0.path())
            .env(
                "CK_TEST_RELEASE_INDEX_PUBKEY",
                STANDARD.encode(signing_key().verifying_key().to_bytes()),
            )
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log);
        for key in POISON {
            command.env(key, "/nonexistent-launch-test");
        }
        let mut expected = keep
            .iter()
            .map(|(key, value)| format!("{key}={}", value.to_str().unwrap()))
            .collect::<Vec<_>>();
        let address = match placement {
            Placement::MissingBus => None,
            Placement::UnreachableBus => {
                Some(format!("unix:path={}", self.path("no-bus").display()).into())
            }
            Placement::Scope(address) => Some(address.clone()),
        };
        if let Some(address) = address {
            expected.push(format!(
                "DBUS_SESSION_BUS_ADDRESS={}",
                address.to_str().unwrap()
            ));
            command.env("DBUS_SESSION_BUS_ADDRESS", address);
        }
        if pause {
            command.env("SUBC_TEST_LINUX_PAUSE_BEFORE_RELEASE", self.pause());
        }
        if mutate {
            command.env("SUBC_TEST_LINUX_WRITE_AFTER_SEAL", "1");
        }
        (Daemon(command.spawn().unwrap()), expected)
    }

    async fn connect(&self) -> UnixStream {
        timeout(BUDGET, async {
            loop {
                if let Ok(published) =
                    read_with_local_endpoint(self.path("run/subc-connection.json"))
                {
                    if let Some(LocalEndpoint::Unix { path }) = published.local_endpoint {
                        if let Ok(mut stream) = UnixStream::connect(path).await {
                            authenticate_client_with_role(
                                &mut stream,
                                &published.info,
                                BUDGET,
                                "test",
                            )
                            .await
                            .unwrap();
                            return stream;
                        }
                    }
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "daemon did not start: {}",
                fs::read_to_string(self.path("daemon.log")).unwrap()
            )
        })
    }
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "started by the Linux app launch tests with isolated XDG paths"]
async fn isolated_daemon() {
    let root = PathBuf::from(std::env::var_os("SUBC_APP_TEST_ROOT").unwrap());
    let config = subc_daemon::bootstrap::BootstrapConfig::from_env_for_daemon_binary()
        .unwrap()
        .with_local_listener_socket_dir(root.join("run/s"))
        .with_capture_logs_dir(root.join("logs"))
        .with_config_store_root(root.join("authority"))
        .unwrap();
    subc_daemon::bootstrap::run_with_config(config)
        .await
        .unwrap();
}

async fn send_open(stream: &mut UnixStream) {
    let frame = Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        7,
        serde_json::to_vec(&subc_control::AppOpenRequest::new(LINUX_APP_ID)).unwrap(),
    )
    .unwrap();
    write_frame(stream, &frame).await.unwrap();
}

async fn reply(stream: &mut UnixStream) -> (FrameType, Value) {
    let frame = timeout(BUDGET, read_frame(stream))
        .await
        .expect("app.open reply timed out")
        .unwrap()
        .unwrap();
    assert_eq!(frame.header.corr, 7);
    (
        frame.header.ty,
        serde_json::from_slice(&frame.body).unwrap(),
    )
}

async fn open(stream: &mut UnixStream) -> (FrameType, Value) {
    send_open(stream).await;
    reply(stream).await
}

fn assert_refusal(response: (FrameType, Value), reason: &str) {
    let (kind, body) = response;
    assert_eq!(kind, FrameType::Error, "{body}");
    assert_eq!(body["code"], "app_verification_failed", "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{reason}: ")),
        "{body}"
    );
}

fn launched(response: (FrameType, Value)) -> u32 {
    let (kind, body) = response;
    assert_eq!(kind, FrameType::Response, "{body}");
    assert_eq!(body["status"], "launched", "{body}");
    body["pid"].as_u64().unwrap() as u32
}

async fn read_when_ready(path: &Path) -> Vec<u8> {
    timeout(BUDGET, async {
        loop {
            match fs::read(path) {
                Ok(bytes) => return bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!("read {}: {error}", path.display()),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no report at {}", path.display()))
}

struct ProcessGuard(std::os::fd::OwnedFd);

impl ProcessGuard {
    fn new(pid: u32) -> Self {
        let pid = Pid::from_raw(pid as i32).unwrap();
        Self(rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).unwrap())
    }

    fn kill(&self) {
        rustix::process::pidfd_send_signal(&self.0, Signal::KILL).unwrap();
    }

    async fn wait_for_exit(&self) {
        let fd =
            tokio::io::unix::AsyncFd::new(rustix::io::fcntl_dupfd_cloexec(&self.0, 3).unwrap())
                .unwrap();
        let _ = timeout(BUDGET, fd.readable())
            .await
            .expect("app child did not exit")
            .unwrap();
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        let _ = rustix::process::pidfd_send_signal(&self.0, Signal::KILL);
    }
}

fn assert_cgroup(pid: u32, daemon: &Daemon, placement: &Placement) {
    let cgroup = |pid| {
        fs::read_to_string(format!("/proc/{pid}/cgroup"))
            .unwrap_or_else(|error| panic!("read PID {pid}'s cgroup ({placement:?}): {error}"))
    };
    let group = cgroup(pid);
    let unit = format!("cortexkit-alfonso-desktop-{pid}.scope");
    match placement {
        Placement::Scope(_) => {
            assert!(group.contains(&unit), "child not placed in {unit}: {group}")
        }
        _ => {
            assert!(
                !group.contains(&unit),
                "direct child unexpectedly scoped: {group}"
            );
            assert_eq!(
                group,
                cgroup(daemon.0.id()),
                "not a direct child in daemon cgroup"
            );
        }
    }
}

async fn paused_child(rig: &Rig) -> u32 {
    let bytes = read_when_ready(&rig.pause()).await;
    std::str::from_utf8(&bytes).unwrap().parse().unwrap()
}

fn release(rig: &Rig) {
    fs::write(rig.pause().with_extension("release"), b"").unwrap();
}

/// The person's desktop is gone, or hasn't started yet.
#[tokio::test]
async fn without_a_screen_nothing_starts_and_the_reply_says_so() {
    let rig = Rig::new();
    rig.install(probe());
    let (_daemon, _) = rig.start(&Placement::MissingBus, false, false);
    let mut client = rig.connect().await;
    let screen = rig.path("run").join(SCREEN);
    let gone = rig.path("run").join("gone");
    fs::rename(&screen, &gone).unwrap();
    let (kind, body) = open(&mut client).await;
    assert_eq!(kind, FrameType::Error, "{body}");
    assert_eq!(body["code"], "app_no_desktop", "{body}");
    assert!(!rig.report().exists());
    // The same service opens the app once the desktop is there.
    fs::rename(&gone, &screen).unwrap();
    let app = ProcessGuard::new(launched(open(&mut client).await));
    app.kill();
}

#[tokio::test]
async fn an_app_that_ends_right_after_its_start_isnt_reported_as_open() {
    let rig = Rig::new();
    let (_daemon, _) = rig.start(&Placement::MissingBus, false, false);
    let mut client = rig.connect().await;
    let ending = |code| {
        compile(&format!(
            "#include <unistd.h>\nint main(void) {{ usleep(200000); return {code}; }}\n"
        ))
    };
    rig.install(&ending(3));
    let (kind, body) = open(&mut client).await;
    assert_eq!(kind, FrameType::Error, "{body}");
    assert_eq!(body["code"], "app_ended_at_start", "{body}");
    let message = body["message"].as_str().unwrap();
    assert!(message.contains("(exit code 3)"), "{message}");
    // A missing package isn't cured by opening it once more.
    rig.install(&ending(78));
    let (_, body) = open(&mut client).await;
    assert_eq!(body["code"], "app_ended_at_start", "{body}");
    let message = body["message"].as_str().unwrap();
    assert!(message.contains("a package is missing"), "{message}");
    assert!(
        message.contains("/alfonso-desktop --check-start`"),
        "{message}"
    );
    // One that found another copy of itself ends without an error.
    rig.install(&ending(0));
    launched(open(&mut client).await);
}

#[tokio::test]
async fn launch_inherits_only_the_expected_environment_from_the_daemon() {
    for placement in placements() {
        let rig = Rig::new();
        let signed = rig.install(probe());
        let (daemon, mut expected_env) = rig.start(&placement, false, true);
        let mut client = rig.connect().await;
        let daemon_status = fs::read_to_string(format!("/proc/{}/status", daemon.0.id())).unwrap();
        let mask = |key| {
            u64::from_str_radix(
                daemon_status
                    .lines()
                    .find_map(|line| line.strip_prefix(key))
                    .unwrap()
                    .trim(),
                16,
            )
            .unwrap()
        };
        assert_ne!(
            mask("SigBlk:"),
            0,
            "daemon did not inherit a blocked signal"
        );
        assert_ne!(
            mask("SigIgn:") & (1 << (Signal::PIPE.as_raw() - 1)),
            0,
            "daemon does not ignore SIGPIPE"
        );

        let pid = launched(open(&mut client).await);
        let app = ProcessGuard::new(pid);
        let report: Value = serde_json::from_slice(&read_when_ready(&rig.report()).await).unwrap();
        assert_eq!(report["pid"], pid);
        assert_eq!(report["group"], pid);
        assert_eq!(report["masked"], 0);
        assert_eq!(report["sigpipe_default"], 1);
        assert!(
            report["exe"]
                .as_str()
                .unwrap()
                .starts_with("/memfd:alfonso-desktop"),
            "{report}"
        );
        assert_eq!(report["sha256"], signed);
        let mut changed = probe().to_vec();
        changed.push(b'!');
        assert_eq!(
            fs::read(rig.app()).unwrap(),
            changed,
            "test write did not reach disk"
        );

        let mut env = report["env"]
            .as_array()
            .unwrap()
            .iter()
            .map(|pair| pair.as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        env.sort_unstable();
        // The daemon adds its own Vulkan loader setting and the system's application
        // folders to every launch.
        expected_env.push("VK_LOADER_LAYERS_DISABLE=~implicit~".into());
        expected_env.push(
            "XDG_DATA_DIRS=/usr/local/share:/usr/share:/var/lib/snapd/desktop\
             :/var/lib/flatpak/exports/share:/run/current-system/sw/share"
                .into(),
        );
        expected_env.sort_unstable();
        assert_eq!(
            env, expected_env,
            "loader steering or another unintended variable reached the app"
        );
        assert_cgroup(pid, &daemon, &placement);
        assert!(
            !rig.path("fake-ran").exists(),
            "scope placement searched PATH"
        );

        // The daemon must not reverify the now-tampered installed file while
        // the existing image is live, or accidentally start another app.
        let (kind, body) = open(&mut client).await;
        assert_eq!(kind, FrameType::Response);
        assert_eq!(body["status"], "already_running");
        assert_eq!(body["pid"], pid);
        app.kill();
        app.wait_for_exit().await;
        assert_refusal(open(&mut client).await, "digest_mismatch");
    }
}

/// The daemon in these tests has no setting that opens the switch or lowers the
/// floor: it accepts what a customer's daemon accepts.
#[tokio::test]
async fn launch_accepts_the_first_public_version_and_every_later_one() {
    let rig = Rig::new();
    let digest = rig.install(probe());
    let (_daemon, _) = rig.start(&Placement::MissingBus, false, false);
    let mut client = rig.connect().await;
    for version in ["0.2.1", "0.2.2", "1.0.0"] {
        rig.index(Some(version), Some(&digest), true, true);
        let app = ProcessGuard::new(launched(open(&mut client).await));
        app.kill();
        app.wait_for_exit().await;
    }
}

#[tokio::test]
async fn launch_uses_kept_desktop_after_module_only_upgrade() {
    let rig = Rig::new();
    let installed_digest = rig.install(probe());
    let next_desktop = sha256(b"desktop from the new index, not installed by the module upgrade");
    // A module-only upgrade republishes the shared index but leaves the desktop in place.
    rig.publish_index(
        json!({
            LINUX_APP_ID: desktop_component(Some("0.2.2"), Some(&next_desktop), true),
            "module": {"version":"3.0.0","release":"v3.0.0"},
        }),
        true,
    );
    let (_daemon, _) = rig.start(&Placement::MissingBus, false, false);
    let mut client = rig.connect().await;
    let app = ProcessGuard::new(launched(open(&mut client).await));
    let report: Value = serde_json::from_slice(&read_when_ready(&rig.report()).await).unwrap();
    assert_eq!(report["sha256"], installed_digest);
    app.kill();
    app.wait_for_exit().await;
}

#[tokio::test]
async fn launch_refuses_kept_desktop_below_policy_floor_without_current_floor() {
    let rig = Rig::new();
    fs::write(rig.app(), probe()).unwrap();
    rig.index(Some("0.2.0"), Some(&sha256(probe())), true, true);
    rig.index(Some("0.2.2"), Some(&sha256(b"new desktop")), true, true);
    let (_daemon, _) = rig.start(&Placement::MissingBus, false, false);
    let mut client = rig.connect().await;
    assert_refusal(open(&mut client).await, "below_floor");
    assert!(!rig.report().exists());
}

#[tokio::test]
async fn launch_refuses_the_first_verification_failure_and_starts_nothing() {
    for placement in placements() {
        let rig = Rig::new();
        let (_daemon, _) = rig.start(&placement, true, false);
        let mut client = rig.connect().await;
        let (kind, absent) = open(&mut client).await;
        assert_eq!(kind, FrameType::Error);
        assert_eq!(absent["code"], "app_not_installed");

        let digest = sha256(probe());
        rustix::fs::mknodat(
            rustix::fs::CWD,
            rig.app(),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )
        .unwrap();
        assert_refusal(open(&mut client).await, "index_missing");
        rig.index(None, None, false, false);
        assert_refusal(open(&mut client).await, "index_signature_invalid");
        rig.index(None, None, false, true);
        assert_refusal(open(&mut client).await, "asset_missing");
        rig.index(None, None, true, true);
        assert_refusal(open(&mut client).await, "digest_missing");
        for version in [None, Some("0.2.0"), Some("0.2.1-rc.1"), Some("0.2")] {
            rig.index(version, Some(&digest), true, true);
            assert_refusal(open(&mut client).await, "below_floor");
        }
        rig.index(Some("0.2.1"), Some(&digest), true, true);
        assert_refusal(open(&mut client).await, "install_unreadable");
        fs::remove_file(rig.app()).unwrap();
        symlink(rig.path("probe"), rig.app()).unwrap();
        assert_refusal(open(&mut client).await, "install_unreadable");
        fs::remove_file(rig.app()).unwrap();
        symlink(rig.path("no-such-app"), rig.app()).unwrap();
        assert_refusal(open(&mut client).await, "install_unreadable");
        fs::remove_file(rig.app()).unwrap();
        let mut changed = probe().to_vec();
        changed.push(b'!');
        fs::write(rig.app(), changed).unwrap();
        assert_refusal(open(&mut client).await, "digest_mismatch");
        assert!(
            !rig.pause().exists(),
            "a refused verification forked a child"
        );
        assert!(!rig.report().exists(), "a refused verification ran the app");

        rig.install(b"not an executable for any platform");
        assert!(!rig.report().exists());
        send_open(&mut client).await;
        let pid = paused_child(&rig).await;
        release(&rig);
        assert_refusal(reply(&mut client).await, "memfd_exec_denied");
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "failed exec was not reaped"
        );
        assert!(!rig.report().exists());
        rig.install(probe());
        let _app = ProcessGuard::new(launched(open(&mut client).await));
        assert!(
            !rig.path("fake-ran").exists(),
            "scope placement searched PATH"
        );
    }
}

#[tokio::test]
async fn launch_child_dies_if_daemon_is_killed_at_the_release_barrier() {
    for placement in placements() {
        let rig = Rig::new();
        rig.install(probe());
        let (mut daemon, _) = rig.start(&placement, true, false);
        let mut client = rig.connect().await;
        send_open(&mut client).await;
        let pid = paused_child(&rig).await;
        let child = ProcessGuard::new(pid);
        assert_cgroup(pid, &daemon, &placement);
        daemon.0.kill().unwrap();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&daemon.0.wait().unwrap()),
            Some(9)
        );
        child.wait_for_exit().await;
        assert!(
            !rig.report().exists(),
            "app executed despite no release byte"
        );
    }
}

#[tokio::test]
async fn launch_recovers_from_a_child_killed_before_release_or_exec_timeout() {
    for placement in placements() {
        for interrupt in [Signal::KILL, Signal::STOP] {
            let rig = Rig::new();
            rig.install(probe());
            let (daemon, _) = rig.start(&placement, true, false);
            let mut client = rig.connect().await;
            send_open(&mut client).await;
            let pid = paused_child(&rig).await;
            let child = ProcessGuard::new(pid);
            assert_cgroup(pid, &daemon, &placement);
            rustix::process::pidfd_send_signal(&child.0, interrupt).unwrap();
            if interrupt == Signal::KILL {
                child.wait_for_exit().await;
            } else {
                timeout(BUDGET, async {
                    let status = format!("/proc/{pid}/status");
                    while !fs::read_to_string(&status).unwrap().lines().any(|line| {
                        line.strip_prefix("State:")
                            .is_some_and(|state| state.trim_start().starts_with('T'))
                    }) {
                        sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("app child did not stop");
            }
            release(&rig);
            assert_refusal(reply(&mut client).await, "memfd_exec_denied");
            child.wait_for_exit().await;
            assert!(
                !Path::new(&format!("/proc/{pid}")).exists(),
                "interrupted app was not reaped"
            );
            assert!(
                !rig.report().exists(),
                "interrupted app unexpectedly executed"
            );
            let _app = ProcessGuard::new(launched(open(&mut client).await));
        }
    }
}
