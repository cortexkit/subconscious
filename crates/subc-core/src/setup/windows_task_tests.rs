//! Native Task Scheduler checks use unique temporary task names, never the daemon task.
use super::*;
use cortexkit_test_support::ScratchDir;

fn powershell(script: String) -> CommandResult {
    SystemCommandRunner
        .run(
            "powershell.exe",
            &[
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                script,
            ],
        )
        .expect("run Windows PowerShell")
}

struct TemporaryTask(String);
impl TemporaryTask {
    fn new() -> Self {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        Self(format!(
            "cortexkit-definition-test-{}-{unique}",
            std::process::id()
        ))
    }
    fn cleanup(&self) -> CommandResult {
        powershell(format!("$ErrorActionPreference='Stop'; Stop-ScheduledTask -TaskPath '\\' -TaskName '{}' -ErrorAction SilentlyContinue; Unregister-ScheduledTask -TaskPath '\\' -TaskName '{}' -Confirm:$false -ErrorAction SilentlyContinue; if(Get-ScheduledTask -TaskPath '\\' -TaskName '{}' -ErrorAction SilentlyContinue) {{ throw 'temporary task remains registered' }}", self.0, self.0, self.0))
    }
}
impl Drop for TemporaryTask {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

/// Windows starts these tasks only for an account that is signed in at a desktop.
fn can_start_tasks() -> bool {
    std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true")
}

#[test]
fn native_windows_task_export_update_and_ci_live_instance() {
    let root = ScratchDir::new("native-task-definition");
    let paths = RuntimePaths {
        definition: root.join("définition.xml"),
        config_store_root: root.join("config-store"),
        daemon: PathBuf::from(std::env::var_os("SystemRoot").expect("Windows system root"))
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe"),
    };
    let task = TemporaryTask::new();
    let platform = RuntimePlatform::Windows;
    let desired = desired_definition_checked(platform, &paths)
        .unwrap()
        .replace(platform.identifier(), &format!("\\{}", task.0));
    let old = legacy_definitions(platform, &paths, &desired)[1].clone();
    let register = || {
        let xml = read_windows_definition(&paths.definition).unwrap();
        register_windows_task(
            &paths.definition,
            &xml,
            &format!("\\{}", task.0),
            &mut SystemCommandRunner,
        )
        .unwrap();
    };
    let assert_export = |expected: &str| {
        let exported = export_windows_task_at("\\", &task.0, &mut SystemCommandRunner).unwrap();
        assert!(
            exported.success,
            "export temporary task: {}",
            exported.explanation()
        );
        assert_eq!(
            canonical_registered_windows(&exported.stdout).unwrap(),
            canonical_registered_windows(expected).unwrap(),
            "native registered values must match the submitted definition"
        );
    };
    fs::write(&paths.definition, &old).unwrap();
    register();
    assert_export(&old);
    fs::write(&paths.definition, &desired).unwrap();
    update_windows_task_at(&paths, "\\", &task.0, &mut SystemCommandRunner).unwrap();
    assert_export(&desired);

    // Require the live-process proof on GitHub's Windows runners, including the
    // interactive logon that the daemon task requires. Other headless build
    // servers can check registration/export/update without a desktop token.
    if can_start_tasks() {
        let marker = root
            .join("running-pid")
            .to_string_lossy()
            .replace('\'', "''");
        let arguments = format!(
            r#"-NoProfile -NonInteractive -Command "[IO.File]::WriteAllText('{marker}', [string]$PID); Start-Sleep -Seconds 180""#
        );
        let (before, rest) = old.split_once("<Arguments>").unwrap();
        let (_, after) = rest.split_once("</Arguments>").unwrap();
        let running = format!(
            "{before}<Arguments>{}</Arguments>{after}",
            xml_text(&arguments)
        );
        fs::write(&paths.definition, &running).unwrap();
        register();
        let started = powershell(format!("$ErrorActionPreference='Stop'; Start-ScheduledTask -TaskPath '\\' -TaskName '{}'; $watch=[Diagnostics.Stopwatch]::StartNew(); while(-not(Test-Path -LiteralPath '{marker}')) {{ if($watch.Elapsed.TotalSeconds -gt 20) {{ throw ('temporary task did not start: ' + ((Get-ScheduledTaskInfo -TaskPath '\\' -TaskName '{}') | ConvertTo-Json -Compress)) }}; Start-Sleep -Milliseconds 50 }}; $child=Get-Process -Id ([int](Get-Content -LiteralPath '{marker}')); @{{pid=$child.Id; start=$child.StartTime.ToFileTimeUtc()}} | ConvertTo-Json -Compress", task.0, task.0));
        assert!(
            started.success,
            "start temporary task: {}",
            started.explanation()
        );
        let before: Value = serde_json::from_str(started.stdout.trim()).unwrap();
        fs::write(&paths.definition, &desired).unwrap();
        update_windows_task_at(&paths, "\\", &task.0, &mut SystemCommandRunner).unwrap();
        assert_export(&desired);
        let observed = powershell(format!("$ErrorActionPreference='Stop'; $child=Get-Process -Id {}; @{{pid=$child.Id; start=$child.StartTime.ToFileTimeUtc(); state=[string](Get-ScheduledTask -TaskPath '\\' -TaskName '{}').State}} | ConvertTo-Json -Compress", before["pid"], task.0));
        assert!(
            observed.success,
            "original task process must survive: {}",
            observed.explanation()
        );
        let after: Value = serde_json::from_str(observed.stdout.trim()).unwrap();
        assert_eq!(after["pid"], before["pid"]);
        assert_eq!(after["start"], before["start"]);
        assert_eq!(after["state"], "Running");
    } else {
        eprintln!("live-instance proof requires GITHUB_ACTIONS=true and an interactive Windows logon; registration/export/update were checked");
    }
    let changed = powershell(format!("$ErrorActionPreference='Stop'; $t=Get-ScheduledTask -TaskPath '\\' -TaskName '{}'; $t.Settings.RestartCount=1; Set-ScheduledTask -InputObject $t | Out-Null", task.0));
    assert!(
        changed.success,
        "change only the registered retry count: {}",
        changed.explanation()
    );
    let edited = export_windows_task_at("\\", &task.0, &mut SystemCommandRunner).unwrap();
    assert!(
        edited.success,
        "export edited registration: {}",
        edited.explanation()
    );
    assert_ne!(
        canonical_registered_windows(&edited.stdout).unwrap(),
        canonical_registered_windows(&desired).unwrap(),
        "an actual task edit must differ even though the submitted XML file is unchanged"
    );
    let cleanup = task.cleanup();
    assert!(
        cleanup.success,
        "remove temporary task: {}",
        cleanup.explanation()
    );
}

/// Letters that no single old Windows code page has together.
const FOLDER: &str = "J\u{fc}rgen \u{142} \u{65e5}\u{672c}";

#[test]
fn native_windows_task_runs_a_program_in_a_folder_with_other_letters() {
    use windows_task::{is_missing, owner, state_at, Owner, State};

    let root = ScratchDir::new("native-task-letters");
    let platform = RuntimePlatform::Windows;
    let paths = runtime_paths(platform, &root.join(FOLDER).join("bin"), root.path());
    let bin = paths.daemon.parent().unwrap();
    fs::create_dir_all(bin).unwrap();
    // The command prompt stands in for the service: it runs from any folder.
    let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
    fs::copy(system.join("cmd.exe"), &paths.daemon).unwrap();
    let marker = bin.join("started");
    let task = TemporaryTask::new();
    let name = format!("\\{}", task.0);
    let state = || state_at("\\", &task.0, &mut SystemCommandRunner).unwrap();
    let schtasks = |args: &[&str]| {
        let args: Vec<_> = args.iter().map(|&arg| arg.to_owned()).collect();
        SystemCommandRunner.run("schtasks.exe", &args).unwrap()
    };
    let wait_for = |wanted: State| {
        let started = Instant::now();
        while state() != wanted {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "the task never became {wanted:?}: {:?}",
                powershell(format!(
                    "Get-ScheduledTaskInfo -TaskPath '\\' -TaskName '{}'",
                    task.0
                ))
            );
            thread::sleep(Duration::from_millis(200));
        }
    };

    let desired = desired_definition_checked(platform, &paths)
        .unwrap()
        .replace(platform.identifier(), &name);
    let (before, rest) = desired.split_once("<Arguments>").unwrap();
    let (_, after) = rest.split_once("</Arguments>").unwrap();
    let arguments = xml_text(&format!(
        r#"/d /c "echo started>"{}"& ping -n 120 127.0.0.1 >nul""#,
        marker.display()
    ));
    let definition = format!("{before}<Arguments>{arguments}</Arguments>{after}");
    fs::write(&paths.definition, &definition).unwrap();

    assert_eq!(state(), State::Missing);
    let register = || {
        register_windows_task(
            &paths.definition,
            &definition,
            &name,
            &mut SystemCommandRunner,
        )
        .unwrap();
        let left = fs::read_dir(root.join(FOLDER)).unwrap().count();
        assert_eq!(left, 2, "only the definition and the bin folder stay");
    };
    let assert_registered = || {
        let exported = export_windows_task_at("\\", &task.0, &mut SystemCommandRunner).unwrap();
        assert!(exported.success, "{}", exported.explanation());
        assert_eq!(
            canonical_registered_windows(&exported.stdout).unwrap(),
            canonical_registered_windows(&definition).unwrap()
        );
    };
    register();
    assert_registered();
    assert_eq!(state(), State::NotRunning);
    update_windows_task_at(&paths, "\\", &task.0, &mut SystemCommandRunner).unwrap();
    assert_registered();
    let sid = subc_os::named_pipe::current_user_sid_string().unwrap();
    let user = current_windows_user().unwrap();
    assert_eq!(
        owner(&mut SystemCommandRunner, &name, &sid, &user),
        Owner::ThisAccount
    );

    if can_start_tasks() {
        let run = schtasks(&["/Run", "/TN", &name]);
        assert!(run.success, "{}", run.explanation());
        wait_for(State::Running);
        let started = Instant::now();
        while !marker.is_file() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the program didn't get the path in its arguments"
            );
            thread::sleep(Duration::from_millis(50));
        }
        let end = schtasks(&["/End", "/TN", &name]);
        assert!(end.success, "{}", end.explanation());
        wait_for(State::NotRunning);
    } else {
        eprintln!(
            "not started: this account isn't signed in at a desktop, or GITHUB_ACTIONS isn't true"
        );
    }

    let disabled = schtasks(&["/Change", "/TN", &name, "/DISABLE"]);
    assert!(disabled.success, "{}", disabled.explanation());
    assert_eq!(state(), State::NotRunning);

    let delete = ["/Delete", "/HRESULT", "/TN", &name, "/F"];
    let deleted = schtasks(&delete);
    assert!(deleted.success, "{}", deleted.explanation());
    assert_eq!(state(), State::Missing);
    let again = schtasks(&delete);
    assert!(!again.success && is_missing(&again), "{again:?}");
}

/// Setup downloads with PowerShell, which gets the place for the file from `ck`.
#[test]
fn a_download_lands_in_a_folder_with_other_letters() {
    use std::io::{Read as _, Write as _};

    let root = ScratchDir::new("native-download-letters");
    let folder = root.join(FOLDER);
    fs::create_dir(&folder).unwrap();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/file", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello")
            .unwrap();
    });
    let file = folder.join("download");
    crate::setup::release_index::download(&url, &file).unwrap();
    server.join().unwrap();
    assert_eq!(fs::read(file).unwrap(), b"hello");
}
