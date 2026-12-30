use super::*;
use crate::setup::install_journal::{activation, files, registration, Action, Step, Undo};
use crate::setup::runtime::CommandResult;
use cortexkit_test_support::ScratchDir;
use std::{fs, path::PathBuf};

use login_start::State::{self, Off, On, Unknown};

struct Manager {
    platform: RuntimePlatform,
    definition: PathBuf,
    login: State,
    manager_fails: bool,
    trace: Vec<String>,
    task: Option<String>,
}

impl CommandRunner for Manager {
    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
        self.trace.push(format!("{program} {}", args.join(" ")));
        let asks_for_state = runtime::asks_for_windows_task_state(program, args);
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let result = |success, stdout| CommandResult {
            success,
            exit_code: Some(if success { 0 } else { 1 }),
            stdout,
            stderr: String::new(),
        };
        match (self.platform, args.as_slice()) {
            (RuntimePlatform::Linux, ["--user", "is-enabled", _]) => Ok(match self.login {
                On => result(true, "enabled".into()),
                Off => result(false, "disabled".into()),
                Unknown => result(false, "bad".into()),
            }),
            (RuntimePlatform::Linux, ["--user", "is-active", _]) if !self.manager_fails => {
                Ok(result(false, "inactive".into()))
            }
            (RuntimePlatform::Macos, ["print", _]) if !self.manager_fails => {
                Ok(result(true, "state = waiting".into()))
            }
            (RuntimePlatform::Windows, _) if asks_for_state && !self.manager_fails => {
                Ok(result(true, "Ready".into()))
            }
            (RuntimePlatform::Windows, _) if asks_for_state => {
                Err("fixture manager query failed".into())
            }
            (RuntimePlatform::Linux, ["--user", "is-active", _])
            | (RuntimePlatform::Macos, ["print", _]) => Err("fixture manager query failed".into()),
            (RuntimePlatform::Macos, ["print-disabled", _]) => Ok(match self.login {
                On => result(true, r#""cortexkit.subc" => enabled"#.into()),
                Off => result(true, r#""cortexkit.subc" => disabled"#.into()),
                Unknown => result(false, String::new()),
            }),
            (RuntimePlatform::Windows, ["/Query", "/TN", _, "/XML"]) => Ok(match self.login {
                On => result(true, TASK.into()),
                Off => result(
                    true,
                    TASK.replace("</Settings>", "<Enabled>false</Enabled></Settings>"),
                ),
                Unknown => result(false, String::new()),
            }),
            (RuntimePlatform::Linux, ["--user", "daemon-reload"]) => {
                Ok(result(true, String::new()))
            }
            (RuntimePlatform::Linux, ["--user", "show", ..]) => Ok(result(
                true,
                format!(
                    "FragmentPath={}\nNeedDaemonReload=no\n",
                    self.definition.display()
                ),
            )),
            (RuntimePlatform::Windows, ["/Create", "/HRESULT", "/TN", _, "/XML", xml, "/F"]) => {
                assert_ne!(Path::new(xml), self.definition);
                self.task = Some(login_start::decode_task_xml(&fs::read(xml).unwrap()));
                Ok(result(true, String::new()))
            }
            _ => panic!("unexpected manager command: {}", self.trace.last().unwrap()),
        }
    }
}

const TASK: &str = "<Task><Triggers><LogonTrigger><Enabled>true</Enabled></LogonTrigger></Triggers><Settings><StartWhenAvailable>true</StartWhenAvailable></Settings></Task>";

#[test]
fn protected_starters_never_start_from_authorization_through_registration() {
    for starter in Starter::ALL {
        for platform in [
            RuntimePlatform::Linux,
            RuntimePlatform::Macos,
            RuntimePlatform::Windows,
        ] {
            for (marker, login) in [(true, On), (true, Off), (true, Unknown), (false, Off)] {
                for readable in [true, false] {
                    check_trace(starter, platform, marker, login, readable);
                }
            }
        }
    }
}

fn check_trace(
    starter: Starter,
    platform: RuntimePlatform,
    marker: bool,
    login: State,
    readable: bool,
) {
    let root = ScratchDir::new("protected-starter");
    let paths = RuntimePaths {
        definition: root.join("service"),
        daemon: root.join("daemon"),
        config_store_root: root.join("store"),
    };
    fs::write(&paths.daemon, "installed daemon").unwrap();
    fs::write(&paths.definition, TASK).unwrap();
    let stop = root.join(stack::STOPPED_MARKER);
    if marker {
        fs::write(&stop, "person's marker").unwrap();
    }
    let settings = root.join("settings");
    if readable {
        fs::write(&settings, r#"{"confirm_module_control":true}"#).unwrap();
    } else {
        fs::create_dir(&settings).unwrap();
    }
    let mut runner = Manager {
        platform,
        definition: paths.definition.clone(),
        login,
        manager_fails: false,
        trace: Vec::new(),
        task: None,
    };
    let decision = Decision::read(&root, platform, &paths, &mut runner).unwrap();
    let connection = root.join("not-listening.json");
    let control = crate::setup::ModuleControl::new(Some(&connection), "ck upgrade").unwrap();
    let mut declined_to_start = false;
    control
        .preflight_with(&paths.daemon, &paths.config_store_root, &settings, || {
            let result = decision.start_for_preflight(platform, &paths, &mut runner, None);
            declined_to_start = matches!(result.as_ref(), Err(error) if error == NEXT_START);
            result
        })
        .unwrap();
    assert!(
        declined_to_start,
        "{starter:?} {platform:?} {marker} {login:?} {readable}"
    );
    let lifecycle = decision.lifecycle();
    let old = files::digest(&paths.definition).unwrap();
    let new = TASK.replace("<StartWhenAvailable>true", "<StartWhenAvailable>false");
    fs::write(&paths.definition, &new).unwrap();
    let mut service = registration::Service {
        platform,
        paths: &paths,
        runner: &mut runner,
        lifecycle,
    };
    let before = service.record(&paths.definition, true, old);
    let after = service.record(
        &paths.definition,
        true,
        files::digest(&paths.definition).unwrap(),
    );
    match starter {
        Starter::RegistrationRecovery => {
            let step = Step {
                target: paths.definition.clone(),
                action: Action::Registration {
                    before: after.clone(),
                    after,
                },
            };
            service.undo(&step, Undo::Quiesce).unwrap();
            service.undo(&step, Undo::Reactivate).unwrap();
        }
        Starter::ActivationRecovery => {
            let mut recovery = crate::setup::install_journal::system::SystemRecovery {
                module_control: None,
                lifecycle,
                executable: &paths.daemon,
                connection: None,
                platform,
                paths: &paths,
                runner: &mut runner,
            };
            use activation::Control;
            let mut activation = recovery.control(&paths.daemon, None);
            activation.restore_daemon_registration(true).unwrap();
            activation.start(None).unwrap();
        }
        _ => service.apply(&before, &after).unwrap(),
    }

    assert_eq!(fs::read_to_string(&paths.definition).unwrap(), new);
    assert_eq!(
        fs::read_to_string(&stop).ok().as_deref(),
        marker.then_some("person's marker")
    );
    assert_eq!(runner.login, login);
    if platform == RuntimePlatform::Windows && login != Unknown {
        let task = runner
            .task
            .as_deref()
            .expect("task definition was not registered");
        let xml = roxmltree::Document::parse(task).unwrap();
        let settings = xml
            .root_element()
            .children()
            .find(|node| node.has_tag_name("Settings"))
            .unwrap();
        let enabled = settings
            .children()
            .find(|node| node.has_tag_name("Enabled"))
            .unwrap();
        assert_eq!(
            enabled.text(),
            Some(if login == On { "true" } else { "false" })
        );
    } else {
        assert!(
            runner.task.is_none(),
            "unexpected task creation: {:?}",
            runner.trace
        );
    }
}

/// `ck upgrade` in cron or after `su - name` replaced the programs of modules that
/// ran on, and said that the person had stopped CortexKit.
#[test]
fn a_question_that_the_service_manager_does_not_answer_is_no_stop_by_the_person() {
    for platform in [
        RuntimePlatform::Linux,
        RuntimePlatform::Macos,
        RuntimePlatform::Windows,
    ] {
        for marker in [false, true] {
            for login in [On, Off, Unknown] {
                let root = ScratchDir::new("unanswered-manager");
                let paths = RuntimePaths {
                    definition: root.join("service"),
                    daemon: root.join("daemon"),
                    config_store_root: root.join("store"),
                };
                fs::write(&paths.definition, TASK).unwrap();
                if marker {
                    fs::write(root.join(stack::STOPPED_MARKER), "").unwrap();
                }
                let mut runner = Manager {
                    platform,
                    definition: paths.definition.clone(),
                    login,
                    manager_fails: true,
                    trace: Vec::new(),
                    task: None,
                };
                let refusal = Decision::read(&root, platform, &paths, &mut runner).unwrap_err();
                assert!(
                    refusal.contains("nothing was changed")
                        && refusal.ends_with(runtime::user_manager::help()),
                    "{refusal}"
                );
                assert!(!refusal.contains("fixture manager query failed"));
            }
        }
    }
}

#[test]
fn person_stopped_uses_the_switch_only_when_the_manager_is_not_running() {
    for login in [On, Off, Unknown] {
        for marker in [Some(true), None, Some(false)] {
            assert!(!Decision::from_observations(true, marker, login).person_stopped());
        }
        assert!(Decision::from_observations(false, None, login).person_stopped());
        assert!(Decision::from_observations(false, Some(true), login).person_stopped());
    }
    assert!(!Decision::from_observations(false, Some(false), On).person_stopped());
    assert!(Decision::from_observations(false, Some(false), Off).person_stopped());
    assert!(Decision::from_observations(false, Some(false), Unknown).person_stopped());
}

#[test]
fn unknown_windows_switch_defers_the_task_change_until_setup() {
    use crate::setup::inventory::Inventory;

    struct TaskScheduler {
        login: State,
        current_xml: String,
        definition: PathBuf,
        calls: Vec<String>,
    }

    impl CommandRunner for TaskScheduler {
        fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
            self.calls.push(args.join(" "));
            let asks_for_state = runtime::asks_for_windows_task_state(program, args);
            let args: Vec<_> = args.iter().map(String::as_str).collect();
            let stdout = match (program, args.as_slice()) {
                ("schtasks.exe", ["/Query", "/TN", _]) => String::new(),
                _ if asks_for_state => "Ready".into(),
                ("schtasks.exe", ["/Change", "/TN", _, "/ENABLE"]) => {
                    self.login = On;
                    String::new()
                }
                ("schtasks.exe", ["/Query", "/TN", _, "/XML"]) if self.login == On => {
                    self.current_xml.clone()
                }
                ("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", script])
                    if script.contains("Export-ScheduledTask") =>
                {
                    self.current_xml.clone()
                }
                ("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", script])
                    if script.contains("Set-ScheduledTask") =>
                {
                    self.current_xml = fs::read_to_string(&self.definition).unwrap();
                    String::new()
                }
                _ => panic!("unexpected call: {program} {args:?}"),
            };
            Ok(CommandResult {
                success: true,
                exit_code: Some(0),
                stdout,
                stderr: String::new(),
            })
        }
    }

    let root = ScratchDir::new("protected-task");
    let platform = RuntimePlatform::Windows;
    let paths = RuntimePaths {
        definition: root.join("task.xml"),
        daemon: root.join("ck-subc.exe"),
        config_store_root: root.join("stores/config"),
    };
    let desired = runtime::desired_definition_checked(platform, &paths).unwrap();
    let old_xml = desired.replace("<StartWhenAvailable>true", "<StartWhenAvailable>false");
    assert_ne!(desired, old_xml);
    fs::write(&paths.definition, &old_xml).unwrap();
    let mut inventory =
        Inventory::load(root.join("installer-manifest.json"), "windows-x64").unwrap();
    inventory.record(
        "runtime-definition",
        &paths.definition,
        serde_json::Map::from_iter([(
            "definition_semantics".into(),
            crate::setup::definition::canonical(platform, &old_xml)
                .unwrap()
                .into(),
        )]),
    );
    inventory.start_transaction().unwrap();
    let mut runner = TaskScheduler {
        login: Unknown,
        current_xml: old_xml.clone(),
        definition: paths.definition.clone(),
        calls: Vec::new(),
    };
    let mut service = registration::Service {
        platform,
        paths: &paths,
        runner: &mut runner,
        lifecycle: Lifecycle::LeaveStopped(Unknown),
    };
    let (result, notes) = crate::setup::messages::keep(|| service.install(&mut inventory));
    result.unwrap();
    assert_eq!(notes, [runtime::TASK_NOT_UPDATED]);
    assert!(service.runner.calls.is_empty());
    assert_eq!(service.runner.current_xml, old_xml);
    assert_eq!(fs::read_to_string(&paths.definition).unwrap(), old_xml);

    service.lifecycle = Lifecycle::Normal;
    service.install_for_setup(&mut inventory).unwrap();
    assert_eq!(service.runner.current_xml, desired);
    assert_eq!(fs::read_to_string(&paths.definition).unwrap(), desired);
}

#[test]
fn explicit_setup_reads_back_launchd_enable_before_bootstrap() {
    use crate::setup::inventory::Inventory;

    struct Launchd<'a> {
        paths: &'a RuntimePaths,
        bootstrapped: bool,
        accept_enable: bool,
        enabled: bool,
        trace: Vec<String>,
    }

    impl CommandRunner for Launchd<'_> {
        fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
            assert_eq!(program, "launchctl");
            self.trace.push(args[0].clone());
            let (success, stdout) = match args[0].as_str() {
                "print" if self.bootstrapped => (true, format!(
                    "state = running\nprogram = {}\narguments = {{\n\t{}\n\t--config-store-root\n\t{}\n}}\n",
                    self.paths.daemon.display(), self.paths.daemon.display(), self.paths.config_store_root.display(),
                )),
                "print" => (false, String::new()),
                "enable" => {
                    self.enabled = self.accept_enable;
                    (self.enabled, String::new())
                }
                "print-disabled" => (true, format!("\"cortexkit.subc\" => {}", if self.enabled { "enabled" } else { "disabled" })),
                "bootstrap" => {
                    assert!(self.enabled);
                    self.bootstrapped = true;
                    (true, String::new())
                }
                _ => panic!("unexpected launchd call: {args:?}"),
            };
            Ok(CommandResult {
                success,
                exit_code: Some(if success { 0 } else { 1 }),
                stdout,
                stderr: String::new(),
            })
        }
    }

    for accept_enable in [true, false] {
        let root = ScratchDir::new("protected-setup-launchd");
        let paths = RuntimePaths {
            definition: root.join("launchagent.plist"),
            daemon: root.join("ck-subc"),
            config_store_root: root.join("stores/config"),
        };
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "macos-arm64").unwrap();
        inventory.start_transaction().unwrap();
        let mut runner = Launchd {
            paths: &paths,
            bootstrapped: false,
            accept_enable,
            enabled: false,
            trace: Vec::new(),
        };
        let mut service = registration::Service {
            platform: RuntimePlatform::Macos,
            paths: &paths,
            runner: &mut runner,
            lifecycle: Lifecycle::Normal,
        };
        let result = service.install_for_setup(&mut inventory);
        let relevant: Vec<_> = runner
            .trace
            .iter()
            .filter(|command| command.as_str() != "print")
            .map(String::as_str)
            .collect();
        if accept_enable {
            result.unwrap();
            assert_eq!(relevant, ["enable", "print-disabled", "bootstrap"]);
        } else {
            assert!(result.unwrap_err().contains("read back off"));
            assert_eq!(relevant, ["enable", "print-disabled"]);
        }
    }
}
