#![forbid(unsafe_code)]

use std::{
    collections::BTreeMap,
    fs, io,
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use cortexkit_test_support::ScratchDir;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
#[cfg(unix)]
use rustix::process::{kill_process, test_kill_process, Pid, Signal};
use serde_json::{json, Value};
#[cfg(unix)]
use std::os::unix::fs::{symlink, PermissionsExt};

#[path = "common/inspecting_program/mod.rs"]
mod inspecting_program;
#[path = "common/stand_in_proxy/mod.rs"]
mod stand_in_proxy;

const CK: &str = env!("CARGO_BIN_EXE_ck-under-test");
const FIXTURE: &str = env!("CARGO_BIN_EXE_doctor-module-fixture");
const FIX_PROMPT: &str = "Apply this fix? [y/N]";
const RISKY_FIX_PROMPT: &str = "Apply this risky fix? [y/N]";
const DEEP_STOP_PROMPT: &str = "Stop blocked for up to 30 minutes to finish its deep checks? Fonsos that use it wait until it is back.";
const TITLE_PROMPT: &str = "Issue title (required):";
const DESCRIPTION_PROMPT: &str = "Issue description (optional):";
const ISSUE_PROMPT: &str = "File this report as a public issue";
const LIMIT: Duration = Duration::from_secs(25);
const SECONDARY_EXIT: u32 = if cfg!(windows) { 130 } else { 143 };
const PTY_SIZE: (u16, u16) = if cfg!(windows) { (150, 512) } else { (30, 180) };
type PtyWriter = Arc<Mutex<Box<dyn Write + Send>>>;

struct Rig {
    root: ScratchDir,
    entries: BTreeMap<String, Value>,
}

#[derive(Debug, serde::Deserialize)]
struct FixtureProcess {
    pid: u32,
    start_time: u64,
    image: PathBuf,
}

impl Rig {
    fn new() -> Self {
        let root = ScratchDir::new("doctor-programs-cli");
        for path in [
            "data/doctor-fixture",
            "data/cortexkit",
            "config/cortexkit",
            "run",
            "bin",
            "home",
        ] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        #[cfg(unix)]
        fs::set_permissions(root.join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        #[cfg(windows)]
        for folder in ["run", "config/cortexkit", "data/cortexkit"] {
            subc_os::windows_acl::create_private_dir(&root.join(folder)).unwrap();
        }
        Self {
            root,
            entries: BTreeMap::new(),
        }
    }

    fn program(&mut self, id: &str, mut scenario: Value) -> PathBuf {
        let path = self.root.join(format!(
            "bin/fixture-{}{}",
            self.entries.len(),
            std::env::consts::EXE_SUFFIX
        ));
        fs::hard_link(FIXTURE, &path)
            .or_else(|_| fs::copy(FIXTURE, &path).map(|_| ()))
            .unwrap();
        scenario["record_stages"] = true.into();
        fs::write(self.stage(&path, "json"), scenario.to_string()).unwrap();
        self.entries
            .insert(id.into(), json!({"program": path, "enabled": false}));
        path
    }

    fn stage(&self, program: &Path, stage: &str) -> PathBuf {
        self.root.join("data/doctor-fixture").join(format!(
            "{}.{stage}",
            program.file_stem().unwrap().to_str().unwrap()
        ))
    }

    fn process(&self, program: &Path, stage: &str) -> FixtureProcess {
        let path = self.stage(program, stage);
        until(|| serde_json::from_slice(&fs::read(&path).ok()?).ok())
    }

    fn write_config(&self) {
        fs::write(
            self.root.join("config/cortexkit/subc.jsonc"),
            json!({"version": 1, "modules": self.entries}).to_string(),
        )
        .unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_as(Path::new(CK), args)
    }

    fn command_as(&self, path: &Path, args: &[&str]) -> Command {
        self.write_config();
        let mut command = Command::new(path);
        command
            .env_clear()
            .current_dir(self.root.path())
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_RUNTIME_DIR", self.root.join("run"))
            .env("PATH", self.root.join("bin"))
            .env("TERM", "xterm-256color")
            .args(args);
        #[cfg(windows)]
        {
            command
                .env("USERPROFILE", self.root.join("home"))
                .env("APPDATA", self.root.join("config"))
                .env("LOCALAPPDATA", self.root.join("data"))
                .env("TEMP", self.root.path())
                .env("TMP", self.root.path());
            for name in ["SystemRoot", "WINDIR", "COMSPEC"] {
                if let Some(value) = std::env::var_os(name) {
                    command.env(name, value);
                }
            }
        }
        command
    }

    fn output(&self, args: &[&str]) -> Output {
        self.command(args)
            .env("CK_RESCUE_SESSION", "test")
            .output()
            .unwrap()
    }

    fn issue_tty(&self, api: &FakeApi) -> Tty {
        let mut command = self.command(&["doctor", "--issue"]);
        command
            .env("CK_DOCTOR_TEST_GITHUB_API", &api.base)
            .env("GH_HOST", "example.invalid");
        Tty::start(&command)
    }

    fn reports(&self) -> PathBuf {
        self.root
            .join("data")
            .join("cortexkit")
            .join("doctor")
            .join("reports")
    }

    fn link_fixture(&self, path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        if fs::symlink_metadata(path).is_ok() {
            fs::remove_file(path).unwrap();
        }
        fs::hard_link(FIXTURE, path)
            .or_else(|_| fs::copy(FIXTURE, path).map(|_| ()))
            .unwrap();
    }

    /// Installs the fake `ck-account` in CortexKit's program folder and writes
    /// its scenario. Returns the marker directory used by the fake.
    fn install_account(&self, dir_name: &str, scenario: &Value) -> PathBuf {
        let program = self
            .root
            .join("data/cortexkit/bin")
            .join(format!("ck-account{}", std::env::consts::EXE_SUFFIX));
        self.link_fixture(&program);
        self.account_scenario(dir_name, scenario)
    }

    fn account_scenario(&self, dir_name: &str, scenario: &Value) -> PathBuf {
        let dir = self.root.join(dir_name);
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.json"), scenario.to_string()).unwrap();
        dir
    }

    fn account_command(&self, args: &[&str], dir: &Path) -> Command {
        let mut command = self.command(args);
        command
            .env("CK_ACCOUNT_FAKE_DIR", dir)
            .env("CK_ACCOUNT_MARKER", "inherited-marker")
            .env("CORTEXKIT_TERMINAL_CONFIRM", "424242")
            .env("TZ", "UTC-6");
        command
    }

    #[cfg(target_os = "linux")]
    fn seed_install(&self) {
        for path in ["bin/ck-subc", "cmd/ck"] {
            let path = self.root.join("data/cortexkit").join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"installed executable placeholder").unwrap();
        }
    }

    fn log(&self, module: &str, text: &str) {
        let folder = self.root.join("data/cortexkit").join(module).join("logs");
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join(format!("{module}.2026-09-05.log")),
            format!("2026-09-05T10:00:01.000Z INFO  doctor-fixture.fixture: {text}\n"),
        )
        .unwrap();
    }

    #[cfg(unix)]
    fn gh(&self, auth: u32, create: u32, sleep: bool) {
        let program = self.root.join("bin/gh");
        fs::write(
            &program,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$GH_HOST" "$@" > "gh.$1"
case "$1" in
    auth) exit {auth} ;;
    issue)
        for arg in "$@"; do
            [ "$previous" = "--body-file" ] && /bin/cat "$arg" > body.sent
            previous=$arg
        done
        {sleep}
        printf '%s\n' 'https://github.com/example/doctor-fixture/issues/1'
        exit {create} ;;
esac
exit 99
"#,
                sleep = if sleep { "/bin/sleep 2" } else { ":" }
            ),
        )
        .unwrap();
        fs::set_permissions(program, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[cfg(windows)]
    fn gh(&self, auth: u32, create: u32, sleep: bool) {
        fs::hard_link(FIXTURE, self.root.join("bin/gh.exe"))
            .or_else(|_| fs::copy(FIXTURE, self.root.join("bin/gh.exe")).map(|_| ()))
            .unwrap();
        fs::write(
            self.root.join("gh.json"),
            json!([auth, create, if sleep { 2000 } else { 0 }]).to_string(),
        )
        .unwrap();
    }
}

fn until<T>(mut read: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + LIMIT;
    loop {
        if let Some(value) = read() {
            return value;
        }
        assert!(
            Instant::now() < end,
            "test condition did not arrive within {LIMIT:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace('\r', "")
}

fn document(path: &Path) -> Value {
    let data = fs::read(path).unwrap();
    serde_json::from_slice(&data).unwrap_or_else(|error| panic!("{error}: {}", text(&data)))
}

fn observed_start_time(pid: u32) -> io::Result<Option<u64>> {
    #[cfg(unix)]
    {
        if let Some(start_time) = subc_os::start_time(pid) {
            return Ok(Some(start_time));
        }
        // An unreadable or unreaped process is not proof of teardown.
        match test_kill_process(Pid::from_raw(pid as i32).unwrap()) {
            Err(rustix::io::Errno::SRCH) => Ok(None),
            Ok(()) => Err(io::Error::other(
                "process exists, but its start time is unavailable",
            )),
            Err(error) => Err(error.into()),
        }
    }
    #[cfg(windows)]
    {
        let Some(process) = subc_os::Process::open(pid)? else {
            return Ok(None);
        };
        if let Some(observation) = process.observe() {
            Ok(Some(observation.start_time))
        } else if process.wait_for_exit(Duration::ZERO)? {
            Ok(None)
        } else {
            Err(io::Error::other(
                "process exists, but its start time is unavailable",
            ))
        }
    }
}

impl FixtureProcess {
    fn absent(&self, observation: &io::Result<Option<u64>>) -> bool {
        // A replacement at the same PID does not keep the fixture alive.
        observation
            .as_ref()
            .is_ok_and(|time| *time != Some(self.start_time))
    }
}

fn gone(process: &FixtureProcess) -> bool {
    process.absent(&observed_start_time(process.pid))
}

fn assert_gone(process: &FixtureProcess) {
    let observed = observed_start_time(process.pid);
    if !process.absent(&observed) {
        let current = subc_os::local_peer::DiagnosticProcess::capture(process.pid);
        let image = current.short_name();
        let start_time = subc_os::start_time(process.pid);
        panic!("fixture {} was not gone: expected image {:?}, start {}; liveness probe {observed:?}; current image {image:?}, start {start_time:?}", process.pid, process.image, process.start_time);
    }
}

#[test]
fn doctor_gone_compares_process_start_time_at_the_same_pid() {
    let pid = std::process::id();
    let start_time = subc_os::start_time(pid).unwrap();
    let current = FixtureProcess {
        pid,
        start_time,
        image: std::env::current_exe().unwrap(),
    };
    assert!(!gone(&current), "the current process is still alive");
    let other = FixtureProcess {
        start_time: start_time ^ 1,
        ..current
    };
    assert!(
        gone(&other),
        "a different creation time identifies a different process"
    );
}

struct Tty {
    child: Option<Box<dyn Child + Send + Sync>>,
    master: Option<Box<dyn MasterPty + Send>>,
    writer: Option<PtyWriter>,
    output: Arc<Mutex<Vec<u8>>>,
    reader: Option<thread::JoinHandle<io::Result<()>>>,
    stdout: PathBuf,
}

impl Tty {
    fn start(command: &Command) -> Self {
        let cwd = command.get_current_dir().unwrap();
        let stdout = cwd.join("stdout");
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: PTY_SIZE.0,
                cols: PTY_SIZE.1,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        #[cfg(unix)]
        let mut builder = {
            let mut builder = CommandBuilder::new("/bin/sh");
            builder.args(["-c", "exec \"$@\" > stdout", "doctor-test"]);
            builder
        };
        #[cfg(windows)]
        let mut builder = {
            let mut builder = CommandBuilder::new(FIXTURE);
            builder.arg("--redirect-doctor-cli");
            builder
        };
        builder.arg(command.get_program());
        builder.args(command.get_args());
        builder.cwd(cwd);
        builder.env_clear();
        for (name, value) in command.get_envs() {
            if let Some(value) = value {
                builder.env(name, value);
            }
        }
        let writer = Arc::new(Mutex::new(pair.master.take_writer().unwrap()));
        #[cfg(windows)]
        let console_input = Arc::clone(&writer);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let child = pair.slave.spawn_command(builder).unwrap();
        drop(pair.slave);
        let output = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&output);
        let reader = thread::spawn(move || {
            #[cfg(windows)]
            let mut answered_cursor_query = false;
            let mut block = [0; 4096];
            loop {
                match reader.read(&mut block) {
                    Ok(0) => break,
                    Ok(n) => {
                        captured.lock().unwrap().extend_from_slice(&block[..n]);
                        #[cfg(windows)]
                        if !answered_cursor_query
                            && captured
                                .lock()
                                .unwrap()
                                .windows(4)
                                .any(|bytes| bytes == b"\x1b[6n")
                        {
                            // The Windows pseudo-terminal waits for a cursor position before it emits the prompt.
                            answered_cursor_query = true;
                            let mut input = console_input.lock().unwrap();
                            input.write_all(b"\x1b[1;1R")?;
                            input.flush()?;
                        }
                    }
                    #[cfg(unix)]
                    Err(error)
                        if error.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error()) =>
                    {
                        break
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        });
        Self {
            child: Some(child),
            master: Some(pair.master),
            writer: Some(writer),
            output,
            reader: Some(reader),
            stdout,
        }
    }

    #[cfg(unix)]
    fn pid(&self) -> Pid {
        Pid::from_raw(self.child.as_ref().unwrap().process_id().unwrap() as i32).unwrap()
    }

    #[cfg(unix)]
    fn signal(&self, signal: Signal) {
        kill_process(self.pid(), signal).unwrap();
    }

    #[cfg(unix)]
    fn foreground(&self) -> Option<u32> {
        self.master
            .as_ref()
            .unwrap()
            .process_group_leader()
            .and_then(Pid::from_raw)
            .map(|pid| pid.as_raw_pid() as u32)
    }

    fn interrupt(&mut self) {
        #[cfg(unix)]
        self.signal(Signal::INT);
        #[cfg(windows)]
        self.send("\x03");
    }

    fn secondary_interrupt(&mut self) {
        #[cfg(unix)]
        self.signal(Signal::TERM);
        // Windows has no SIGTERM delivery to a PID. Use the attached console.
        #[cfg(windows)]
        self.interrupt();
    }

    fn read_terminal(&self) -> String {
        let output = self.output.lock().unwrap();
        #[cfg(unix)]
        {
            text(&output)
        }
        #[cfg(windows)]
        {
            let mut terminal = vt100::Parser::new(PTY_SIZE.0, PTY_SIZE.1, 0);
            terminal.process(&output);
            terminal.screen().contents()
        }
    }

    fn expect(&self, needle: &str, count: usize) {
        let deadline = Instant::now() + LIMIT;
        loop {
            let dialogue = self.read_terminal();
            if dialogue.matches(needle).count() >= count {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "did not see {count} x {needle:?}\nterminal:\n{dialogue}\nstdout:\n{}",
                fs::read_to_string(&self.stdout).unwrap_or_default(),
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn send(&mut self, answer: &str) {
        #[cfg(windows)]
        let answer = answer.replace('\n', "\r");
        self.writer
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .write_all(answer.as_bytes())
            .unwrap();
    }

    fn answer_title(&mut self, title: &str, description: &str) {
        self.expect(TITLE_PROMPT, 1);
        self.send(&format!("{title}\n"));
        self.expect(DESCRIPTION_PROMPT, 1);
        self.send(&format!("{description}\n"));
    }

    fn finish(mut self, expected: u32) -> (String, String) {
        let deadline = Instant::now() + LIMIT;
        let status = loop {
            match self.child.as_mut().unwrap().try_wait() {
                Ok(Some(status)) => {
                    self.child.take();
                    break Ok(status);
                }
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Ok(None) => {
                    break Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "doctor CLI did not exit",
                    ))
                }
                Err(error) => break Err(error),
            }
        };
        // Reap a timed-out child before a test assertion can begin unwinding.
        self.stop_child();
        self.close_console();
        self.reader
            .take()
            .unwrap()
            .join()
            .unwrap()
            .expect("read doctor console");
        let stdout = text(&fs::read(&self.stdout).unwrap());
        let dialogue = self.read_terminal();
        let status = status
            .unwrap_or_else(|error| panic!("{error}\nterminal:\n{dialogue}\nstdout:\n{stdout}"));
        assert_eq!(
            status.exit_code(),
            expected,
            "terminal:\n{dialogue}\nstdout:\n{stdout}"
        );
        (stdout, dialogue)
    }

    fn stop_child(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn close_console(&mut self) {
        drop(self.writer.take());
        drop(self.master.take());
    }
}

impl Drop for Tty {
    fn drop(&mut self) {
        self.stop_child();
        self.close_console();
    }
}

enum ApiReply {
    Status(u16, &'static str),
    Redirect,
    Timeout,
}

struct FakeApi {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    task: Option<thread::JoinHandle<()>>,
}

impl FakeApi {
    fn new(reply: ApiReply) -> Self {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let redirect = format!("{base}/repos/example/public");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let recorded = Arc::clone(&requests);
        let stopped = Arc::clone(&stop);
        let task = thread::spawn(move || {
            let mut held = Vec::new();
            while !stopped.load(Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(error) => panic!("accept public API request: {error}"),
                };
                // On Windows an accepted socket inherits the listener's
                // non-blocking mode (Unix sockets don't), so a read issued
                // before the request bytes arrive fails with WouldBlock.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                    let mut byte = [0];
                    if stream.read(&mut byte).unwrap() == 0 {
                        break;
                    }
                    request.push(byte[0]);
                }
                recorded.lock().unwrap().push(text(&request));
                let response = match reply {
                    ApiReply::Status(code, body) => format!("HTTP/1.1 {code} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()),
                    ApiReply::Redirect if text(&request).contains(" /repos/example/public ") => "HTTP/1.1 200 OK\r\nContent-Length: 17\r\nConnection: close\r\n\r\n{\"private\":false}".to_owned(),
                    ApiReply::Redirect => format!("HTTP/1.1 302 Found\r\nLocation: {redirect}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                    ApiReply::Timeout => {
                        held.push(stream);
                        continue;
                    }
                };
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        Self {
            base,
            requests,
            stop,
            task: Some(task),
        }
    }

    fn public() -> Self {
        Self::new(ApiReply::Status(200, r#"{"private":false}"#))
    }

    fn assert_requests(&self, count: usize) {
        let requests = self.requests.lock().unwrap();
        assert_eq!(requests.len(), count, "{requests:?}");
        for request in requests.iter() {
            let request = request.to_ascii_lowercase();
            assert!(
                request.starts_with("get /repos/example/doctor-fixture http/1.1\n"),
                "{request}"
            );
            assert!(
                request.contains(concat!("user-agent: ck/", env!("CARGO_PKG_VERSION"))),
                "{request}"
            );
            assert!(!request.contains("authorization:"), "{request}");
        }
    }
}

impl Drop for FakeApi {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        // A failed request can panic on the server thread. Do not turn an
        // already-failing test into a process abort by panicking in cleanup.
        if let Some(Err(failure)) = self.task.take().map(thread::JoinHandle::join) {
            if !thread::panicking() {
                std::panic::resume_unwind(failure);
            }
        }
    }
}

fn report_paths(stdout: &str) -> Vec<PathBuf> {
    stdout
        .lines()
        .filter_map(|line| {
            let (_, path) = line.rsplit_once(" [")?;
            let path = path.strip_suffix(']')?;
            (path.ends_with(".md") || path.ends_with(".json")).then(|| PathBuf::from(path))
        })
        .collect()
}

#[test]
fn doctor_issue_conflicts_and_help() {
    let rig = Rig::new();
    let report = rig.root.join("usage.json");
    for (flags, refused) in [
        (&["--fix"][..], "--fix"),
        (&["--json"][..], "--json"),
        (&["--agent"][..], "--agent"),
        (&["--forget"][..], "--forget"),
        (&["--subc", "overridden.json"][..], "--subc"),
    ] {
        let output = rig
            .command(&["doctor", "--issue", "--report"])
            .arg(&report)
            .args(flags)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(text(&output.stderr).contains(&format!("cannot be used with {refused}")));
        assert!(!report.exists());
    }
    let output = rig
        .command(&["doctor", "--issue"])
        .env("SUBC_CONNECTION_FILE", "local.json")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(text(&output.stderr).contains("cannot be used with SUBC_CONNECTION_FILE"));
    let ckni = rig
        .root
        .join(format!("bin/ckni{}", std::env::consts::EXE_SUFFIX));
    fs::hard_link(CK, &ckni)
        .or_else(|_| fs::copy(CK, &ckni).map(|_| ()))
        .unwrap();
    let output = rig
        .command_as(&ckni, &["doctor", "--issue"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(text(&output.stderr).contains("cannot be used with ckni"));
    let output = rig.output(&["help", "doctor"]);
    assert!(output.status.success());
    let help = text(&output.stdout);
    assert!(help.contains("--issue"));
    assert!(help.contains("save sanitized module reports and ask before filing publicly"));
    let output = rig.output(&["help", "doctor", "--issue"]);
    assert!(output.status.success());
    assert!(text(&output.stdout).contains("--report <file>"));
}

#[test]
fn doctor_module_prompt_uses_the_terminal_with_stdout_redirected() {
    let mut rig = Rig::new();
    let program = rig.program("safe", json!({"record_fix": true, "clean_after_fix": true}));
    let mut tty = Tty::start(&rig.command(&["doctor", "--fix"]));
    tty.expect(FIX_PROMPT, 1);
    let plan = tty.read_terminal();
    assert!(plan.contains("safe: The fixture state needs repair."));
    assert!(plan.contains("Reset the fixture state.\n  - Verify the fixture state."));
    assert!(plan.contains("No module stop is needed."));
    tty.send("n\n");
    let (stdout, _) = tty.finish(1);
    assert!(stdout.contains("safe: The fixture state needs repair."));
    assert!(stdout.contains("Run: ck doctor --fix"));
    assert!(stdout.contains("Module fix module.failed [safe]: declined"));
    for only_tty in [FIX_PROMPT, "Verify the fixture state.", "Nothing to fix."] {
        assert!(!stdout.contains(only_tty), "{stdout}");
    }
    assert!(!rig.stage(&program, "fix.started").exists());

    let mut tty = Tty::start(&rig.command(&["doctor", "--fix"]));
    tty.expect(FIX_PROMPT, 1);
    tty.send("yes\n");
    let (stdout, _) = tty.finish(1);
    assert!(stdout.contains("Module fix module.failed [safe]: applied; fixed"));
    assert!(!stdout.contains("safe: The fixture state needs repair."));
    assert!(rig.stage(&program, "recheck.finished").exists());
}

#[test]
fn doctor_explains_a_fix_refused_for_lack_of_an_os_prompt() {
    let mut rig = Rig::new();
    rig.program("safe", json!({"fix": "no_presence_prompt"}));
    let mut tty = Tty::start(&rig.command(&["doctor", "--fix"]));
    tty.expect(FIX_PROMPT, 1);
    tty.send("yes\n");
    let (stdout, _) = tty.finish(1);
    assert!(
        stdout.contains(
            "Module fix module.failed [safe]: applied; refused no_presence_prompt (this computer can't show the Verify it's you prompt; do the fix steps by hand)"
        ),
        "{stdout}"
    );
}

#[test]
fn doctor_plain_fix_prompt_labels_a_risky_fix() {
    let mut rig = Rig::new();
    let program = rig.program("risky", json!({"risky": true, "record_fix": true}));
    let mut tty = Tty::start(&rig.command(&["doctor", "--fix"]));
    tty.expect(RISKY_FIX_PROMPT, 1);
    let plan = tty.read_terminal();
    assert!(plan.contains("risky: The fixture state needs repair."));
    assert!(plan.contains("No module stop is needed."));
    tty.send("n\n");
    let (stdout, _) = tty.finish(1);
    assert!(stdout.contains("Module fix module.failed [risky]: declined"));
    assert!(!rig.stage(&program, "fix.started").exists());
}

#[test]
fn doctor_module_fix_refuses_rescue_terminal_and_missing_terminal() {
    let mut rig = Rig::new();
    let program = rig.program("safe", json!({"record_fix": true}));
    let mut cmd = rig.command(&["doctor", "--fix", "--json"]);
    cmd.env("CK_RESCUE_SESSION", "1");
    let tty = Tty::start(&cmd);
    let (stdout, dialogue) = tty.finish(1);
    let result: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        result["fix"]["module_fixes"][0]["skip_reason"],
        "no_terminal"
    );
    assert!(!dialogue.contains(FIX_PROMPT));
    assert!(!rig.stage(&program, "fix.started").exists());

    #[cfg(target_os = "linux")]
    {
        let mut cmd = rig.command_as(
            Path::new("/usr/bin/setsid"),
            &[
                "--wait",
                "/bin/sh",
                "-c",
                "exec 0<&-; exec \"$@\"",
                "test",
                CK,
                "doctor",
                "--fix",
                "--json",
            ],
        );
        let output = cmd.output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            document["fix"]["module_fixes"][0]["skip_reason"],
            "no_terminal"
        );
        assert!(!rig.stage(&program, "fix.started").exists());
    }
    #[cfg(windows)]
    {
        let mut command = rig.command(&["doctor", "--fix"]);
        command.env("CK_TEST_REDIRECT_STDIN", "1");
        let (out, dialogue) = Tty::start(&command).finish(1);
        assert!(
            out.contains("skipped no_terminal; the answer must be typed in a console window"),
            "{out}"
        );
        assert!(!dialogue.contains(FIX_PROMPT));
        assert!(!rig.stage(&program, "fix.started").exists());
    }
}

#[test]
fn doctor_signal_during_fix_finishes_and_writes_requested_report() {
    for (exit, save) in [(130, false), (SECONDARY_EXIT, true)] {
        let mut rig = Rig::new();
        let program = rig.program("slow", json!({"fix": "sleep", "record_fix": true}));
        let mut command = rig.command(&["doctor", "--fix", "--json"]);
        let report = rig.root.join("requested.json");
        if save {
            command.arg("--report").arg(&report);
        }
        let mut tty = Tty::start(&command);
        tty.expect(FIX_PROMPT, 1);
        tty.send("y\n");
        let fixture = rig.process(&program, "fix.started");
        if save {
            tty.secondary_interrupt();
        } else {
            tty.interrupt();
        }
        tty.expect("waiting for a module fix", 1);
        let (stdout, _) = tty.finish(exit);
        let result: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(
            result["fix"]["module_fixes"][0]["result"]["outcome"],
            "fixed"
        );
        assert!(!rig.stage(&program, "recheck.started").exists());
        assert_gone(&fixture);
        if save {
            assert_eq!(document(&report)["fix"], result["fix"]);
        }
    }
}

#[test]
fn doctor_partial_registration_keeps_checks_and_the_sigint_listener() {
    for signal in [false, true] {
        let mut rig = Rig::new();
        let program = rig.program("slow", json!({"check_sleep_ms": 1000}));
        let mut command = rig.command(&["doctor", "--fix", "--json"]);
        command.env("CK_TEST_FAIL_SIGTERM_REGISTRATION", "1");
        let mut tty = Tty::start(&command);
        let fixture = rig.process(&program, "check.started");
        if signal {
            tty.interrupt();
            tty.expect("waiting for a module check", 1);
        }
        let (stdout, dialogue) = tty.finish(if signal { 130 } else { 1 });
        let result: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(result["modules"][0]["outcome"], "findings");
        assert_eq!(
            result["fix"]["module_fixes"][0]["skip_reason"],
            if signal {
                "interrupted"
            } else {
                "signal_setup_failed"
            }
        );
        assert!(!dialogue.contains(FIX_PROMPT));
        assert!(!rig.stage(&program, "fix.started").exists());
        assert_gone(&fixture);
    }
}

#[test]
fn doctor_interrupt_latches_across_pool_jobs_and_during_a_second_pass() {
    let mut rig = Rig::new();
    let early = rig.program("early", json!({"check": "clean"}));
    let slow = rig.program("slow", json!({"check": "clean", "check_sleep_ms": 1600}));
    let mut tty = Tty::start(&rig.command(&["doctor", "--json"]));
    let early_process = rig.process(&early, "check.finished");
    let slow_process = rig.process(&slow, "check.started");
    tty.secondary_interrupt();
    tty.expect("waiting for a module check", 1);
    let (stdout, _) = tty.finish(SECONDARY_EXIT);
    let result: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(result["modules"].as_array().unwrap().len(), 2);
    assert_gone(&early_process);
    assert_gone(&slow_process);

    let mut rig = Rig::new();
    let program = rig.program(
        "slow",
        json!({"clean_after_fix": true, "check_sleep_ms": 1000}),
    );
    let mut tty = Tty::start(&rig.command(&["doctor", "--json", "--fix"]));
    tty.expect(FIX_PROMPT, 1);
    tty.send("y\n");
    let fixture = rig.process(&program, "recheck.started");
    tty.secondary_interrupt();
    tty.expect("waiting for a module check", 1);
    let (stdout, dialogue) = tty.finish(SECONDARY_EXIT);
    let result: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        result["fix"]["module_fixes"][0]["result"]["outcome"],
        "fixed"
    );
    assert_eq!(result["modules"][0]["outcome"], "clean");
    assert_eq!(dialogue.matches(FIX_PROMPT).count(), 1);
    assert_gone(&fixture);
}

#[test]
fn doctor_issue_saves_private_unique_reports_with_isolated_log_tails() {
    let mut rig = Rig::new();
    let long = format!("{}x", "é".repeat(127));
    let only_a = "First fixture allowlisted marker";
    let only_b = "Second fixture allowlisted marker";
    rig.program(&long, json!({}));
    rig.program("alpha", json!({"log_template": only_a}));
    rig.program("other", json!({"log_template": only_b}));
    rig.program("no-log", json!({}));
    rig.program("runner-only", json!({"check": "crash"}));
    rig.log("alpha", only_a);
    rig.log("other", only_b);
    let api = FakeApi::public();
    rig.gh(0, 0, false);
    #[cfg(unix)]
    let mut command = rig.command_as(
        Path::new("/bin/sh"),
        &[
            "-c",
            "umask 0477; exec \"$@\"",
            "test",
            CK,
            "doctor",
            "--issue",
        ],
    );
    #[cfg(windows)]
    let mut command = rig.command(&["doctor", "--issue"]);
    command
        .env("CK_DOCTOR_TEST_GITHUB_API", &api.base)
        .env("CK_RESCUE_SESSION", "1");
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", text(&output.stderr));
    let stdout = text(&output.stdout);
    let paths = report_paths(&stdout);
    assert_eq!(paths.len(), 4, "{stdout}");
    assert!(
        stdout.contains(&format!("{long}: saved_only [")),
        "{stdout}"
    );
    assert!(!stdout.contains("runner-only: saved"));
    for path in &paths {
        assert_eq!(path.parent().unwrap(), rig.reports());
        assert_private(path, false);
        let name = path.file_name().unwrap().to_str().unwrap();
        let (stamp, random) = name.strip_suffix(".md").unwrap().split_once('-').unwrap();
        assert_eq!(stamp.len(), 16);
        assert!(stamp.ends_with('Z'));
        assert_eq!(random.len(), 16);
        assert!(random.bytes().all(|b| b.is_ascii_hexdigit()));
    }
    for path in [rig.reports(), rig.reports().parent().unwrap().to_owned()] {
        assert_private(&path, true);
    }
    let a = fs::read_to_string(&paths[0]).unwrap();
    let no_log = fs::read_to_string(&paths[1]).unwrap();
    let b = fs::read_to_string(&paths[2]).unwrap();
    assert!(a.contains(only_a) && !a.contains(only_b), "{a}");
    assert!(b.contains(only_b) && !b.contains(only_a), "{b}");
    assert!(
        !no_log.contains("text omitted") && !no_log.contains("could not"),
        "{no_log}"
    );
    let again = report_paths(&text(&command.output().unwrap().stdout));
    assert_eq!(again.len(), 4);
    assert!(again.iter().all(|path| !paths.contains(path)));
    api.assert_requests(0);
    assert!(!rig.root.join("gh.auth").exists());
}

#[test]
fn doctor_issue_refuses_a_link_and_never_tightens_existing_report_dirs() {
    for link in [true, false] {
        let mut rig = Rig::new();
        rig.program("reportable", json!({}));
        let parent = rig.reports();
        let parent = parent.parent().unwrap();
        #[cfg(windows)]
        subc_os::windows_acl::create_private_dir(parent).unwrap();
        #[cfg(unix)]
        fs::create_dir(parent).unwrap();
        #[cfg(unix)]
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
        let target = if link {
            rig.root.join("unrelated")
        } else {
            rig.reports()
        };
        fs::create_dir(&target).unwrap();
        #[cfg(unix)]
        let original_mode = if link { 0o700 } else { 0o750 };
        #[cfg(unix)]
        fs::set_permissions(&target, fs::Permissions::from_mode(original_mode)).unwrap();
        #[cfg(windows)]
        if link {
            subc_os::windows_acl::create_private_dir(&target).unwrap();
        } else {
            subc_os::windows_acl::test_support::grant_everyone(&target);
        }
        if link {
            #[cfg(unix)]
            symlink(&target, rig.reports()).unwrap();
            #[cfg(windows)]
            {
                let result = Command::new("cmd.exe")
                    .args(["/d", "/c", "mklink", "/j"])
                    .arg(rig.reports())
                    .arg(&target)
                    .output()
                    .unwrap();
                assert!(
                    result.status.success(),
                    "mklink /j: {}",
                    text(&result.stderr)
                );
            }
        }
        let result = rig.output(&["doctor", "--issue"]);
        assert_eq!(result.status.code(), Some(1));
        let stdout = text(&result.stdout);
        assert!(
            stdout.ends_with("reportable: skipped save_failed\n"),
            "{stdout}"
        );
        assert!(fs::read_dir(&target).unwrap().next().is_none());
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(target).unwrap().permissions().mode() & 0o777,
            original_mode
        );
        #[cfg(windows)]
        if !link {
            assert!(subc_os::windows_acl::verify_private_dir(&target).is_err());
        }
    }
}

fn assert_private(path: &Path, directory: bool) {
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        if directory { 0o700 } else { 0o600 }
    );
    #[cfg(windows)]
    subc_os::windows_acl::test_support::assert_owner_only(path, directory, true);
}

#[test]
fn doctor_issue_invalid_manifest_saves_local_report_without_raw_log_text() {
    let mut rig = Rig::new();
    rig.program(
        "broken-manifest",
        json!({"manifest": "invalid_repository", "log_template": "RAW-LOG-CANARY"}),
    );
    rig.log("broken-manifest", "RAW-LOG-CANARY");
    let api = FakeApi::public();
    rig.gh(0, 0, false);
    let tty = rig.issue_tty(&api);
    let (stdout, terminal) = tty.finish(1);
    assert!(
        stdout.contains("broken-manifest: skipped manifest_invalid ["),
        "{stdout}"
    );
    assert!(
        stdout.contains("The module's manifest was invalid. This report is local only."),
        "{stdout}"
    );
    assert!(!terminal.contains(TITLE_PROMPT));
    let paths = report_paths(&stdout);
    assert_eq!(paths.len(), 1);
    assert_eq!(paths[0].parent().unwrap(), rig.reports());
    assert_eq!(paths[0].extension().unwrap(), "json");
    assert_private(&paths[0], false);
    let body = fs::read_to_string(&paths[0]).unwrap();
    assert!(!body.contains("RAW-LOG-CANARY"), "{body}");
    let note: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(note["schema"], "ck.doctor-report/v1");
    assert_eq!(note["module_id"], "broken-manifest");
    assert_eq!(note["check"]["outcome"], "ok");
    assert_eq!(note["findings"][0]["id"], "module.failed");
    assert!(note.get("repository").is_none());
    assert_eq!(note["logs"], json!([]));
    api.assert_requests(0);
    assert!(!rig.root.join("gh.auth").exists());
}

#[test]
fn doctor_issue_invalid_manifest_cannot_save_a_nonconforming_module_id() {
    let mut rig = Rig::new();
    rig.program("parent:child", json!({"manifest": "invalid_repository"}));
    let api = FakeApi::public();
    rig.gh(0, 0, false);
    let tty = rig.issue_tty(&api);
    let (stdout, terminal) = tty.finish(1);
    assert!(
        stdout.contains("parent:child: The fixture state needs repair."),
        "{stdout}"
    );
    assert!(
        stdout.contains("parent:child: skipped save_failed\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("The module ID is not valid for the report format."),
        "{stdout}"
    );
    assert!(!terminal.contains(TITLE_PROMPT));
    assert!(!rig.reports().exists());
    api.assert_requests(0);
    assert!(!rig.root.join("gh.auth").exists());
}

#[test]
fn doctor_issue_awaits_manifest_batch_and_skips_replaced_programs() {
    let mut rig = Rig::new();
    let changed = rig.program("alpha-changed", json!({}));
    let slow = rig.program(
        "beta-hanging",
        json!({"manifest": "hanging", "check_sleep_ms": 1200}),
    );
    let valid = rig.program("gamma-valid", json!({}));
    let api = FakeApi::public();
    let mut tty = rig.issue_tty(&api);
    let fixture = rig.process(&changed, "check.finished");
    until(|| gone(&fixture).then_some(()));
    fs::rename(&changed, changed.with_extension("saved")).unwrap();
    fs::copy(FIXTURE, &changed).unwrap();
    let hanging_process = rig.process(&slow, "manifest.started");
    let valid_process = rig.process(&valid, "manifest.finished");
    assert!(!tty.read_terminal().contains(TITLE_PROMPT));
    tty.expect(TITLE_PROMPT, 1);
    assert_gone(&hanging_process);
    assert_gone(&valid_process);
    assert!(!rig.stage(&changed, "manifest.started").exists());
    tty.answer_title("Ready", "");
    tty.expect(ISSUE_PROMPT, 1);
    tty.send("n\n");
    let (stdout, _) = tty.finish(1);
    assert!(
        stdout.contains("alpha-changed: skipped program_changed\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("beta-hanging: skipped manifest_timed_out\n"),
        "{stdout}"
    );
    assert!(stdout.contains("gamma-valid: declined ["), "{stdout}");
    api.assert_requests(1);
}

#[test]
fn doctor_issue_refuses_non_public_api_responses_without_gh() {
    for response in [
        ApiReply::Status(200, r#"{"private":true}"#),
        ApiReply::Status(404, "{}"),
        ApiReply::Redirect,
        ApiReply::Timeout,
    ] {
        let mut rig = Rig::new();
        rig.program("public-test", json!({}));
        #[cfg(target_os = "linux")]
        rig.seed_install();
        let _daemon = WireDaemon::start(&rig, None, StartReply::Ack);
        rig.gh(0, 0, false);
        let api = FakeApi::new(response);
        let mut tty = rig.issue_tty(&api);
        tty.answer_title("A title", "A description");
        let (stdout, dialogue) = tty.finish(u32::from(!cfg!(target_os = "linux")));
        assert!(stdout.contains("public-test: not_public ["), "{stdout}");
        assert_eq!(report_paths(&stdout).len(), 1);
        assert!(!dialogue.contains(ISSUE_PROMPT));
        api.assert_requests(1);
        assert!(!rig.root.join("gh.auth").exists());
    }
}

/// A module may write its log only to stderr. Its manifest then names the
/// service's capture of it, under the run folder.
#[test]
fn doctor_issue_preview_reports_a_module_that_logs_to_stderr() {
    const KNOWN: &str = "The fixture index was rebuilt";
    let mut rig = Rig::new();
    rig.program(
        "doctor-fixture",
        json!({"manifest": "stderr_log", "log_template": KNOWN}),
    );
    #[cfg(target_os = "linux")]
    rig.seed_install();
    let run_logs = rig.root.join("data/cortexkit/run/logs");
    fs::create_dir_all(&run_logs).unwrap();
    fs::write(
        run_logs.join("doctor-fixture.stderr.log"),
        format!(
            "2026-09-05T10:00:01.001Z 2026-09-05T10:00:01.000Z INFO  doctor-fixture.fixture: {KNOWN}\n"
        ),
    )
    .unwrap();
    let _daemon = WireDaemon::start(&rig, None, StartReply::Ack);
    let api = FakeApi::public();
    let output = rig
        .command(&["doctor", "--issue", "--json", "--preview"])
        .env("CK_DOCTOR_TEST_GITHUB_API", &api.base)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    let shown: Value = serde_json::from_slice(&output.stdout).unwrap();
    let report = shown["targets"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{shown:#}"));
    assert!(report.contains(KNOWN), "{report}");
}

#[test]
fn doctor_issue_preview_reads_words_only_from_stdin() {
    let mut rig = Rig::new();
    rig.program("doctor-fixture", json!({}));
    #[cfg(target_os = "linux")]
    rig.seed_install();
    let _daemon = WireDaemon::start(&rig, None, StartReply::Ack);
    let api = FakeApi::public();
    let preview = |extra: &[&str]| {
        let mut command = rig.command(&["doctor", "--issue", "--json", "--preview"]);
        command
            .args(extra)
            .env("CK_DOCTOR_WORDS", "words-from-environment")
            .env("CK_DOCTOR_TEST_GITHUB_API", &api.base);
        command
    };

    let input = rig.root.join("preview-input");
    fs::write(&input, "words-from-stdin").unwrap();
    for (flags, expected) in [
        (vec![], ""),
        (
            vec!["--words-stdin"],
            "In the person's own words:\nwords-from-stdin",
        ),
    ] {
        let output = preview(&flags)
            .stdin(fs::File::open(&input).unwrap())
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", text(&output.stderr));
        let shown: Value = serde_json::from_slice(&output.stdout).unwrap();
        let body: Value =
            serde_json::from_str(shown["targets"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["description"], expected);
        assert!(!text(&output.stdout).contains("words-from-environment"));
    }

    let argv = preview(&["--words-stdin=words-from-argv"])
        .output()
        .unwrap();
    assert_eq!(argv.status.code(), Some(2));
    assert!(argv.stdout.is_empty());
    assert!(!text(&argv.stderr).contains("words-from-argv"));

    fs::write(&input, "x".repeat(4_001)).unwrap();
    let oversize = preview(&["--words-stdin"])
        .stdin(fs::File::open(&input).unwrap())
        .output()
        .unwrap();
    assert_eq!(oversize.status.code(), Some(2));
    assert!(oversize.stdout.is_empty());
    assert!(text(&oversize.stderr).contains("words_too_long:"));

    doctor_stream_refusal(
        rig.output(&[
            "doctor",
            "--issue",
            "--json",
            "--stream",
            "--submit",
            &format!("sha256:{}", "0".repeat(64)),
            "--words-stdin",
        ]),
        "usage",
        Some("issue"),
    );
}

#[test]
fn doctor_issue_file_and_fallback_use_the_preview_and_hide_private_id() {
    const PRIVATE: &str = "person-doctor@example.invalid";
    for (auth, create, outcome) in [
        (
            0,
            0,
            "filed https://github.com/example/doctor-fixture/issues/1",
        ),
        (73, 0, "url_printed"),
        (0, 74, "url_printed"),
    ] {
        let mut rig = Rig::new();
        rig.program(PRIVATE, json!({"private_ref": "private-branch-canary", "private_path": "/tmp/private-filename"}));
        #[cfg(target_os = "linux")]
        rig.seed_install();
        let _daemon = WireDaemon::start(&rig, None, StartReply::Ack);
        let api = FakeApi::public();
        rig.gh(auth, create, false);
        if auth != 0 {
            let output = rig
                .command(&["doctor", "--issue"])
                .env("CK_RESCUE_SESSION", "1")
                .env("CK_DOCTOR_TEST_GITHUB_API", &api.base)
                .output()
                .unwrap();
            let stdout = text(&output.stdout);
            assert!(
                stdout.contains(&format!("{PRIVATE}: saved_only [")),
                "{stdout}"
            );
            let body = fs::read_to_string(&report_paths(&stdout)[0]).unwrap();
            assert!(!body.contains(PRIVATE), "{body}");
            api.assert_requests(0);
            assert!(!rig.root.join("gh.auth").exists());
        }
        let mut terminal = rig.issue_tty(&api);
        terminal.expect(TITLE_PROMPT, 1);
        terminal.send("\n");
        terminal.expect(TITLE_PROMPT, 2);
        terminal.answer_title(&format!("Issue for {PRIVATE}"), "This state needs repair");
        terminal.expect(ISSUE_PROMPT, 1);
        let shown = terminal.read_terminal();
        let shown = shown.split_once("\nTitle: ").unwrap().1;
        let (title, rest) = shown.split_once('\n').unwrap();
        let (preview, _) = rest
            .split_once("\nFile this report as a public issue")
            .unwrap();
        assert!(
            title.starts_with("Issue for ") && !title.contains(PRIVATE),
            "{shown}"
        );
        assert!(
            !preview.contains(PRIVATE)
                && !preview.contains("private-branch-canary")
                && !preview.contains("private-filename"),
            "{preview}"
        );
        terminal.send("Y\n");
        let (stdout, dialogue) =
            terminal.finish(u32::from(create != 0 || !cfg!(target_os = "linux")));
        assert!(
            stdout.contains(&format!("{PRIVATE}: {outcome} [")),
            "{stdout}"
        );
        let paths = report_paths(&stdout);
        assert_eq!(paths.len(), 1);
        let saved = fs::read_to_string(&paths[0]).unwrap();
        #[cfg(unix)]
        assert_eq!(saved, preview);
        #[cfg(windows)]
        assert_eq!(saved.trim_end(), preview.trim_end());
        api.assert_requests(1);
        assert_eq!(
            fs::read_to_string(rig.root.join("gh.auth")).unwrap(),
            "github.com\nauth\nstatus\n--hostname\ngithub.com\n"
        );
        if auth == 0 {
            let args = fs::read_to_string(rig.root.join("gh.issue")).unwrap();
            assert_eq!(args, format!("github.com\nissue\ncreate\n--repo\ngithub.com/example/doctor-fixture\n--title\n{title}\n--body-file\n{}\n", paths[0].display()));
            assert_eq!(
                fs::read_to_string(rig.root.join("body.sent")).unwrap(),
                saved
            );
        } else {
            assert!(!rig.root.join("gh.issue").exists());
        }
        if outcome == "url_printed" {
            let url = dialogue
                .lines()
                .find(|line| line.contains("/issues/new?"))
                .unwrap();
            assert!(url.contains("?title=Issue%20for%20") && url.contains("&body="));
            assert!(
                !url.contains(PRIVATE) && !url.contains("person-doctor%40"),
                "{url}"
            );
        }
    }
}

#[test]
fn doctor_issue_interrupted_during_manifest_batch_skips_all_filing() {
    let mut rig = Rig::new();
    let a = rig.program("alpha", json!({}));
    let b = rig.program("beta", json!({"manifest_sleep_ms": 1300}));
    let api = FakeApi::public();
    rig.gh(0, 0, false);
    let mut tty = rig.issue_tty(&api);
    let a_process = rig.process(&a, "manifest.finished");
    let b_process = rig.process(&b, "manifest.started");
    tty.secondary_interrupt();
    tty.expect("waiting for a module manifest", 1);
    let (stdout, terminal) = tty.finish(SECONDARY_EXIT);
    assert!(
        stdout.ends_with("alpha: skipped interrupted\nbeta: skipped interrupted\n"),
        "{stdout}"
    );
    assert!(!terminal.contains(TITLE_PROMPT));
    assert!(!rig.reports().exists());
    assert_gone(&a_process);
    assert_gone(&b_process);
    api.assert_requests(0);
    assert!(!rig.root.join("gh.auth").exists());
}

#[test]
fn doctor_issue_interrupted_during_gh_finishes_the_file_and_skips_the_sibling() {
    let mut rig = Rig::new();
    rig.program("alpha", json!({}));
    rig.program("beta", json!({}));
    let api = FakeApi::public();
    rig.gh(0, 0, true);
    let mut tty = rig.issue_tty(&api);
    tty.answer_title("First issue", "");
    tty.expect(ISSUE_PROMPT, 1);
    tty.send("y\n");
    until(|| rig.root.join("body.sent").exists().then_some(()));
    tty.secondary_interrupt();
    tty.expect("waiting for gh issue create", 1);
    let (stdout, terminal) = tty.finish(SECONDARY_EXIT);
    assert!(
        stdout.contains("alpha: filed https://github.com/example/doctor-fixture/issues/1 ["),
        "{stdout}"
    );
    assert!(stdout.ends_with("beta: skipped interrupted\n"), "{stdout}");
    assert_eq!(terminal.matches(TITLE_PROMPT).count(), 1);
    api.assert_requests(1);
}

#[derive(Clone, Copy)]
enum StartReply {
    Ack,
    Unanswered,
}

#[derive(Default)]
struct WireEvents {
    calls: Mutex<Vec<subc_control::ClientControlRequest>>,
    hold_stop: std::sync::atomic::AtomicBool,
    stop_ack: tokio::sync::Notify,
}

struct WireDaemon {
    _runtime: tokio::runtime::Runtime,
    events: Arc<WireEvents>,
}

impl WireDaemon {
    fn start(
        rig: &Rig,
        entry: Option<subc_control::SupervisorEntry>,
        start_reply: StartReply,
    ) -> Self {
        use subc_transport::{
            generate_daemon_id, generate_key, write_atomic, ConnectionInfo, Endpoint,
            CONNECTION_FILE_NAME, SCHEMA_VERSION,
        };

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let connection = ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: Some(subc_protocol::PROTOCOL_VERSION),
            endpoints: vec![Endpoint {
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
            }],
            key: generate_key().unwrap(),
            daemon_id: generate_daemon_id().unwrap(),
            pid: std::process::id(),
            daemon_ver: "doctor-test-daemon".into(),
        };
        write_atomic(rig.root.join("run").join(CONNECTION_FILE_NAME), &connection).unwrap();
        let events = Arc::new(WireEvents::default());
        let worker_events = Arc::clone(&events);
        runtime.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let connection = connection.clone();
                let entry = entry.clone();
                let events = Arc::clone(&worker_events);
                tokio::spawn(Self::serve(stream, connection, entry, start_reply, events));
            }
        });
        Self {
            _runtime: runtime,
            events,
        }
    }

    async fn serve(
        mut stream: tokio::net::TcpStream,
        connection: subc_transport::ConnectionInfo,
        mut entry: Option<subc_control::SupervisorEntry>,
        start_reply: StartReply,
        events: Arc<WireEvents>,
    ) {
        use subc_control::{
            ClientControlRequest as Request, ClientControlResponse as Response, StderrCaptureState,
            StderrTail, TerminalHistory,
        };
        use subc_daemon::{read_frame, write_frame, Frame};
        use subc_protocol::{FrameType, PROTOCOL_VERSION};

        subc_transport::authenticate_server(
            &mut stream,
            &connection.key,
            &connection.daemon_id,
            &connection.daemon_ver,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        let catalog: Vec<_> = entry
            .iter()
            .map(|row| {
                let mut module = subc_control::CatalogEntry::new(&row.module_id, vec![], vec![]);
                module.capabilities = Some(subc_protocol::manifest::CapabilityDeclarations {
                    provides: vec![subc_protocol::manifest::DOCTOR_CAPABILITY.into()],
                    requires: Vec::new(),
                    must_never_reach: Vec::new(),
                });
                module
            })
            .collect();
        while let Ok(Some(frame)) = read_frame(&mut stream).await {
            let request: Request = serde_json::from_slice(&frame.body).unwrap();
            events.calls.lock().unwrap().push(request.clone());
            let reply = match request {
                Request::ServerDescribe {} => Response::ServerDescribe {
                    protocol_ver: PROTOCOL_VERSION,
                    subc_ops: vec![],
                    capabilities: vec![],
                    connected_clients: 1,
                    counters: None,
                    build_git_sha: None,
                    build_lock_digest: None,
                    capability_requirements: vec![],
                    machine_id: None,
                    config_path: None,
                    pid: None,
                    uptime_ms: None,
                    disk: None,
                },
                Request::SupervisorList {} => Response::SupervisorList {
                    generation: 1,
                    modules: entry.iter().cloned().collect(),
                    daemon: None,
                    agent_commands: None,
                },
                Request::SupervisorHealth {} => Response::SupervisorHealth {
                    generation: 1,
                    modules: vec![],
                },
                Request::CatalogList { module_id: None } => Response::CatalogList {
                    generation: 1,
                    modules: catalog.clone(),
                    subc_ops: vec![],
                },
                Request::SupervisorTerminals { module_id } => Response::SupervisorTerminals {
                    module_id,
                    terminals: TerminalHistory {
                        daemon_started_at_ms: 0,
                        entries: vec![],
                        dropped: 0,
                        journal_skipped_lines: 0,
                        journal_read_errors: 0,
                        journal_write_failures: 0,
                    },
                },
                Request::SupervisorStderrTail { module_id, .. } => Response::SupervisorStderrTail {
                    module_id,
                    tail: StderrTail {
                        capture: StderrCaptureState::Captured,
                        entries: vec![],
                        dropped_lines: 0,
                    },
                },
                Request::SupervisorSetEnabled { module_id, enabled } => {
                    let row = entry.as_mut().expect("daemon has a module to stop");
                    assert_eq!(row.module_id, module_id);
                    assert_ne!(row.enabled, enabled);
                    if enabled && matches!(start_reply, StartReply::Unanswered) {
                        std::future::pending::<()>().await;
                    }
                    if !enabled && events.hold_stop.load(std::sync::atomic::Ordering::Relaxed) {
                        events.stop_ack.notified().await;
                    }
                    row.enabled = enabled;
                    row.live = enabled;
                    row.state = if enabled { "running" } else { "disabled" }.into();
                    Response::SupervisorAck {
                        module_id,
                        applied: true,
                    }
                }
                other => panic!("unexpected doctor RPC: {other:?}"),
            };
            let reply = Frame::build_with_version(
                frame.header.ver,
                FrameType::Response,
                frame.header.flags,
                0,
                0,
                frame.header.corr,
                serde_json::to_vec(&reply).unwrap(),
            )
            .unwrap();
            write_frame(&mut stream, &reply).await.unwrap();
        }
    }

    fn enabled_calls(&self) -> Vec<bool> {
        use subc_control::ClientControlRequest::SupervisorSetEnabled;

        self.events
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter_map(|call| match call {
                SupervisorSetEnabled { enabled, .. } => Some(*enabled),
                _ => None,
            })
            .collect()
    }
}

fn supervisor_row(id: &str, state: &str, live: bool) -> subc_control::SupervisorEntry {
    subc_control::SupervisorEntry::new(
        id,
        state,
        true,
        live,
        subc_control::SupervisorHealthStatus::Unknown,
    )
    .with_drain_timeout_ms(Some(200))
}

fn doctor_stream_frames(stdout: &[u8]) -> Vec<Value> {
    assert!(stdout.ends_with(b"\n"));
    assert!(!stdout.contains(&b'\r'));
    let lines: Vec<Value> = text(stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {line}")))
        .collect();
    for (index, event) in lines.iter().enumerate() {
        assert_eq!(event["schema"], "ck.doctor.event/v1");
        assert_eq!(event["seq"], index + 1);
    }
    assert_eq!(lines.first().unwrap()["type"], "start");
    assert_eq!(lines.last().unwrap()["type"], "end");
    lines
}

fn doctor_stream_refusal(output: Output, code: &str, mode: Option<&str>) {
    assert_eq!(output.status.code(), Some(2), "{}", text(&output.stderr));
    let events = doctor_stream_frames(&output.stdout);
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(events[0]["mode"], json!(mode));
    assert_eq!(events[1]["type"], "error");
    assert_eq!(events[1]["code"], code);
    assert!(!events[1]["sentence"].as_str().unwrap().is_empty());
    assert_eq!(events[2]["exit_code"], 2);
}

#[test]
fn doctor_stream_every_usage_refusal_has_a_handshake() {
    let rig = Rig::new();
    let digest = format!("sha256:{}", "a".repeat(64));
    let only = format!("vault/check.failed@{digest}");
    let duplicate = format!("{only},{only}");
    for args in [
        vec!["doctor", "--full", "--json", "--stream"],
        vec!["doctor", "--report", "--json", "--stream"],
        vec!["--subc", "missing", "doctor", "--json", "--stream"],
        vec!["doctor", "--stream", "--json", "--subc", "missing"],
        vec!["--verbose", "doctor", "--json", "--stream"],
        vec!["doctor", "--json", "--stream", "--forget"],
        vec!["--stream", "doctor", "--json", "--unknown"],
        vec!["doctor", "--json", "--stream", "--only", &only],
    ] {
        doctor_stream_refusal(rig.output(&args), "usage", Some("check"));
    }
    for bad_only in ["vault/check.failed@bad-digest", &duplicate] {
        doctor_stream_refusal(
            rig.output(&["doctor", "--fix", "--json", "--stream", "--only", bad_only]),
            "usage",
            Some("fix"),
        );
    }
    doctor_stream_refusal(
        rig.output(&[
            "doctor",
            "--fix",
            "--json",
            "--stream",
            "--only",
            &only,
            "--parent-window",
            "0xff",
        ]),
        "usage",
        Some("fix"),
    );
    doctor_stream_refusal(
        rig.output(&["doctor", "--issue", "--json", "--stream", "--submit"]),
        "usage",
        Some("issue"),
    );
    let mut fix = rig.command(&["doctor", "--fix", "--json", "--stream", "--only", &only]);
    fix.env("SUBC_CONNECTION_FILE", "override");
    doctor_stream_refusal(fix.output().unwrap(), "usage", Some("fix"));
    let agent = ["doctor", "--agent", "--stream"];
    doctor_stream_refusal(rig.output(&agent), "usage", Some("agent"));
    doctor_stream_refusal(
        rig.command(&agent)
            .env("SUBC_CONNECTION_FILE", "override")
            .output()
            .unwrap(),
        "usage",
        Some("agent"),
    );
    let ckni = rig
        .root
        .join(format!("bin/ckni{}", std::env::consts::EXE_SUFFIX));
    fs::hard_link(CK, &ckni)
        .or_else(|_| fs::copy(CK, &ckni).map(|_| ()))
        .unwrap();
    doctor_stream_refusal(
        rig.command_as(&ckni, &agent).output().unwrap(),
        "usage",
        Some("agent"),
    );

    let forced = rig.output(&[
        "doctor", "--fix", "--json", "--stream", "--only", &only, "--force",
    ]);
    assert_eq!(forced.status.code(), Some(2));
    let frames = doctor_stream_frames(&forced.stdout);
    assert_eq!(frames.len(), 3, "{frames:?}");
    assert_eq!(frames[0]["mode"], "fix");
    assert_eq!(frames[1]["type"], "fix_skipped");
    assert_eq!(frames[1]["reason"], "gone");
    assert_eq!(frames[2]["exit_code"], 2);
    let legacy = rig.output(&["doctor", "--fix", "--json", "--force"]);
    assert_eq!(legacy.status.code(), Some(2));
    assert!(legacy.stdout.is_empty());
}

#[test]
fn doctor_stream_reads_group_start_before_helper_release() {
    use std::{
        io::{BufRead, BufReader},
        process::Stdio,
        sync::mpsc,
    };

    let mut rig = Rig::new();
    rig.program("aaa", json!({"check":"clean"}));
    let held = rig.program("claustrum", json!({"wait_stage":"check"}));
    fs::write(
        rig.root.join("failure.json"),
        br#"{"schema":"ck.doctor.from/v1","module":"claustrum","code":"private-code","at_ms":0}"#,
    )
    .unwrap();
    let mut child = rig
        .command(&["doctor", "--json", "--stream", "--from", "failure.json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (send, recv) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if send.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let release = rig.stage(&held, "check.release");
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut lines = Vec::new();
    let first = loop {
        match recv.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(line) => {
                let event: Value = serde_json::from_str(&line).unwrap();
                let admitted = event["type"] == "group_start"
                    && event["group"].as_str().unwrap().starts_with("module:");
                lines.push(line);
                if admitted {
                    break Some(event);
                }
            }
            Err(_) => break None,
        }
    };
    let completed_before_release = rig.stage(&held, "check.finished").exists();
    // Also unblock the helper on a timeout so a failing test cannot strand it.
    fs::write(release, b"release").unwrap();
    let first = first.expect("timed out reading a module group_start before releasing the helper");
    assert_eq!(
        first["group"], "module:claustrum",
        "--from changes scheduler admission, not just the drawing order"
    );
    assert!(
        !completed_before_release,
        "the held helper completed without release"
    );
    lines.extend(recv);
    reader.join().unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(1));
    let frames = doctor_stream_frames(format!("{}\n", lines.join("\n")).as_bytes());
    assert_eq!(
        frames[0]["groups"][3],
        json!({"id":"module:claustrum","title":"Credential Vault"})
    );
    assert_eq!(frames[0]["from"], json!({"module":"claustrum"}));
    assert_eq!(frames.last().unwrap()["exit_code"], status.code().unwrap());
    assert_eq!(
        frames.last().unwrap()["from"],
        json!({"module":"claustrum","explained":true})
    );
    let findings: Vec<_> = frames
        .iter()
        .filter(|event| event["type"] == "finding")
        .collect();
    assert!(findings
        .iter()
        .any(|event| event["group"] == "daemon" && event["finding"]["severity"] == "error"));
    assert!(findings.iter().any(|event| event["group"] == "modules"
        && event["finding"]["id"] == "module.daemon_unavailable"));
    assert!(findings
        .iter()
        .any(|event| event["group"] == "module:claustrum"
            && event["finding"]["sentence"]
                == "Credential Vault: The fixture state needs repair."
            && event["finding"]["explains_from"] == true));
    assert!(findings
        .iter()
        .all(|event| event["finding"].get("evidence").is_none()));
    assert!(frames.iter().any(|event| event["type"] == "group_end"
        && event["group"] == "module:claustrum"
        && event["outcome"] == "checked"));
    assert!(!lines.iter().any(|line| line.contains("private-code")));
}

#[test]
fn doctor_stream_from_checks_bounds_schema_and_file_type() {
    let rig = Rig::new();
    let _daemon = WireDaemon::start(&rig, None, StartReply::Ack);
    let valid =
        br#"{"schema":"ck.doctor.from/v1","module":"unknown-module","code":"sentinel","at_ms":0}"#;
    let file = rig.root.join("failure.json");
    let open = |path: &str| rig.output(&["doctor", "--json", "--stream", "--from", path]);
    let mut at_limit = valid.to_vec();
    at_limit.resize(16 * 1024, b' ');
    fs::write(&file, &at_limit).unwrap();
    let accepted = open("failure.json");
    let frames = doctor_stream_frames(&accepted.stdout);
    assert_eq!(frames[0]["from"], json!({"module":"unknown-module"}));
    assert_eq!(
        frames.last().unwrap()["from"],
        json!({"module":"unknown-module","explained":false})
    );
    at_limit.push(b' ');
    fs::write(&file, at_limit).unwrap();
    doctor_stream_refusal(open("failure.json"), "from_refused", Some("check"));

    for malformed in [
        r#"{"schema":"ck.doctor.from/v1","module":"m","code":"x","at_ms":0,"unknown":1}"#,
        r#"{"schema":"ck.doctor.from/v1","module":"m","code":"x","at_ms":0,"message":null,"message":null}"#,
        r#"{"schema":"ck.doctor.from/v1","module":"m","code":"x","at_ms":0,"module":"m"}"#,
        r#"{"schema":"ck.doctor.from/v1","module":"m","code":"x","at_ms":0} true"#,
        r#"{"schema":"ck.doctor.from/v1","module":"m","at_ms":0}"#,
        r#"{"schema":"ck.doctor.from/v1","module":"m","code":"x"}"#,
        r#"{"schema":"ck.doctor.from/v1","code":"x","at_ms":0}"#,
        r#"{"schema":"ck.doctor.from/v2","module":"m","code":"x","at_ms":0}"#,
        r#"{"schema":"ck.doctor.from/v1","module":"a/b","code":"x","at_ms":0}"#,
        r#"["ck.doctor.from/v1","m",null,"x",null,null,0,null]"#,
    ] {
        fs::write(&file, malformed).unwrap();
        doctor_stream_refusal(open("failure.json"), "from_refused", Some("check"));
    }
    fs::write(&file, valid).unwrap();
    let link = rig.root.join("link.json");
    #[cfg(unix)]
    symlink(&file, &link).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(&file, &link).unwrap();
    doctor_stream_refusal(open("link.json"), "from_refused", Some("check"));
    doctor_stream_refusal(open("data"), "from_refused", Some("check"));
    #[cfg(unix)]
    {
        use std::process::Stdio;
        let fifo = rig.root.join("fifo");
        assert!(Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let mut child = rig
            .command(&["doctor", "--json", "--stream", "--from", "fifo"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("doctor blocked opening a FIFO");
            }
            thread::sleep(Duration::from_millis(10));
        }
        doctor_stream_refusal(
            child.wait_with_output().unwrap(),
            "from_refused",
            Some("check"),
        );
    }
}

#[test]
fn doctor_stream_override_has_no_module_groups_and_marks_the_unreachable_daemon() {
    let mut rig = Rig::new();
    let program = rig.program("claustrum", json!({}));
    let path = rig.root.join("failure.json");
    let trace = |code, message| {
        fs::write(&path, json!({"schema":"ck.doctor.from/v1", "module":"claustrum", "code":code, "message":message,"at_ms":0}).to_string()).unwrap();
        let output = rig
            .command(&["doctor", "--json", "--stream", "--from", "failure.json"])
            .env("SUBC_CONNECTION_FILE", rig.root.join("missing-connection"))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let trace = doctor_stream_frames(&output.stdout);
        assert_eq!(trace[0]["groups"].as_array().unwrap().len(), 6);
        assert_eq!(trace.last().unwrap()["exit_code"], 1);
        assert_eq!(trace.last().unwrap()["from"]["explained"], true);
        assert!(trace.iter().any(|line| line["group"] == "modules"
            && line["finding"]["id"] == "module_program.connection_override"));
        let related: Vec<_> = trace
            .into_iter()
            .filter(|line| line["finding"]["explains_from"] == true)
            .map(|line| line["finding"]["key"].clone())
            .collect();
        assert_eq!(related, vec![json!("ck/daemon.unreachable")]);
        related
    };
    assert_eq!(trace("one", "first"), trace("two", "second"));
    assert!(!rig.stage(&program, "check.started").exists());
}

#[test]
#[cfg(target_os = "linux")]
fn doctor_stream_groups_summaries_and_duplicate_keys_in_a_successful_check() {
    let mut rig = Rig::new();
    rig.seed_install();
    let program = rig.program(
        "claustrum",
        json!({"finding":"module.starting", "severity":"info"}),
    );
    rig.program("other", json!({"risky":true,"needs_stop":true}));
    rig.program("usage", json!({"check":"usage_exit_one"}));
    rig.entries
        .insert("skip".into(), json!({"program":program,"protocol":"none"}));
    let _daemon = WireDaemon::start(
        &rig,
        Some(supervisor_row("claustrum", "starting", true)),
        StartReply::Ack,
    );
    let output = rig.output(&["doctor", "--json", "--stream", "--evidence"]);
    let events = doctor_stream_frames(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{events:?}");
    let groups: Vec<_> = events[0]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|group| group["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        groups,
        [
            "install",
            "service",
            "daemon",
            "disk",
            "update",
            "modules",
            "module:claustrum",
            "module:other",
            "module:skip",
            "module:usage"
        ]
    );
    let mut open = std::collections::BTreeSet::new();
    for event in &events[1..events.len() - 1] {
        let group = event["group"].as_str().unwrap();
        assert!(groups.contains(&group));
        match event["type"].as_str().unwrap() {
            "group_start" => assert!(open.insert(group)),
            "group_end" => assert!(open.remove(group)),
            "finding" | "summary" => assert!(open.contains(group)),
            kind => panic!("unexpected event {kind}"),
        }
    }
    assert!(open.is_empty());
    let findings: Vec<_> = events
        .iter()
        .filter_map(|event| event.get("finding"))
        .collect();
    let repeated: Vec<_> = findings
        .iter()
        .copied()
        .filter(|row| row["owner"] == "claustrum" && row["id"] == "module.starting")
        .collect();
    assert_eq!(repeated.len(), 2);
    assert_eq!(repeated[0]["key"], "claustrum/module.starting");
    assert_eq!(repeated[0]["sentence"], "Credential Vault is starting.");
    assert_eq!(repeated[1]["key"], "claustrum/module.starting~2");
    assert!(repeated.iter().all(|row| row["fix"].is_null()));
    assert!(findings
        .iter()
        .filter(|row| row["owner"] == "ck")
        .all(|row| row["fix"].is_null()));
    let other = findings.iter().find(|row| row["owner"] == "other").unwrap();
    assert_eq!(other["severity"], "warning");
    assert_eq!(other["section"], "attention");
    assert_eq!(other["sentence"], "other: The fixture state needs repair.");
    assert_eq!(
        other["next"],
        json!([{"label":"Run","command":"ck doctor --fix"}])
    );
    assert_eq!(other["fix"]["class"], "risky");
    assert_eq!(other["fix"]["needs_stop"], true);
    assert_eq!(
        other["fix"]["steps"],
        json!(["Reset the fixture state.", "Verify the fixture state."])
    );
    assert_eq!(
        other["fix"]["digest"]
            .as_str()
            .unwrap()
            .strip_prefix("sha256:")
            .unwrap()
            .len(),
        64
    );
    assert!(other.get("evidence").is_some());
    for (group, sentence) in [
        ("daemon", "CortexKit service running"),
        ("modules", "0 modules running"),
        ("module:claustrum", "Credential Vault checked: 1 note"),
    ] {
        assert!(events.iter().any(|event| event["type"] == "summary"
            && event["group"] == group
            && event["sentence"] == sentence));
    }
    assert_eq!(events.last().unwrap()["exit_code"], 0);
    assert_eq!(events.last().unwrap()["ok"], true);
    assert_eq!(
        events.last().unwrap()["counts"],
        json!({
            "attention":findings.iter().filter(|row| row["section"] == "attention").count(),
            "fine":findings.iter().filter(|row| row["section"] == "fine").count(),
            "no_checks":2,
        })
    );
}

#[test]
fn doctor_plain_distinguishes_declared_failure_from_usage_and_shows_verbose_notes() {
    let mut rig = Rig::new();
    for (id, check) in [
        ("declared", "usage_exit_one"),
        ("usage-one", "usage_exit_one"),
        ("usage-sixty-four", "usage_exit_sixty_four"),
    ] {
        rig.program(id, json!({"check": check}));
    }
    rig.program("notes", json!({"severity": "info"}));
    let _daemon = WireDaemon::start(
        &rig,
        Some(supervisor_row("declared", "running", true)),
        StartReply::Ack,
    );
    let output = rig.output(&["doctor"]);
    let stdout = text(&output.stdout);
    assert!(
        stdout.starts_with("ck doctor · this computer · "),
        "{stdout}"
    );
    assert!(
        stdout.contains("  ! declared's check exited without a report.\n"),
        "{stdout}"
    );
    assert!(stdout.contains("\n  1 module running\n"), "{stdout}");
    assert!(
        stdout.contains("\nNo checks yet: usage-one, usage-sixty-four\n"),
        "{stdout}"
    );
    // One line counts every note; the list per module comes with --verbose.
    assert!(!stdout.contains("notes checked:"), "{stdout}");
    let all_notes = note_count(&stdout);
    assert!(
        !stdout.contains("The fixture state needs repair."),
        "{stdout}"
    );
    // How the app would be verified is for whoever asks for every detail.
    assert!(!stdout.contains("Alfonso Desktop ("), "{stdout}");

    let verbose = rig.output(&["doctor", "--verbose"]);
    assert_eq!(verbose.status.code(), output.status.code());
    let stdout = text(&verbose.stdout);
    assert_eq!(
        stdout.contains("Alfonso Desktop ("),
        cfg!(any(windows, target_os = "linux")),
        "{stdout}"
    );
    assert!(
        stdout.contains("  notes: The fixture state needs repair.\n"),
        "{stdout}"
    );
    assert!(stdout.contains("\n  notes checked: 1 note\n"), "{stdout}");
    assert_eq!(note_count(&stdout) + 1, all_notes);
    assert!(!stdout.contains("Evidence:"), "{stdout}");
}

/// The number in the report's own line "  2 notes".
fn note_count(report: &str) -> usize {
    report
        .lines()
        .find_map(|line| {
            let (count, word) = line.strip_prefix("  ")?.split_once(' ')?;
            matches!(word, "note" | "notes").then(|| count.parse().ok())?
        })
        .expect("the report counts its notes")
}

#[test]
fn doctor_full_json_reports_the_mode_that_ran_without_stopping() {
    let mut rig = Rig::new();
    let old = rig.program("old", json!({"check": "clean"}));
    let blocked = rig.program(
        "blocked",
        json!({"full": "findings", "finding": "store.in_use"}),
    );
    rig.entries.insert(
        "skipped".into(),
        json!({"program": old, "protocol": "none"}),
    );
    let daemon = WireDaemon::start(
        &rig,
        Some(supervisor_row("blocked", "running", true)),
        StartReply::Ack,
    );
    let (stdout, dialogue) = Tty::start(&rig.command(&["doctor", "--full", "--json"])).finish(1);
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["schema"], "ck.doctor.report/v1");
    assert_eq!(
        report["modules"],
        json!([
            {"id":"blocked","outcome":"findings","findings":1,"detail":null,"mode":"full"},
            {"id":"old","outcome":"clean","findings":0,"detail":"full_not_supported","mode":"quick"},
            {"id":"skipped","outcome":"not_asked","findings":0,"detail":"protocol_none"},
        ])
    );
    assert!(report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["id"] == "store.in_use"));
    assert!(!dialogue.contains(DEEP_STOP_PROMPT), "{dialogue}");
    assert!(daemon.enabled_calls().is_empty());
    assert!(rig.stage(&old, "check.finished").is_file());
    assert!(!rig.stage(&blocked, "check.started").exists());
}

#[test]
fn doctor_full_noninteractive_never_stops() {
    let mut rig = Rig::new();
    rig.program(
        "blocked",
        json!({"full": "findings", "finding": "store.in_use"}),
    );
    let daemon = WireDaemon::start(
        &rig,
        Some(supervisor_row("blocked", "running", true)),
        StartReply::Ack,
    );
    let output = rig.output(&["doctor", "--full"]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output.stderr));
    assert!(text(&output.stdout).contains("blocked: The fixture state needs repair."));
    assert!(!text(&output.stderr).contains(DEEP_STOP_PROMPT));
    assert!(daemon.enabled_calls().is_empty());
}

#[test]
fn doctor_full_runs_one_at_a_time_and_uses_the_check_mode_for_fixes() {
    let mut rig = Rig::new();
    let first = rig.program(
        "a",
        json!({"full": "findings", "wait_stage": "full", "clean_after_fix": true}),
    );
    let later = rig.program("b", json!({"clean_after_fix": true}));
    let quick = rig.output(&["doctor", "--json"]);
    assert_eq!(quick.status.code(), Some(1), "{}", text(&quick.stderr));
    let quick: Value = serde_json::from_slice(&quick.stdout).unwrap();
    assert_eq!(
        quick["modules"],
        json!([
            {"id":"a","outcome":"findings","findings":1,"detail":null},
            {"id":"b","outcome":"findings","findings":1,"detail":null},
        ])
    );
    assert!(rig.stage(&first, "check.finished").is_file());
    assert!(!rig.stage(&first, "full.started").exists());
    fs::remove_file(rig.stage(&later, "check.started")).unwrap();

    let mut tty = Tty::start(&rig.command(&["doctor", "--full", "--fix"]));
    rig.process(&first, "full.started");
    tty.expect("of up to 30 min", 2);
    let dialogue = tty.read_terminal();
    let mut progress = dialogue
        .lines()
        .filter(|line| line.starts_with("Checking a in full, "));
    assert_ne!(progress.next().unwrap(), progress.next().unwrap());
    assert!(!rig.stage(&later, "check.started").exists());
    fs::write(rig.stage(&first, "full.release"), []).unwrap();
    tty.expect(FIX_PROMPT, 1);
    tty.send("y\n");
    tty.expect(FIX_PROMPT, 2);
    tty.send("y\n");
    let (stdout, _) = tty.finish(1);
    assert!(stdout.contains("full checks are not supported"), "{stdout}");
    assert!(rig.stage(&first, "fix-full.finished").is_file());
    assert!(!rig.stage(&first, "fix.started").exists());
    assert!(rig.stage(&later, "fix.finished").is_file());
    assert!(!rig.stage(&later, "fix-full.started").exists());
}

#[test]
fn doctor_full_restores_after_success_and_failure() {
    for retry in ["clean", "crash"] {
        let mut rig = Rig::new();
        let program = rig.program(
            "blocked",
            json!({
                "full": "findings", "finding": "store.in_use", "full_retry": retry,
                "wait_stage": "full-retry",
            }),
        );
        let later = rig.program("later", json!({"full": "clean"}));
        let daemon = WireDaemon::start(
            &rig,
            Some(supervisor_row("blocked", "running", true)),
            StartReply::Ack,
        );
        let mut tty = Tty::start(&rig.command(&["doctor", "--full"]));
        tty.expect(DEEP_STOP_PROMPT, 1);
        assert!(daemon.enabled_calls().is_empty());
        tty.send("y\n");
        let fixture = rig.process(&program, "full-retry.started");
        assert_eq!(daemon.enabled_calls(), [false]);
        fs::write(rig.stage(&program, "full-retry.release"), []).unwrap();
        let (stdout, dialogue) = tty.finish(1);
        assert_eq!(daemon.enabled_calls(), [false, true]);
        assert_eq!(dialogue.matches(DEEP_STOP_PROMPT).count(), 1);
        assert!(
            !stdout.contains("blocked: The fixture state needs repair."),
            "{stdout}"
        );
        assert_eq!(
            stdout.contains("blocked's check exited without a report."),
            retry == "crash",
            "{stdout}"
        );
        assert!(rig.stage(&later, "full.started").exists());
        assert!(!rig.stage(&program, "check.started").exists());
        assert_gone(&fixture);
    }
}

#[test]
fn doctor_full_ctrl_c_cancels_the_stopped_check_and_restarts_promptly() {
    let mut rig = Rig::new();
    let program = rig.program(
        "blocked",
        json!({"full": "findings", "finding": "store.in_use", "full_retry": "sleep"}),
    );
    let later = rig.program("later", json!({"full": "clean"}));
    let daemon = WireDaemon::start(
        &rig,
        Some(supervisor_row("blocked", "running", true)),
        StartReply::Ack,
    );
    let report_path = rig.root.join("report.json");
    let mut tty = Tty::start(&rig.command(&["doctor", "--full", "--report", "report.json"]));
    tty.expect(DEEP_STOP_PROMPT, 1);
    tty.send("y\n");
    let fixture = rig.process(&program, "full-retry.started");
    assert_eq!(daemon.enabled_calls(), [false]);
    #[cfg(unix)]
    assert_eq!(tty.foreground(), Some(tty.pid().as_raw_pid() as u32));

    // The helper sleeps for a minute. The bound allows the runner's two-second
    // TERM-to-KILL grace period, but does not allow waiting for the helper to finish.
    let deadline = Instant::now() + Duration::from_secs(6);
    tty.send("\x03");
    while daemon.enabled_calls() != [false, true] && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let restarted_promptly = daemon.enabled_calls() == [false, true];
    #[cfg(unix)]
    if !restarted_promptly {
        // A build that doesn't cancel the check on Ctrl-C leaves ck running; end the
        // ck process this test started so the failure doesn't leave it behind.
        let _ = kill_process(Pid::from_raw(fixture.pid as i32).unwrap(), Signal::TERM);
    }
    let (stdout, dialogue) = tty.finish(130);
    assert!(
        restarted_promptly,
        "Ctrl-C did not restart the module within 6 s: {dialogue}"
    );
    assert_eq!(daemon.enabled_calls(), [false, true]);
    assert!(dialogue.contains("Cancelling the full check"), "{dialogue}");
    assert!(
        stdout.contains("blocked: full check interrupted."),
        "{stdout}"
    );
    assert_eq!(dialogue.matches(DEEP_STOP_PROMPT).count(), 1);
    let report = document(&report_path);
    assert_eq!(
        report["modules"][0],
        json!({
            "id": "blocked", "outcome": "interrupted", "mode": "full", "findings": 0, "detail": null,
        })
    );
    assert!(!report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["owner"] == "blocked" && row["layer"] == "module_program"));
    assert!(!rig.stage(&later, "full.started").exists());
    assert_gone(&fixture);
}

#[test]
fn doctor_full_decline_keeps_store_in_use() {
    let mut rig = Rig::new();
    let program = rig.program(
        "blocked",
        json!({"full": "findings", "finding": "store.in_use"}),
    );
    let daemon = WireDaemon::start(
        &rig,
        Some(supervisor_row("blocked", "running", true)),
        StartReply::Ack,
    );
    let mut tty = Tty::start(&rig.command(&["doctor", "--full"]));
    tty.expect(DEEP_STOP_PROMPT, 1);
    tty.send("n\n");
    let (stdout, dialogue) = tty.finish(1);
    assert_eq!(dialogue.matches(DEEP_STOP_PROMPT).count(), 1);
    assert!(
        stdout.contains("blocked: The fixture state needs repair."),
        "{stdout}"
    );
    assert!(!rig.stage(&program, "full-retry.started").exists());
    assert!(daemon.enabled_calls().is_empty());
}

#[test]
fn doctor_full_does_not_ask_again_when_rechecking_after_fix() {
    let mut rig = Rig::new();
    let program = rig.program(
        "blocked",
        json!({"full": "findings", "finding": "store.in_use"}),
    );
    let daemon = WireDaemon::start(
        &rig,
        Some(supervisor_row("blocked", "running", true)),
        StartReply::Ack,
    );
    let mut tty = Tty::start(&rig.command(&["doctor", "--full", "--fix"]));
    tty.expect(DEEP_STOP_PROMPT, 1);
    tty.send("n\n");
    tty.expect(FIX_PROMPT, 1);
    tty.send("y\n");
    let (stdout, dialogue) = tty.finish(1);
    assert_eq!(dialogue.matches(DEEP_STOP_PROMPT).count(), 1);
    assert_eq!(dialogue.matches("Checking blocked in full, 0 s").count(), 2);
    assert!(
        stdout.contains("blocked: The fixture state needs repair."),
        "{stdout}"
    );
    assert!(rig.stage(&program, "fix-full.finished").is_file());
    assert!(daemon.enabled_calls().is_empty());
}

#[test]
fn doctor_full_help_names_the_flag_and_limit() {
    let output = Rig::new().output(&["doctor", "--help"]);
    assert!(output.status.success());
    let stdout = text(&output.stdout);
    assert!(stdout.contains("usage:\n  ck doctor [<options>]"));
    assert!(stdout.lines().any(|line| line
        == "  --full           run deep checks one module at a time (up to 30 minutes each)"));
}

#[test]
fn doctor_issue_ignores_a_daemon_only_module_finding() {
    let mut rig = Rig::new();
    let program = rig.program("blocked", json!({"check": "clean"}));
    let _daemon = WireDaemon::start(
        &rig,
        Some(supervisor_row("blocked", "failed", false)),
        StartReply::Ack,
    );
    let api = FakeApi::public();
    let tty = rig.issue_tty(&api);
    let (stdout, dialogue) = tty.finish(1);
    assert!(
        stdout.contains("blocked stopped after a failure."),
        "{stdout}"
    );
    assert!(
        stdout.ends_with("No module findings to file.\n"),
        "{stdout}"
    );
    assert!(!dialogue.contains(TITLE_PROMPT));
    assert!(!rig.stage(&program, "manifest.started").exists());
    api.assert_requests(0);
}

#[test]
fn doctor_sigint_to_ck_or_to_the_foreground_fix_restores_owned_stop() {
    // Windows gives the helper a separate process group and has no terminal
    // foreground group to transfer. Ctrl-C there goes to ck, not the helper.
    let foreground_cases = if cfg!(windows) {
        &[false][..]
    } else {
        &[false, true]
    };
    for &foreground in foreground_cases {
        let mut rig = Rig::new();
        let program = rig.program("stopped", json!({"fix": "sleep", "needs_stop": true}));
        let later = rig.program("z-later", json!({}));
        let daemon = WireDaemon::start(
            &rig,
            Some(supervisor_row("stopped", "running", true)),
            StartReply::Ack,
        );
        let mut tty = Tty::start(&rig.command(&["doctor", "--fix", "--json"]));
        tty.expect(FIX_PROMPT, 1);
        tty.send("y\n");
        let fixture = rig.process(&program, "fix.started");
        assert_eq!(daemon.enabled_calls(), [false]);
        if foreground {
            // The child owns the terminal so its own consent dialogue can work.
            #[cfg(unix)]
            assert_eq!(tty.foreground(), Some(fixture.pid));
            tty.send("\x03");
        } else {
            tty.interrupt();
            tty.expect("Interrupted; waiting for", 1);
            tty.interrupt();
            tty.expect("Interrupted; waiting for", 2);
        }
        let (stdout, dialogue) = tty.finish(130);
        let result: Value = serde_json::from_str(&stdout).unwrap();
        let fix = &result["fix"]["module_fixes"][0];
        assert_eq!(
            fix["result"]["outcome"],
            if foreground { "no_result" } else { "fixed" },
            "{fix}"
        );
        if foreground {
            assert_eq!(fix["result"]["code"], "crashed", "{fix}");
        }
        assert_eq!(fix["restart"], "enabled");
        assert_eq!(
            result["fix"]["module_fixes"][1]["skip_reason"],
            "interrupted"
        );
        assert_eq!(dialogue.matches(FIX_PROMPT).count(), 1);
        assert!(!rig.stage(&later, "fix.started").exists());
        assert_eq!(daemon.enabled_calls(), [false, true]);
        assert_gone(&fixture);
    }
}

#[test]
fn doctor_interrupt_during_stop_skips_fix_and_during_start_overrides_failure() {
    for start_reply in [StartReply::Ack, StartReply::Unanswered] {
        let mut rig = Rig::new();
        let program = rig.program("stopped", json!({"needs_stop": true}));
        let daemon = WireDaemon::start(
            &rig,
            Some(supervisor_row("stopped", "running", true)),
            start_reply,
        );
        let mut command = rig.command(&["doctor", "--fix", "--json"]);
        command.env("CK_TEST_OPERATOR_RESPONSE_BUDGET_MS", "100");
        let mut tty = Tty::start(&command);
        tty.expect(FIX_PROMPT, 1);
        let during_stop = matches!(start_reply, StartReply::Ack);
        if during_stop {
            daemon
                .events
                .hold_stop
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        tty.send("y\n");
        if during_stop {
            until(|| (daemon.enabled_calls() == [false]).then_some(()));
            tty.secondary_interrupt();
            tty.expect("waiting for a module stop or operator approval", 1);
            daemon.events.stop_ack.notify_one();
        } else {
            until(|| (daemon.enabled_calls() == [false, true]).then_some(()));
            tty.secondary_interrupt();
            tty.expect("Interrupted; waiting for", 1);
        }
        let (stdout, _) = tty.finish(SECONDARY_EXIT);
        let result: Value = serde_json::from_str(&stdout).unwrap();
        let fix = &result["fix"]["module_fixes"][0];
        assert_eq!(daemon.enabled_calls(), [false, true]);
        if during_stop {
            assert_eq!(fix["skip_reason"], "interrupted");
            assert_eq!(fix["restart"], "enabled");
            assert!(!rig.stage(&program, "fix.started").exists());
        } else {
            assert_eq!(fix["result"]["outcome"], "fixed");
            assert_eq!(fix["restart"], "failed");
            assert_gone(&rig.process(&program, "fix.finished"));
        }
    }
}

#[test]
fn doctor_interrupt_during_first_pass_does_not_undo_an_offered_update() {
    use ck_ui::time::{Timestamp, UtcOffset};
    use subc_core::window::journal::{Action, Owner, Record, Step};

    let mut rig = Rig::new();
    let program = rig.program("slow", json!({"check_sleep_ms": 1000}));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let time = Timestamp::from_unix_millis(now as i64).civil(UtcOffset::UTC);
    let id = format!(
        "{:04}{:02}{:02}-{}-1234",
        time.year,
        time.month,
        time.day,
        time.hms().replace(':', "")
    );
    let root = fs::canonicalize(rig.root.join("data/cortexkit")).unwrap();
    let directory = root.join("windows").join(&id);
    fs::create_dir_all(&directory).unwrap();
    let journal = directory.join("journal");
    {
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(unix)]
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&journal)
            .unwrap();
        #[cfg(windows)]
        let mut file = subc_os::windows_acl::create_private_file(&journal).unwrap();
        let begin = Record::Begin {
            version: 1,
            id: id.clone(),
            began_ms: now,
            unprotected: true,
            note: None,
        };
        // Preserve the platform's boot identity, but represent a process that
        // no longer owns the window because its start time does not match.
        let mut owner = Owner::current().unwrap();
        owner.start_time = if owner.start_time == 1 { 2 } else { 1 };
        let step = Record::Step {
            step: Box::new(Step {
                target: root.join("test-fixture"),
                action: Action::File {
                    before: None,
                    after: Some("0".repeat(64)),
                    mode: None,
                },
                owner,
                module: None,
                role: None,
                config_generation: None,
            }),
        };
        for record in [begin, step] {
            writeln!(file, "{}", serde_json::to_string(&record).unwrap()).unwrap();
        }
    }
    let before = fs::read(&journal).unwrap();
    let mut tty = Tty::start(&rig.command(&["doctor", "--fix", "--json"]));
    let fixture = rig.process(&program, "check.started");
    tty.secondary_interrupt();
    tty.expect("waiting for a module check", 1);
    let (stdout, dialogue) = tty.finish(SECONDARY_EXIT);
    let result: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(result["offer"]["window_id"], id, "{result}");
    assert_eq!(result["offer"]["command"], "ck upgrade --undo");
    assert_eq!(result["fix"]["skipped"], "interrupted", "{result}");
    assert_eq!(
        result["fix"]["module_fixes"][0]["skip_reason"],
        "interrupted"
    );
    assert!(!dialogue.contains(FIX_PROMPT));
    assert_eq!(fs::read(&journal).unwrap(), before);
    assert_gone(&fixture);
}

fn sorted_doctor_ids(document: &Value) -> Vec<String> {
    let mut ids: Vec<String> = document["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    ids
}

fn run_with_open_stdin(command: &mut Command) -> Output {
    let mut child = command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let held_stdin = child.stdin.take().unwrap();
    let output = child.wait_with_output().unwrap();
    drop(held_stdin);
    output
}

fn expected_local_day_time(ms: u64, offset_secs: i32) -> String {
    use chrono::Offset as _;
    let time = chrono::DateTime::from_timestamp_millis(ms as i64).unwrap();
    // Windows programs take the zone from the system and ignore `TZ`.
    let offset = if cfg!(windows) && offset_secs != 0 {
        time.with_timezone(&chrono::Local).offset().fix()
    } else {
        chrono::FixedOffset::east_opt(offset_secs).unwrap()
    };
    time.with_timezone(&offset)
        .format("%A, %-d %B, %H:%M")
        .to_string()
}

fn process_gone(pid: u32) -> bool {
    matches!(observed_start_time(pid), Ok(None))
}

#[test]
fn doctor_account_deletion_pending_is_first_in_plain_json_and_stream() {
    let rig = Rig::new();
    // Baseline without ck-account installed.
    let baseline_json = rig.output(&["doctor", "--json"]);
    assert!(
        baseline_json.stderr.is_empty(),
        "{}",
        text(&baseline_json.stderr)
    );
    let baseline_doc: Value = serde_json::from_slice(&baseline_json.stdout).unwrap();
    assert!(!sorted_doctor_ids(&baseline_doc).contains(&"account.deletion_pending".into()));
    assert!(baseline_doc["findings"].as_array().unwrap().len() > 1);
    let baseline_stream = rig.output(&["doctor", "--json", "--stream"]);
    let baseline_end = doctor_stream_frames(&baseline_stream.stdout).pop().unwrap();
    assert_eq!(baseline_end["type"], "end");

    let ms = 1_800_172_800_000_u64;
    // `TZ=UTC-6` is POSIX time zone notation for UTC+06:00.
    let expected_when = expected_local_day_time(ms, 6 * 3600);
    let utc_when = expected_local_day_time(ms, 0);
    assert!(cfg!(windows) || expected_when != utc_when);

    let pending_stdout =
        json!({"deletion": {"state": "pending", "execute_after_ms": ms}}).to_string();
    let dir = rig.install_account("account-pending", &json!({"stdout": pending_stdout}));
    let mut json_command = rig.account_command(&["doctor", "--json"], &dir);
    let output = run_with_open_stdin(&mut json_command);

    assert!(output.stderr.is_empty(), "stderr: {}", text(&output.stderr));
    assert_eq!(
        String::from_utf8(fs::read(dir.join("args")).unwrap()).unwrap(),
        "status\n--json\n"
    );
    assert_eq!(fs::read_to_string(dir.join("stdin")).unwrap(), "eof");
    // Like `ck`'s own hand-over, other env stays inherited but not its confirm agent.
    assert_eq!(fs::read_to_string(dir.join("confirm-env")).unwrap(), "");
    assert_eq!(
        fs::read_to_string(dir.join("marker-env")).unwrap(),
        "inherited-marker"
    );

    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    let findings = document["findings"].as_array().unwrap();
    assert_eq!(findings[0]["id"], "account.deletion_pending", "{document}");
    assert_eq!(findings[0]["severity"], "warning");
    assert_eq!(findings[0]["layer"], "service");
    assert_eq!(findings[0]["owner"], "ck");
    assert_eq!(findings[0]["evidence"]["execute_after_ms"], json!(ms));
    assert_eq!(
        findings[0]["evidence"]["command"],
        json!("ck account delete --cancel")
    );
    assert_eq!(
        findings[0]["summary"],
        json!(format!("Your CortexKit account will be deleted, not before {expected_when}. To keep it: `ck account delete --cancel`"))
    );
    assert!(findings[0]["summary"]
        .as_str()
        .unwrap()
        .contains(&expected_when));
    assert!(
        expected_when == utc_when || !findings[0]["summary"].as_str().unwrap().contains(&utc_when)
    );
    // Warning severity counts as attention without adding an error to `ok` or exit.
    assert_eq!(document["ok"], baseline_doc["ok"]);
    assert_eq!(output.status.code(), baseline_json.status.code());

    // Plain output: first finding line, local day and time, command without full stop or backticks.
    let plain = rig.account_command(&["doctor"], &dir).output().unwrap();
    let plain_text = text(&plain.stdout);
    assert!(!plain_text.contains("PRIVATE_ACCOUNT_STDERR_SENTINEL"));
    let plain_line = format!(
        "  ! Your CortexKit account will be deleted, not before {expected_when}.\n      To keep it: ck account delete --cancel\n"
    );
    assert!(plain_text.contains(&plain_line), "{plain_text}");
    assert!(!plain_text.contains("--cancel."), "{plain_text}");
    let attention_pos = plain_text.find("need attention").unwrap();
    let bang_pos = plain_text.find("  ! ").unwrap();
    assert!(attention_pos < bang_pos);
    assert_eq!(
        &plain_text[bang_pos..bang_pos + plain_line.len()],
        plain_line,
        "{plain_text}"
    );
    assert_eq!(plain.status.code(), baseline_json.status.code());

    // Stream: emitted through the normal finding events in its layer's group.
    let stream = rig
        .account_command(&["doctor", "--json", "--stream"], &dir)
        .output()
        .unwrap();
    let frames = doctor_stream_frames(&stream.stdout);
    let matches: Vec<_> = frames
        .iter()
        .filter(|frame| {
            frame["type"] == "finding" && frame["finding"]["id"] == "account.deletion_pending"
        })
        .collect();
    assert_eq!(matches.len(), 1, "{frames:?}");
    let row = &matches[0]["finding"];
    assert_eq!(matches[0]["group"], "service");
    assert_eq!(row["section"], "attention");
    assert_eq!(row["severity"], "warning");
    assert_eq!(
        row["sentence"],
        json!(format!(
            "Your CortexKit account will be deleted, not before {expected_when}."
        ))
    );
    assert_eq!(
        row["next"],
        json!([{"label": "To keep it", "command": "ck account delete --cancel"}])
    );
    let end = frames.last().unwrap();
    assert_eq!(
        end["counts"]["attention"].as_u64().unwrap(),
        baseline_end["counts"]["attention"].as_u64().unwrap() + 1
    );
    assert_eq!(end["ok"], baseline_end["ok"]);
    assert_eq!(stream.status.code(), baseline_stream.status.code());
}

#[test]
fn doctor_account_deletion_quiet_cases_add_nothing_and_keep_exit_and_stderr() {
    let rig = Rig::new();
    let baseline = rig.output(&["doctor", "--json"]);
    let baseline_doc: Value = serde_json::from_slice(&baseline.stdout).unwrap();
    let baseline_ids = sorted_doctor_ids(&baseline_doc);

    let ms = 1_800_172_800_000_u64;
    let pending_json =
        json!({"deletion": {"state": "pending", "execute_after_ms": ms}}).to_string();
    let cases = [
        ("null", json!({"stdout": "{\"deletion\":null}"})),
        ("missing-deletion", json!({"stdout": "{}"})),
        (
            "cancelled-state",
            json!({"stdout": json!({"deletion": {"state": "cancelled", "execute_after_ms": ms}}).to_string()}),
        ),
        (
            "unknown-state",
            json!({"stdout": json!({"deletion": {"state": "future_state", "execute_after_ms": ms}}).to_string()}),
        ),
        (
            "wrong-case-state",
            json!({"stdout": json!({"deletion": {"state": "Pending", "execute_after_ms": ms}}).to_string()}),
        ),
        (
            "missing-ms",
            json!({"stdout": "{\"deletion\":{\"state\":\"pending\"}}"}),
        ),
        (
            "string-ms",
            json!({"stdout": "{\"deletion\":{\"state\":\"pending\",\"execute_after_ms\":\"1800172800000\"}}"}),
        ),
        (
            "negative-ms",
            json!({"stdout": "{\"deletion\":{\"state\":\"pending\",\"execute_after_ms\":-5}}"}),
        ),
        (
            "object-deletion-bad-type",
            json!({"stdout": "{\"deletion\":[1,2]}"}),
        ),
        ("garbage", json!({"stdout": "not json at all"})),
        ("empty", json!({"stdout": ""})),
        ("non-utf8", json!({"stdout_hex": "fffffe00"})),
        ("exit-1-garbage", json!({"stdout": "refused", "exit": 1})),
        (
            "exit-1-pending",
            json!({"stdout": pending_json.as_str(), "exit": 1}),
        ),
        (
            "exit-2-pending",
            json!({"stdout": pending_json.as_str(), "exit": 2}),
        ),
    ];

    for (index, (name, scenario)) in cases.into_iter().enumerate() {
        let dir = rig.install_account(&format!("account-quiet-{index}"), &scenario);
        let output = rig
            .account_command(&["doctor", "--json"], &dir)
            .output()
            .unwrap();
        let document: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("{name}: {error}: {}", text(&output.stdout)));
        assert_eq!(
            sorted_doctor_ids(&document),
            baseline_ids,
            "{name}: findings changed: {document}"
        );
        assert_eq!(document["ok"], baseline_doc["ok"], "{name}");
        assert_eq!(output.status.code(), baseline.status.code(), "{name}");
        assert!(
            output.stderr.is_empty(),
            "{name}: stderr {}",
            text(&output.stderr)
        );
        assert!(!text(&output.stdout).contains("PRIVATE_ACCOUNT_STDERR_SENTINEL"));
        // Prove the fake really ran with `status --json` and produced this case.
        assert!(
            dir.join("pid").exists(),
            "{name}: fake ck-account never ran"
        );
        assert_eq!(
            fs::read_to_string(dir.join("args")).unwrap(),
            "status\n--json\n"
        );
    }
}

#[test]
fn doctor_account_deletion_missing_program_and_path_only_are_quiet() {
    let rig = Rig::new();
    let baseline = rig.output(&["doctor", "--json"]);
    let baseline_doc: Value = serde_json::from_slice(&baseline.stdout).unwrap();
    let baseline_ids = sorted_doctor_ids(&baseline_doc);

    // 1. No ck-account anywhere.
    let missing = rig.output(&["doctor", "--json"]);
    assert_eq!(missing.status.code(), baseline.status.code());
    assert!(missing.stderr.is_empty(), "{}", text(&missing.stderr));
    let missing_doc: Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert_eq!(sorted_doctor_ids(&missing_doc), baseline_ids);

    // 2. A `ck-account` on PATH only (Rig sets PATH to root/bin) is never started.
    let ms = 1_800_172_800_000_u64;
    let path_bin = rig
        .root
        .join("bin")
        .join(format!("ck-account{}", std::env::consts::EXE_SUFFIX));
    rig.link_fixture(&path_bin);
    let marker_dir = rig.account_scenario(
        "account-on-path-marker",
        &json!({"stdout": json!({"deletion": {"state": "pending", "execute_after_ms": ms}}).to_string()}),
    );
    let path_only = rig
        .account_command(&["doctor", "--json"], &marker_dir)
        .output()
        .unwrap();
    assert_eq!(path_only.status.code(), baseline.status.code());
    assert!(path_only.stderr.is_empty(), "{}", text(&path_only.stderr));
    let path_doc: Value = serde_json::from_slice(&path_only.stdout).unwrap();
    assert_eq!(sorted_doctor_ids(&path_doc), baseline_ids);
    assert!(
        !marker_dir.join("pid").exists(),
        "ck-account from PATH was started!"
    );
}

#[test]
fn doctor_account_deletion_hung_program_is_killed_and_doctor_finishes_in_time() {
    let rig = Rig::new();
    let baseline = rig.output(&["doctor", "--json"]);
    let baseline_doc: Value = serde_json::from_slice(&baseline.stdout).unwrap();
    let baseline_ids = sorted_doctor_ids(&baseline_doc);

    let ms = 1_800_172_800_000_u64;
    // Sleeps for 60 seconds: a working 4-second deadline must end it long before.
    let dir = rig.install_account(
        "account-hung",
        &json!({
            "sleep_ms": 60_000,
            "stdout": json!({"deletion": {"state": "pending", "execute_after_ms": ms}}).to_string(),
        }),
    );
    let mut command = rig.account_command(&["doctor", "--json"], &dir);
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let exit = loop {
        match child.try_wait().unwrap() {
            Some(status) => break status,
            None if start.elapsed() < Duration::from_secs(12) => {
                thread::sleep(Duration::from_millis(25));
            }
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("ck doctor did not finish within 12s with a hung ck-account");
            }
        }
    };
    let elapsed = start.elapsed();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status, exit);
    assert!(
        elapsed < Duration::from_secs(7),
        "ck doctor took {elapsed:?} instead of finishing within its 4s check budget"
    );
    assert!(output.stderr.is_empty(), "stderr: {}", text(&output.stderr));

    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(sorted_doctor_ids(&document), baseline_ids, "{document}");
    assert_eq!(document["ok"], baseline_doc["ok"]);
    assert_eq!(output.status.code(), baseline.status.code());

    let pid: u32 = fs::read_to_string(dir.join("pid"))
        .expect("hung ck-account started and wrote its pid")
        .trim()
        .parse()
        .unwrap();
    let gone_deadline = Instant::now() + Duration::from_secs(3);
    while !process_gone(pid) {
        assert!(
            Instant::now() < gone_deadline,
            "hung ck-account process {pid} is still alive or unreaped"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !dir.join("after-sleep").exists(),
        "hung ck-account finished sleeping instead of being killed"
    );
}

#[test]
fn doctor_account_deletion_never_appears_in_problem_reports_or_titles() {
    let mut rig = Rig::new();
    rig.program("alpha", json!({}));
    let ms = 1_800_172_800_000_u64;
    let pending_json =
        json!({"deletion": {"state": "pending", "execute_after_ms": ms}}).to_string();
    let dir = rig.install_account("account-for-reports", &json!({"stdout": pending_json}));
    let markers = [
        "account.deletion_pending",
        "will be deleted",
        "ck account delete --cancel",
        "To keep it",
    ];

    // Non-vacuous guard: this setup does produce the finding in live doctor JSON.
    let live = rig
        .account_command(&["doctor", "--json"], &dir)
        .output()
        .unwrap();
    let live_doc: Value = serde_json::from_slice(&live.stdout).unwrap();
    assert_eq!(
        live_doc["findings"][0]["id"], "account.deletion_pending",
        "{live_doc}"
    );

    // 1. `--report` file (both with `--json` and plain) never holds it.
    for (index, extra) in [vec!["--json", "--report"], vec!["--report"]]
        .into_iter()
        .enumerate()
    {
        let path = rig.root.join(format!("problem-report-{index}.json"));
        let mut command = rig.account_command(&["doctor"], &dir);
        command.args(&extra).arg(&path);
        let output = command.output().unwrap();
        assert!(
            path.exists(),
            "report file missing: {}",
            text(&output.stdout)
        );
        let saved = fs::read_to_string(&path).unwrap();
        for marker in markers {
            assert!(
                !saved.contains(marker),
                "report contains {marker:?}: {saved}"
            );
        }
        let saved_json: Value = serde_json::from_str(&saved).unwrap();
        assert!(saved_json["findings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["id"] != "account.deletion_pending"));
        assert_eq!(saved_json["report"]["sanitized"], false);
        assert!(saved_json["log_tails"].is_array());
    }

    // 2. `--issue` preview targets (the exact public title and body filed later)
    //    never hold it, nor do preview JSON or saved local report files.
    let api = FakeApi::public();
    let preview = rig
        .account_command(&["doctor", "--issue", "--json", "--preview"], &dir)
        .env("CK_DOCTOR_TEST_GITHUB_API", &api.base)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(
        preview.status.success(),
        "preview failed: {}",
        text(&preview.stderr)
    );
    let preview_text = text(&preview.stdout);
    for marker in markers {
        assert!(
            !preview_text.contains(marker),
            "preview contains {marker:?}"
        );
    }
    let preview_doc: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(preview_doc["schema"], "ck.doctor.issue_preview/v1");
    let targets = preview_doc["targets"].as_array().unwrap();
    assert!(
        !targets.is_empty(),
        "expected public targets in {preview_doc}"
    );
    for target in targets {
        let title = target["title"].as_str().unwrap();
        let body = target["text"].as_str().unwrap();
        assert!(
            !title.contains("deleted") && !title.contains("cancel"),
            "{title}"
        );
        for marker in markers {
            assert!(
                !body.contains(marker),
                "target body contains {marker:?}: {body}"
            );
        }
    }

    // 3. Interactive-mode-off `ck doctor --issue` stdout and its saved report files.
    let issue = rig
        .account_command(&["doctor", "--issue"], &dir)
        .env("CK_DOCTOR_TEST_GITHUB_API", &api.base)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let issue_stdout = text(&issue.stdout);
    assert!(issue_stdout.contains("alpha:"), "{issue_stdout}");
    for marker in markers {
        assert!(
            !issue_stdout.contains(marker),
            "--issue stdout has {marker:?}: {issue_stdout}"
        );
    }
    if let Ok(entries) = fs::read_dir(rig.reports()) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                let body = fs::read_to_string(&path).unwrap_or_default();
                for marker in markers {
                    assert!(
                        !body.contains(marker),
                        "saved {} has {marker:?}",
                        path.display()
                    );
                }
            }
        }
    }
}

#[test]
fn doctor_warns_about_an_old_macos_in_every_form() {
    const FACT: &str = "CortexKit needs macOS 15 or newer. This Mac has macOS 14.7.";
    const HINT: &str = "Update macOS in System Settings, General, Software Update.";
    let rig = Rig::new();
    let run = |args: &[&str], version: &str| {
        rig.command(args)
            .env("CK_TEST_MACOS_VERSION", version)
            .output()
            .unwrap()
    };
    let finding = |output: &Output| -> Option<Value> {
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        let findings = document["findings"].as_array().unwrap();
        let found = findings
            .iter()
            .find(|finding| finding["id"] == "install.macos_too_old");
        found.cloned()
    };
    let supported = run(&["doctor", "--json"], "15.0");
    assert_eq!(finding(&supported), None);
    let old = run(&["doctor", "--json"], "14.7");
    assert_eq!(old.status.code(), supported.status.code());
    let found = finding(&old).unwrap();
    assert_eq!(found["severity"], "warning");
    assert_eq!(found["summary"], FACT);

    let plain = run(&["doctor"], "14.7");
    let shown = format!("  ! {FACT}\n      {HINT}\n");
    assert!(text(&plain.stdout).contains(&shown), "{plain:?}");

    let stream = run(&["doctor", "--json", "--stream"], "14.7");
    let found = text(&stream.stdout)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|line| line["finding"]["id"] == "install.macos_too_old")
        .unwrap();
    assert_eq!(found["group"], "install");
    assert_eq!(found["finding"]["sentence"], format!("{FACT} {HINT}"));
    assert_eq!(found["finding"]["next"], json!([]));
    assert_eq!(found["finding"]["fix"], Value::Null);
}

/// `SSL_CERT_FILE` stands in for the computer's own list. Without the test
/// server's authority on it, its certificate is from nobody that `ck` knows.
#[test]
fn doctor_says_whether_cortexkit_accepts_an_inspected_network() {
    let server = inspecting_program::Server::start(
        inspecting_program::VALID,
        "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
    );
    let rig = Rig::new();
    let run = |args: &[&str], list: Option<&str>| {
        let mut command = rig.command(args);
        if let Some(list) = list {
            command
                .env("CK_TEST_INSPECTED_NETWORK_URL", &server.url)
                .env("SSL_CERT_FILE", list);
        }
        command.output().unwrap()
    };
    let document = |output: &Output| -> Value { serde_json::from_slice(&output.stdout).unwrap() };

    let direct = run(&["doctor", "--json"], None);
    assert!(!sorted_doctor_ids(&document(&direct)).contains(&"network.inspected".into()));

    for (list, severity, mark, sentence, hint) in [
        (
            inspecting_program::AUTHORITY_FILE,
            "info",
            "  ",
            "A program on this computer or in its network inspects encrypted connections, and CortexKit accepts it because its certificate is on this computer's list.",
            "Whoever runs that program can read what CortexKit sends to the internet, as with your browser.",
        ),
        (
            "no-such-file.pem",
            "warning",
            "  ! ",
            "A program on this computer or in its network inspects encrypted connections, but CortexKit can't find that program's certificate on this computer's list, so it can't connect to the internet.",
            "Ask the administrator to add the certificate to this computer's list, then try again.",
        ),
    ] {
        let output = run(&["doctor", "--json"], Some(list));
        let document = document(&output);
        let finding = document["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|finding| finding["id"] == "network.inspected")
            .unwrap_or_else(|| panic!("no finding: {document}"));
        assert_eq!(finding["layer"], "service");
        assert_eq!(finding["severity"], severity);
        assert!(finding["evidence"]["reason"]
            .as_str()
            .unwrap()
            .contains("UnknownIssuer"));
        assert_eq!(output.status.code(), direct.status.code());

        let plain = run(&["doctor"], Some(list));
        let shown = text(&plain.stdout);
        assert!(
            shown.contains(&format!("\n{mark}{sentence}\n      {hint}\n")),
            "{shown}"
        );
        assert!(!shown.contains("UnknownIssuer"), "{shown}");

        let stream = run(&["doctor", "--json", "--stream"], Some(list));
        let frames = doctor_stream_frames(&stream.stdout);
        let finding = frames
            .iter()
            .find(|frame| frame["finding"]["id"] == "network.inspected")
            .unwrap();
        assert_eq!(finding["group"], "service");
        assert_eq!(
            finding["finding"]["sentence"],
            json!(format!("{sentence} {hint}"))
        );
        assert_eq!(finding["finding"]["next"], json!([]));
    }
}

/// Doctor's own request goes to a server that only the stand-in proxy finds.
#[test]
fn doctor_names_a_proxy_that_lets_nothing_through() {
    use stand_in_proxy::{nobody, PlainServer, Proxy, StandInProxy, REFUSED, WANTS_SIGN_IN};

    const PASSWORD: &str = "tr0ub4dor";
    let rig = Rig::new();
    let command = |args: &[&str], variables: &[(&str, String)]| {
        let mut command = rig.command(args);
        command.env("CK_TEST_INSPECTED_NETWORK_URL", "http://health.test/health");
        for (name, value) in variables {
            command.env(name, value);
        }
        command.output().unwrap()
    };
    let network = |output: &Output| -> Vec<Value> {
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        document["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|finding| finding["id"].as_str().unwrap().starts_with("network."))
            .cloned()
            .collect()
    };

    let server = PlainServer::ok();
    let working = StandInProxy::start(Proxy::LeadTo(server.address));
    let through = [("HTTP_PROXY", working.place.clone())];
    assert_eq!(
        network(&command(&["doctor", "--json"], &through)),
        [Value::Null; 0]
    );
    assert_eq!((working.seen().len(), server.requests()), (1, 1));

    let (refusing, asking) = (
        StandInProxy::start(REFUSED),
        StandInProxy::start(WANTS_SIGN_IN),
    );
    for (place, what, reason, hint) in [
        (nobody(), "didn't answer.", "proxy_no_answer", "Check the proxy's address in HTTP_PROXY and whether this computer is in the network it belongs to, then try again."),
        (refusing.place, "refused the connection (status 403).", "proxy_refused", "Ask your network's administrator to allow connections to cortexkit.io and github.com."),
        (asking.place, "didn't accept the name and password.", "proxy_sign_in_required", "Check the name and password in HTTP_PROXY, then try again."),
    ] {
        let variables = [("HTTP_PROXY", format!("http://somebody:{PASSWORD}@{place}"))];
        let sentence = format!("The proxy http://{place} from HTTP_PROXY {what}");
        let json = command(&["doctor", "--json"], &variables);
        let findings = network(&json);
        let [finding] = &findings[..] else {
            panic!("{findings:?}");
        };
        assert_eq!(finding["id"], "network.proxy_failed");
        assert_eq!((&finding["layer"], &finding["severity"]), (&json!("service"), &json!("error")));
        assert_eq!(finding["summary"], json!(sentence));
        let evidence = &finding["evidence"];
        assert_eq!(evidence["hint"], hint);
        assert_eq!(evidence["proxy"], json!(format!("http://{place}")));
        assert_eq!(evidence["set_in"], "HTTP_PROXY");
        assert!(evidence["reason"].as_str().unwrap().contains(reason), "{finding}");

        let plain = command(&["doctor"], &variables);
        assert!(
            text(&plain.stdout).contains(&format!("\n  ! {sentence}\n      {hint}\n")),
            "{}",
            text(&plain.stdout)
        );
        let report = rig.root.join("report.json");
        let reported = command(
            &["doctor", "--json", "--report", report.to_str().unwrap()],
            &variables,
        );
        let report = fs::read_to_string(&report).unwrap();
        assert!(report.contains("network.proxy_failed"), "{report}");
        for said in [&json, &plain, &reported] {
            let said = format!("{}{}{report}", text(&said.stdout), text(&said.stderr));
            assert!(!said.contains(PASSWORD), "{said}");
        }
    }
}

/// The service isn't started from this terminal, so its parts don't have the variable.
#[test]
fn doctor_warns_of_a_proxy_that_only_this_terminal_has() {
    let rig = Rig::new();
    let settings = rig.root.join("proxy-config");
    fs::create_dir_all(settings.join("cortexkit")).unwrap();
    let file = settings.join("cortexkit/daemon.jsonc");
    let finding = |id: &str, variables: &[(&str, &str)]| -> Option<Value> {
        let mut command = rig.command(&["doctor", "--json"]);
        command.env("XDG_CONFIG_HOME", &settings);
        command.envs(variables.iter().copied());
        let output = command.output().unwrap();
        assert!(!text(&output.stdout).contains("tr0ub4dor"));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        let findings = document["findings"].as_array().unwrap();
        findings.iter().find(|finding| finding["id"] == id).cloned()
    };
    let only_here = |variables: &[(&str, &str)]| finding("network.proxy_only_here", variables);
    const PROXY: (&str, &str) = ("HTTPS_PROXY", "http://proxy.test:8080");

    assert_eq!(only_here(&[]), None);
    let warning = only_here(&[PROXY]).expect("a warning");
    assert_eq!(warning["severity"], "warning");
    assert_eq!(
        warning["summary"],
        "Only this terminal uses the proxy http://proxy.test:8080, from HTTPS_PROXY. CortexKit's parts go online without it."
    );
    assert_eq!(warning["evidence"]["command"], "ck setup");
    let mut plain = rig.command(&["doctor"]);
    plain
        .env("XDG_CONFIG_HOME", &settings)
        .env(PROXY.0, PROXY.1);
    let plain = text(&plain.output().unwrap().stdout).to_string();
    assert!(plain.contains("CortexKit's parts go online without it.\n      Setup can save it for them, or you do it in Alfonso: Settings, CortexKit service.\n      Run: ck setup\n"), "{plain}");
    let warning = only_here(&[("ALL_PROXY", "http://me:tr0ub4dor@proxy.test:8080")]).unwrap();
    assert_eq!(warning["evidence"]["command"], Value::Null);
    assert!(warning["evidence"]["hint"]
        .as_str()
        .unwrap()
        .starts_with("The proxy needs a name and password, and CortexKit doesn't save those."));

    // The computer's own settings name one, or CortexKit's do.
    assert_eq!(only_here(&[PROXY, ("CK_TEST_COMPUTER_PROXY", "1")]), None);
    fs::write(&file, r#"{"proxy": {"address": "http://other.test:8080"}}"#).unwrap();
    assert_eq!(only_here(&[PROXY]), None);
    // One that can't be used counts as none.
    fs::write(&file, r#"{"proxy": {"address": "other.test"}}"#).unwrap();
    assert!(only_here(&[PROXY]).is_some());

    // Doctor says so without the service, and doesn't repeat a password.
    assert_eq!(
        finding("network.proxy_unusable", &[]).unwrap()["severity"],
        "warning"
    );
    let sign_in = r#"{"proxy": {"address": "http://me:tr0ub4dor@other.test:8080"}}"#;
    fs::write(&file, sign_in).unwrap();
    let unusable = finding("network.proxy_unusable", &[]).unwrap();
    let said = unusable["summary"].as_str().unwrap();
    assert!(said.ends_with("can't be used: /proxy/address must not have a name or password, because settings files don't keep secrets."), "{said}");
}

#[test]
fn doctor_says_that_it_does_not_run_a_script_only_if_nothing_else_leads_out() {
    use stand_in_proxy::PlainServer;

    let rig = Rig::new();
    let findings = |url: &str| {
        let output = rig
            .command(&["doctor", "--json"])
            .env("CK_TEST_INSPECTED_NETWORK_URL", url)
            .env("CK_TEST_PROXY_SCRIPT", "1")
            .output()
            .unwrap();
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        let mut findings = document["findings"].as_array().unwrap().clone();
        findings.retain(|finding| finding["id"].as_str().unwrap().starts_with("network."));
        findings
    };
    let server = PlainServer::ok();
    assert_eq!(
        findings(&format!("http://{}/health", server.address)),
        [Value::Null; 0]
    );
    assert_eq!(server.requests(), 1);

    let nobody = stand_in_proxy::nobody();
    let found = findings(&format!("http://{nobody}/health"));
    let [finding] = &found[..] else {
        panic!("{found:?}");
    };
    assert_eq!(finding["id"], "network.proxy_script");
    assert_eq!(finding["severity"], "warning");
    assert!(finding["evidence"]["hint"]
        .as_str()
        .unwrap()
        .contains("set HTTPS_PROXY"));
}
