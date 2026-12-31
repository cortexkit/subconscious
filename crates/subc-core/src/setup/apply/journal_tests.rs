use super::*;
use crate::setup::apply::tests::backend_without_user_manager;
use crate::setup::runtime::CommandResult;
use crate::setup::test_exec::write_executable;
use cortexkit_test_support::ScratchDir;
use serde_json::json;
use std::{
    cell::Cell,
    rc::Rc,
    sync::{Arc, Mutex},
};

struct Supervisor {
    image: PathBuf,
    running: PathBuf,
    registered: PathBuf,
    started: PathBuf,
    pid: u64,
    pending_registration: bool,
}

impl CommandRunner for Supervisor {
    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
        let args = args.iter().map(String::as_str).collect::<Vec<_>>();
        let stdout = match (program, args.as_slice()) {
            ("systemctl", ["--user", "is-enabled" | "is-active", _]) => String::new(),
            (_, ["--json", "module", "list"]) => {
                let modules = if self.registered.exists() {
                    json!([{"module_id": "insula", "enabled": self.running.exists()}])
                } else {
                    json!([])
                };
                json!({"modules": modules}).to_string()
            }
            (_, ["--json", "provenance", "insula"]) => {
                let observed = if self.running.exists()
                    && !std::mem::take(&mut self.pending_registration)
                {
                    let status = if fs::read(&self.image).ok() == fs::read(&self.running).ok() {
                        "match"
                    } else {
                        "mismatch"
                    };
                    json!({"pid": self.pid, "spawned_at_ms": 1, "running_image": {"status": status}})
                } else {
                    json!({"running_image": {"reason": "not_running"}})
                };
                json!({"modules": [{"module_id": "insula", "daemon_observed": observed}]})
                    .to_string()
            }
            (_, ["module", "stop", "insula"]) => {
                assert!(self.image.exists(), "quiesce must precede file removal");
                fs::remove_file(&self.running).unwrap();
                String::new()
            }
            (_, ["module", "start", "insula"]) => {
                fs::write(&self.started, b"").unwrap();
                if let Err(error) = fs::copy(&self.image, &self.running) {
                    return Ok(CommandResult {
                        stderr: format!("could not start ck-insula: {error}"),
                        ..Default::default()
                    });
                }
                self.pid += 1;
                String::new()
            }
            _ => panic!("unexpected command: {program} {args:?}"),
        };
        Ok(CommandResult {
            success: true,
            stdout,
            ..Default::default()
        })
    }
}

fn undo_transaction(backend: &mut SetupBackend) {
    let mut recovery = SystemRecovery {
        module_control: None,
        lifecycle: Default::default(),
        executable: &backend.executable,
        connection: None,
        platform: backend.platform,
        paths: &backend.paths.runtime_paths,
        runner: &mut backend.runner,
    };
    backend.inventory.undo_transaction(&mut recovery).unwrap();
}

fn assert_fresh_rollback(rescan_fails: bool, pending_registration: bool) {
    let root = ScratchDir::new("setup-fresh-module-rollback");
    let mut backend = backend_without_user_manager(&root);
    let component = Component::Insula;
    let image = backend.paths.binary_home.join("ck-insula");
    let running = root.join("running");
    let registered = root.join("registered");
    let started = root.join("started");
    let config = backend.paths.config_path.clone();
    let original_config = "{\n  // Retain comments on rollback.\n  \"modules\": {}\n}\n";
    fs::create_dir_all(&backend.paths.binary_home).unwrap();
    fs::write(&config, original_config).unwrap();
    write_executable(
        &backend.executable,
        format!(
            "#!/bin/sh\n[ \"$*\" = 'module rescan' ] || exit 2\ncd -- \"$(dirname -- \"$0\")/..\" || exit 2\ncp bin/ck-insula running || exit 2\ntouch registered\nif [ {} -ne 0 ]; then\n  echo 'rescan failed after applying configuration' >&2\n  exit 1\nfi\n",
            u8::from(rescan_fails)
        )
        .as_bytes(),
    );
    backend.runner = Box::new(Supervisor {
        image: image.clone(),
        running: running.clone(),
        registered: registered.clone(),
        started: started.clone(),
        pid: 1164,
        pending_registration,
    });

    backend.inventory.start_transaction().unwrap();
    backend
        .inventory
        .transaction()
        .unwrap()
        .write(&image, b"new insula image", 0o755)
        .unwrap();
    backend
        .apply(&SetupOperation::ConfigureComponent { component })
        .unwrap();
    assert_eq!(
        subc_jsonc::read_document(&config).unwrap().1["modules"]["insula"]["program"],
        json!(image)
    );

    let result = backend.apply(&SetupOperation::RescanComponent { component });
    assert!(registered.exists() && running.exists());
    if rescan_fails {
        let error = result.unwrap_err();
        assert!(
            error.contains("rescan failed after applying configuration"),
            "{error}"
        );
    } else {
        result.unwrap();
        backend
            .apply(&SetupOperation::EnableComponent { component })
            .unwrap();
        assert!(running.exists());
        let transaction = backend.inventory.transaction().unwrap();
        // A later configuration edit succeeds, but a write below a file cannot.
        // Rollback must undo config changes on both sides of the activation.
        transaction.write(&config, b"{}\n", 0o600).unwrap();
        transaction
            .write(&image.join("settings"), b"{}", 0o600)
            .unwrap_err();
    }
    undo_transaction(&mut backend);
    assert_eq!(fs::read_to_string(config).unwrap(), original_config);
    assert!(!image.exists());
    assert!(
        !running.exists(),
        "the freshly added module survived rollback"
    );
    assert!(
        !started.exists(),
        "rollback must not start a freshly added module"
    );
}

#[test]
fn setup_fresh_module_registered_between_observations_is_not_reactivated_on_rollback() {
    assert_fresh_rollback(false, true);
}

#[test]
fn setup_fresh_module_already_running_at_module_start_is_stopped_on_rollback() {
    assert_fresh_rollback(false, false);
}

#[test]
fn setup_fresh_module_is_stopped_when_rescan_fails_after_applying_config() {
    assert_fresh_rollback(true, false);
}

#[test]
fn setup_rollback_restarts_the_old_build_of_a_previously_enabled_module() {
    use activation::Control;

    let root = ScratchDir::new("upgrade-enabled-module-rollback");
    let mut backend = backend_without_user_manager(&root);
    let image = backend.paths.binary_home.join("ck-insula");
    let running = root.join("running");
    let registered = root.join("registered");
    let started = root.join("started");
    let candidate = root.join("candidate");
    fs::create_dir_all(&backend.paths.binary_home).unwrap();
    fs::write(&image, b"old insula image").unwrap();
    fs::copy(&image, &running).unwrap();
    fs::write(&registered, b"").unwrap();
    fs::write(&candidate, b"new insula image").unwrap();
    backend.runner = Box::new(Supervisor {
        image: image.clone(),
        running: running.clone(),
        registered,
        started: started.clone(),
        pid: 1164,
        pending_registration: false,
    });

    backend.inventory.start_transaction().unwrap();
    let transaction = backend.inventory.transaction().unwrap();
    let mut recovery = SystemRecovery {
        module_control: None,
        lifecycle: Default::default(),
        executable: &backend.executable,
        connection: None,
        platform: backend.platform,
        paths: &backend.paths.runtime_paths,
        runner: &mut backend.runner,
    };
    let mut control = recovery.control(&image, None);
    let prior = activation::capture(&mut control, Some("insula")).unwrap();
    assert!(prior.module_enabled());
    let index = activation::prepare_with_before(
        transaction.journal(),
        &image,
        Some("insula"),
        prior,
        Some(Build::Image {
            sha256: files::digest(&candidate).unwrap().unwrap(),
        }),
    )
    .unwrap();
    control.stop(Some("insula")).unwrap();
    transaction.replace(&image, &candidate).unwrap();
    control.start(Some("insula")).unwrap();
    let journal = transaction.journal();
    activation::wait_verified(journal.step(index), &mut control).unwrap();
    journal.done(index).unwrap();
    assert_eq!(fs::read(&running).unwrap(), b"new insula image");
    fs::remove_file(&started).unwrap();

    undo_transaction(&mut backend);
    assert!(started.exists());
    assert_eq!(fs::read(&image).unwrap(), b"old insula image");
    assert_eq!(fs::read(&running).unwrap(), b"old insula image");
}

/// systemd with a service that ends at once: it restarts the service twice
/// and then gives up.
struct FailingService {
    definition: PathBuf,
    log: PathBuf,
    restarts: Rc<Cell<u32>>,
    enabled: bool,
    logged_exits: usize,
}

impl CommandRunner for FailingService {
    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
        assert_eq!(program, "systemctl", "the log already has the reason");
        let args = args.iter().map(String::as_str).collect::<Vec<_>>();
        let (success, stdout) = match args.as_slice() {
            ["--user", "daemon-reload"] => (true, String::new()),
            ["--user", "enable", _] => {
                self.enabled = true;
                (true, String::new())
            }
            ["--user", "start", _] => {
                let now = chrono::Utc::now() + chrono::TimeDelta::milliseconds(1);
                let now = now.format("%Y-%m-%dT%H:%M:%S%.3fZ");
                fs::create_dir_all(self.log.parent().unwrap()).unwrap();
                fs::write(
                    &self.log,
                    format!("{now} ERROR subc: subc-core failed error=\"port 8757 in use on loopback 127.0.0.1: Address already in use (os error 98); set the port in config\"\n").repeat(self.logged_exits),
                )
                .unwrap();
                (true, String::new())
            }
            ["--user", "is-enabled", _] if self.enabled => (true, "enabled".into()),
            ["--user", "is-enabled", _] => (false, "not-found".into()),
            ["--user", "is-active", _] => (false, "activating".into()),
            ["--user", "show", .., property] if property.starts_with("--property=ActiveState") => {
                let restarts = self.restarts.get();
                self.restarts.set(restarts + 1);
                let state = if restarts < 2 {
                    "ActiveState=activating\nSubState=auto-restart\n"
                } else {
                    "ActiveState=failed\nSubState=failed\n"
                };
                (true, state.into())
            }
            ["--user", "show", ..] => (
                true,
                format!("FragmentPath={}\n", self.definition.display()),
            ),
            _ => panic!("unexpected command: {args:?}"),
        };
        Ok(CommandResult {
            success,
            exit_code: Some(i32::from(!success)),
            stdout,
            ..Default::default()
        })
    }
}

#[test]
fn setup_stops_waiting_for_a_service_that_systemd_gave_up_on_and_says_why() {
    setup_reports_service_start_failure(1, 3);
}

#[test]
fn setup_stops_waiting_after_three_logged_exits_before_the_manager_gives_up() {
    setup_reports_service_start_failure(3, 0);
}

fn setup_reports_service_start_failure(logged_exits: usize, manager_polls: u32) {
    use crate::setup::presentation::{self, PartState, SetupEvent};

    let root = ScratchDir::new("setup-service-gave-up");
    let mut backend = backend_without_user_manager(&root);
    fs::create_dir_all(&backend.paths.binary_home).unwrap();
    write_executable(
        &backend.paths.runtime_paths.daemon,
        format!(
            "#!/bin/sh\necho '{}'\n",
            json!({"build_git_sha": "a".repeat(40), "build_lock_digest": "b".repeat(64)})
        )
        .as_bytes(),
    );
    let restarts = Rc::new(Cell::new(0));
    backend.runner = Box::new(FailingService {
        definition: backend.paths.runtime_paths.definition.clone(),
        log: root.join("run/logs").join(cortexkit_log::segment_name(
            "subc",
            std::time::SystemTime::now(),
        )),
        restarts: Rc::clone(&restarts),
        enabled: false,
        logged_exits,
    });
    backend.active_part = Some(Component::Core);
    backend.inventory.start_transaction().unwrap();

    let states = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&states);
    let started = std::time::Instant::now();
    presentation::with_test_listener(
        Arc::new(move |event| {
            if let SetupEvent::Part {
                component: Component::Core,
                state,
            } = event
            {
                seen.lock().unwrap().push(state);
            }
        }),
        || {
            let error = backend.write_runtime_transaction(true).unwrap_err();
            presentation::failed(Component::Core, &error);
        },
    );
    // The usual limit of this wait is three minutes.
    assert!(started.elapsed() < std::time::Duration::from_secs(30));
    assert_eq!(
        restarts.get(),
        manager_polls,
        "how many times Setup had to ask systemd if it had given up"
    );
    assert_eq!(
        *states.lock().unwrap(),
        [
            PartState::Working {
                phrase: "starting".into()
            },
            PartState::Failed {
                reason: "Another program uses port 8757, so the CortexKit service couldn't start. End that program or restart this computer, then run ck setup again.".into()
            },
        ]
    );
}

struct EndedPart(std::time::Instant);

impl Validator for EndedPart {
    fn run(&mut self, _: &str, _: &[String]) -> Result<validation::ValidationResult, String> {
        Ok(validation::ValidationResult {
            success: true,
            output: r#"{"module":{"state":"restarting","live":false,"restart_count":3,"last_exit_code":7}}"#
                .into(),
        })
    }

    fn settle_pause(&mut self, pause: std::time::Duration) {
        self.0 += pause;
    }

    fn now(&self) -> std::time::Instant {
        self.0
    }
}

#[test]
fn another_process_that_answered_for_a_part_never_counts_as_a_part_that_is_down() {
    let started = std::time::Instant::now();
    for (conflicts, kept) in [(0, true), (1, false)] {
        let mut steps = ComponentSteps {
            installed_programs: Some(components::InstalledPrograms::none()),
            ..Default::default()
        };
        let mut seen = 0;
        let result = wait_for_optional_start(
            Component::Cingulate,
            &mut steps,
            started,
            None,
            &mut EndedPart(started),
            || {
                seen += 1;
                Ok(if seen <= conflicts {
                    activation::SetupStart::Conflict("a different build".into())
                } else {
                    activation::SetupStart::Absent
                })
            },
        );
        assert_eq!(result.is_ok(), kept, "{result:?}");
        assert_eq!(steps.health_problem.is_some(), kept);
    }
}

/// A program that ends again and again can end just before Setup asks for its start.
#[test]
fn a_part_that_keeps_ending_is_named_with_its_exit_code_even_if_the_start_was_refused() {
    let started = std::time::Instant::now();
    for (answer, down) in [
        (
            (|| activation::SetupStart::Absent) as fn() -> activation::SetupStart,
            true,
        ),
        (
            || activation::SetupStart::Conflict("a different build".into()),
            false,
        ),
    ] {
        let mut steps = ComponentSteps {
            installed_programs: Some(components::InstalledPrograms::none()),
            ..Default::default()
        };
        let result = wait_for_optional_start(
            Component::Insula,
            &mut steps,
            started,
            Some("the running process has changed".into()),
            &mut EndedPart(started),
            || Ok(answer()),
        );
        if down {
            assert_eq!(result, Ok(()));
            assert_eq!(
                steps.health_problem.unwrap().state(Component::Insula),
                crate::setup::presentation::PartState::InstalledWithProblem {
                    running: false,
                    sentence: "Usage Limits isn't running. Its process exited with code 7.".into(),
                }
            );
        } else {
            assert_eq!(result, Err("the running process has changed".into()));
        }
    }
}

#[test]
fn only_parts_that_cortexkit_can_do_without_may_stay_down() {
    let steps = ComponentSteps {
        installed_programs: Some(components::InstalledPrograms::none()),
        ..Default::default()
    };
    for part in [Component::Core, Component::Claustrum, Component::Account] {
        assert!(
            programs_that_may_stay_down(part, &steps).is_none(),
            "{part}"
        );
    }
    assert!(programs_that_may_stay_down(Component::Cingulate, &steps).is_some());
}
