use super::*;
use crate::doctor::{
    classify_service_and_daemon, run_with_blocked_describe, DescribeOutcome, Severity,
};
use crate::setup::runtime::CommandResult;
use cortexkit_test_support::ScratchDir;
use plist::{Dictionary, Value as Plist};
use serde_json::{json, Value};
use std::{cell::Cell, collections::VecDeque, ops::Range};
use subc_client_rs::SupervisorListResponse;
use subc_control::SupervisorHealthReport;
use subc_daemon::{ExecutableIdentity, RecordReadError};

use LoginStartPolicy::{Preserve, Update};
use LoginStartState::{Off, On, Unknown as Unreadable};
use RuntimePlatform::{Linux, Macos, Windows};
const PLATFORMS: [RuntimePlatform; 3] = [Macos, Linux, Windows];
const SHORT: Duration = Duration::from_millis(250);

#[derive(Default)]
struct FakeClock(Cell<Duration>);
impl Clock for FakeClock {
    fn elapsed(&self) -> Duration {
        self.0.get()
    }
    fn sleep(&self, duration: Duration) {
        self.0.set(self.elapsed() + duration);
    }
}

struct FakePresence {
    texts: Vec<String>,
    outcome: Outcome,
}
impl Presence for FakePresence {
    fn prompt(&mut self, text: &str) -> Outcome {
        self.texts.push(text.into());
        self.outcome.clone()
    }
}

impl Stack {
    /// The question and the work, which `ck` does in two processes.
    fn restart_with(
        &self,
        presence: &mut impl Presence,
        runner: &mut dyn CommandRunner,
        run: impl FnOnce(&LockedStack<'_>, &mut dyn CommandRunner) -> StackResult,
    ) -> StackResult {
        match self.approve_restart(presence, runner) {
            Ok(()) => self.restart_locked(runner, run),
            Err(result) => *result,
        }
    }
}

struct Fixture {
    _tmp: ScratchDir,
    stack: Stack,
}
impl Fixture {
    fn new(platform: RuntimePlatform) -> Self {
        let tmp = ScratchDir::new("stack-command");
        let root = tmp.join("install");
        fs::create_dir(&root).unwrap();
        let paths = runtime::runtime_paths(platform, &root.join("bin"), tmp.path());
        fs::create_dir_all(paths.definition.parent().unwrap()).unwrap();
        fs::write(
            &paths.definition,
            runtime::desired_definition_checked(platform, &paths).unwrap(),
        )
        .unwrap();
        let stack = Stack {
            root,
            paths,
            platform,
            config: tmp.join("subc.jsonc"),
            connection: None,
        };
        Self { _tmp: tmp, stack }
    }
    fn marker(&self) -> PathBuf {
        self.stack.marker()
    }
    fn lock(&self, command: &str) -> LockedStack<'_> {
        self.stack.lock(command).unwrap()
    }
    fn binding_error(&self, definition: impl AsRef<[u8]>) -> String {
        fs::write(&self.stack.paths.definition, definition).unwrap();
        self.stack.check_binding().unwrap_err()
    }
    fn refusal(&self, reason: &str) -> String {
        format!(
            "the service start file {} {reason}; run ck setup to repair it",
            self.stack.paths.definition.display()
        )
    }
    fn runner<'a>(&'a self, clock: &'a FakeClock) -> FakeRunner<'a> {
        FakeRunner {
            fixture: self,
            clock,
            jobs: VecDeque::new(),
            default_job: Seen::Idle,
            fail_stop: false,
            fail_start: false,
            unanswered_restart: false,
            ends_itself: false,
            asked_to_end: Vec::new(),
            foreign_fragment: false,
            gave_up: false,
            login: On,
            enable: None,
            disable: None,
            login_reads: VecDeque::new(),
            marker_at_set: Vec::new(),
            started: false,
            stopped: false,
            slow: None,
            calls: Vec::new(),
        }
    }
}

#[test]
fn stack_accepts_setup_definition_on_each_platform() {
    for platform in PLATFORMS {
        let fixture = Fixture::new(platform);
        fixture.lock("ck stack start");
    }
}

#[test]
fn a_command_waits_for_a_clean_up_that_the_service_runs() {
    let fixture = Fixture::new(PLATFORMS[0]);
    let clean_up = InstallLock::acquire_within(
        &fixture.stack.root.join("installer-manifest.json"),
        "ck upgrade --clean-up",
        Duration::ZERO,
    )
    .unwrap();
    std::thread::scope(|threads| {
        threads.spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(clean_up);
        });
        fixture.lock("ck upgrade --undo");
    });
}

#[test]
fn stack_accepts_custom_launch_agent_in_xml_and_binary() {
    let fixture = Fixture::new(Macos);
    let paths = &fixture.stack.paths;
    let mut dict = Dictionary::new();
    let mut limits = Dictionary::new();
    limits.insert("NumberOfFiles".into(), 65536.into());
    dict.insert("SoftResourceLimits".into(), Plist::Dictionary(limits));
    dict.insert("ExitTimeOut".into(), 35.into());
    dict.insert("ProcessType".into(), "Interactive".into());
    let mut env = Dictionary::new();
    env.insert("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into());
    env.insert("XDG_RUNTIME_DIR".into(), "/tmp/example-runtime".into());
    dict.insert("EnvironmentVariables".into(), Plist::Dictionary(env));
    let mut keep_alive = Dictionary::new();
    keep_alive.insert("SuccessfulExit".into(), false.into());
    dict.insert("KeepAlive".into(), Plist::Dictionary(keep_alive));
    dict.insert("RunAtLoad".into(), true.into());
    dict.insert("Label".into(), "cortexkit.subc".into());
    dict.insert(
        "ProgramArguments".into(),
        Plist::Array(vec![
            paths.daemon.to_string_lossy().into_owned().into(),
            "--config-store-root".into(),
            paths
                .config_store_root
                .to_string_lossy()
                .into_owned()
                .into(),
        ]),
    );
    let plist = Plist::Dictionary(dict);
    let mut definition = Vec::new();
    plist.to_writer_xml(&mut definition).unwrap();
    fs::write(&paths.definition, &definition).unwrap();
    fixture.lock("ck stack start");

    definition.clear();
    plist.to_writer_binary(&mut definition).unwrap();
    fs::write(&paths.definition, &definition).unwrap();
    fixture.lock("ck stack start");
}

#[test]
fn stack_names_changed_launch_agent_program_store_and_label() {
    let fixture = Fixture::new(Macos);
    let paths = &fixture.stack.paths;
    let setup = fs::read_to_string(&paths.definition).unwrap();
    let program = paths.daemon.to_string_lossy();
    let store = paths.config_store_root.to_string_lossy();
    let plist = Plist::from_reader_xml(setup.as_bytes()).unwrap();
    let check = |key: &str, value: Plist, reason: String| {
        let mut changed = plist.clone();
        changed
            .as_dictionary_mut()
            .unwrap()
            .insert(key.into(), value);
        let mut definition = Vec::new();
        changed.to_writer_xml(&mut definition).unwrap();
        assert_eq!(fixture.binding_error(definition), fixture.refusal(&reason));
    };
    let arguments = |program: &str, store: &str| {
        Plist::Array(vec![
            program.into(),
            "--config-store-root".into(),
            store.into(),
        ])
    };
    check(
        "ProgramArguments",
        arguments("/other/ck-subc", &store),
        format!("starts \"/other/ck-subc\", not this install's {program:?}"),
    );
    check(
        "ProgramArguments",
        arguments(&program, "/other/config-store"),
        format!("uses config store \"/other/config-store\", not this install's {store:?}"),
    );
    check(
        "Label",
        "other.subc".into(),
        "has Label \"other.subc\", not this install's \"cortexkit.subc\"".into(),
    );
    check(
        "Program",
        "/other/ck-subc".into(),
        format!("sets Program to \"/other/ck-subc\", which starts it instead of this install's {program:?}"),
    );
    check(
        "Program",
        true.into(),
        "does not have a text Program".into(),
    );

    let mut plist = plist;
    plist
        .as_dictionary_mut()
        .unwrap()
        .insert("Program".into(), program.into_owned().into());
    plist.to_file_xml(&paths.definition).unwrap();
    fixture.lock("ck stack start");
}

#[test]
fn stack_checks_systemd_exec_start_in_service_section() {
    let mut fixture = Fixture::new(Linux);
    fixture.stack.paths.daemon = fixture._tmp.join("bin with %$").join("ck-subc");
    let paths = &fixture.stack.paths;
    let setup = runtime::desired_definition_checked(Linux, paths).unwrap();
    let exec = setup
        .lines()
        .find_map(|line| line.strip_prefix("ExecStart="))
        .unwrap();
    assert!(exec.contains("bin with %%$$"));
    fs::write(
        &paths.definition,
        format!("[Unit]\n# A locally edited unit.\nDescription=Daemon\n[Service]\nEnvironment=FOO=\\\n\nEnvironment=BAR=\\\\\nExecStart = {exec}\nRestart=always\n"),
    )
    .unwrap();
    fixture.lock("ck stack start");

    assert_eq!(
        fixture.binding_error("[Service]\nExecStart=/other/ck-subc\n"),
        fixture.refusal(&format!(
            "has ExecStart=/other/ck-subc, not this install's ExecStart={exec}"
        )),
    );
    for text in [
        format!("[Unit]\nExecStart={exec}\n"),
        format!("[Service]\nEnvironment=FOO=\\\n# Continued assignment.\nExecStart={exec}\n"),
        format!("[Service]\nExecStart={exec}\nExecStart=\n"),
    ] {
        assert_eq!(
            fixture.binding_error(text),
            fixture.refusal("does not have an ExecStart command in [Service]"),
        );
    }
    assert_eq!(
        fixture.binding_error(format!(
            "[Service]\nExecStart={exec}\nExecStart=/other/ck-subc\n"
        )),
        fixture.refusal("has more than one ExecStart command in [Service]"),
    );
}

#[test]
fn stack_checks_windows_exec_command_and_arguments() {
    let mut fixture = Fixture::new(Windows);
    fixture.stack.paths.daemon = fixture._tmp.join("bin & tools").join("ck-subc.exe");
    let paths = &fixture.stack.paths;
    let setup = runtime::desired_definition_checked(Windows, paths).unwrap();
    let program = paths.daemon.to_string_lossy();
    let arguments = format!(
        "--config-store-root \"{}\"",
        paths.config_store_root.display()
    );
    let customized = setup
        .replace("&amp;", "&#38;")
        .replace("<Command>", "<Command><!-- Daemon executable. -->")
        .replace("<Settings>", "<Settings>\n<Hidden>true</Hidden>");
    fs::write(&paths.definition, &customized).unwrap();
    fixture.lock("ck stack start");

    let changed = setup.find("<Command>").unwrap() + "<Command>".len();
    let rest = setup[changed..].find("</Command>").unwrap() + changed;
    let other = r"C:\other\ck-subc.exe";
    assert_eq!(
        fixture.binding_error(format!("{}{other}{}", &setup[..changed], &setup[rest..])),
        fixture.refusal(&format!("starts {other:?}, not this install's {program:?}")),
    );
    assert_eq!(
        fixture.binding_error(setup.replace("--config-store-root", "--other")),
        fixture.refusal(&format!(
            "passes {:?}, not this install's startup arguments {arguments:?}",
            arguments.replace("--config-store-root", "--other")
        )),
    );
}

#[test]
fn stack_explains_missing_or_nonregular_daemon_start_file() {
    let fixture = Fixture::new(Macos);
    let path = &fixture.stack.paths.definition;
    fs::remove_file(path).unwrap();
    assert_eq!(
        fixture.stack.check_binding().unwrap_err(),
        fixture.refusal("is missing")
    );
    fs::create_dir(path).unwrap();
    assert_eq!(
        fixture.stack.check_binding().unwrap_err(),
        fixture.refusal("is not a regular file")
    );
}

#[cfg(unix)]
#[test]
fn stack_does_not_follow_daemon_start_file_symlink() {
    let fixture = Fixture::new(Macos);
    let path = &fixture.stack.paths.definition;
    let target = fixture._tmp.join("valid.plist");
    fs::rename(path, &target).unwrap();
    std::os::unix::fs::symlink(target, path).unwrap();
    assert_eq!(
        fixture.stack.check_binding().unwrap_err(),
        fixture.refusal("is a link or redirected file")
    );
}

#[derive(Clone, Copy)]
enum Seen {
    Idle,
    Absent,
    Live(Option<u32>),
    Failure,
    Inconclusive,
}

struct FakeRunner<'a> {
    fixture: &'a Fixture,
    clock: &'a FakeClock,
    jobs: VecDeque<Seen>,
    default_job: Seen,
    fail_stop: bool,
    fail_start: bool,
    unanswered_restart: bool,
    /// Whether the service ends itself when it is asked to.
    ends_itself: bool,
    asked_to_end: Vec<Duration>,
    foreign_fragment: bool,
    gave_up: bool,
    login: LoginStartState,
    enable: Option<(bool, LoginStartState)>,
    disable: Option<(bool, LoginStartState)>,
    login_reads: VecDeque<LoginStartState>,
    marker_at_set: Vec<Option<String>>,
    started: bool,
    stopped: bool,
    slow: Option<(&'static str, Duration)>,
    calls: Vec<String>,
}
impl FakeRunner<'_> {
    fn mutations(&self) -> Vec<&str> {
        self.calls
            .iter()
            .filter(|call| {
                call.contains(" bootout ")
                    || call.contains(" stop ")
                    || call.contains(" /End ")
                    || call.contains(" bootstrap ")
                    || call.contains(" kickstart ")
                    || call.contains(" start ")
                    || call.contains(" /Run ")
            })
            .map(String::as_str)
            .collect()
    }

    fn login_sets(&self) -> Vec<&str> {
        let enable = login_set_call(&self.fixture.stack, true);
        let disable = login_set_call(&self.fixture.stack, false);
        self.calls
            .iter()
            .map(String::as_str)
            .filter(|call| *call == enable || *call == disable)
            .collect()
    }

    fn read_login(&mut self) -> LoginStartState {
        self.login_reads.pop_front().unwrap_or(self.login)
    }
}
impl CommandRunner for FakeRunner<'_> {
    fn end_service(&mut self, _: &Path, _: Option<&Path>, limit: Duration) -> bool {
        self.asked_to_end.push(limit);
        self.ends_itself
    }
    fn announce_restart(&mut self, _: Option<&Path>) -> Result<(), String> {
        self.calls.push("shutdown intent restart".into());
        if self.unanswered_restart {
            self.clock.sleep(DAEMON_REQUEST_BOUND);
            Err("daemon did not answer the restart announcement".into())
        } else {
            Ok(())
        }
    }
    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
        let call = format!("{program} {}", args.join(" "));
        self.calls.push(call.clone());
        if let Some((verb, duration)) = self.slow {
            if args.iter().any(|arg| arg == verb) {
                self.clock.sleep(duration);
            }
        }
        let success = |stdout: String| {
            Ok(CommandResult {
                success: true,
                exit_code: Some(0),
                stdout,
                stderr: String::new(),
            })
        };
        let failure = |stderr: &str| {
            Ok(CommandResult {
                success: false,
                exit_code: Some(1),
                stdout: String::new(),
                stderr: stderr.into(),
            })
        };
        let negative = |stdout: &str| {
            Ok(CommandResult {
                success: false,
                exit_code: Some(1),
                stdout: stdout.into(),
                stderr: String::new(),
            })
        };
        let platform = self.fixture.stack.platform;
        let unit = platform.identifier();
        let launch = format!("gui/{}/{unit}", runtime::current_uid());
        let seen = self.jobs.front().copied().unwrap_or(self.default_job);
        match (
            platform,
            program,
            args.first().map(String::as_str),
            args.get(1).map(String::as_str),
        ) {
            (Macos, "launchctl", Some("print-disabled"), _) => {
                assert_eq!(
                    args,
                    ["print-disabled", &format!("gui/{}", runtime::current_uid())]
                );
                match self.read_login() {
                    On => success(format!("\"{unit}\" => enabled")),
                    Off => success(format!("\"{unit}\" => disabled")),
                    Unreadable => failure("could not read login start"),
                }
            }
            (Macos, "launchctl", Some("print"), Some(target)) => {
                assert_eq!(args, ["print", &launch]);
                assert_eq!(target, launch);
                self.jobs.pop_front();
                match seen {
                    Seen::Idle => success("state = not running".into()),
                    Seen::Live(pid) => success(format!("state = running\n{}", pid.map_or_else(String::new, |pid| format!("pid = {pid}")))),
                    Seen::Absent => failure(&format!("Bad request.\nCould not find service \"{unit}\" in domain for user gui: 501")),
                    Seen::Failure => failure("could not contact launchd"),
                    Seen::Inconclusive => success("no state in this answer".into()),
                }
            }
            (Linux, "systemctl", Some("--user"), Some("is-enabled")) => {
                assert_eq!(args, ["--user", "is-enabled", unit]);
                match seen {
                    Seen::Absent => negative("not-found"),
                    Seen::Failure => {
                        self.jobs.pop_front();
                        failure("Failed to connect to bus")
                    }
                    _ => match self.read_login() {
                        On => success("enabled".into()),
                        Off => negative("disabled"),
                        Unreadable => success("static".into()),
                    },
                }
            }
            (Linux, "systemctl", Some("--user"), Some("is-active")) => {
                assert_eq!(args, ["--user", "is-active", unit]);
                self.jobs.pop_front();
                match seen {
                    Seen::Absent => negative("unknown"),
                    Seen::Idle => negative("inactive"),
                    Seen::Live(_) => success("active".into()),
                    Seen::Inconclusive => success("unexpected output".into()),
                    Seen::Failure => unreachable!(),
                }
            }
            (Linux, "systemctl", Some("--user"), Some("show"))
                if args.last().unwrap().contains("ActiveState") =>
            {
                success(if self.gave_up {
                    "ActiveState=failed\nSubState=failed".into()
                } else {
                    "ActiveState=activating\nSubState=auto-restart".into()
                })
            }
            (Linux, "timeout", ..) if self.gave_up => {
                assert_eq!(args[1..3], ["journalctl", "--user"]);
                success("subc-core: the settings can't be read\n".into())
            }
            (Linux, "systemctl", Some("--user"), Some("show")) => {
                assert_eq!(args, ["--user", "show", "-p", "FragmentPath", unit]);
                if self.foreign_fragment {
                    return success(format!(
                        "FragmentPath={}",
                        self.fixture._tmp.join("foreign.service").display()
                    ));
                }
                success(format!(
                    "FragmentPath={}",
                    self.fixture.stack.paths.definition.display()
                ))
            }
            (Windows, "schtasks.exe", Some("/Query"), _) if args.last().unwrap() == "/XML" => {
                assert_eq!(args, ["/Query", "/TN", unit, "/XML"]);
                match self.read_login() {
                    On => {
                        success("<Task><Settings><Enabled>true</Enabled></Settings></Task>".into())
                    }
                    Off => {
                        success("<Task><Settings><Enabled>false</Enabled></Settings></Task>".into())
                    }
                    Unreadable => failure("could not read login start"),
                }
            }
            (Windows, "powershell.exe", ..) => {
                assert!(
                    runtime::asks_for_windows_task_state(program, args),
                    "{call}"
                );
                self.jobs.pop_front();
                match seen {
                    Seen::Idle => success("Ready\r\n".into()),
                    Seen::Live(_) => success("Running\r\n".into()),
                    Seen::Absent => success("Missing\r\n".into()),
                    Seen::Failure => failure("Get-ScheduledTask : Access is denied."),
                    Seen::Inconclusive => success("Unknown\r\n".into()),
                }
            }
            _ if call == stop_call(&self.fixture.stack) => {
                if self.fail_stop {
                    failure("cannot stop")
                } else {
                    self.stopped = true;
                    success(String::new())
                }
            }
            _ if call == start_call(&self.fixture.stack, false)
                || call == start_call(&self.fixture.stack, true) =>
            {
                if self.fail_start {
                    failure("cannot start")
                } else {
                    self.started = true;
                    success(String::new())
                }
            }
            _ if call == login_set_call(&self.fixture.stack, true)
                || call == login_set_call(&self.fixture.stack, false) =>
            {
                self.marker_at_set
                    .push(fs::read_to_string(self.fixture.marker()).ok());
                let (failed, readback) = if call == login_set_call(&self.fixture.stack, true) {
                    self.enable.unwrap_or((false, On))
                } else {
                    self.disable.unwrap_or((false, Off))
                };
                self.login = readback;
                if failed {
                    failure("setter failed")
                } else {
                    success(String::new())
                }
            }
            _ => panic!("unexpected manager command: {call}"),
        }
    }
}

fn stop_call(stack: &Stack) -> String {
    let unit = stack.platform.identifier();
    match stack.platform {
        Macos => format!("launchctl bootout gui/{}/{unit}", runtime::current_uid()),
        Linux => format!("systemctl --user stop {unit}"),
        Windows => format!("schtasks.exe /End /TN {unit}"),
    }
}
fn start_call(stack: &Stack, unloaded: bool) -> String {
    let unit = stack.platform.identifier();
    match stack.platform {
        Macos if unloaded => format!(
            "launchctl bootstrap gui/{} {}",
            runtime::current_uid(),
            stack.paths.definition.display()
        ),
        Macos => format!("launchctl kickstart gui/{}/{unit}", runtime::current_uid()),
        Linux => format!("systemctl --user start {unit}"),
        Windows => format!("schtasks.exe /Run /TN {unit}"),
    }
}

fn login_set_call(stack: &Stack, enabled: bool) -> String {
    let unit = stack.platform.identifier();
    let verb = if enabled { "enable" } else { "disable" };
    match stack.platform {
        Macos => format!("launchctl {verb} gui/{}/{unit}", runtime::current_uid()),
        Linux => format!("systemctl --user {verb} {unit}"),
        Windows => format!("schtasks.exe /Change /TN {unit} /{}", verb.to_uppercase()),
    }
}

#[derive(Default)]
struct FakeHost {
    list: Option<SupervisorListResponse>,
    list_replies: VecDeque<SupervisorListResponse>,
    /// Which of the requests for the list get no answer, counted from 1.
    no_list_at: Range<usize>,
    lists_asked: usize,
    cached_health: Vec<SupervisorHealthReport>,
    health_limits: Vec<Duration>,
    connect: bool,
    config: BTreeMap<String, bool>,
    rosters: VecDeque<Result<Option<LiveChildrenRoster>, RecordReadError>>,
    roster_path: Option<PathBuf>,
    processes: BTreeMap<u32, ProcessReading>,
    daemon_reads: VecDeque<ProcessReading>,
    daemon_epochs: VecDeque<u64>,
    image_reasons: BTreeMap<u32, SurvivorReason>,
    reads: Vec<&'static str>,
    /// Whether a container whose place is on record reads as empty.
    recorded_containers_are_empty: bool,
    programs_end_with_the_service: bool,
}
impl Host for FakeHost {
    fn list(&mut self, _: Duration) -> Option<SupervisorListResponse> {
        self.reads.push("list");
        self.lists_asked += 1;
        if self.no_list_at.contains(&self.lists_asked) {
            return None;
        }
        self.list_replies.pop_front().or_else(|| self.list.clone())
    }
    fn cached_health(&mut self, limit: Duration) -> Vec<SupervisorHealthReport> {
        self.health_limits.push(limit);
        self.cached_health.clone()
    }
    fn connects(&mut self, _: Duration) -> bool {
        self.reads.push("connect");
        self.connect
    }
    fn roster(&mut self) -> Result<Option<LiveChildrenRoster>, RecordReadError> {
        self.reads.push("roster");
        if let Some(next) = self.rosters.pop_front() {
            return next;
        }
        self.roster_path
            .as_deref()
            .map_or(Ok(None), subc_daemon::read_live_children_roster)
    }
    fn configured(&mut self) -> Result<BTreeMap<String, bool>, String> {
        Ok(self.config.clone())
    }
    fn process(&mut self, pid: u32) -> ProcessReading {
        self.reads.push("child identity");
        self.processes
            .get(&pid)
            .copied()
            .unwrap_or(ProcessReading::Gone)
    }
    fn daemon_process(&mut self, pid: u32) -> ProcessReading {
        self.reads.push("daemon identity");
        self.daemon_reads.pop_front().unwrap_or_else(|| {
            self.processes
                .get(&pid)
                .copied()
                .unwrap_or(ProcessReading::Gone)
        })
    }
    fn daemon_epoch(&mut self, pid: u32) -> Option<u64> {
        self.daemon_epochs.pop_front().or_else(|| {
            self.list
                .as_ref()?
                .daemon
                .as_ref()
                .filter(|row| row.pid == pid)
                .map(|row| row.start_time_ms)
        })
    }
    fn executable(&mut self, child: &LiveChild) -> Option<SurvivorReason> {
        self.image_reasons.get(&child.pid).copied()
    }
    fn same_boot(&mut self, _: &LiveChild) -> Option<bool> {
        Some(true)
    }
    fn container_empty(&mut self, child: &LiveChild) -> bool {
        self.recorded_containers_are_empty && child.container.is_some()
    }
    fn programs_end_with_the_service(&self) -> bool {
        self.programs_end_with_the_service
    }
}

fn entry(name: &str, pid: u32) -> LiveChild {
    LiveChild {
        module_id: name.into(),
        pid,
        protocol: ModuleProtocol::Subc,
        start_time: Some(11),
        executable: Some(ExecutableIdentity::from(subc_os::FileIdentity {
            device: 1,
            inode: 2,
        })),
        cgroup_name: None,
        container: None,
    }
}
fn roster(children: Vec<LiveChild>) -> LiveChildrenRoster {
    LiveChildrenRoster {
        version: 2,
        children,
        retained_reasons: BTreeMap::new(),
    }
}
fn list(modules: Vec<SupervisorEntry>) -> SupervisorListResponse {
    SupervisorListResponse {
        generation: 0,
        modules,
        daemon: Some(subc_control::DaemonResources::new(42, 1234, "1.2.3")),
        agent_commands: None,
    }
}
fn wire(name: &str, state: &str, live: bool, health: SupervisorHealthStatus) -> SupervisorEntry {
    SupervisorEntry::new(name, state, true, live, health)
}
fn seed_roster(host: &mut FakeHost, path: PathBuf, children: Vec<LiveChild>) {
    fs::write(
        &path,
        serde_json::to_vec(&json!({"version":2,"children":children})).unwrap(),
    )
    .unwrap();
    host.roster_path = Some(path);
}

#[test]
fn stop_accepts_only_a_conclusive_already_stopped_reading() {
    for platform in PLATFORMS {
        for (seen, expected) in [
            (Seen::Idle, platform == Windows),
            (Seen::Absent, platform != Windows),
            (Seen::Live(None), false),
            (Seen::Failure, false),
            (Seen::Inconclusive, false),
        ] {
            let fixture = Fixture::new(platform);
            let clock = FakeClock::default();
            let mut runner = fixture.runner(&clock);
            runner.fail_stop = true;
            runner.default_job = seen;
            let result = fixture.lock("ck stack stop").stop_inner(
                Budget::new(&clock, SHORT),
                StopIntent::Stop,
                Preserve,
                &mut FakeHost::default(),
                &mut runner,
            );
            assert_eq!(
                result.exit,
                if expected { 0 } else { 1 },
                "{platform:?}: {result:?}"
            );
            assert_eq!(runner.mutations(), [stop_call(&fixture.stack)]);
            assert_eq!(fixture.marker().exists(), expected);
            if expected {
                let marker = fs::read_to_string(fixture.marker()).unwrap();
                assert!(marker.starts_with("stopped_at_ms="));
                assert!(marker.ends_with("\ncommand=ck stack stop\n"));
            } else {
                assert!(result.manager_error.unwrap().contains("cannot stop"));
            }
        }
    }
}

#[test]
fn stop_manager_failure_does_not_write_marker_or_disable_login_start() {
    for platform in PLATFORMS {
        let fixture = Fixture::new(platform);
        let clock = FakeClock::default();
        let mut runner = fixture.runner(&clock);
        runner.fail_stop = true;
        runner.default_job = Seen::Live(None);
        let result = fixture.lock("ck stack stop").stop_inner(
            Budget::new(&clock, SHORT),
            StopIntent::Stop,
            Update,
            &mut FakeHost::default(),
            &mut runner,
        );
        assert_eq!(result.exit, 1);
        assert_eq!(result.login_start, On);
        assert!(result.manager_error.unwrap().contains("cannot stop"));
        assert!(!fixture.marker().exists());
        assert_eq!(runner.mutations(), [stop_call(&fixture.stack)]);
        assert!(runner.login_sets().is_empty());
    }
}

#[test]
fn stop_marker_write_failure_still_disables_login_start() {
    for platform in PLATFORMS {
        let fixture = Fixture::new(platform);
        // A file cannot replace an existing directory, even with elevated privileges.
        fs::create_dir(fixture.marker()).unwrap();
        let clock = FakeClock::default();
        let mut runner = fixture.runner(&clock);
        runner.disable = Some((true, Off));
        let result = fixture.lock("ck stack stop").stop_inner(
            Budget::new(&clock, SHORT),
            StopIntent::Stop,
            Update,
            &mut FakeHost::default(),
            &mut runner,
        );
        assert_eq!(result.exit, 1);
        assert_eq!(result.login_start, Off);
        assert!(result
            .message
            .unwrap()
            .contains("could not write the stopped marker"));
        assert!(fixture.marker().is_dir());
        let stop = stop_call(&fixture.stack);
        let disable = login_set_call(&fixture.stack, false);
        assert!(runner
            .calls
            .windows(2)
            .any(|calls| calls == [stop.as_str(), disable.as_str()]));
        assert!(runner.stopped);
    }
}

#[test]
fn stop_reports_disable_readback_failure_without_restarting() {
    for platform in PLATFORMS {
        for (setting, message) in [
            (On, "CortexKit is stopped but will start at the next sign-in. Run ck stack stop again."),
            (Unreadable, "CortexKit is stopped; whether it starts at the next sign-in could not be read. Run ck stack stop again."),
        ] {
            let fixture = Fixture::new(platform);
            let clock = FakeClock::default();
            let mut runner = fixture.runner(&clock);
            runner.disable = Some((false, setting));
            let mut host = FakeHost::default();
            let result = fixture.lock("ck stack stop").stop_inner(
                Budget::new(&clock, SHORT),
                StopIntent::Stop,
                Update,
                &mut host,
                &mut runner,
            );
            assert_eq!(result.exit, 1);
            assert_eq!(result.login_start, setting);
            assert_eq!(result.message.as_deref(), Some(message));
            assert_eq!(runner.marker_at_set, [Some(fs::read_to_string(fixture.marker()).unwrap())]);
            assert_eq!(runner.mutations(), [stop_call(&fixture.stack)]);
            assert_eq!(runner.login_sets(), [login_set_call(&fixture.stack, false)]);
            assert!(runner.stopped && !runner.started);
            assert!(host.reads.contains(&"connect"), "the daemon-exit wait was skipped");
        }
    }
}

#[test]
fn stop_result_reads_login_start_again_after_the_wait() {
    let fixture = Fixture::new(Windows);
    let clock = FakeClock::default();
    let mut runner = fixture.runner(&clock);
    runner.login_reads = VecDeque::from([Off, Unreadable]);
    let result = fixture.lock("ck stack stop").stop_inner(
        Budget::new(&clock, SHORT),
        StopIntent::Stop,
        Update,
        &mut FakeHost::default(),
        &mut runner,
    );
    assert_eq!(result.exit, 0, "the disable read-back matched");
    assert_eq!(result.login_start, Unreadable, "the final read failed");
    let last = runner.calls.len() - 1;
    assert!(runner.calls[last - 1].starts_with("powershell.exe "));
    assert!(runner.calls[last].ends_with("/XML"));
}

#[test]
fn stop_waits_for_daemon_then_both_rosters_without_signalling() {
    for platform in PLATFORMS {
        let fixture = Fixture::new(platform);
        let clock = FakeClock::default();
        let mut runner = fixture.runner(&clock);
        let mut container = entry("container", 53);
        container.container = Some(Default::default());
        let mut host = FakeHost {
            list: Some(list(Vec::new())),
            rosters: VecDeque::from([
                Ok(Some(roster(vec![
                    entry("old", 50),
                    entry("reused", 51),
                    entry("hidden", 52),
                    container,
                ]))),
                Ok(Some(roster(vec![entry("fresh", 54)]))),
            ]),
            processes: BTreeMap::from([
                (42, ProcessReading::Alive(1234)),
                (50, ProcessReading::Alive(11)),
                (51, ProcessReading::Alive(12)),
                (52, ProcessReading::Unreadable),
                (54, ProcessReading::Alive(11)),
            ]),
            image_reasons: BTreeMap::from([(54, SurvivorReason::ExecutableChanged)]),
            ..FakeHost::default()
        };
        let timeout = Duration::from_secs(61);
        let result = fixture.lock("ck stack stop").stop_inner(
            Budget::new(&clock, timeout),
            StopIntent::Stop,
            Update,
            &mut host,
            &mut runner,
        );
        assert_eq!(result.exit, 1);
        assert!(result.daemon_past_bound);
        assert_eq!(result.login_start, Off);
        assert_eq!(clock.elapsed(), timeout);
        assert_eq!(runner.mutations(), [stop_call(&fixture.stack)]);
        assert!(!runner.calls.iter().any(|call| call.contains("intent")));
        assert_eq!(&host.reads[..3], ["list", "roster", "daemon identity"]);
        let fresh = host
            .reads
            .iter()
            .rposition(|read| *read == "roster")
            .unwrap();
        assert_eq!(host.reads[fresh - 1], "daemon identity");
        assert_eq!(host.reads[fresh + 1], "child identity");
        assert_eq!(
            result
                .survivors
                .iter()
                .map(|child| (child.name.as_str(), child.reason))
                .collect::<Vec<_>>(),
            [
                ("old", None),
                ("hidden", Some(SurvivorReason::IdentityUnreadable)),
                ("container", Some(SurvivorReason::ContainerUnproven)),
                ("fresh", Some(SurvivorReason::ExecutableChanged)),
            ]
        );
        let human = result.human(true);
        for line in [
            "old (process 50) is still running.",
            "hidden (process 52) may still be running.",
            " or a program it started may still be running.",
        ] {
            assert!(human.contains(line), "{human}");
        }
        assert!(fixture.marker().exists());
        let json = serde_json::to_value(result).unwrap();
        let survivor = json["survivors"][0].as_object().unwrap();
        let keys = ["executable", "name", "pid", "reason", "start_time", "state"];
        assert_eq!(survivor.len(), keys.len());
        assert!(keys.iter().all(|key| survivor.contains_key(*key)));
    }
}

#[test]
fn stop_does_not_count_a_daemon_gone_after_its_epoch_moves() {
    let fixture = Fixture::new(RuntimePlatform::Linux);
    let clock = FakeClock::default();
    let mut runner = fixture.runner(&clock);
    let mut host = FakeHost {
        list: Some(list(Vec::new())),
        processes: BTreeMap::from([(42, ProcessReading::Alive(123))]),
        // Raw start ticks are fixed; the projected boot time advances by two seconds.
        daemon_epochs: VecDeque::from([1234, 3234]),
        ..FakeHost::default()
    };
    let result = fixture.lock("ck stack stop").stop_inner(
        Budget::new(&clock, Duration::from_secs(61)),
        StopIntent::Stop,
        Update,
        &mut host,
        &mut runner,
    );
    assert!(result.daemon_past_bound);
    assert_eq!(result.exit, 1);
    assert_eq!(host.daemon_epoch(42), Some(3234));
}

#[test]
fn stop_reports_roster_errors_but_still_marks_a_stopped_manager() {
    for platform in PLATFORMS {
        for (data, expected) in [
            (Some("{"), Some(RosterErrorKind::Malformed)),
            (
                Some(r#"{"version":9,"children":[]}"#),
                Some(RosterErrorKind::UnknownVersion),
            ),
            (Some(r#"{"version":1,"children":[]}"#), None),
            (Some(r#"{"version":2,"children":[]}"#), None),
            (None, None),
        ] {
            let fixture = Fixture::new(platform);
            let path = fixture._tmp.join("live-children.json");
            if let Some(data) = data {
                fs::write(&path, data).unwrap();
            }
            let clock = FakeClock::default();
            let mut runner = fixture.runner(&clock);
            let mut host = FakeHost {
                roster_path: Some(path),
                ..FakeHost::default()
            };
            let result = fixture.lock("ck stack stop").stop_inner(
                Budget::new(&clock, SHORT),
                StopIntent::Stop,
                Update,
                &mut host,
                &mut runner,
            );
            assert_eq!(result.exit, u8::from(expected.is_some()));
            assert_eq!(result.roster_error.map(|error| error.kind), expected);
            assert!(fixture.marker().exists());
        }
        // An I/O error only in the fresh read must also fail the stop.
        let fixture = Fixture::new(platform);
        let path = fixture._tmp.join("live-children.json");
        fs::create_dir(&path).unwrap();
        let clock = FakeClock::default();
        let mut runner = fixture.runner(&clock);
        let mut host = FakeHost {
            roster_path: Some(path),
            rosters: VecDeque::from([Ok(None)]),
            ..FakeHost::default()
        };
        let result = fixture.lock("ck stack stop").stop_inner(
            Budget::new(&clock, SHORT),
            StopIntent::Stop,
            Update,
            &mut host,
            &mut runner,
        );
        assert_eq!(result.exit, 1);
        assert_eq!(
            result.roster_error.unwrap().kind,
            RosterErrorKind::Unreadable
        );
        assert!(fixture.marker().exists());
    }
}

#[test]
fn stop_checks_daemon_fallback_final_manager_and_pid_reuse() {
    for platform in PLATFORMS {
        for (final_read, connects, daemon_reading, expected, past_bound) in [
            (Seen::Idle, false, None, 0, false),
            (Seen::Idle, true, None, 1, true),
            (Seen::Live(None), false, None, 1, true),
            (
                Seen::Live(Some(88)),
                false,
                Some(ProcessReading::Gone),
                1,
                false,
            ),
            (
                Seen::Failure,
                false,
                Some(ProcessReading::Alive(1235)),
                1,
                false,
            ),
        ] {
            let fixture = Fixture::new(platform);
            let clock = FakeClock::default();
            let mut runner = fixture.runner(&clock);
            runner.default_job = final_read;
            let mut host = FakeHost {
                list: daemon_reading.map(|_| list(Vec::new())),
                connect: connects,
                processes: BTreeMap::from([(55, ProcessReading::Alive(12))]),
                rosters: VecDeque::from([Ok(Some(roster(vec![entry("reused", 55)])))]),
                ..FakeHost::default()
            };
            if let Some(reading) = daemon_reading {
                // Bind the listed birth before the manager stop, then inspect
                // the PID again after it has departed or been reused.
                host.daemon_reads = VecDeque::from([ProcessReading::Alive(100); 2]);
                host.processes.insert(42, reading);
            }
            let result = fixture.lock("ck stack stop").stop_inner(
                Budget::new(&clock, SHORT),
                StopIntent::Stop,
                Update,
                &mut host,
                &mut runner,
            );
            assert_eq!(result.exit, expected, "{platform:?} {result:?}");
            assert_eq!(result.daemon_past_bound, past_bound);
            assert!(result.survivors.is_empty());
            assert!(fixture.marker().exists());
            assert_eq!(
                result.manager_error.is_some(),
                matches!(final_read, Seen::Failure)
            );
            if platform == Macos && matches!(final_read, Seen::Live(Some(88))) {
                assert_eq!(result.relaunched_pid, Some(88));
            }
        }
    }
}

/// On a slow Mac, launchd named the service for a moment after its process had ended,
/// and an undo took that for a service that didn't stop.
#[test]
fn a_stop_waits_until_the_manager_has_forgotten_the_ended_service() {
    for (always, expected) in [(Seen::Idle, 0), (Seen::Live(Some(42)), 1)] {
        let fixture = Fixture::new(Macos);
        let clock = FakeClock::default();
        let mut runner = fixture.runner(&clock);
        runner.jobs = VecDeque::from([Seen::Live(Some(42)); 4]);
        runner.default_job = always;
        let mut host = FakeHost {
            list: Some(list(Vec::new())),
            processes: BTreeMap::from([(42, ProcessReading::Gone)]),
            daemon_reads: VecDeque::from([ProcessReading::Alive(100); 2]),
            ..FakeHost::default()
        };
        let result = fixture.lock("ck stack stop").stop_inner(
            Budget::new(&clock, Duration::from_secs(60)),
            StopIntent::Stop,
            Update,
            &mut host,
            &mut runner,
        );
        assert_eq!(result.exit, expected, "{result:?}");
        assert!(!result.daemon_past_bound);
        assert!(clock.elapsed() <= Duration::from_secs(11), "{result:?}");
        assert_eq!(result.relaunched_pid, (expected == 1).then_some(42));
    }
}

#[test]
fn a_windows_service_is_asked_to_end_itself_before_the_manager_ends_it() {
    let seconds = Duration::from_secs;
    for (platform, timeout, ends_itself, asked, cut) in [
        (Windows, STOP_TIMEOUT, true, vec![seconds(40)], false),
        (Windows, STOP_TIMEOUT, false, vec![seconds(40)], true),
        // What is left of a shorter time is for the service manager.
        (Windows, seconds(15), false, vec![seconds(5)], true),
        (Windows, seconds(10), true, vec![], true),
        // The service manager asks by itself.
        (Linux, STOP_TIMEOUT, true, vec![], true),
        (Macos, STOP_TIMEOUT, true, vec![], true),
    ] {
        let fixture = Fixture::new(platform);
        let clock = FakeClock::default();
        let mut runner = fixture.runner(&clock);
        runner.ends_itself = ends_itself;
        let result = fixture.lock("ck stack stop").stop_inner(
            Budget::new(&clock, timeout),
            StopIntent::Stop,
            Preserve,
            &mut FakeHost::default(),
            &mut runner,
        );
        assert_eq!(result.exit, 0, "{platform:?}: {result:?}");
        assert_eq!(runner.asked_to_end, asked, "{platform:?}");
        let expected = if cut {
            vec![stop_call(&fixture.stack)]
        } else {
            Vec::new()
        };
        assert_eq!(runner.mutations(), expected, "{platform:?}");
        assert!(fixture.marker().exists());
    }
}

#[test]
fn revert_restart_intent_is_announced_before_the_manager_stop() {
    for platform in PLATFORMS {
        let fixture = Fixture::new(platform);
        let clock = FakeClock::default();
        let mut runner = fixture.runner(&clock);
        let mut host = FakeHost {
            list: Some(list(Vec::new())),
            ..FakeHost::default()
        };
        let result = fixture.lock("ck window revert").stop_inner(
            Budget::new(&clock, Duration::from_secs(3)),
            StopIntent::Restart,
            Preserve,
            &mut host,
            &mut runner,
        );
        assert_eq!(result.exit, 0);
        assert_eq!(runner.calls[0], "shutdown intent restart");
        assert_eq!(runner.mutations(), [stop_call(&fixture.stack)]);
        assert!(runner.login_sets().is_empty());
        assert_eq!(result.login_start, On);
    }
}

#[test]
fn restart_prompts_once_and_refuses_before_checking_the_window_or_changing_state() {
    let fixture = Fixture::new(Linux);
    let clock = FakeClock::default();
    let held = fixture.lock("another stack command");
    for (outcome, refusal) in [
        (Outcome::Declined, json!("presence_declined")),
        (Outcome::NoPresence, json!("presence_unavailable")),
        (Outcome::Approved, Value::Null),
    ] {
        let mut presence = FakePresence {
            texts: Vec::new(),
            outcome,
        };
        let mut runner = fixture.runner(&clock);
        let result = fixture
            .stack
            .restart_with(&mut presence, &mut runner, |_, _| {
                panic!("a prompt or lock refusal must not reach the window check")
            });
        assert_eq!(
            presence.texts,
            ["Allow `ck stack restart` to restart CortexKit?"]
        );
        assert_eq!(result.exit, 2);
        if refusal.is_null() {
            assert!(result
                .message
                .as_deref()
                .unwrap()
                .contains("another stack command"));
        }
        let json = serde_json::to_value(result).unwrap();
        assert_eq!(json["refusal"], refusal);
        assert_eq!(json["login_start"], "on");
        assert!(runner.mutations().is_empty() && runner.login_sets().is_empty());
        assert!(!fixture.marker().exists());
    }
    drop(held);
}

#[test]
fn restart_refuses_unsafe_state_before_either_leg() {
    for platform in PLATFORMS {
        for (manager, marked, login, blocked_window, message) in [
            (Seen::Failure, false, On, false, None),
            (Seen::Idle, true, On, false, Some("CortexKit was stopped by you; use ck stack start.")),
            (Seen::Live(None), false, Off, false, Some("Login start is off, so a restart could leave CortexKit stopped at sign-in. Run ck stack stop, then ck stack start.")),
            (Seen::Live(None), false, Unreadable, false, Some("Login start is unknown, so a restart could leave CortexKit stopped at sign-in. Run ck stack stop, then ck stack start.")),
            (Seen::Live(None), false, On, true, Some("window blocked is reverting")),
        ] {
            let fixture = Fixture::new(platform);
            let clock = FakeClock::default();
            let mut runner = fixture.runner(&clock);
            runner.jobs.push_back(manager);
            runner.login = login;
            if marked {
                fs::write(fixture.marker(), "stopped by the person").unwrap();
            }
            let mut host = FakeHost::default();
            let result = fixture.stack.restart_with(
                &mut FakePresence { texts: Vec::new(), outcome: Outcome::Approved },
                &mut runner,
                |locked, runner| locked.restart_steps(&clock, SHORT, || {
                    if blocked_window {
                        WindowCheck::Reverting { id: "blocked".into() }
                    } else {
                        WindowCheck::Open
                    }
                }, &mut host, runner),
            );
            assert_eq!(result.exit, 2, "{platform:?}: {result:?}");
            assert_eq!(result.message.as_deref(), message);
            assert_eq!(result.manager_error.is_some(), message.is_none());
            assert_eq!(result.login_start, login);
            assert_eq!(result.refusal, None);
            assert!(host.reads.is_empty());
            assert!(runner.mutations().is_empty() && runner.login_sets().is_empty());
            assert_eq!(fs::read_to_string(fixture.marker()).ok().as_deref(), marked.then_some("stopped by the person"));
        }
    }
}

#[test]
fn restart_uses_a_separate_stop_budget_and_keeps_stale_marker() {
    for platform in PLATFORMS {
        let fixture = Fixture::new(platform);
        fs::write(fixture.marker(), "stale marker").unwrap();
        let clock = FakeClock::default();
        let mut runner = fixture.runner(&clock);
        let bootstraps = platform == Macos;
        let stopped = if bootstraps { Seen::Absent } else { Seen::Idle };
        runner.jobs = VecDeque::from([Seen::Live(None), stopped, stopped]);
        runner.unanswered_restart = true;
        let stop_delay = Duration::from_secs(3);
        let stop_verb = match platform {
            Macos => "bootout",
            Linux => "stop",
            Windows => "/End",
        };
        runner.slow = Some((stop_verb, stop_delay));
        let unchecked = wire(
            "unchecked",
            "Running",
            true,
            SupervisorHealthStatus::Unknown,
        );
        let mut host = FakeHost {
            list_replies: VecDeque::from([list(vec![])]),
            list: Some(list(vec![unchecked])),
            rosters: VecDeque::from([Ok(None), Ok(None)]),
            processes: BTreeMap::from([(50, ProcessReading::Alive(11))]),
            ..FakeHost::default()
        };
        seed_roster(
            &mut host,
            fixture._tmp.join("live-children.json"),
            vec![entry("unchecked", 50)],
        );
        let mut presence = FakePresence {
            texts: Vec::new(),
            outcome: Outcome::Approved,
        };
        let result = fixture
            .stack
            .restart_with(&mut presence, &mut runner, |locked, runner| {
                locked.restart_steps(
                    &clock,
                    SHORT,
                    || {
                        let holder =
                            fs::read_to_string(fixture.stack.root.join("stack.lock.holder"))
                                .unwrap();
                        assert!(holder.contains("ck stack restart"));
                        WindowCheck::Open
                    },
                    &mut host,
                    runner,
                )
            });
        assert_eq!(
            presence.texts,
            ["Allow `ck stack restart` to restart CortexKit?"]
        );
        assert_eq!(result.exit, 0, "{platform:?}: {result:?}");
        assert_eq!(result.not_health_checked, ["unchecked"]);
        assert_eq!(result.login_start, On);
        assert!(!result.marker_removed);
        assert_eq!(clock.elapsed(), stop_delay + DAEMON_REQUEST_BOUND + SHORT);
        let announcement = runner
            .calls
            .iter()
            .position(|call| call == "shutdown intent restart")
            .unwrap();
        let stop = stop_call(&fixture.stack);
        assert!(announcement < runner.calls.iter().position(|call| call == &stop).unwrap());
        assert_eq!(
            runner.mutations(),
            [stop, start_call(&fixture.stack, bootstraps)]
        );
        assert!(runner.login_sets().is_empty());
        assert_eq!(
            fs::read_to_string(fixture.marker()).unwrap(),
            "stale marker"
        );
    }
}

#[test]
fn restart_does_not_start_after_an_unsuccessful_stop() {
    for platform in PLATFORMS {
        for fail_stop in [true, false] {
            let fixture = Fixture::new(platform);
            let clock = FakeClock::default();
            let mut runner = fixture.runner(&clock);
            runner.default_job = Seen::Live(None);
            runner.fail_stop = fail_stop;
            // A module that is left doesn't excuse a service that is.
            let mut carried = entry("thalamus-harness", 50);
            carried.cgroup_name = Some("m-thalamus-harness_1".into());
            let mut host = FakeHost {
                rosters: VecDeque::from([Ok(Some(roster(vec![carried])))]),
                ..FakeHost::default()
            };
            let result = fixture.stack.restart_with(
                &mut FakePresence {
                    texts: Vec::new(),
                    outcome: Outcome::Approved,
                },
                &mut runner,
                |locked, runner| {
                    locked.restart_steps(&clock, SHORT, || WindowCheck::NoWindow, &mut host, runner)
                },
            );
            assert_eq!(result.exit, 1);
            assert_eq!(result.manager_error.is_some(), fail_stop);
            assert_eq!(result.daemon_past_bound, !fail_stop);
            assert_eq!(result.survivors.len(), usize::from(!fail_stop));
            assert_eq!(runner.mutations(), [stop_call(&fixture.stack)]);
            assert!(runner.login_sets().is_empty());
            assert!(!runner
                .calls
                .iter()
                .any(|call| call == "shutdown intent restart"));
            assert!(!fixture.marker().exists());
        }
    }
}

/// The service has ended and only a module can't be proven gone: the starting
/// service deals with that one, so the others must not stay off.
#[test]
fn restart_starts_again_when_only_a_module_is_not_proven_gone() {
    for platform in PLATFORMS {
        let fixture = Fixture::new(platform);
        let clock = FakeClock::default();
        let mut runner = fixture.runner(&clock);
        let stopped = if platform == Macos {
            Seen::Absent
        } else {
            Seen::Idle
        };
        runner.jobs = VecDeque::from([Seen::Live(None), stopped, stopped]);
        let mut carried = entry("thalamus-harness", 50);
        carried.cgroup_name = Some("m-thalamus-harness_1".into());
        let mut host = FakeHost {
            list_replies: VecDeque::from([list(vec![])]),
            list: Some(list(vec![])),
            rosters: VecDeque::from([
                Ok(Some(roster(vec![carried]))),
                Ok(None),
                Ok(None),
                Ok(None),
            ]),
            ..FakeHost::default()
        };
        let result = fixture.stack.restart_with(
            &mut FakePresence {
                texts: Vec::new(),
                outcome: Outcome::Approved,
            },
            &mut runner,
            |locked, runner| {
                locked.restart_steps(&clock, SHORT, || WindowCheck::NoWindow, &mut host, runner)
            },
        );
        assert_eq!(result.exit, 0, "{platform:?}: {result:?}");
        assert_eq!(
            runner.mutations(),
            [
                stop_call(&fixture.stack),
                start_call(&fixture.stack, platform == Macos)
            ]
        );
        assert!(result.survivors.is_empty());
        assert_eq!(
            result.human_restart(),
            "Stack restarted.\nThird-Party Harnesses may not have ended before the restart."
        );
    }
}

/// The service records a module that keeps its container across restarts twice.
#[test]
fn a_stop_accepts_both_rows_of_a_container_that_has_emptied() {
    for module_of_the_process in ["thalamus-harness", "other"] {
        let fixture = Fixture::new(Linux);
        let clock = FakeClock::default();
        let mut runner = fixture.runner(&clock);
        let mut container = entry("thalamus-harness", 50);
        container.cgroup_name = Some("m-thalamus-harness_1".into());
        container.container = Some(subc_daemon::ContainerIdentity::default());
        let mut process = entry(module_of_the_process, 50);
        process.cgroup_name = container.cgroup_name.clone();
        let mut host = FakeHost {
            rosters: VecDeque::from([Ok(Some(roster(vec![container, process])))]),
            recorded_containers_are_empty: true,
            ..FakeHost::default()
        };
        let result = fixture.lock("ck stack stop").stop_inner(
            Budget::new(&clock, Duration::from_secs(61)),
            StopIntent::Stop,
            Update,
            &mut host,
            &mut runner,
        );
        let left: Vec<_> = result.survivors.iter().map(|row| &row.name).collect();
        if module_of_the_process == "other" {
            assert_eq!(left, ["other"]);
        } else {
            assert!(left.is_empty(), "{left:?}");
            assert_eq!(result.exit, 0, "{result:?}");
        }
    }
}

/// Windows records no place for a kept container, so nothing but the end of the
/// service says that its programs have ended.
#[test]
fn a_stop_counts_a_modules_programs_as_ended_with_the_service_that_held_them() {
    const DAEMON: u32 = 42;
    for (held_by_service, service_ends, process, stopped) in [
        (true, true, ProcessReading::Gone, true),
        (true, true, ProcessReading::Alive(11), false),
        (true, false, ProcessReading::Gone, false),
        (false, true, ProcessReading::Gone, false),
    ] {
        let fixture = Fixture::new(Linux);
        let clock = FakeClock::default();
        let mut runner = fixture.runner(&clock);
        let mut container = entry("thalamus-harness", 50);
        container.container = Some(subc_daemon::ContainerIdentity::default());
        let rows = vec![container, entry("thalamus-harness", 50)];
        let mut daemon_reads = VecDeque::from([ProcessReading::Alive(1), ProcessReading::Alive(1)]);
        if service_ends {
            daemon_reads.push_back(ProcessReading::Gone);
        }
        let mut host = FakeHost {
            list: Some(list(Vec::new())),
            daemon_reads,
            processes: BTreeMap::from([(DAEMON, ProcessReading::Alive(1)), (50, process)]),
            rosters: VecDeque::from([Ok(Some(roster(rows.clone()))), Ok(Some(roster(rows)))]),
            programs_end_with_the_service: held_by_service,
            ..FakeHost::default()
        };
        let result = fixture.lock("ck stack stop").stop_inner(
            Budget::new(&clock, Duration::from_secs(61)),
            StopIntent::Stop,
            Update,
            &mut host,
            &mut runner,
        );
        assert_eq!(result.daemon_past_bound, !service_ends, "{result:?}");
        assert_eq!(result.survivors.is_empty(), stopped, "{result:?}");
        assert_eq!(result.exit == 0, stopped, "{result:?}");
    }
}

/// Only the container's row says where the container is.
#[test]
fn a_process_row_takes_the_container_of_its_own_cgroup() {
    let row = |module: &str, pid, cgroup: Option<&str>, contained: bool| {
        let mut child = entry(module, pid);
        child.cgroup_name = cgroup.map(str::to_owned);
        child.container = contained.then(|| subc_daemon::ContainerIdentity {
            pgid: Some(pid),
            ..Default::default()
        });
        (child, false)
    };
    let mut children = [
        row("harness", 50, Some("harness_1"), true),
        row("harness", 60, Some("harness_1"), false),
        row("harness", 70, Some("harness_2"), false),
        row("other", 80, Some("harness_1"), false),
        row("harness", 90, None, false),
    ];
    share_containers(&mut children);
    let groups: Vec<_> = children
        .iter()
        .map(|(child, _)| {
            child
                .container
                .as_ref()
                .and_then(|container| container.pgid)
        })
        .collect();
    assert_eq!(groups, [Some(50), Some(50), None, None, None]);
}

#[test]
fn restart_start_failure_rechecks_manager_and_reports_health_or_stop() {
    for platform in PLATFORMS {
        for (manager_after_start, fail_start, budget, module_health, message) in [
            (Seen::Live(None), false, SHORT, Some(SupervisorHealthStatus::Failing), "CortexKit restarted but is not healthy: index"),
            (Seen::Live(None), false, SHORT, None, "CortexKit restarted but is not healthy: the service did not answer supervisor.list by the deadline"),
            (Seen::Idle, true, SHORT, None, "CortexKit is stopped; it starts at the next sign-in or with ck stack start"),
            (Seen::Failure, false, Duration::ZERO, None, "CortexKit is stopped; it starts at the next sign-in or with ck stack start"),
        ] {
            let fixture = Fixture::new(platform);
            let clock = FakeClock::default();
            let mut runner = fixture.runner(&clock);
            runner.jobs = VecDeque::from([Seen::Idle, Seen::Idle, manager_after_start]);
            runner.fail_start = fail_start;
            let list = module_health.map(|health| list(vec![wire("index", "Running", true, health).with_last_probe_ms(Some(1))]));
            let mut host = FakeHost {
                list,
                processes: BTreeMap::from([(50, ProcessReading::Alive(11))]),
                ..FakeHost::default()
            };
            seed_roster(&mut host, fixture._tmp.join("live-children.json"), vec![entry("index", 50)]);
            let result = fixture.stack.restart_with(
                &mut FakePresence { texts: Vec::new(), outcome: Outcome::Approved },
                &mut runner,
                |locked, runner| locked.restart_steps(&clock, budget, || WindowCheck::NoWindow, &mut host, runner),
            );
            assert_eq!(result.exit, 1, "{platform:?}: {result:?}");
            assert_eq!(result.message.as_deref().unwrap().lines().next(), Some(message));
            assert_eq!(result.login_start, On);
            assert_eq!(result.refusal, None);
            assert!(runner.jobs.is_empty(), "restart did not recheck the manager");
            assert_eq!(result.unhealthy == ["index"], module_health.is_some());
            assert_eq!(result.daemon_unreachable, matches!(manager_after_start, Seen::Live(_)) && module_health.is_none());
            if budget.is_zero() {
                assert!(runner.mutations().is_empty());
            } else {
                assert_eq!(runner.mutations(), [start_call(&fixture.stack, false)]);
            }
            assert!(runner.login_sets().is_empty());
            assert!(!fixture.marker().exists());
        }
    }
}

#[test]
fn a_start_that_systemd_gave_up_on_ends_at_once_with_the_reason() {
    for gave_up in [true, false] {
        let fixture = Fixture::new(Linux);
        let clock = FakeClock::default();
        let mut runner = fixture.runner(&clock);
        runner.gave_up = gave_up;
        let result = fixture.lock("ck stack start").start_inner(
            Budget::new(&clock, SHORT),
            Update,
            || WindowCheck::NoWindow,
            &mut FakeHost::default(),
            &mut runner,
        );
        assert_eq!(result.exit, 1);
        assert!(result.daemon_unreachable);
        let shown = result.human(false);
        let reason = "The CortexKit service couldn't start: the settings can't be read";
        assert_eq!(shown.contains(reason), gave_up, "{shown}");
        assert_eq!(shown.contains("by the deadline"), !gave_up, "{shown}");
        assert_eq!(
            clock.elapsed(),
            if gave_up { Duration::ZERO } else { SHORT }
        );
    }
}

#[test]
fn start_refusal_order_protects_the_marker_until_the_job_is_stale() {
    for platform in PLATFORMS {
        for (seen, window, connects, removed, evidence) in [
            (
                Seen::Failure,
                WindowCheck::Reverting {
                    id: "blocked".into(),
                },
                true,
                false,
                "Service manager:",
            ),
            (
                Seen::Live(None),
                WindowCheck::Reverting {
                    id: "in-progress".into(),
                },
                true,
                false,
                "window in-progress is reverting",
            ),
            (
                Seen::Live(None),
                WindowCheck::RevertInterrupted { id: "held".into() },
                true,
                false,
                "window held has an interrupted revert; run `ck upgrade --undo` to finish it",
            ),
            (
                Seen::Live(None),
                WindowCheck::Unreadable {
                    id: "bad".into(),
                    error: "torn".into(),
                },
                true,
                false,
                "window bad is unreadable: torn",
            ),
            (
                Seen::Live(None),
                WindowCheck::Open,
                false,
                true,
                "reports the service live",
            ),
            (
                Seen::Live(Some(99)),
                WindowCheck::NoWindow,
                false,
                true,
                "reports the service live",
            ),
            (
                Seen::Idle,
                WindowCheck::NoWindow,
                true,
                false,
                "already answering connections",
            ),
        ] {
            let fixture = Fixture::new(platform);
            fs::write(fixture.marker(), "unchanged").unwrap();
            let clock = FakeClock::default();
            let mut runner = fixture.runner(&clock);
            runner.default_job = seen;
            runner.login = Off;
            let checked = Cell::new(false);
            let mut host = FakeHost {
                connect: connects,
                ..FakeHost::default()
            };
            let result = fixture.lock("ck stack start").start_inner(
                Budget::new(&clock, SHORT),
                Update,
                || {
                    checked.set(true);
                    window
                },
                &mut host,
                &mut runner,
            );
            assert_eq!(result.exit, 2);
            assert_eq!(result.refusal, None);
            assert_eq!(checked.get(), !matches!(seen, Seen::Failure));
            assert_eq!(
                host.reads,
                if matches!(seen, Seen::Idle) {
                    vec!["connect"]
                } else {
                    vec![]
                }
            );
            assert!(result.human(false).contains(evidence));
            assert_eq!(result.marker_removed, removed);
            assert_eq!(fixture.marker().exists(), !removed);
            assert!(runner.mutations().is_empty());
            if removed {
                assert_eq!(runner.login_sets(), [login_set_call(&fixture.stack, true)]);
                assert_eq!(result.login_start, On);
            } else {
                assert!(runner.login_sets().is_empty());
                assert_eq!(fs::read_to_string(fixture.marker()).unwrap(), "unchanged");
                let expected = if platform == Linux && matches!(seen, Seen::Failure) {
                    Unreadable
                } else {
                    Off
                };
                assert_eq!(result.login_start, expected);
            }
        }
    }
}

#[test]
fn start_deadline_and_foreign_fragment_refuse_without_enabling_login_start() {
    for (expired, foreign_fragment, exit, message) in [
        (true, false, 2, "deadline passed before starting the stack"),
        (false, true, 1, "foreign.service"),
    ] {
        let fixture = Fixture::new(Linux);
        fs::write(fixture.marker(), "stop").unwrap();
        let clock = FakeClock::default();
        let mut runner = fixture.runner(&clock);
        runner.login = Off;
        runner.foreign_fragment = foreign_fragment;
        let result = fixture.lock("ck stack start").start_inner(
            Budget::new(&clock, SHORT),
            Update,
            || {
                if expired {
                    clock.sleep(SHORT);
                }
                WindowCheck::NoWindow
            },
            &mut FakeHost::default(),
            &mut runner,
        );
        assert_eq!(result.exit, exit);
        assert_eq!(result.refusal, None);
        assert_eq!(result.login_start, Off);
        assert!(result.human(false).contains(message));
        assert_eq!(fs::read_to_string(fixture.marker()).unwrap(), "stop");
        assert!(runner.login_sets().is_empty());
        assert!(runner.mutations().is_empty());
    }
}

#[test]
fn start_enable_readback_failure_launches_nothing_and_only_live_job_clears_marker() {
    for platform in PLATFORMS {
        for live in [false, true] {
            for setting in [Off, Unreadable] {
                let fixture = Fixture::new(platform);
                fs::write(fixture.marker(), "stop").unwrap();
                let clock = FakeClock::default();
                let mut runner = fixture.runner(&clock);
                runner.login = Off;
                runner.enable = Some((false, setting));
                if live {
                    runner.default_job = Seen::Live(None);
                }
                let result = fixture.lock("ck stack start").start_inner(
                    Budget::new(&clock, SHORT),
                    Update,
                    || WindowCheck::NoWindow,
                    &mut FakeHost::default(),
                    &mut runner,
                );
                assert_eq!(result.exit, if live { 2 } else { 1 });
                assert_eq!(result.login_start, setting);
                assert_eq!(result.marker_removed, live);
                assert_eq!(fixture.marker().exists(), !live);
                assert!(result
                    .human(false)
                    .contains(&format!("login start is {setting}")));
                assert_eq!(runner.login_sets(), [login_set_call(&fixture.stack, true)]);
                assert!(runner.mutations().is_empty());
            }
        }
    }
}

#[test]
fn start_failed_launch_reports_failed_disable_when_marker_was_present() {
    for platform in PLATFORMS {
        for (marker, setting, message) in [
            (true, On, Some("CortexKit did not start and will start at the next sign-in.")),
            (true, Unreadable, Some("CortexKit did not start; whether it starts at the next sign-in could not be read.")),
            (false, On, None),
        ] {
            let fixture = Fixture::new(platform);
            if marker {
                fs::write(fixture.marker(), "stop").unwrap();
            }
            let clock = FakeClock::default();
            let mut runner = fixture.runner(&clock);
            runner.login = Off;
            runner.fail_start = true;
            runner.disable = Some((false, setting));
            let result = fixture.lock("ck stack start").start_inner(
                Budget::new(&clock, SHORT),
                Update,
                || WindowCheck::NoWindow,
                &mut FakeHost::default(),
                &mut runner,
            );
            assert_eq!(result.exit, 1);
            assert_eq!(result.login_start, setting);
            assert_eq!(result.message.as_deref(), message);
            assert!(result.manager_error.unwrap().contains("cannot start"));
            assert!(!runner.started && !result.marker_removed);
            if marker {
                assert_eq!(fs::read_to_string(fixture.marker()).unwrap(), "stop");
                assert_eq!(runner.login_sets(), [login_set_call(&fixture.stack, true), login_set_call(&fixture.stack, false)]);
            } else {
                assert!(!fixture.marker().exists());
                assert_eq!(runner.login_sets(), [login_set_call(&fixture.stack, true)]);
            }
        }
    }
}

#[test]
fn start_deadline_distinguishes_manager_failure_unreachable_and_empty() {
    for platform in PLATFORMS {
        for (fail_start, answers, exit) in [(true, false, 1), (false, false, 1), (false, true, 0)] {
            let fixture = Fixture::new(platform);
            fs::write(fixture.marker(), "stop").unwrap();
            let clock = FakeClock::default();
            let mut runner = fixture.runner(&clock);
            runner.default_job = if platform == Macos {
                Seen::Absent
            } else {
                Seen::Idle
            };
            runner.fail_start = fail_start;
            runner.login = Off;
            runner.enable = Some((true, On));
            runner.disable = Some((true, Off));
            let mut host = FakeHost {
                list: answers.then(|| list(vec![])),
                ..FakeHost::default()
            };
            let result = fixture.lock("ck stack start").start_inner(
                Budget::new(&clock, SHORT),
                Update,
                || WindowCheck::NoWindow,
                &mut host,
                &mut runner,
            );
            assert_eq!(runner.mutations(), [start_call(&fixture.stack, true)]);
            assert_eq!(fixture.marker().exists(), fail_start);
            assert_eq!(result.exit, exit);
            assert_eq!(runner.started, !fail_start);
            assert_eq!(result.login_start, if fail_start { Off } else { On });
            let mut expected = vec![login_set_call(&fixture.stack, true)];
            if fail_start {
                expected.push(login_set_call(&fixture.stack, false));
            }
            assert_eq!(runner.login_sets(), expected);
            let launch = start_call(&fixture.stack, true);
            let enable = login_set_call(&fixture.stack, true);
            let pos = runner
                .calls
                .iter()
                .position(|call| *call == launch)
                .unwrap();
            assert_eq!(
                runner.calls[pos - 2],
                enable,
                "enable and read back before launch"
            );
            if fail_start {
                assert_eq!(runner.calls[pos + 1], login_set_call(&fixture.stack, false));
            }
            assert_eq!(result.daemon_unreachable, !answers && !fail_start);
            assert_eq!(
                clock.elapsed(),
                if result.daemon_unreachable {
                    SHORT
                } else {
                    Duration::ZERO
                }
            );
            assert_eq!(result.manager_error.is_some(), fail_start);
            if fail_start {
                assert!(result
                    .manager_error
                    .as_ref()
                    .unwrap()
                    .contains("cannot start"));
                assert!(result.human(false).contains("cannot start"));
            }
            let json = serde_json::to_value(result).unwrap();
            assert_eq!(json["schema"], "ck.stack.result/v1");
            assert_eq!(json["exit"], exit);
            assert_eq!(json["login_start"], if fail_start { "off" } else { "on" });
            assert!(json["refusal"].is_null());
            for key in [
                "survivors",
                "unhealthy",
                "not_health_checked",
                "degraded",
                "restored",
                "marker_removed",
                "daemon_unreachable",
                "daemon_past_bound",
                "relaunched_pid",
                "manager_error",
                "roster_error",
            ] {
                assert!(json.get(key).is_some(), "missing result key {key}");
            }
        }
    }
}

#[test]
fn revert_start_preserves_login_start() {
    let fixture = Fixture::new(Linux);
    fs::write(fixture.marker(), "stop").unwrap();
    let clock = FakeClock::default();
    let mut runner = fixture.runner(&clock);
    runner.login = Off;
    let result = fixture.lock("ck window revert").start_inner(
        Budget::new(&clock, SHORT),
        Preserve,
        || WindowCheck::NoWindow,
        &mut FakeHost {
            list: Some(list(vec![])),
            ..FakeHost::default()
        },
        &mut runner,
    );
    assert_eq!(result.exit, 0);
    assert_eq!(result.login_start, Off);
    assert!(runner.login_sets().is_empty());
    assert!(runner.started && result.marker_removed);
}

#[test]
fn start_classifies_health_and_expected_modules_at_the_injected_deadline() {
    use SupervisorHealthStatus::{Failing, Ok as Healthy, Unknown};
    for platform in PLATFORMS {
        for scenario in 0..3 {
            let fixture = Fixture::new(platform);
            let clock = FakeClock::default();
            let mut runner = fixture.runner(&clock);
            let mut modules = vec![
                wire("approved", "Running", true, Healthy)
                    .with_configured_enabled(Some(true))
                    .with_last_probe_ms(Some(1)),
                wire("not-approved", "Failed", false, Failing).with_configured_enabled(Some(false)),
                wire("process-only", "Running", true, Unknown).with_protocol(ModuleProtocol::None),
            ];
            modules[0].enabled = false;
            let mut children = vec![entry("approved", 50), entry("process-only", 51)];
            if scenario > 0 {
                modules.push(wire("not-probed", "Running", false, Unknown));
                children.push(entry("not-probed", 52));
            }
            if scenario > 1 {
                modules.extend([
                    wire("probe-failed", "Running", true, Failing).with_last_probe_ms(Some(1)),
                    wire("probe-unknown", "Running", true, Unknown).with_last_probe_ms(Some(1)),
                    wire("http", "Running", true, Unknown).with_protocol(ModuleProtocol::None),
                    wire("down", "Restarting", false, Healthy),
                    wire("no-roster-pid", "Running", true, Healthy).with_last_probe_ms(Some(1)),
                ]);
                children.extend([
                    entry("probe-failed", 53),
                    entry("probe-unknown", 54),
                    entry("http", 55),
                ]);
            }
            let mut host = FakeHost {
                list: Some(list(modules)),
                config: BTreeMap::from([
                    ("not-approved".into(), true),
                    ("process-only".into(), false),
                    ("http".into(), true),
                ]),
                processes: children
                    .iter()
                    .map(|child| (child.pid, ProcessReading::Alive(11)))
                    .collect(),
                ..FakeHost::default()
            };
            seed_roster(&mut host, fixture._tmp.join("live-children.json"), children);
            fs::write(fixture.marker(), "stop").unwrap();
            let result = fixture.lock("ck stack start").start_inner(
                Budget::new(&clock, SHORT),
                Update,
                || WindowCheck::NoWindow,
                &mut host,
                &mut runner,
            );
            assert_eq!(
                clock.elapsed(),
                if scenario == 0 { Duration::ZERO } else { SHORT }
            );
            assert_eq!(result.exit, u8::from(scenario > 1));
            assert_eq!(result.login_start, On);
            assert!(runner.started && result.marker_removed && !fixture.marker().exists());
            assert!(host.health_limits.is_empty());
            let human = result.human(false);
            let json = serde_json::to_value(&result).unwrap();
            if scenario > 0 {
                assert!(human.contains("Running, not health-checked: not-probed"));
                assert_eq!(json["not_health_checked"], json!(["not-probed"]));
            }
            if scenario > 1 {
                assert!(human
                    .contains("Unhealthy: probe-failed, probe-unknown, http, down, no-roster-pid"));
                assert!(
                    human.contains("supervisor.list reports serving; roster reports no live entry")
                );
                assert_eq!(
                    json["unhealthy"],
                    json!([
                        "probe-failed",
                        "probe-unknown",
                        "http",
                        "down",
                        "no-roster-pid"
                    ])
                );
            }
        }
    }
}

#[test]
fn start_lists_degraded_at_deadline_without_failing() {
    use SupervisorHealthStatus::{Degraded, Ok as Healthy};
    let note = "7 sessions waiting for the previous lease to expire";
    for platform in PLATFORMS {
        for cached_status in [Some(Degraded), Some(Healthy), None] {
            let fixture = Fixture::new(platform);
            let clock = FakeClock::default();
            let mut runner = fixture.runner(&clock);
            let module = wire("index", "Running", true, Degraded).with_last_probe_ms(Some(1));
            let mut host = FakeHost {
                list: Some(list(vec![module])),
                cached_health: cached_status.into_iter().map(|status| {
                    serde_json::from_value(json!({
                        "module_id": "index", "status": status, "detail": note, "consecutive_failures": 0,
                    })).unwrap()
                }).collect(),
                processes: BTreeMap::from([(50, ProcessReading::Alive(11))]),
                ..FakeHost::default()
            };
            seed_roster(
                &mut host,
                fixture._tmp.join("live-children.json"),
                vec![entry("index", 50)],
            );
            fs::write(fixture.marker(), "stop").unwrap();
            let result = fixture.lock("ck stack start").start_inner(
                Budget::new(&clock, SHORT),
                Update,
                || WindowCheck::NoWindow,
                &mut host,
                &mut runner,
            );
            assert_eq!(clock.elapsed(), SHORT);
            assert_eq!(
                result.exit, 0,
                "a running degraded module must not fail start"
            );
            assert!(result.unhealthy.is_empty());
            assert_eq!(result.login_start, On);
            assert!(runner.started && result.marker_removed && !fixture.marker().exists());
            assert_eq!(host.health_limits, [SHORT]);
            let detail = (cached_status == Some(Degraded)).then_some(note);
            let human = result.human(false);
            assert!(human.contains("index: running, degraded"));
            assert_eq!(
                human.contains(&format!("running, degraded: {note}")),
                detail.is_some()
            );
            assert_eq!(
                serde_json::to_value(result).unwrap()["degraded"],
                json!([{"name": "index", "detail": detail}])
            );
        }
    }
}

#[test]
fn start_waits_a_moment_for_parts_that_are_only_degraded() {
    use SupervisorHealthStatus::{Degraded, Failing, Ok as Healthy};
    let state =
        |name: &str, health| wire(name, "Running", true, health).with_last_probe_ms(Some(1));
    let polls = (super::DEGRADED_SETTLE.as_millis() / POLL.as_millis()) as usize;
    // The second part is still failing in the first replies, then turns degraded and
    // later healthy. Each change starts the short wait again.
    let run = |replies: Vec<Vec<SupervisorEntry>>, last: Vec<SupervisorEntry>, no_list_at| {
        let fixture = Fixture::new(Linux);
        let clock = FakeClock::default();
        let mut runner = fixture.runner(&clock);
        let mut host = FakeHost {
            list_replies: replies.into_iter().map(list).collect(),
            list: Some(list(last)),
            no_list_at,
            processes: BTreeMap::from([
                (50, ProcessReading::Alive(11)),
                (51, ProcessReading::Alive(11)),
            ]),
            ..FakeHost::default()
        };
        seed_roster(
            &mut host,
            fixture._tmp.join("live-children.json"),
            vec![entry("index", 50), entry("tools", 51)],
        );
        let result = fixture.lock("ck stack start").start_inner(
            Budget::new(&clock, Duration::from_secs(120)),
            Update,
            || WindowCheck::NoWindow,
            &mut host,
            &mut runner,
        );
        (clock.elapsed(), result)
    };

    let waits = vec![state("index", Degraded), state("tools", Healthy)];
    let (took, result) = run(Vec::new(), waits.clone(), 0..0);
    assert_eq!(took, super::DEGRADED_SETTLE);
    assert_eq!(result.exit, 0);
    assert_eq!(result.degraded.len(), 1);

    let mut replies = vec![vec![state("index", Degraded), state("tools", Failing)]; 40];
    replies.extend(vec![
        vec![state("index", Degraded), state("tools", Degraded)];
        polls - 1
    ]);
    let (took, result) = run(replies, waits.clone(), 0..0);
    assert_eq!(
        took,
        POLL * (40 + polls as u32 - 1) + super::DEGRADED_SETTLE
    );
    assert_eq!(result.exit, 0);

    // The service didn't answer for a while, so it may have started again.
    let (took, result) = run(Vec::new(), waits, polls..polls + 50);
    assert_eq!(
        took,
        POLL * (polls as u32 - 1 + 50) + super::DEGRADED_SETTLE
    );
    assert_eq!(result.exit, 0);

    // A part that doesn't work is waited for as long as before.
    let (took, result) = run(
        Vec::new(),
        vec![state("index", Degraded), state("tools", Failing)],
        0..0,
    );
    assert_eq!(took, Duration::from_secs(120));
    assert_eq!(result.exit, 1);
}

#[test]
fn start_returns_early_when_degraded_module_recovers() {
    for platform in PLATFORMS {
        let fixture = Fixture::new(platform);
        let clock = FakeClock::default();
        let mut runner = fixture.runner(&clock);
        let degraded = wire("index", "Running", true, SupervisorHealthStatus::Degraded)
            .with_last_probe_ms(Some(1));
        let healthy =
            wire("index", "Running", true, SupervisorHealthStatus::Ok).with_last_probe_ms(Some(2));
        let mut host = FakeHost {
            list_replies: VecDeque::from([list(vec![degraded]), list(vec![healthy])]),
            processes: BTreeMap::from([(50, ProcessReading::Alive(11))]),
            ..FakeHost::default()
        };
        seed_roster(
            &mut host,
            fixture._tmp.join("live-children.json"),
            vec![entry("index", 50)],
        );
        let result = fixture.lock("ck stack start").start_inner(
            Budget::new(&clock, SHORT),
            Update,
            || WindowCheck::NoWindow,
            &mut host,
            &mut runner,
        );
        assert_eq!(clock.elapsed(), POLL);
        assert_eq!(result.exit, 0);
        assert_eq!(host.health_limits, [SHORT]);
        assert!(!result.human(false).contains("degraded"));
        assert_eq!(serde_json::to_value(result).unwrap()["degraded"], json!([]));
    }
}

#[test]
fn doctor_classifies_unanswered_daemon_from_manager_and_marker() {
    for (platform, seen, marker, manager, pid, service, daemon, manager_error) in [
        (
            Macos,
            Seen::Live(Some(42)),
            "stale",
            "running",
            Some(42),
            Some(("service.stale_marker", Severity::Info)),
            "daemon.unreachable",
            None,
        ),
        (
            Linux,
            Seen::Live(None),
            "absent",
            "running",
            None,
            None,
            "daemon.unreachable",
            None,
        ),
        (
            Linux,
            Seen::Idle,
            "absent",
            "loaded",
            None,
            Some(("service.not_running", Severity::Error)),
            "daemon.not_running",
            None,
        ),
        (
            Macos,
            Seen::Absent,
            "absent",
            "not_loaded",
            None,
            Some(("service.not_loaded", Severity::Error)),
            "daemon.not_running",
            None,
        ),
        (
            Windows,
            Seen::Failure,
            "absent",
            "unknown",
            None,
            Some(("service.unknown", Severity::Warning)),
            "daemon.unreachable",
            Some("Access is denied"),
        ),
        (
            Windows,
            Seen::Inconclusive,
            "unknown",
            "unknown",
            None,
            Some(("service.unknown", Severity::Warning)),
            "daemon.unreachable",
            Some("it answered \"Unknown\""),
        ),
    ] {
        let fixture = Fixture::new(platform);
        if marker != "absent" {
            fs::write(fixture.marker(), "stop").unwrap();
        }
        let clock = FakeClock::default();
        let mut runner = fixture.runner(&clock);
        runner.jobs.push_back(seen);
        let (job, marker_state) =
            observe_manager_and_marker(platform, &mut runner, &fixture.stack.root);
        assert!(runner.jobs.is_empty());
        assert!(runner.mutations().is_empty());

        let findings =
            classify_service_and_daemon(job, marker_state, &DescribeOutcome::default(), None);
        let expected = service.into_iter().chain([(daemon, Severity::Error)]);
        assert!(
            findings
                .iter()
                .map(|f| (f.id.as_str(), f.severity))
                .eq(expected),
            "{platform:?} {manager} {marker}: {findings:?}"
        );
        if service.is_some() {
            assert_eq!(findings[0].evidence["marker"], marker);
        }
        let evidence = &findings.last().unwrap().evidence;
        assert_eq!(evidence["manager"], manager);
        assert_eq!(evidence["recorded_pid"], json!(pid));
        match manager_error {
            Some(reason) => assert!(evidence["manager_error"].as_str().unwrap().contains(reason)),
            None => assert_eq!(evidence["manager_error"], Value::Null),
        }
    }
}

#[test]
fn doctor_describe_deadline_keeps_marker_based_deliberate_stop_verdict() {
    let fixture = Fixture::new(Windows);
    fs::write(fixture.marker(), "stop").unwrap();
    let clock = FakeClock::default();
    let mut runner = fixture.runner(&clock);
    runner.jobs.push_back(Seen::Idle);
    let observation = observe_manager_and_marker(Windows, &mut runner, &fixture.stack.root);
    assert!(runner.jobs.is_empty());
    assert!(runner.mutations().is_empty());

    let start = Instant::now();
    let result = run_with_blocked_describe(observation);
    assert!(start.elapsed() < Duration::from_secs(15));
    assert_eq!(result.exit_code, 1);
    assert!(!result.document.daemon_answered);
    let findings = &result.document.findings;
    let stopped = findings.iter().find(|f| f.id == "service.stopped").unwrap();
    assert_eq!(stopped.severity, Severity::Warning);
    assert_eq!(stopped.evidence["marker"], "present");
    assert_eq!(stopped.evidence["manager"], "loaded");
    let daemon = findings
        .iter()
        .find(|f| f.id == "daemon.not_running")
        .unwrap();
    assert_eq!(daemon.evidence["connection_pid_hint"], std::process::id());
    let errors: Vec<_> = findings
        .iter()
        .filter(|f| f.severity == Severity::Error)
        .map(|f| f.id.as_str())
        .collect();
    assert_eq!(errors, ["daemon.not_running"]);
    assert!(!findings.iter().any(|f| f.id == "daemon.timed_out"));
}

#[test]
fn status_renders_offline_roster_errors_and_live_source_disagreement() {
    for platform in PLATFORMS {
        let fixture = Fixture::new(platform);
        fs::write(fixture.marker(), "stop").unwrap();
        let clock = FakeClock::default();
        let mut runner = fixture.runner(&clock);
        runner.default_job = Seen::Failure;
        let roster_path = fixture._tmp.join("live-children.json");
        fs::write(&roster_path, "bad roster").unwrap();
        let mut host = FakeHost {
            config: BTreeMap::from([("configured".into(), false)]),
            roster_path: Some(roster_path.clone()),
            ..FakeHost::default()
        };
        let report = fixture
            .stack
            .status_inner(&clock, SHORT, &mut host, &mut runner);
        assert_eq!(clock.elapsed(), SHORT);
        assert_eq!(report.source, Source::ManagerAndRoster);
        assert_eq!(report.manager, ManagerState::Unknown);
        assert_eq!(report.stopped_marker, MarkerState::Unknown);
        assert_eq!(report.daemon_version, "unknown");
        assert_eq!(report.modules[0].state, ModuleState::Indeterminate);
        assert_eq!(report.modules[0].health, Health::Unknown);
        assert_eq!(
            report.roster_error.as_ref().unwrap().kind,
            RosterErrorKind::Malformed
        );
        let json = serde_json::to_value(&report).unwrap();
        for key in [
            "source",
            "manager",
            "stopped_marker",
            "daemon_pid",
            "daemon_start_time",
            "daemon_version",
            "roster_error",
            "modules",
        ] {
            assert!(json.get(key).is_some(), "missing status key {key}");
        }
        assert_eq!(json["schema"], "ck.stack.status/v1");
        assert_eq!(json["source"], "manager+roster");
        assert_eq!(json["daemon_start_time"], Value::Null);
        assert!(report.human().contains("Roster malformed:"));
        assert!(runner.mutations().is_empty());

        runner.default_job = Seen::Live(Some(42));
        let mut down = wire(
            "disagreement",
            "Failed",
            false,
            SupervisorHealthStatus::Failing,
        );
        down.tree_unavailable = Some("not_running".into());
        host.list = Some(list(vec![
            wire(
                "stopped",
                "Restarting",
                false,
                SupervisorHealthStatus::Unknown,
            ),
            down,
        ]));
        host.processes.insert(55, ProcessReading::Alive(11));
        seed_roster(&mut host, roster_path, vec![entry("disagreement", 55)]);
        host.reads.clear();
        let report = fixture
            .stack
            .status_inner(&clock, SHORT, &mut host, &mut runner);
        assert_eq!(&host.reads[..2], ["list", "roster"]);
        assert_eq!(report.source, Source::Daemon);
        assert_eq!(report.stopped_marker, MarkerState::Stale);
        assert_eq!(report.daemon_start_time, Some(1234));
        assert_eq!(report.daemon_version, "1.2.3");
        assert_eq!(report.modules[0].state, ModuleState::Stopped);
        assert_eq!(report.modules[1].state, ModuleState::Indeterminate);
        assert!(report
            .human()
            .contains("supervisor.list reports not running; roster reports running"));
    }
}

#[test]
fn presence_precedes_locks_and_binding_and_refusals_leave_the_marker() {
    // Linux names its terminal, the other systems their prompt.
    let nobody_to_ask = subc_control::operator_prompt::refusal_sentence("no_presence").unwrap();
    for platform in PLATFORMS {
        let fixture = Fixture::new(platform);
        fs::write(fixture.marker(), "marker").unwrap();
        let holder = fixture.lock("ck window revert");
        for (prompt, command) in [
            (STOP_PROMPT, "ck stack stop"),
            (START_PROMPT, "ck stack start"),
        ] {
            let local = |failure| Outcome::LocalAuthenticationError {
                failure,
                domain: "com.apple.LocalAuthentication".into(),
                code: -2,
            };
            for (outcome, sentence) in [
                (Outcome::Declined, "it wasn't confirmed"),
                (
                    Outcome::ProviderErrorWithReason {
                        reason: subc_presence::NOT_AUTHENTICATED,
                    },
                    "Nothing was done: the password was wrong, or the question was closed.",
                ),
                (
                    local(LocalAuthenticationFailure::Declined),
                    "it wasn't confirmed",
                ),
                (local(LocalAuthenticationFailure::NoPresence), nobody_to_ask),
                (Outcome::NoPresence, nobody_to_ask),
                (Outcome::UnsupportedPlatform, nobody_to_ask),
                (
                    Outcome::AuthorizedWithoutPrompt,
                    "approved without asking anybody",
                ),
                (Outcome::SetupRequired, "run `ck setup operator-prompt`"),
                (
                    Outcome::ProviderErrorWithReason {
                        reason: "root_user",
                    },
                    "can't work as root",
                ),
                (
                    Outcome::ProviderErrorWithReason {
                        reason: subc_presence::ACCOUNT_WITHOUT_PASSWORD,
                    },
                    "this account has no password",
                ),
                (Outcome::ProviderError, "didn't complete"),
                (Outcome::Approved, "ck window revert"),
            ] {
                let mut presence = FakePresence {
                    texts: Vec::new(),
                    outcome: outcome.clone(),
                };
                let result = match fixture
                    .stack
                    .confirm_and_lock(prompt, command, &mut presence)
                {
                    Ok(_) => panic!("a second command acquired the revert's locks"),
                    Err(result) => fixture
                        .stack
                        .report_login_start(*result, &mut fixture.runner(&FakeClock::default())),
                };
                assert_eq!(presence.texts, [prompt]);
                assert_eq!(result.exit, 2);
                assert_eq!(result.login_start, On);
                let json = serde_json::to_value(result).unwrap();
                let error = json["message"].as_str().unwrap();
                assert!(error.contains(sentence), "{outcome:?}: {error}");
                let refusal = match sentence {
                    "ck window revert" => Value::Null,
                    "it wasn't confirmed"
                    | "Nothing was done: the password was wrong, or the question was closed." => {
                        "presence_declined".into()
                    }
                    _ => "presence_unavailable".into(),
                };
                assert_eq!(json["refusal"], refusal, "{outcome:?}");
                assert_eq!(fs::read_to_string(fixture.marker()).unwrap(), "marker");
            }
        }
        drop(holder);
        let second_root = fixture._tmp.join("other-install");
        fs::create_dir(&second_root).unwrap();
        let definition = fixture.stack.paths.definition.clone();
        let mut paths =
            runtime::runtime_paths(platform, &second_root.join("bin"), fixture._tmp.path());
        paths.definition = definition.clone();
        let wrong = Stack {
            root: second_root.clone(),
            paths,
            platform,
            config: PathBuf::new(),
            connection: None,
        };
        let mut presence = FakePresence {
            texts: Vec::new(),
            outcome: Outcome::Approved,
        };
        for (prompt, command) in [
            (STOP_PROMPT, "ck stack stop"),
            (START_PROMPT, "ck stack start"),
        ] {
            let error = match wrong.confirm_and_lock(prompt, command, &mut presence) {
                Ok(_) => panic!("wrong install bound to the job"),
                Err(result) => {
                    assert_eq!(result.exit, 2);
                    assert_eq!(result.refusal, None);
                    result.message.unwrap()
                }
            };
            assert!(error.contains(&definition.display().to_string()));
            assert!(error.contains("not this install's"), "{error}");
            assert!(error.contains("other-install"), "{error}");
        }
        assert_eq!(presence.texts, [STOP_PROMPT, START_PROMPT]);
        assert_eq!(fs::read_to_string(fixture.marker()).unwrap(), "marker");
    }
    assert_eq!(
        STOP_PROMPT,
        "Allow `ck stack stop` to stop CortexKit? Its parts stop and give up long-running work."
    );
    assert_eq!(START_PROMPT, "Allow `ck stack start` to start CortexKit?");
}

#[test]
fn manager_completion_past_the_deadline_fails_without_cancelling_and_updates_marker() {
    for (platform, verb) in [(Macos, "bootout"), (Linux, "stop"), (Windows, "/End")] {
        let fixture = Fixture::new(platform);
        let clock = FakeClock::default();
        let mut runner = fixture.runner(&clock);
        runner.slow = Some((verb, Duration::from_secs(1)));
        let mut host = FakeHost {
            list: Some(list(Vec::new())),
            ..FakeHost::default()
        };
        let result = fixture.lock("ck stack stop").stop_inner(
            Budget::new(&clock, SHORT),
            StopIntent::Stop,
            Update,
            &mut host,
            &mut runner,
        );
        assert_eq!(result.exit, 1);
        assert_eq!(runner.mutations(), [stop_call(&fixture.stack)]);
        assert_eq!(runner.login_sets(), [login_set_call(&fixture.stack, false)]);
        assert_eq!(result.login_start, Off);
        assert!(fixture.marker().exists());
        assert!(result.human(true).contains(&format!(
            "`{}` took longer than the deadline",
            stop_call(&fixture.stack)
        )));
        assert!(serde_json::to_value(result).unwrap()["message"]
            .as_str()
            .unwrap()
            .contains("took longer than the deadline"));
    }
    let fixture = Fixture::new(Linux);
    let clock = FakeClock::default();
    let mut runner = fixture.runner(&clock);
    runner.slow = Some(("show", Duration::from_secs(1)));
    let result = fixture.lock("ck stack stop").stop_inner(
        Budget::new(&clock, SHORT),
        StopIntent::Stop,
        Update,
        &mut FakeHost::default(),
        &mut runner,
    );
    assert_eq!(result.exit, 1);
    assert!(runner.mutations().is_empty());
    assert!(runner.login_sets().is_empty());
    assert_eq!(result.login_start, On);
    assert!(!fixture.marker().exists());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn replaced_executable_is_not_proof_that_a_live_process_is_gone() {
    use std::{io::Read as _, process::Stdio};

    let fixture = Fixture::new(RuntimePlatform::current());
    let original = fixture._tmp.join("waiter");
    let replacement = fixture._tmp.join("replacement");
    fs::copy("/bin/bash", &original).unwrap();
    fs::copy("/bin/bash", &replacement).unwrap();
    // Use an ad-hoc signature because the copy is no longer a system binary.
    #[cfg(target_os = "macos")]
    assert!(std::process::Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-"])
        .arg(&original)
        .status()
        .unwrap()
        .success());
    let mut child = std::process::Command::new(&original)
        .args([
            "--noprofile",
            "--norc",
            "-c",
            "printf ready; read -r line || :",
        ])
        .env_remove("BASH_ENV")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = [0; 5];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut ready)
        .unwrap();
    assert_eq!(&ready, b"ready");
    let mut record = entry("waiter", child.id());
    record.start_time = subc_os::start_time(child.id());
    assert!(record.start_time.is_some());
    record.executable = subc_os::file_identity(&original).map(ExecutableIdentity::from);
    let mut host = fixture.stack.engine().unwrap();
    assert_eq!(
        survivor_reason(&mut host, &record, false, false),
        Some(None)
    );
    fs::rename(replacement, original).unwrap();
    let reason = survivor_reason(&mut host, &record, false, false);
    assert!(matches!(
        reason,
        Some(Some(
            SurvivorReason::ExecutableChanged | SurvivorReason::IdentityUnreadable
        ))
    ));
    #[cfg(target_os = "linux")]
    assert_eq!(reason, Some(Some(SurvivorReason::ExecutableChanged)));
    // Closing the pipe lets the running child exit without a signal.
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
    assert_eq!(survivor_reason(&mut host, &record, false, false), None);
}

/// The only port that is still refused is one that the settings name. Starting the service
/// again would fail in the same way, so all three commands give the reason and the way out.
#[test]
fn a_named_port_that_another_program_has_is_the_reason_the_service_is_stopped() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let fixture = Fixture::new(Linux);
    let settings = &fixture.stack.config;
    fs::write(settings, format!(r#"{{"version":1,"port":{port}}}"#)).unwrap();
    let reason = format!(
        "Another program uses port {port}, which your settings name for CortexKit: change or remove \"port\" in {}, then run ck stack start.",
        settings.display()
    );
    let clock = FakeClock::default();
    let mut host = FakeHost::default();
    let mut runner = fixture.runner(&clock);
    runner.default_job = Seen::Idle;

    let status = |runner: &mut FakeRunner<'_>, host: &mut FakeHost| {
        let status = fixture.stack.status_inner(&clock, SHORT, host, runner);
        status.human().lines().last().unwrap().to_owned()
    };
    assert_eq!(status(&mut runner, &mut host), reason);

    let started = fixture.lock("ck stack start").start_inner(
        Budget::new(&clock, SHORT),
        LoginStartPolicy::Update,
        || WindowCheck::NoWindow,
        &mut host,
        &mut runner,
    );
    assert_eq!(started.exit, 2);
    assert_eq!(started.message.as_deref(), Some(reason.as_str()));
    assert!(runner.mutations().is_empty());

    // Without the name, the service takes another port. (Giving the port back instead
    // would let another test that runs now take it.)
    fs::write(settings, r#"{"version":1}"#).unwrap();
    assert_eq!(
        status(&mut runner, &mut host),
        "Stopped. It starts at the next sign-in."
    );
}

#[test]
fn a_question_nobody_answers_says_that_it_waits_on_the_screen() {
    let (said, lines) = std::sync::mpsc::channel();
    let say = |line: &str| said.send(line.to_owned()).unwrap();
    // The answer comes only after the line, so the test doesn't depend on a time.
    let answer = while_waiting(Duration::from_millis(1), say, || {
        lines.recv_timeout(Duration::from_secs(60)).unwrap()
    });
    assert_eq!(answer, WAITS_ON_THE_SCREEN);
}

#[test]
fn an_answered_question_says_nothing_about_waiting() {
    let answer = while_waiting(
        Duration::from_secs(3600),
        |line| panic!("said although it was answered: {line}"),
        || 7,
    );
    assert_eq!(answer, 7);
}
