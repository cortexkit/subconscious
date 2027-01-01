use super::*;
use crate::setup::start_failure;
use std::time::SystemTime;
use subc_transport::connection_file;

pub(super) fn announce_restart(connection: Option<&Path>) -> Result<(), String> {
    send_intent(connection, "restart")
}

/// Ask the running service to let running work finish and then end itself. Only
/// a service on Windows knows this; an older one and those on other systems refuse.
pub(super) fn ask_to_end(connection: Option<&Path>) -> Result<(), String> {
    send_intent(connection, "end")
}

/// The longest a service takes that was asked to end itself, with a little to spare.
pub(crate) const END_LIMIT: Duration = Duration::from_secs(DAEMON_STOP_TIMEOUT_SECS + 5);

/// How long Task Scheduler gets to notice that the service has ended.
const TASK_SETTLE: Duration = Duration::from_secs(10);

/// Let the service of `daemon` finish running work and end itself. Returns
/// whether it has: otherwise it has to be ended from outside.
///
/// Task Scheduler ends a program at once and in the middle of whatever it does,
/// and Windows has no signal that asks for more. On macOS and Linux the service
/// manager sends one, so nothing calls this there.
pub(super) fn end_by_itself<R: CommandRunner>(
    runner: &mut R,
    daemon: &Path,
    connection: Option<&Path>,
    limit: Duration,
    ask: impl FnOnce(Option<&Path>) -> Result<(), String>,
) -> bool {
    // Only the service of this installation: the connection file can name another
    // one, and a process that ended long ago.
    let Ok(Some(service)) = connected_daemon(runner, daemon, connection) else {
        return false;
    };
    if ask(connection).is_err()
        || wait_for_exit(runner, Some(&service), limit.min(END_LIMIT)).is_err()
    {
        return false;
    }
    // A task that still counts as running ignores the next start.
    let settled = Instant::now() + TASK_SETTLE;
    loop {
        match windows_task_state(runner) {
            Ok(WindowsTaskState::Running) => {}
            Ok(_) => return true,
            Err(_) => return false,
        }
        if Instant::now() >= settled {
            return false;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn send_intent(connection: Option<&Path>, intent: &'static str) -> Result<(), String> {
    let discovered = connection_file::discover(connection).map_err(|error| error.to_string())?;
    // Setup is synchronous and can be called from a Tokio runtime. Keep its
    // bounded control exchange on a separate runtime rather than nesting one.
    thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), async {
                use subc_protocol::{Flags, Frame, FrameType, Priority};
                use subc_transport::{
                    authenticate_client,
                    frame_io::{read_frame, write_frame},
                };
                let endpoint = discovered
                    .info
                    .endpoints
                    .first()
                    .ok_or("no service endpoint")?;
                let address = std::net::SocketAddr::new(
                    endpoint
                        .host
                        .parse()
                        .map_err(|error: std::net::AddrParseError| error.to_string())?,
                    endpoint.port,
                );
                let mut stream = tokio::net::TcpStream::connect(address)
                    .await
                    .map_err(|error| error.to_string())?;
                // Otherwise the system can hold back the request after the handshake.
                let _ = stream.set_nodelay(true);
                authenticate_client(&mut stream, &discovered.info, Duration::from_secs(2))
                    .await
                    .map_err(|error| error.to_string())?;
                let body =
                    serde_json::to_vec(&subc_control::ClientControlRequest::DaemonShutdownIntent {
                        intent: Value::String(intent.into()),
                    })
                    .map_err(|error| error.to_string())?;
                let frame = Frame::build(
                    FrameType::Request,
                    Flags::new(false, Priority::Interactive, false),
                    0,
                    0,
                    1,
                    body,
                )
                .map_err(|error| error.to_string())?;
                write_frame(&mut stream, &frame)
                    .await
                    .map_err(|error| error.to_string())?;
                let reply = read_frame(&mut stream)
                    .await
                    .map_err(|error| error.to_string())?
                    .ok_or("service disconnected")?;
                if reply.header.ty != FrameType::Response {
                    return Err(format!(
                        "service refused the {intent} request: {}",
                        String::from_utf8_lossy(&reply.body)
                    ));
                }
                Ok(())
            })
            .await
            .map_err(|error| error.to_string())?
        })
    })
    .join()
    .map_err(|_| "restart announcement thread failed".to_owned())?
}

fn image_matches(image: &Path, daemon: &Path) -> bool {
    let normalize = |path: &Path| {
        path.to_string_lossy()
            .trim_end_matches(" (deleted)")
            .replace('\\', "/")
    };
    let mut image = normalize(image);
    let mut daemon = normalize(daemon);
    if cfg!(windows) {
        image.make_ascii_lowercase();
        daemon.make_ascii_lowercase();
    }
    if image == daemon {
        return true;
    }
    // Windows keeps a running image beside its replacement until it exits.
    let Some((parent, name)) = daemon.rsplit_once('/') else {
        return false;
    };
    image.starts_with(&format!("{parent}/.{name}.replaced-"))
        && !image[parent.len() + 1..].contains('/')
}

pub(super) fn daemon_processes<R: CommandRunner + ?Sized>(
    runner: &mut R,
    daemon: &Path,
) -> Result<Vec<DaemonProcess>, String> {
    let result = if cfg!(windows) {
        runner.run("powershell.exe", &[
            "-NoProfile".into(), "-NonInteractive".into(), "-Command".into(),
            "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[System.Text.UTF8Encoding]::new($false); ConvertTo-Json -Compress -InputObject @(Get-CimInstance Win32_Process | Select-Object ProcessId,ExecutablePath)".into(),
        ])?
    } else {
        runner.run("ps", &["-ww".into(), "-axo".into(), "pid=,comm=".into()])?
    };
    if !result.success {
        return Err(format!(
            "could not inspect service processes: {}",
            result.explanation()
        ));
    }
    let images: Vec<(u32, PathBuf)> = if cfg!(windows) {
        let rows: Vec<Value> = serde_json::from_str(result.stdout.trim())
            .map_err(|error| format!("invalid process list: {error}"))?;
        rows.iter()
            .filter_map(|row| {
                Some((
                    u32::try_from(row.get("ProcessId")?.as_u64()?).ok()?,
                    PathBuf::from(row.get("ExecutablePath")?.as_str()?),
                ))
            })
            .collect()
    } else {
        result
            .stdout
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                let (pid, image) = line.split_once(char::is_whitespace)?;
                let pid: u32 = pid.parse().ok()?;
                // Linux's comm is only a short task name, not its executable path.
                let image = if cfg!(target_os = "linux") {
                    fs::read_link(format!("/proc/{pid}/exe")).ok()?
                } else {
                    PathBuf::from(image.trim())
                };
                Some((pid, image))
            })
            .collect()
    };
    Ok(images
        .into_iter()
        .filter(|(_, image)| image_matches(image, daemon))
        .filter_map(|(pid, _)| {
            Some(DaemonProcess {
                pid,
                start_time: subc_os::start_time(pid)?,
            })
        })
        .collect())
}

pub(in crate::setup) fn connected_daemon<R: CommandRunner>(
    runner: &mut R,
    daemon: &Path,
    connection: Option<&Path>,
) -> Result<Option<DaemonProcess>, String> {
    let Ok(discovered) = connection_file::discover(connection) else {
        return Ok(None);
    };
    Ok(runner
        .daemon_processes(daemon)?
        .into_iter()
        .find(|process| process.pid == discovered.info.pid))
}

pub(super) fn wait_for_exit<R: CommandRunner>(
    runner: &mut R,
    old: Option<&DaemonProcess>,
    timeout: Duration,
) -> Result<(), String> {
    // Stop requests may return before the process exits. Never launch a peer
    // while the old incarnation can still win the singleton probe.
    let Some(old) = old else {
        return Ok(());
    };
    let deadline = Instant::now() + timeout;
    while runner.process_running(old) {
        if Instant::now() >= deadline {
            return Err(format!("refusal: daemon-stop-timeout: service pid {} did not exit within {} seconds; replacement was not started", old.pid, timeout.as_secs()));
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

#[derive(Debug)]
struct ServiceObservation {
    finished: bool,
    /// The service manager won't start the service again by itself.
    gave_up: bool,
    state: String,
    last_result: String,
    process_present: bool,
}

fn service_observation<R: CommandRunner>(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    runner: &mut R,
) -> Result<ServiceObservation, String> {
    let (program, args) = match platform {
        RuntimePlatform::Windows => {
            let (path, name) = super::windows_task::path_and_name();
            ("powershell.exe", vec![
                "-NoProfile".into(), "-NonInteractive".into(), "-Command".into(),
                format!("$ErrorActionPreference='Stop'; $t=Get-ScheduledTask -TaskPath '{path}' -TaskName '{name}'; $i=$t | Get-ScheduledTaskInfo; @{{state=$t.State.ToString(); result=('0x{{0:X8}}' -f $i.LastTaskResult)}} | ConvertTo-Json -Compress"),
            ])
        }
        RuntimePlatform::Macos => (
            "launchctl",
            vec![
                "print".into(),
                format!("gui/{}/{}", current_uid(), platform.identifier()),
            ],
        ),
        RuntimePlatform::Linux => (
            "systemctl",
            vec![
                "--user".into(),
                "show".into(),
                platform.identifier().into(),
                "--property=ActiveState,SubState,ExecMainStatus,Result".into(),
            ],
        ),
    };
    let result = runner.run(program, &args)?;
    if !result.success {
        return Err(format!(
            "could not observe service job: {}",
            result.explanation()
        ));
    }
    let (state, last_result, finished) = match platform {
        RuntimePlatform::Windows => {
            let value: Value = serde_json::from_str(&result.stdout)
                .map_err(|error| format!("invalid task state: {error}"))?;
            let state = value["state"].as_str().unwrap_or("unknown").to_string();
            let last_result = value["result"].as_str().unwrap_or("unknown").to_string();
            let finished = matches!(state.as_str(), "Ready" | "Disabled");
            (state, last_result, finished)
        }
        RuntimePlatform::Macos => {
            let field = |name: &str| {
                result
                    .stdout
                    .lines()
                    .find_map(|line| line.trim().strip_prefix(name))
                    .unwrap_or("unknown")
                    .to_string()
            };
            let state = field("state = ");
            let finished = matches!(state.as_str(), "not running" | "exited" | "waiting");
            (state, field("last exit code = "), finished)
        }
        RuntimePlatform::Linux => {
            let field = |name: &str| {
                result
                    .stdout
                    .lines()
                    .find_map(|line| line.strip_prefix(name))
                    .unwrap_or("unknown")
                    .to_string()
            };
            let active = field("ActiveState=");
            let finished = matches!(active.as_str(), "inactive" | "failed");
            (
                format!("{active}/{}", field("SubState=")),
                format!("{} (status {})", field("Result="), field("ExecMainStatus=")),
                finished,
            )
        }
    };
    let gave_up = platform == RuntimePlatform::Linux && state.starts_with("failed/");
    let process_present = !runner.daemon_processes(&paths.daemon)?.is_empty();
    Ok(ServiceObservation {
        finished,
        gave_up,
        state,
        last_result,
        process_present,
    })
}

/// How long to wait between two looks at a service that is starting. On Windows, a look
/// starts PowerShell and can take a second or more of processor time. Looking no more than
/// half of the time leaves the computer to the service.
pub(in crate::setup) fn pause_after_look(look: Duration, shortest: Duration) -> Duration {
    look.clamp(shortest, Duration::from_secs(2))
}

/// Wait until the service that was started after `started_after` is ready. An
/// error names the service's own reason when it wrote one.
pub(crate) fn wait_for_service_ready<R: CommandRunner>(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    runner: &mut R,
    started_after: SystemTime,
    timeout: Duration,
    ready: impl FnMut() -> Result<bool, String>,
) -> Result<(), String> {
    let _quiet = crate::setup::presentation::waiting("the CortexKit service");
    poll_service_ready(platform, paths, runner, started_after, timeout, ready)
        .map_err(|error| start_failure::explain(platform, paths, runner, started_after, error))
}

fn poll_service_ready<R: CommandRunner>(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    runner: &mut R,
    started_after: SystemTime,
    timeout: Duration,
    mut ready: impl FnMut() -> Result<bool, String>,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let mut retried = false;
    loop {
        let began = Instant::now();
        if ready()? {
            return Ok(());
        }
        if start_failure::exited_repeatedly(paths, started_after) {
            return Err(start_failure::EXITED_REPEATEDLY.into());
        }
        let observation = service_observation(platform, paths, runner)?;
        let detail = format!(
            "process {}; task/job state {}; last result {}",
            if observation.process_present {
                "present"
            } else {
                "absent"
            },
            observation.state,
            observation.last_result
        );
        // systemd has started the service again several times by now, so one more
        // start from here wouldn't help.
        if observation.gave_up {
            return Err(format!(
                "the service manager stopped trying to start the service: {detail}"
            ));
        }
        if observation.finished && !observation.process_present {
            if retried {
                return Err(format!(
                    "the service did not stay running after one start retry: {detail}"
                ));
            }
            start(platform, paths, runner).map_err(|error| {
                format!("the service did not stay running: {detail}; start retry failed: {error}")
            })?;
            retried = true;
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "completion did not become healthy within {} seconds: {detail}",
                timeout.as_secs()
            ));
        }
        thread::sleep(pause_after_look(
            began.elapsed(),
            Duration::from_millis(250),
        ));
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_announcement_sends_control_request_and_reports_old_daemon_refusal() {
        use subc_protocol::{Flags, Frame, FrameType, Priority, PROTOCOL_VERSION};
        use subc_transport::{
            authenticate_server,
            frame_io::{read_frame, write_frame},
            ConnectionInfo, Endpoint, SCHEMA_VERSION,
        };
        for refused in [false, true] {
            let root = cortexkit_test_support::ScratchDir::new("restart-announcement");
            let connection = root.join("connection.json");
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let info = ConnectionInfo {
                schema: SCHEMA_VERSION,
                wire_version: Some(PROTOCOL_VERSION),
                endpoints: vec![Endpoint {
                    host: "127.0.0.1".into(),
                    port: listener.local_addr().unwrap().port(),
                }],
                key: subc_transport::generate_key().unwrap(),
                daemon_id: subc_transport::generate_daemon_id().unwrap(),
                pid: std::process::id(),
                daemon_ver: "test".into(),
            };
            subc_transport::write_atomic(&connection, &info).unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                authenticate_server(
                    &mut stream,
                    &info.key,
                    &info.daemon_id,
                    &info.daemon_ver,
                    Duration::from_secs(2),
                )
                .await
                .unwrap();
                let request = read_frame(&mut stream).await.unwrap().unwrap();
                assert_eq!(request.header.channel, 0);
                assert_eq!(
                    serde_json::from_slice::<Value>(&request.body).unwrap(),
                    serde_json::json!({"op":"daemon.shutdown_intent", "intent":"restart"})
                );
                let (ty, body) = if refused {
                    (
                        FrameType::Error,
                        serde_json::json!({"code":"unknown_control_op", "message":"old daemon"}),
                    )
                } else {
                    (
                        FrameType::Response,
                        serde_json::json!({"op":"daemon.shutdown_intent", "intent":"restart", "expires_at_ms":120_000}),
                    )
                };
                let reply = Frame::build(
                    ty,
                    Flags::new(false, Priority::Interactive, false),
                    0,
                    0,
                    request.header.corr,
                    serde_json::to_vec(&body).unwrap(),
                )
                .unwrap();
                write_frame(&mut stream, &reply).await.unwrap();
            });
            let result =
                tokio::task::spawn_blocking(move || super::announce_restart(Some(&connection)))
                    .await
                    .unwrap();
            assert_eq!(result.is_err(), refused, "{result:?}");
            server.await.unwrap();
        }
    }
    use super::*;

    #[derive(Default)]
    struct Manager {
        polls: usize,
        starts: usize,
        present: bool,
        linger: bool,
        never_exits: bool,
        observation: Option<String>,
        /// The service answers when it is asked to end itself.
        ends_itself: bool,
        verbs: Vec<String>,
    }

    impl CommandRunner for Manager {
        fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
            if windows_task::asks_for_state(program, args) {
                return Ok(CommandResult {
                    success: true,
                    stdout: "Ready".into(),
                    ..CommandResult::default()
                });
            }
            self.verbs.extend(args.first().cloned());
            if args
                .iter()
                .any(|arg| matches!(arg.as_str(), "/Run" | "bootstrap" | "kickstart" | "start"))
            {
                assert!(
                    !self.linger || self.polls >= 3,
                    "start raced the old daemon"
                );
                self.starts += 1;
            }
            Ok(CommandResult {
                success: true,
                exit_code: Some(0),
                stdout: self
                    .observation
                    .clone()
                    .unwrap_or_else(|| r#"{"state":"Ready","result":"0x00000000"}"#.into()),
                stderr: String::new(),
            })
        }

        fn daemon_processes(&mut self, _: &Path) -> Result<Vec<DaemonProcess>, String> {
            Ok(if self.present {
                vec![DaemonProcess {
                    pid: 123,
                    start_time: 1,
                }]
            } else {
                vec![]
            })
        }

        fn end_service(&mut self, _: &Path, _: Option<&Path>, _: Duration) -> bool {
            self.ends_itself
        }

        fn process_running(&mut self, _: &DaemonProcess) -> bool {
            self.polls += 1;
            self.never_exits || self.polls < 3
        }
    }

    fn paths() -> RuntimePaths {
        RuntimePaths {
            daemon: "ck-subc.exe".into(),
            definition: "daemon.xml".into(),
            config_store_root: "config-store".into(),
        }
    }

    #[test]
    fn restart_waits_for_lingering_daemon_before_start_on_windows_and_macos() {
        for platform in [RuntimePlatform::Windows, RuntimePlatform::Macos] {
            let mut manager = Manager {
                linger: true,
                ..Manager::default()
            };
            restart_via_service_manager_on(
                platform,
                &paths(),
                None,
                &mut manager,
                Some(&DaemonProcess {
                    pid: 123,
                    start_time: 1,
                }),
            )
            .unwrap();
            assert_eq!(manager.starts, 1);
            assert_eq!(manager.polls, 3);
        }
    }

    #[test]
    fn a_windows_service_that_ends_itself_is_not_cut() {
        for (ends_itself, restart, uninstall) in [
            (true, &["/Run"][..], &["/Delete"][..]),
            (false, &["/End", "/Run"], &["/End", "/PID", "/Delete"]),
        ] {
            let manager = || Manager {
                ends_itself,
                ..Manager::default()
            };
            let windows = RuntimePlatform::Windows;
            let mut runner = manager();
            restart_via_service_manager_on(windows, &paths(), None, &mut runner, None).unwrap();
            assert_eq!(runner.verbs, restart);

            let mut runner = manager();
            let login = login_start::State::On;
            restart_preserving_login(windows, &paths(), None, &mut runner, None, login).unwrap();
            assert_eq!(runner.verbs, restart);

            let mut runner = manager();
            deregister(windows, &paths(), Some(123), &mut runner).unwrap();
            assert_eq!(runner.verbs, uninstall);
        }
    }

    #[test]
    fn a_service_counts_as_ended_by_itself_only_when_it_answered_and_is_gone() {
        let root = cortexkit_test_support::ScratchDir::new("service-ends-itself");
        let connection = root.join("connection.json");
        subc_transport::write_atomic(
            &connection,
            &subc_transport::ConnectionInfo {
                schema: subc_transport::SCHEMA_VERSION,
                wire_version: Some(subc_protocol::PROTOCOL_VERSION),
                endpoints: vec![subc_transport::Endpoint {
                    host: "127.0.0.1".into(),
                    port: 1,
                }],
                key: vec![7; 32],
                daemon_id: [8; 16],
                pid: 123,
                daemon_ver: "test".into(),
            },
        )
        .unwrap();
        let end = |manager: &mut Manager, limit, answer: Result<(), String>| {
            let mut asked = false;
            let ended = end_by_itself(manager, &paths().daemon, Some(&connection), limit, |at| {
                assert_eq!(at, Some(connection.as_path()));
                asked = true;
                answer
            });
            (asked, ended)
        };
        let ours = || Manager {
            present: true,
            ..Manager::default()
        };
        let long = Duration::from_secs(5);

        let mut manager = ours();
        assert_eq!(end(&mut manager, long, Ok(())), (true, true));
        assert_eq!(manager.polls, 3, "waits until the process is gone");

        let mut manager = ours();
        assert_eq!(
            end(&mut manager, long, Err("intent must be 'restart'".into())),
            (true, false)
        );
        assert_eq!(manager.polls, 0, "a refusal is not waited for");

        let mut manager = Manager {
            never_exits: true,
            ..ours()
        };
        assert_eq!(end(&mut manager, Duration::ZERO, Ok(())), (true, false));

        // The connection file names a process that isn't this installation's.
        assert_eq!(end(&mut Manager::default(), long, Ok(())), (false, false));
    }

    #[test]
    fn restart_refuses_with_pid_when_old_daemon_does_not_exit() {
        let mut manager = Manager {
            never_exits: true,
            ..Manager::default()
        };
        let error = wait_for_exit(
            &mut manager,
            Some(&DaemonProcess {
                pid: 123,
                start_time: 1,
            }),
            Duration::ZERO,
        )
        .unwrap_err();
        assert!(
            error.contains("daemon-stop-timeout") && error.contains("123"),
            "{error}"
        );
        assert_eq!(manager.starts, 0);
    }

    #[test]
    fn completion_retries_once_then_reports_finished_task_without_process() {
        let mut manager = Manager::default();
        let error = wait_for_service_ready(
            RuntimePlatform::Windows,
            &paths(),
            &mut manager,
            SystemTime::now(),
            Duration::from_secs(5),
            || Ok(false),
        )
        .unwrap_err();
        assert_eq!(manager.starts, 1);
        assert!(
            error.contains("the service did not stay running"),
            "{error}"
        );
        assert!(
            error.contains("process absent")
                && error.contains("Ready")
                && error.contains("0x00000000"),
            "{error}"
        );
    }

    #[test]
    fn completion_accepts_a_healthy_retry() {
        let mut manager = Manager::default();
        let mut probes = 0;
        wait_for_service_ready(
            RuntimePlatform::Windows,
            &paths(),
            &mut manager,
            SystemTime::now(),
            Duration::from_secs(5),
            || {
                probes += 1;
                Ok(probes >= 2)
            },
        )
        .unwrap();
        assert_eq!(manager.starts, 1);
    }

    #[test]
    fn completion_does_not_retry_a_process_that_is_still_starting() {
        let mut manager = Manager {
            present: true,
            ..Manager::default()
        };
        let error = wait_for_service_ready(
            RuntimePlatform::Windows,
            &paths(),
            &mut manager,
            SystemTime::now(),
            Duration::ZERO,
            || Ok(false),
        )
        .unwrap_err();
        assert_eq!(manager.starts, 0);
        assert!(error.contains("process present"), "{error}");
    }

    #[test]
    fn completion_diagnoses_finished_jobs_on_macos_and_linux() {
        for (platform, observation) in [
            (
                RuntimePlatform::Macos,
                "state = not running\nlast exit code = 0",
            ),
            (
                RuntimePlatform::Linux,
                "ActiveState=inactive\nSubState=dead\nResult=success\nExecMainStatus=0",
            ),
        ] {
            let mut manager = Manager {
                observation: Some(observation.into()),
                ..Manager::default()
            };
            let error = wait_for_service_ready(
                platform,
                &paths(),
                &mut manager,
                SystemTime::now(),
                Duration::from_secs(5),
                || Ok(false),
            )
            .unwrap_err();
            assert_eq!(manager.starts, 1);
            assert!(
                error.contains("the service did not stay running")
                    && error.contains("process absent"),
                "{error}"
            );
        }
    }

    #[test]
    fn completion_ends_at_once_when_systemd_gave_up() {
        let mut manager = Manager {
            observation: Some(
                "ActiveState=failed\nSubState=failed\nResult=exit-code\nExecMainStatus=1".into(),
            ),
            ..Manager::default()
        };
        let mut probes = 0;
        let error = wait_for_service_ready(
            RuntimePlatform::Linux,
            &paths(),
            &mut manager,
            SystemTime::now(),
            Duration::from_secs(5),
            || {
                probes += 1;
                Ok(false)
            },
        )
        .unwrap_err();
        assert_eq!((probes, manager.starts), (1, 0));
        assert!(error.contains("stopped trying to start"), "{error}");
        assert!(error.contains("failed/failed"), "{error}");
    }

    #[test]
    fn completion_keeps_waiting_while_systemd_restarts_the_service() {
        let mut manager = Manager {
            observation: Some(
                "ActiveState=activating\nSubState=auto-restart\nResult=exit-code\nExecMainStatus=1"
                    .into(),
            ),
            ..Manager::default()
        };
        let mut probes = 0;
        wait_for_service_ready(
            RuntimePlatform::Linux,
            &paths(),
            &mut manager,
            SystemTime::now(),
            Duration::from_secs(5),
            || {
                probes += 1;
                Ok(probes == 3)
            },
        )
        .unwrap();
        assert_eq!(manager.starts, 0);
    }

    fn service_wait_log(root: &cortexkit_test_support::ScratchDir, at: SystemTime, line: &str) {
        use std::{fs, io::Write as _};

        let logs = root.join("run/logs");
        fs::create_dir_all(&logs).unwrap();
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(logs.join(cortexkit_log::segment_name("subc", at)))
            .unwrap();
        let stamp = chrono::DateTime::<chrono::Utc>::from(at).format("%Y-%m-%dT%H:%M:%S%.3fZ");
        writeln!(file, "{stamp} {line}").unwrap();
    }

    #[test]
    fn completion_stops_at_the_third_logged_start_failure_on_every_platform() {
        for (platform, observation) in [
            (RuntimePlatform::Macos, "state = spawn scheduled"),
            (
                RuntimePlatform::Linux,
                "ActiveState=activating\nSubState=auto-restart\nResult=exit-code\nExecMainStatus=1",
            ),
            (
                RuntimePlatform::Windows,
                r#"{"state":"Queued","result":"0x00041325"}"#,
            ),
        ] {
            let root = cortexkit_test_support::ScratchDir::new("service-wait-repeated");
            let paths = RuntimePaths {
                config_store_root: root.join("config-store"),
                ..paths()
            };
            let mut manager = Manager {
                observation: Some(observation.into()),
                ..Manager::default()
            };
            let since = SystemTime::now();
            for attempt in 1..=3 {
                service_wait_log(
                    &root,
                    since - Duration::from_secs(attempt),
                    "ERROR subc: subc-core failed error=old",
                );
            }
            let mut probes = 0;
            let error = wait_for_service_ready(
                platform,
                &paths,
                &mut manager,
                since,
                Duration::from_secs(5),
                || {
                    probes += 1;
                    if probes <= 3 {
                        service_wait_log(
                            &root,
                            since + Duration::from_millis(probes),
                            &format!("ERROR subc: subc-core failed error=attempt-{probes}"),
                        );
                    }
                    Ok(probes == 4)
                },
            )
            .expect_err("the three new exits must end the wait before a fourth probe");
            assert_eq!(probes, 3, "{error}");
            assert_eq!(manager.starts, 0);
            assert_eq!(
                start_failure::sentence(&error, "try again").as_deref(),
                Some("The CortexKit service couldn't start: attempt-3")
            );
        }
    }

    #[test]
    fn completion_keeps_waiting_for_a_slow_healthy_service() {
        let root = cortexkit_test_support::ScratchDir::new("service-wait-slow");
        let paths = RuntimePaths {
            config_store_root: root.join("config-store"),
            ..paths()
        };
        let mut manager = Manager {
            present: true,
            observation: Some("state = running".into()),
            ..Manager::default()
        };
        let since = SystemTime::now();
        for attempt in 1..=3 {
            service_wait_log(
                &root,
                since - Duration::from_secs(attempt),
                "ERROR subc: subc-core failed error=old",
            );
        }
        service_wait_log(
            &root,
            since + Duration::from_millis(1),
            "INFO subc: daemon exiting: bootstrap completed normally",
        );
        service_wait_log(
            &root,
            since + Duration::from_millis(2),
            "ERROR subc: subc-core failed error=first-attempt",
        );
        let mut probes = 0;
        wait_for_service_ready(
            RuntimePlatform::Macos,
            &paths,
            &mut manager,
            since,
            Duration::from_secs(5),
            || {
                probes += 1;
                service_wait_log(
                    &root,
                    since + Duration::from_millis(2 + probes),
                    "ERROR subc: a module failed error=other",
                );
                Ok(probes == 4)
            },
        )
        .unwrap();
        assert_eq!((probes, manager.starts), (4, 0));
    }

    #[test]
    fn completion_timeout_reports_the_last_current_error_as_evidence() {
        let root = cortexkit_test_support::ScratchDir::new("service-wait-current-error");
        let paths = RuntimePaths {
            config_store_root: root.join("config-store"),
            ..paths()
        };
        let mut manager = Manager {
            present: true,
            ..Manager::default()
        };
        let since = SystemTime::now();
        service_wait_log(
            &root,
            since - Duration::from_secs(1),
            "ERROR subc: subc-core failed error=old",
        );
        for (ms, error) in [(1, "First error"), (2, "Last error")] {
            service_wait_log(
                &root,
                since + Duration::from_millis(ms),
                &format!("ERROR subc: {error}"),
            );
        }
        let error = wait_for_service_ready(
            RuntimePlatform::Windows,
            &paths,
            &mut manager,
            since,
            Duration::ZERO,
            || Ok(false),
        )
        .unwrap_err();
        assert_eq!(
            start_failure::sentence(&error, "try again").as_deref(),
            Some("The last error while the CortexKit service was starting was: Last error")
        );
    }

    #[test]
    fn completion_does_not_retry_a_queued_task_without_a_process_yet() {
        let mut manager = Manager {
            observation: Some(r#"{"state":"Queued","result":"0x00041325"}"#.into()),
            ..Manager::default()
        };
        let error = wait_for_service_ready(
            RuntimePlatform::Windows,
            &paths(),
            &mut manager,
            SystemTime::now(),
            Duration::ZERO,
            || Ok(false),
        )
        .unwrap_err();
        assert_eq!(manager.starts, 0);
        assert!(
            error.contains("Queued") && error.contains("process absent"),
            "{error}"
        );
    }

    #[test]
    fn process_scan_finds_the_actual_executable_not_just_its_short_name() {
        let image = std::env::current_exe().unwrap();
        let processes = daemon_processes(&mut SystemCommandRunner, &image).unwrap();
        assert!(processes
            .iter()
            .any(|process| process.pid == std::process::id()));
    }

    #[test]
    fn image_check_accepts_replaced_image_but_not_an_unrelated_pid() {
        let daemon = Path::new("/bin/ck-subc.exe");
        assert!(image_matches(
            Path::new("/bin/.ck-subc.exe.replaced-42-1"),
            daemon
        ));
        assert!(!image_matches(Path::new("/elsewhere/ck-subc.exe"), daemon));
        assert!(!image_matches(Path::new("/bin/not-ck-subc.exe"), daemon));
    }
}
