use super::*;
use crate::setup::install_journal::{activation, system::SystemRecovery};
use crate::setup::inventory::Inventory;
use crate::setup::runtime::{CommandResult, DaemonProcess};
use cortexkit_test_support::ScratchDir;
use std::fs;

use RuntimePlatform::{Linux, Macos, Windows};

const PLATFORMS: [RuntimePlatform; 3] = [Linux, Macos, Windows];

#[derive(Clone, Copy, Default)]
enum Restore {
    #[default]
    Normal,
    LeaveOn,
    Unreadable,
}

struct Manager<'a> {
    platform: RuntimePlatform,
    paths: &'a RuntimePaths,
    enabled: bool,
    running: bool,
    reject_launch: bool,
    unknown: bool,
    restore: Restore,
    trace: Vec<String>,
    registered_xml: Option<String>,
    started_images: Vec<String>,
}

impl Manager<'_> {
    fn read_switch(&self) -> (bool, String) {
        if self.unknown {
            return (
                false,
                if self.platform == Linux { "bad" } else { "" }.into(),
            );
        }
        match self.platform {
            Linux if self.enabled => (true, "enabled".into()),
            Linux => (false, "disabled".into()),
            Macos => (true, format!("\"cortexkit.subc\" => {}", !self.enabled)),
            Windows => (true, self.export_task()),
        }
    }

    fn export_task(&self) -> String {
        let definition = fs::read_to_string(&self.paths.definition).unwrap();
        definition.replace(
            "</Settings>",
            &format!("<Enabled>{}</Enabled></Settings>", self.enabled),
        )
    }

    fn launch(&mut self) -> (bool, String) {
        let accepted =
            !std::mem::take(&mut self.reject_launch) && (self.enabled || self.platform == Linux);
        if accepted {
            self.running = true;
            self.started_images
                .push(fs::read_to_string(&self.paths.daemon).unwrap());
        }
        (accepted, String::new())
    }

    fn disable(&mut self) -> (bool, String) {
        match self.restore {
            Restore::Normal => self.enabled = false,
            Restore::LeaveOn => {}
            Restore::Unreadable => {
                self.enabled = false;
                self.unknown = true;
            }
        }
        // A setter error must not override a matching read-back.
        (
            matches!(self.restore, Restore::LeaveOn | Restore::Unreadable),
            String::new(),
        )
    }

    fn ready() -> (bool, String) {
        (true, String::new())
    }

    fn build() -> serde_json::Value {
        serde_json::json!({"build_git_sha": "1".repeat(40), "build_lock_digest": "2".repeat(64)})
    }
}

impl CommandRunner for Manager<'_> {
    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
        let asks_for_state = runtime::asks_for_windows_task_state(program, args);
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let (verb, result) = match (program, args.as_slice()) {
            ("systemctl", ["--user", "is-enabled", _])
            | ("launchctl", ["print-disabled", _])
            | ("schtasks.exe", ["/Query", "/TN", _, "/XML"]) => ("read", self.read_switch()),
            ("systemctl", ["--user", "is-active", _]) => (
                "status",
                (self.running, if self.running { "active" } else { "inactive" }.into()),
            ),
            ("launchctl", ["print", _]) if self.running => (
                "status",
                (true, format!(
                    "state = running\nprogram = {}\narguments = {{\n\t{}\n\t--config-store-root\n\t{}\n}}\n",
                    self.paths.daemon.display(),
                    self.paths.daemon.display(),
                    self.paths.config_store_root.display(),
                )),
            ),
            ("launchctl", ["print", _]) => (
                "status",
                (false, "Could not find service \"cortexkit.subc\" in domain for user gui: 501".into()),
            ),
            ("schtasks.exe", ["/Query", "/TN", _]) => ("status", Self::ready()),
            _ if asks_for_state => (
                "status",
                (true, if self.running { "Running" } else { "Ready" }.into()),
            ),
            ("systemctl", ["--user", "show", ..]) => (
                "fragment",
                (true, format!("FragmentPath={}\nNeedDaemonReload=no\n", self.paths.definition.display())),
            ),
            ("powershell.exe", [.., script]) if script.contains("Export-ScheduledTask") => (
                "export",
                (true, self.export_task()),
            ),
            ("powershell.exe", [.., script]) if script.contains("Set-ScheduledTask") => {
                ("update", Self::ready())
            }
            ("schtasks.exe", ["/Create", "/HRESULT", "/TN", _, "/XML", xml, "/F"]) => {
                let xml = login_start::decode_task_xml(&fs::read(xml).unwrap());
                let task = roxmltree::Document::parse(&xml).unwrap();
                let enabled = task.root_element().children()
                    .find(|node| node.has_tag_name("Settings")).unwrap().children()
                    .find(|node| node.has_tag_name("Enabled")).unwrap().text().unwrap();
                self.enabled = enabled.parse().unwrap();
                self.registered_xml = Some(xml);
                ("create", Self::ready())
            }
            ("systemctl", ["--user", "daemon-reload"]) => ("reload", Self::ready()),
            ("systemctl", ["--user", "enable", ..])
            | ("launchctl", ["enable", _])
            | ("schtasks.exe", ["/Change", "/TN", _, "/ENABLE"]) => {
                self.enabled = true;
                ("enable", Self::ready())
            }
            ("launchctl", ["disable", _])
            | ("schtasks.exe", ["/Change", "/TN", _, "/DISABLE"]) => ("disable", self.disable()),
            ("systemctl", ["--user", "stop", _])
            | ("launchctl", ["bootout", ..])
            | ("schtasks.exe", ["/End", "/TN", _]) => {
                self.running = false;
                ("stop", Self::ready())
            }
            ("systemctl", ["--user", "restart", _]) => ("restart", self.launch()),
            ("systemctl", ["--user", "start", _])
            | ("launchctl", ["bootstrap", _, _])
            | ("schtasks.exe", ["/Run", "/TN", _]) => ("launch", self.launch()),
            ("fake-ck", ["--subc", _, "--json", "daemon"]) => {
                assert!(self.running);
                assert_eq!(fs::read_to_string(&self.paths.daemon).unwrap(), "prior");
                ("describe", (true, Self::build().to_string()))
            }
            _ => panic!("unexpected {program} {args:?}"),
        };
        self.trace.push(verb.into());
        Ok(CommandResult {
            success: result.0,
            exit_code: Some(if result.0 { 0 } else { 1 }),
            stdout: result.1,
            ..CommandResult::default()
        })
    }

    fn daemon_processes(&mut self, _: &Path) -> Result<Vec<DaemonProcess>, String> {
        Ok(Vec::new())
    }
}

struct Fixture {
    root: ScratchDir,
    paths: RuntimePaths,
    platform: RuntimePlatform,
}

impl Fixture {
    fn new(platform: RuntimePlatform) -> Self {
        let root = ScratchDir::new("protected-restart");
        let paths = RuntimePaths {
            definition: root.join("service"),
            daemon: root.join("daemon"),
            // The installed definition uses an absolute path. Match that spelling
            // in the simulated launchd output, even on a Windows test host.
            config_store_root: std::path::absolute(root.join("stores").join("config")).unwrap(),
        };
        fs::write(&paths.daemon, "prior").unwrap();
        fs::write(
            &paths.definition,
            runtime::desired_definition_checked(platform, &paths).unwrap(),
        )
        .unwrap();
        Self {
            root,
            paths,
            platform,
        }
    }

    fn inventory(&self) -> Inventory {
        let mut inventory =
            Inventory::load(self.root.join("installer-manifest.json"), "test").unwrap();
        inventory.record(
            "runtime-definition",
            &self.paths.definition,
            serde_json::Map::from_iter([(
                "definition_semantics".into(),
                crate::setup::definition::canonical(
                    self.platform,
                    &fs::read_to_string(&self.paths.definition).unwrap(),
                )
                .unwrap()
                .into(),
            )]),
        );
        inventory.start_transaction().unwrap();
        inventory
    }

    fn manager(&self, enabled: bool) -> Manager<'_> {
        Manager {
            platform: self.platform,
            paths: &self.paths,
            enabled,
            running: true,
            reject_launch: false,
            unknown: false,
            restore: Restore::Normal,
            trace: Vec::new(),
            registered_xml: None,
            started_images: Vec::new(),
        }
    }

    fn decision(&self, runner: &mut Manager<'_>) -> Decision {
        Decision::read(&self.root, self.platform, &self.paths, runner).unwrap()
    }

    fn recovery<'a, R: CommandRunner>(
        &'a self,
        runner: &'a mut R,
        decision: Decision,
        connection: Option<&'a Path>,
    ) -> SystemRecovery<'a, R> {
        SystemRecovery {
            lifecycle: decision.lifecycle(),
            module_control: None,
            executable: Path::new("fake-ck"),
            connection,
            platform: self.platform,
            paths: &self.paths,
            runner,
        }
    }
}

fn actions<'a>(manager: &'a Manager<'_>) -> Vec<&'a str> {
    manager
        .trace
        .iter()
        .map(String::as_str)
        .filter(|action| !matches!(*action, "status" | "fragment" | "export" | "describe"))
        .collect()
}

#[test]
fn upgrade_preserves_login_start_on_all_service_managers() {
    for platform in PLATFORMS {
        for enabled in [true, false] {
            let fixture = Fixture::new(platform);
            let mut runner = fixture.manager(enabled);
            let decision = fixture.decision(&mut runner);
            assert!(decision.running);
            fixture
                .recovery(&mut runner, decision, None)
                .install_and_restart_daemon(&mut fixture.inventory())
                .unwrap();
            assert!(runner.running, "{platform:?}");
            assert_eq!(runner.enabled, enabled, "{platform:?}");
            let trace = actions(&runner);
            if enabled {
                assert!(
                    matches!(trace.last(), Some(&("restart" | "launch"))),
                    "{trace:?}"
                );
                continue;
            }
            match platform {
                Linux => assert_eq!(trace, ["read", "read", "reload", "stop", "launch"]),
                Macos => assert_eq!(
                    trace,
                    ["read", "stop", "enable", "read", "launch", "disable", "read"]
                ),
                Windows => {
                    assert_eq!(
                        trace,
                        ["read", "create", "stop", "enable", "read", "launch", "disable", "read"]
                    );
                    assert!(runner
                        .registered_xml
                        .unwrap()
                        .contains("<Enabled>false</Enabled></Settings>"));
                }
            }
        }
    }
}

#[test]
fn upgrade_with_unknown_login_start_launches_without_setting_or_recreating() {
    for platform in PLATFORMS {
        for enabled in [true, false] {
            let fixture = Fixture::new(platform);
            let mut runner = fixture.manager(enabled);
            runner.unknown = true;
            // A disabled systemd unit is startable, but a masked one is not.
            runner.reject_launch = !enabled && platform == Linux;
            let decision = fixture.decision(&mut runner);
            assert!(decision.running);
            let result = fixture
                .recovery(&mut runner, decision, None)
                .install_and_restart_daemon(&mut fixture.inventory());
            if enabled {
                result.unwrap();
            } else {
                assert!(result
                    .unwrap_err()
                    .ends_with("CortexKit was not restarted; run ck stack start."));
            }
            assert_eq!(runner.running, enabled);
            assert_eq!(runner.enabled, enabled);
            assert!(runner.registered_xml.is_none());
            let mut expected = vec!["read"];
            if platform == Linux {
                expected.extend(["read", "reload"]);
            }
            expected.extend(["stop", "launch"]);
            assert_eq!(actions(&runner), expected, "{platform:?}");
        }
    }
}

#[test]
fn upgrade_restores_off_after_a_refused_launch_and_reports_failed_readback() {
    for platform in [Macos, Windows] {
        for (restore, read) in [
            (Restore::Normal, "off"),
            (Restore::LeaveOn, "on"),
            (Restore::Unreadable, "unknown"),
        ] {
            let fixture = Fixture::new(platform);
            let mut runner = fixture.manager(false);
            runner.reject_launch = matches!(restore, Restore::Normal);
            runner.restore = restore;
            let decision = fixture.decision(&mut runner);
            let error = fixture
                .recovery(&mut runner, decision, None)
                .install_and_restart_daemon(&mut fixture.inventory())
                .unwrap_err();
            let trace = actions(&runner);
            assert_eq!(
                trace[trace.len() - 5..],
                ["enable", "read", "launch", "disable", "read"]
            );
            if matches!(restore, Restore::Normal) {
                assert!(!runner.running);
                assert!(error.ends_with("CortexKit was not restarted; run ck stack start."));
            } else {
                assert!(runner.running);
                assert!(error.contains(&format!(
                    "Could not restore login start to off (read back {read})"
                )));
            }
            assert_eq!(runner.enabled, matches!(restore, Restore::LeaveOn));
        }
    }
}

#[test]
fn accepted_rollback_after_stop_relaunches_the_prior_image_with_login_start_off() {
    use subc_transport::{ConnectionInfo, Endpoint, SCHEMA_VERSION};

    for platform in PLATFORMS {
        let fixture = Fixture::new(platform);
        let connection = fixture.root.join("connection.json");
        subc_transport::write_atomic(
            &connection,
            &ConnectionInfo {
                schema: SCHEMA_VERSION,
                wire_version: Some(subc_protocol::PROTOCOL_VERSION),
                endpoints: vec![Endpoint {
                    host: "127.0.0.1".into(),
                    port: 1,
                }],
                key: subc_transport::generate_key().unwrap(),
                daemon_id: subc_transport::generate_daemon_id().unwrap(),
                pid: std::process::id(),
                daemon_ver: "fixture".into(),
            },
        )
        .unwrap();
        let mut inventory = fixture.inventory();
        let mut runner = fixture.manager(false);
        let decision = fixture.decision(&mut runner);
        let mut recovery = fixture.recovery(&mut runner, decision, Some(&connection));
        let previous =
            activation::capture(&mut recovery.control(&fixture.paths.daemon, None), None).unwrap();
        let transaction = inventory.transaction().unwrap();
        activation::prepare_with_before(
            transaction.journal(),
            &fixture.paths.daemon,
            None,
            previous,
            Some(
                activation::daemon_build(&serde_json::json!({
                    "build_git_sha": "3".repeat(40), "build_lock_digest": "4".repeat(64)
                }))
                .unwrap(),
            ),
        )
        .unwrap();
        transaction
            .write(&fixture.paths.daemon, b"replacement", 0o700)
            .unwrap();

        recovery.runner.reject_launch = true;
        assert!(recovery
            .install_and_restart_daemon(&mut inventory)
            .unwrap_err()
            .contains("CortexKit was not restarted"));
        assert!(!recovery.runner.running);
        assert!(recovery.runner.started_images.is_empty());
        assert!(fixture.decision(recovery.runner).person_stopped());

        inventory.undo_transaction(&mut recovery).unwrap();
        assert!(runner.running);
        assert_eq!(runner.started_images, ["prior"]);
        assert!(!runner.enabled);
    }
}
