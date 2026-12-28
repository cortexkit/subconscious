use super::*;
use crate::setup::{
    install_journal::Journal,
    protected::Lifecycle,
    runtime::{CommandResult, RuntimePaths, RuntimePlatform},
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_test_support::ScratchDir;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::json;
use std::{fs, io::Write};

const TARGET: AlphaTarget = AlphaTarget::LinuxX64;
const SETTINGS: &str =
    "{\n  // mine\n  \"version\": 1,\n  \"modules\": {\"plexus\": {\"program\": \"/p\"}}\n}\n";

fn body(binary: &str, version: &str) -> String {
    format!(
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo '{binary} {version}'; else exit 1; fi\n"
    )
}

/// A signed release list whose core release carries both programs.
fn release(root: &ScratchDir, version: &str) -> SignedIndex {
    let mut assets = serde_json::Map::new();
    for binary in programs(TARGET) {
        let archive = root.join(format!("{binary}-{version}.zip"));
        let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file(*binary, options).unwrap();
        zip.write_all(body(binary, version).as_bytes()).unwrap();
        zip.start_file(super::super::release_notices::NAME, options)
            .unwrap();
        zip.write_all(format!("notices of {binary} {version}").as_bytes())
            .unwrap();
        zip.finish().unwrap();
        assets.insert(
            (*binary).into(),
            json!({
                "url": format!("file://{}", archive.display()),
                "sha256": components::digest_file(&archive).unwrap(),
                "bytes": 10, "reports": null,
            }),
        );
    }
    let bytes = serde_json::to_vec(&json!({
        "schema": 1, "channel": "alpha", "generated_at_ms": 1,
        "components": {
            "core": {"version": version, "release": format!("subc-core-v{version}"), "assets": {"linux-x64": assets}},
            "plexus": {"version": "9.9.9", "release": "v9.9.9", "assets": {"linux-x64": {}}},
        }
    }))
    .unwrap();
    let signature = STANDARD.encode(SigningKey::from_bytes(&[0x35; 32]).sign(&bytes).to_bytes());
    SignedIndex {
        index: serde_json::from_slice(&bytes).unwrap(),
        bytes,
        signature,
        next_signature: None,
    }
}

/// A daemon that supervises only the adapter and reads the same settings file.
struct Daemon {
    config: PathBuf,
    adapter: PathBuf,
    enabled: Option<bool>,
    running: Option<String>,
    pid: u64,
    healthy: bool,
    /// It ends as soon as it is started.
    crashes: bool,
    calls: Vec<String>,
}

impl Daemon {
    fn start(&mut self) {
        self.pid += 1;
        self.running = files::digest(&self.adapter).unwrap();
    }
}

impl CommandRunner for Daemon {
    fn run(&mut self, command: &str, args: &[String]) -> Result<CommandResult, String> {
        let args = args.iter().map(String::as_str).collect::<Vec<_>>();
        if command != "systemctl" && args[0] == "module" {
            self.calls.push(args[1].into());
        }
        let stdout = match (command, args.as_slice()) {
            ("systemctl", _) => "enabled".into(),
            (_, ["--json", "module", "list"]) => json!({"modules": self.enabled.map(|enabled| {
                json!({"module_id": MODULE, "enabled": enabled})
            }).into_iter().collect::<Vec<_>>()})
            .to_string(),
            (_, ["--json", "provenance", MODULE]) => {
                let observed = match &self.running {
                    Some(image) => {
                        let same = files::digest(&self.adapter).unwrap().as_ref() == Some(image);
                        json!({"pid": self.pid, "spawned_at_ms": self.pid,
                               "running_image": {"status": if same {"match"} else {"mismatch"}}})
                    }
                    None => json!({"running_image": {"reason": "not_running"}}),
                };
                json!({"modules": [{"module_id": MODULE, "daemon_observed": observed}]}).to_string()
            }
            (_, ["--json", "module", "status", MODULE]) => json!({
                "module": {"live": self.running.is_some()},
                "health": {"status": if self.healthy {"ok"} else {"failed"}},
            })
            .to_string(),
            (_, ["module", "stop", MODULE]) => {
                self.enabled = Some(false);
                self.running = None;
                String::new()
            }
            (_, ["module", "start", MODULE]) => {
                self.enabled = Some(true);
                if !self.crashes {
                    self.start();
                }
                String::new()
            }
            (_, ["module", "rescan"]) => {
                let (_, document) = config::read_registration_config(&self.config)
                    .unwrap()
                    .unwrap();
                self.enabled = document["modules"]
                    .get(MODULE)
                    .map(|entry| entry["enabled"] != false);
                if self.enabled == Some(true) {
                    self.start();
                } else {
                    self.running = None;
                }
                "{}".into()
            }
            _ => panic!("unexpected command: {command} {args:?}"),
        };
        Ok(CommandResult {
            success: true,
            exit_code: Some(0),
            stdout,
            stderr: String::new(),
        })
    }
}

struct Host {
    root: ScratchDir,
    bin: PathBuf,
    config: PathBuf,
    inventory: Inventory,
    daemon: Daemon,
}

impl Host {
    fn new(name: &str) -> Self {
        let root = ScratchDir::new(name);
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let config = root.join("subc.jsonc");
        fs::write(&config, SETTINGS).unwrap();
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").unwrap();
        inventory.save().unwrap();
        let daemon = Daemon {
            config: config.clone(),
            adapter: bin.join(ADAPTER),
            enabled: None,
            running: None,
            pid: 100,
            healthy: true,
            crashes: false,
            calls: Vec::new(),
        };
        Self {
            root,
            bin,
            config,
            inventory,
            daemon,
        }
    }

    fn apply(&mut self, index: &SignedIndex) -> Result<bool, String> {
        self.apply_with(index, Lifecycle::Normal)
    }

    fn apply_with(&mut self, index: &SignedIndex, lifecycle: Lifecycle) -> Result<bool, String> {
        self.apply_after(index, lifecycle, false)
            .map(|(installed, _)| installed)
    }

    /// `was_down` says that the adapter didn't run before this step.
    fn apply_after(
        &mut self,
        index: &SignedIndex,
        lifecycle: Lifecycle,
        was_down: bool,
    ) -> Result<(bool, Option<Verdict>), String> {
        let paths = RuntimePaths {
            definition: self.root.join("unit"),
            daemon: self.bin.join("ck-subc"),
            config_store_root: self.root.join("store"),
        };
        apply_or_stays_down(
            &Install {
                index,
                target: TARGET,
                binary_home: &self.bin,
                config_path: &self.config,
                health_deadline: Duration::ZERO,
            },
            &mut self.inventory,
            &mut SystemRecovery {
                module_control: None,
                lifecycle,
                executable: Path::new("ck"),
                connection: None,
                platform: RuntimePlatform::Linux,
                paths: &paths,
                runner: &mut self.daemon,
            },
            was_down.then(|| Comeback::new(Duration::ZERO)),
        )
    }

    fn status(&self, index: &SignedIndex) -> Status {
        status(index, TARGET, &self.bin, &self.config, &self.inventory).unwrap()
    }

    fn installed(&self) -> Vec<Option<String>> {
        programs(TARGET)
            .iter()
            .map(|binary| fs::read_to_string(self.bin.join(binary)).ok())
            .collect()
    }

    fn settings(&self) -> String {
        fs::read_to_string(&self.config).unwrap()
    }
}

fn pair(version: &str) -> Vec<Option<String>> {
    programs(TARGET)
        .iter()
        .map(|binary| Some(body(binary, version)))
        .collect()
}

#[test]
fn local_mcp_installs_both_programs_from_the_core_release_and_starts_the_adapter() {
    let mut host = Host::new("local-mcp-install");
    let index = release(&host.root, "1.0.0");
    assert_eq!(host.status(&index), Status::Due);
    assert_eq!(host.apply(&index), Ok(true));

    assert_eq!(host.installed(), pair("1.0.0"));
    for binary in programs(TARGET) {
        let row = row(&host.inventory, &host.bin.join(binary)).unwrap();
        assert_eq!(row["component"], "plexus");
        assert_eq!(row["version"], "1.0.0");
        assert_eq!(
            fs::read_to_string(host.root.join(format!("licenses/plexus/{binary}.md"))).unwrap(),
            format!("notices of {binary} 1.0.0")
        );
    }
    let settings = host.settings();
    assert!(settings.contains("// mine"), "{settings}");
    let (_, document) = config::read_registration_config(&host.config)
        .unwrap()
        .unwrap();
    assert_eq!(
        document["modules"][MODULE],
        json!({"program": host.bin.join(ADAPTER), "reserved": true, "registration_channel": true})
    );
    assert_eq!(host.daemon.calls, ["rescan"]);
    assert!(host.daemon.running.is_some());
    assert_eq!(host.status(&index), Status::Current);
}

#[test]
fn local_mcp_failed_health_undoes_the_pair_and_its_entry_only() {
    let mut host = Host::new("local-mcp-unhealthy");
    host.daemon.healthy = false;
    let index = release(&host.root, "1.0.0");
    let plexus = host.bin.join("ck-plexus");
    fs::write(&plexus, "service connections").unwrap();

    let error = host.apply(&index).unwrap_err();
    assert!(error.contains("did not become healthy"), "{error}");
    assert_eq!(host.installed(), [None, None]);
    assert_eq!(host.settings(), SETTINGS);
    assert_eq!(fs::read_to_string(&plexus).unwrap(), "service connections");
    assert!(programs(TARGET)
        .iter()
        .all(|binary| row(&host.inventory, &host.bin.join(binary)).is_none()));
    // The last rescan makes the daemon forget the module.
    assert_eq!(host.daemon.calls, ["rescan", "stop", "rescan"]);
    assert_eq!(host.daemon.enabled, None);
    assert!(!Journal::exists(host.inventory.manifest()).unwrap());
    assert_eq!(host.status(&index), Status::Due);
}

#[test]
fn local_mcp_replaces_both_programs_while_the_adapter_is_stopped() {
    let mut host = Host::new("local-mcp-replace");
    let old = release(&host.root, "1.0.0");
    let new = release(&host.root, "1.1.0");
    host.apply(&old).unwrap();
    let settings = host.settings();
    host.daemon.calls.clear();
    assert_eq!(host.status(&new), Status::Due);

    host.daemon.healthy = false;
    host.apply(&new).unwrap_err();
    assert_eq!(host.installed(), pair("1.0.0"));
    assert_eq!(host.settings(), settings);
    assert!(host.daemon.running.is_some(), "the old adapter runs again");
    assert_eq!(host.status(&old), Status::Current);

    host.daemon.healthy = true;
    host.daemon.calls.clear();
    assert_eq!(host.apply(&new), Ok(true));
    assert_eq!(host.installed(), pair("1.1.0"));
    assert_eq!(host.settings(), settings);
    assert_eq!(host.daemon.calls, ["stop", "start"]);
}

/// The new adapter may be the repair, so it stays and got its start.
#[test]
fn local_mcp_that_did_not_run_before_is_updated_and_may_stay_down() {
    let mut host = Host::new("local-mcp-stays-down");
    host.apply(&release(&host.root, "1.0.0")).unwrap();
    let new = release(&host.root, "1.1.0");
    host.daemon.crashes = true;
    host.daemon.running = None;
    host.daemon.calls.clear();
    let down = Verdict::Down {
        process_runs: false,
    };
    assert_eq!(
        host.apply_after(&new, Lifecycle::Normal, true),
        Ok((true, Some(down)))
    );
    assert_eq!(host.installed(), pair("1.1.0"));
    assert_eq!(host.daemon.calls, ["stop", "start"]);
    assert!(!Journal::exists(host.inventory.manifest()).unwrap());

    host.daemon.crashes = false;
    let newer = release(&host.root, "1.2.0");
    assert_eq!(
        host.apply_after(&newer, Lifecycle::Normal, true),
        Ok((true, None))
    );
    assert_eq!(host.installed(), pair("1.2.0"));
}

#[test]
fn local_mcp_leaves_an_entry_for_the_persons_own_program_alone() {
    let mut host = Host::new("local-mcp-own-entry");
    let own = "{\"modules\": {\"mcp-stdio-adapter\": {\"program\": \"/mine/adapter\"}}}\n";
    fs::write(&host.config, own).unwrap();
    let index = release(&host.root, "1.0.0");
    assert_eq!(host.status(&index), Status::OwnEntry);
    assert_eq!(host.apply(&index), Ok(false));
    assert_eq!(host.installed(), [None, None]);
    assert_eq!(host.settings(), own);
    assert!(host.daemon.calls.is_empty());

    let mut document = own.to_owned();
    remove_entry(&mut document, &host.config, &host.bin).unwrap();
    assert_eq!(document, own);
}

#[test]
fn local_mcp_never_replaces_a_program_the_person_placed() {
    let mut host = Host::new("local-mcp-unowned");
    let launcher = host.bin.join(LAUNCHER);
    fs::write(&launcher, "mine").unwrap();
    let index = release(&host.root, "1.0.0");
    assert_eq!(
        unowned(&host.bin, TARGET, &host.inventory),
        std::slice::from_ref(&launcher)
    );
    let error = host.apply(&index).unwrap_err();
    assert!(error.contains(LAUNCHER), "{error}");
    assert_eq!(fs::read_to_string(&launcher).unwrap(), "mine");
    assert_eq!(host.settings(), SETTINGS);
    assert!(host.daemon.calls.is_empty());
}

#[test]
fn local_mcp_does_not_start_an_adapter_the_person_stopped() {
    let mut host = Host::new("local-mcp-disabled");
    host.apply(&release(&host.root, "1.0.0")).unwrap();
    host.daemon.enabled = Some(false);
    host.daemon.running = None;
    host.daemon.calls.clear();
    let new = release(&host.root, "1.1.0");
    host.apply(&new).unwrap();
    assert_eq!(host.installed(), pair("1.1.0"));
    assert_eq!(host.daemon.enabled, Some(false));
    assert!(host.daemon.calls.is_empty());

    // With the whole stack stopped the daemon isn't asked for anything.
    let mut stopped = Host::new("local-mcp-stack-stopped");
    stopped.daemon.healthy = false;
    let index = release(&stopped.root, "1.0.0");
    let left = Lifecycle::LeaveStopped(crate::setup::runtime::login_start::State::On);
    assert_eq!(stopped.apply_with(&index, left), Ok(true));
    assert_eq!(stopped.status(&index), Status::Current);
    assert!(stopped.daemon.calls.is_empty());
}

#[test]
fn local_mcp_missing_or_changed_programs_are_found_and_put_back() {
    let mut host = Host::new("local-mcp-damaged");
    let index = release(&host.root, "1.0.0");
    host.apply(&index).unwrap();
    assert_eq!(damaged(&host.bin, TARGET, &host.inventory).unwrap(), []);
    let (launcher, adapter) = (host.bin.join(LAUNCHER), host.bin.join(ADAPTER));
    fs::remove_file(&launcher).unwrap();
    fs::write(&adapter, "changed").unwrap();
    assert_eq!(
        damaged(&host.bin, TARGET, &host.inventory).unwrap(),
        [
            DamagedProgram {
                binary: LAUNCHER,
                component: Component::Plexus,
                path: launcher,
                missing: true
            },
            DamagedProgram {
                binary: ADAPTER,
                component: Component::Plexus,
                path: adapter,
                missing: false
            },
        ]
    );
    assert_eq!(host.status(&index), Status::Due);
    host.apply(&index).unwrap();
    assert_eq!(host.installed(), pair("1.0.0"));
    assert_eq!(host.status(&index), Status::Current);
}

/// An uninstall keeps the settings and removes the programs. With Settings
/// protection on, the next setup couldn't get anything approved then.
#[test]
fn local_mcp_programs_that_are_gone_come_before_the_approval() {
    let mut host = Host::new("local-mcp-before-approval");
    let before = |host: &Host| before_approval(&host.config, &host.bin, TARGET).unwrap();
    assert_eq!(before(&host), BeforeApproval::ProgramsAndEntry);
    host.apply(&release(&host.root, "1.0.0")).unwrap();
    assert_eq!(before(&host), BeforeApproval::Nothing);
    for binary in [LAUNCHER, ADAPTER] {
        let program = host.bin.join(binary);
        let bytes = fs::read(&program).unwrap();
        fs::remove_file(&program).unwrap();
        assert_eq!(before(&host), BeforeApproval::Programs, "{binary}");
        fs::write(&program, bytes).unwrap();
    }
    // The person's own program is the person's to put back.
    fs::write(
        &host.config,
        r#"{"modules": {"mcp-stdio-adapter": {"program": "/own/adapter"}}}"#,
    )
    .unwrap();
    fs::remove_file(host.bin.join(ADAPTER)).unwrap();
    assert_eq!(before(&host), BeforeApproval::Nothing);
}

#[test]
fn local_mcp_programs_match_what_each_target_ships() {
    for target in AlphaTarget::ALL {
        let windows = target.label().starts_with("windows");
        assert_eq!(programs(target).contains(&LAUNCHER), !windows, "{target}");
        assert_eq!(programs(target).last(), Some(&ADAPTER), "{target}");
    }
    let host = Host::new("local-mcp-unpublished");
    let mut index = release(&host.root, "1.0.0");
    let core = index.index.components.get_mut("core").unwrap();
    core.assets.get_mut("linux-x64").unwrap().remove(LAUNCHER);
    assert_eq!(host.status(&index), Status::NotPublished);
}

#[test]
fn local_mcp_setup_step_needs_service_connections_and_the_same_cortexkit_release() {
    use crate::setup::{
        model::{ComponentState, RuntimeState, SetupObserved, SetupRequest},
        planner::plan_setup,
        PlanOutcome, SetupOperation,
    };

    let request = SetupRequest::install(vec![Component::Plexus]);
    let mut observed = SetupObserved::unconfigured_current_host();
    for component in Component::ALL {
        observed
            .components
            .insert(component, ComponentState::Correct);
    }
    observed.runtime = RuntimeState::Correct;
    observed.core_binary_present = true;
    observed.available_core_version = Some("1.1.0".into());
    observed.installed_core_version = Some("1.1.0".into());
    let plan = |observed: &SetupObserved, request: &SetupRequest| {
        let plan = plan_setup(observed, request);
        assert!(plan.is_authorized(), "{}", plan.render());
        let note = |text: &str| {
            plan.outcomes.contains(&PlanOutcome::SetupNote {
                message: text.into(),
            })
        };
        (
            plan.operations.contains(&SetupOperation::InstallLocalMcp),
            note(OTHER_VERSION_NOTE),
            note(OWN_ENTRY_NOTE),
        )
    };
    observed.local_mcp = Status::Due;
    assert_eq!(plan(&observed, &request), (true, false, false));
    let elsewhere = SetupRequest::install(vec![Component::Aft]);
    assert_eq!(plan(&observed, &elsewhere), (false, false, false));

    observed.installed_core_version = Some("1.0.0".into());
    assert_eq!(plan(&observed, &request), (false, true, false));
    observed.local_mcp = Status::Current;
    assert_eq!(plan(&observed, &request), (false, false, false));
    observed.local_mcp = Status::OwnEntry;
    assert_eq!(plan(&observed, &request), (false, false, true));
}
