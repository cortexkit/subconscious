use super::*;
use crate::setup::{
    install_journal::{system::recover_with_module_control, Journal},
    install_lock, plan_upgrade,
    runtime::{CommandResult, CommandRunner},
    test_exec::write_executable,
    UpgradeOperation, UpgradePlan,
};
use serde_json::{json, Map};

pub(super) const OLD: &[u8] = b"#!/bin/sh\necho 'fixture 0.1.0'\n";
const NEW: &[u8] = b"#!/bin/sh\necho 'fixture 0.2.0'\n";

/// With this file in the root, the service itself is off.
pub(super) const SERVICE_OFF: &str = "service-off";

/// The arguments of `ck` without the service that they name.
pub(super) fn without_connection(args: &[String]) -> Vec<&str> {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["--subc", _, rest @ ..] => rest.to_vec(),
        _ => args,
    }
}

struct Runner(PathBuf);

/// The service of a [`Fixture`] in `root`.
pub(super) fn service(root: &Path) -> Box<dyn CommandRunner> {
    Box::new(Runner(root.to_owned()))
}

impl CommandRunner for Runner {
    fn run(&mut self, _: &str, args: &[String]) -> Result<CommandResult, String> {
        let args = without_connection(args);
        let row = |id: &str| {
            let state = fs::read_to_string(self.0.join(id)).unwrap();
            let state = state.trim();
            let held = matches!(
                state,
                "copied_computer" | "replaced_computer" | "computer_needs_sign_in"
            );
            let mut row = json!({
                "module_id": id,
                "state": match state {
                    "late" | "reject" | "new" | "again" => "running",
                    "broken" | "repairable" => "failed",
                    _ if held => "stopped",
                    other => other,
                },
                "enabled": !matches!(state, "stopped" | "disabled"),
                "configured_enabled": state != "disabled",
                "live": !matches!(state, "stopped" | "disabled" | "failed" | "restarting" | "broken" | "repairable") && !held,
            });
            if held {
                row["stopped"] = json!({"code": state, "message": "Why."});
            }
            row
        };
        // A test can write the module's entry in the catalog to these files. The
        // first one counts until the second module has started again.
        let entry = |id: &str| {
            let first = self.0.join(format!("catalog-{id}-until-restart"));
            let text = (!self.0.join("restart-magic-context").exists())
                .then(|| fs::read(first).ok())
                .flatten()
                .or_else(|| fs::read(self.0.join(format!("catalog-{id}"))).ok());
            let mut entry =
                text.map_or_else(|| json!({}), |text| serde_json::from_slice(&text).unwrap());
            entry["module_id"] = json!(id);
            entry
        };
        let stdout = match args.as_slice() {
            ["--json", ..] | ["module", ..] if self.0.join(SERVICE_OFF).exists() => {
                return Ok(CommandResult {
                    stderr: "CortexKit doesn't run".into(),
                    ..Default::default()
                })
            }
            ["--json", "module", "list"] => {
                json!({"modules": [row("aft"), row("magic-context")]}).to_string()
            }
            ["--json", "catalog"] => json!([entry("aft"), entry("magic-context")]).to_string(),
            ["--json", "module", "status", id] => {
                fs::write(self.0.join(format!("poll-{id}")), []).unwrap();
                json!({"module":row(id), "health":{"status":"healthy"}, "catalog":entry(id)})
                    .to_string()
            }
            ["--json", "provenance", id] => {
                let observed = if row(id)["live"] == true {
                    let pid = match fs::read_to_string(self.0.join(id)).unwrap().trim() {
                        "new" => 2,
                        // The service has started it after a restart of the computer.
                        "again" => 3,
                        _ => 1,
                    };
                    json!({"pid":pid,"spawned_at_ms":pid,"running_image":{"status":"match"}})
                } else {
                    json!({"running_image":{"reason":"not_running"}})
                };
                json!({"modules":[{"module_id":id,"daemon_observed":observed}]}).to_string()
            }
            ["module", verb @ ("stop" | "start"), id] => {
                fs::write(self.0.join(format!("{verb}-{id}")), []).unwrap();
                fs::write(
                    self.0.join(id),
                    if *verb == "start" {
                        "running"
                    } else {
                        "stopped"
                    },
                )
                .unwrap();
                String::new()
            }
            ["--user", "is-active", ..] if self.0.join(SERVICE_OFF).exists() => {
                return Ok(CommandResult {
                    stdout: "inactive".into(),
                    ..Default::default()
                })
            }
            ["--user", "is-active", ..] => "active".into(),
            ["--user", "is-enabled", ..] => "enabled".into(),
            ["--user", "show", ..] => String::new(),
            ["print", ..] if self.0.join(SERVICE_OFF).exists() => "state = exited".into(),
            ["print", ..] => "state = running".into(),
            ["print-disabled", ..] => "{}".into(),
            _ => panic!("unexpected command {args:?}"),
        };
        Ok(CommandResult {
            success: true,
            stdout,
            ..Default::default()
        })
    }
}

pub(super) struct Fixture {
    pub(super) root: cortexkit_test_support::ScratchDir,
    pub(super) backend: SystemUpgradeBackend,
    pub(super) aft: UpgradeTarget,
    pub(super) mc: UpgradeTarget,
}

impl Fixture {
    pub(super) fn new(aft_state: &str) -> Self {
        let root = tests::fixture_dir("switched-off-upgrade");
        let bin = root.join("bin");
        fs::create_dir(&bin).unwrap();
        let aft = tests::upgrade_target("ck-aft");
        let mc = tests::upgrade_target("ck-mc");
        let mut backend = tests::managed_backend(root.path(), aft, &bin.join(aft.label()));
        let mc_destination = bin.join(mc.label());
        backend.targets.insert(
            mc.label().into(),
            ManagedUpgradeTarget {
                target: mc,
                destination: mc_destination.clone(),
                installed_version: "0.1.0".into(),
                installed_archive_sha256: None,
                registration_channel_missing: false,
                waiting_archive_sha256: None,
            },
        );
        backend
            .inventory
            .record("managed-binary", &mc_destination, Map::new());
        backend
            .inventory
            .record("configuration", &backend.config_path, Map::new());
        fs::write(
            &backend.config_path,
            json!({
                "version": 1,
                "modules": {},
                "storage": {"backend": "sqlite", "data_home": root.join("data")},
            })
            .to_string(),
        )
        .unwrap();
        backend.inventory.save().unwrap();
        backend.inventory = Inventory::load_locked(
            backend.inventory.manifest(),
            "linux-x64",
            "upgrade test",
            install_lock::WAIT,
        )
        .unwrap();
        for target in [aft, mc] {
            write_executable(&bin.join(target.label()), OLD);
            tests::stage_candidate(&mut backend, root.path(), target, NEW);
            backend.set_expected_version(target, "0.2.0".into());
        }
        backend.set_supervised_modules(BTreeSet::from(["aft".into(), "magic-context".into()]));
        fs::write(root.join("aft"), aft_state).unwrap();
        fs::write(root.join("magic-context"), "running").unwrap();
        // These releases leave the data as it is.
        for module in ["aft", "magic-context"] {
            let same = crate::setup::upgrade_backup::DataChange::Same;
            backend.rollback.data_changes.insert(module.into(), same);
        }
        backend.runner = Box::new(Runner(root.path().to_owned()));
        write_executable(
            &backend.executable,
            br#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
if [ "$1" != --json ] || [ "$2" != module ] || [ "$3" != restart ]; then exit 2; fi
case "$4" in aft|magic-context) ;; *) exit 2;; esac
touch "restart-$4"
case "$(cat "$4")" in
  late) echo stopped > "$4"; code=module_disabled ;;
  stopped|disabled) code=module_disabled ;;
  failed|reject) code=another_error ;;
  broken) echo '{"applied":true}'; exit 0 ;;
  *) echo new > "$4"; echo '{"applied":true}'; exit 0 ;;
esac
printf '{"schema":"ck.error/v1","code":"%s","message":"unrelated"}\n' "$code"
echo 'module_disabled is not evidence in the error message' >&2
exit 1
"#,
        );
        backend.health_before.patience = still_down_tests::PATIENCE;
        Self {
            root,
            backend,
            aft,
            mc,
        }
    }

    pub(super) fn observed(&self) -> UpgradeObserved {
        let mut observed = UpgradeObserved::for_roster(vec![self.aft, self.mc]);
        observed.platform = super::super::PlatformObservation::Supported(AlphaTarget::LinuxX64);
        observed.supervised_modules = self.backend.supervised_modules.clone();
        for target in [self.aft, self.mc] {
            observed.targets.insert(
                target.label().into(),
                UpgradeState::UpdateAvailable {
                    from: "0.1.0".into(),
                    to: "0.2.0".into(),
                    reason: None,
                },
            );
        }
        observed
    }

    pub(super) fn plan(&self) -> UpgradePlan {
        let mut plan = plan_upgrade(&self.observed());
        // The candidates have already been verified and staged for this test.
        plan.operations
            .retain(|op| !matches!(op, UpgradeOperation::DownloadAndVerify { .. }));
        plan
    }

    pub(super) fn bytes(&self, target: UpgradeTarget) -> Vec<u8> {
        fs::read(self.root.join("bin").join(target.label())).unwrap()
    }

    fn assert_off_upgrade(&mut self, attempted_restart: bool) {
        let report = super::super::execute_upgrade(&self.plan(), &mut self.backend).unwrap();
        assert_eq!(report.left_stopped().collect::<Vec<_>>(), ["aft"]);
        assert_eq!(self.bytes(self.aft), NEW);
        assert_eq!(self.bytes(self.mc), NEW);
        assert_eq!(self.root.join("restart-aft").exists(), attempted_restart);
        assert!(self.root.join("restart-magic-context").exists());
        assert!(!self.root.join("poll-aft").exists());
        assert!(!self.root.join("start-aft").exists());
        assert!(report
            .evidence
            .iter()
            .any(|evidence| evidence.target == self.aft
                && evidence.stage == "post-verification"
                && evidence
                    .detail
                    .ends_with("binary SHA-256 verified; module left stopped")));
        assert!(self
            .backend
            .lines
            .printed
            .iter()
            .any(|line| line.starts_with("upgraded ck-aft") && line.ends_with("; left stopped")));
    }
}

#[test]
fn switched_off_stopped_and_running_modules_are_both_upgraded() {
    Fixture::new("stopped").assert_off_upgrade(false);
}

#[test]
fn switched_off_configured_disabled_and_running_modules_are_both_upgraded() {
    Fixture::new("disabled").assert_off_upgrade(false);
}

/// A part on computer hold stays stopped, but can get a new program. Other
/// parts that are allowed to run get their usual restart and health check.
#[test]
fn switched_off_by_a_computer_hold_is_no_failure_of_the_update() {
    for held in [
        "copied_computer",
        "replaced_computer",
        "computer_needs_sign_in",
    ] {
        Fixture::new(held).assert_off_upgrade(false);
    }
}

#[test]
fn switched_off_restart_refusal_during_the_call_keeps_the_module_down() {
    Fixture::new("late").assert_off_upgrade(true);
}

fn assert_recovery_finished_without_a_start(fixture: Fixture) {
    let paths = fixture.backend.runtime_paths().unwrap();
    let manifest = fixture.backend.inventory.manifest().to_owned();
    let ck = fixture.backend.executable.clone();
    drop(fixture.backend);
    let update = fs::read_dir(fixture.root.join("windows"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap();
    let mut metadata = crate::window::update::UpdateMetadata::read(&update)
        .unwrap()
        .unwrap();
    // The test process survived; give the recorded owner a different start
    // time so recovery sees the update as abandoned.
    metadata.owner.as_mut().unwrap().start_time += 1;
    metadata.write(&update).unwrap();
    let _hold =
        install_lock::InstallHold::take(&manifest, "upgrade test recovery", install_lock::WAIT)
            .unwrap();
    crate::setup::upgrade_backup::recover(fixture.root.path(), || {
        recover_with_module_control(
            &manifest,
            &ck,
            || None,
            &paths,
            &mut Runner(fixture.root.path().to_owned()),
            None,
            None,
        )
        .map(drop)
    })
    .unwrap();
    assert!(!Journal::exists(&manifest).unwrap());
    assert_eq!(fs::read(fixture.root.join("bin/ck-aft")).unwrap(), NEW);
    assert!(!fixture.root.join("start-aft").exists());
    assert!(!fixture.root.join("stop-aft").exists());
    assert_eq!(
        fs::read_to_string(fixture.root.join("aft")).unwrap(),
        "stopped"
    );
}

#[test]
fn switched_off_crashed_module_still_restarts_and_rolls_back_on_failure() {
    let mut fixture = Fixture::new("failed");
    let target = fixture.aft;
    fixture.backend.create_rollback_copy(target).unwrap();
    fixture.backend.replace_destination(target).unwrap();
    fixture.backend.warm_execute(target).unwrap();
    fixture.backend.initiate_module_restart(target).unwrap_err();
    assert!(!fixture.backend.module_left_stopped(target));
    assert!(fixture.root.join("restart-aft").exists());
    fixture.backend.rollback(target).unwrap();
    assert_eq!(fixture.bytes(target), OLD);
    assert!(fixture.root.join("start-aft").exists());
}

#[test]
fn switched_off_recovery_finishes_the_update_without_starting_the_module() {
    let mut fixture = Fixture::new("running");
    let backup = crate::setup::upgrade_backup::plan_backup_at(
        fixture.root.path().to_owned(),
        &fixture.backend.inventory,
        &fixture.plan(),
        &fixture
            .backend
            .targets
            .values()
            .cloned()
            .collect::<Vec<_>>(),
        &fixture.backend.assets.signed_index().index,
        None,
        false,
    )
    .unwrap();
    backup
        .apply(None, true, || {
            fixture.backend.create_rollback_copy(fixture.aft).unwrap();
            fixture.backend.replace_destination(fixture.aft).unwrap();
            assert_eq!(fixture.bytes(fixture.aft), NEW);
            assert!(fixture
                .backend
                .journal_activations
                .contains_key(fixture.aft.label()));
            fs::write(fixture.root.join("aft"), "stopped").unwrap();
        })
        .unwrap();
    assert_recovery_finished_without_a_start(fixture);
}

#[test]
fn switched_off_needs_the_switch_itself_to_be_off() {
    let row = |state: &str, enabled: bool, live: bool| json!({"state": state, "enabled": enabled, "live": live});
    assert!(module_is_switched_off(&row("stopped", false, false)));
    assert!(module_is_switched_off(&row("disabled", false, false)));
    // A module that crashed or exited by itself is down with its switch still on.
    assert!(!module_is_switched_off(&row("stopped", true, false)));
    // Being switched off, but not down yet.
    assert!(!module_is_switched_off(&row("stopped", false, true)));
    assert!(!module_is_switched_off(&row("running", false, false)));
    assert!(!module_is_switched_off(
        &json!({"state": "stopped", "live": false})
    ));
}

#[test]
fn switched_off_module_fails_verification_when_its_new_program_was_changed() {
    let mut fixture = Fixture::new("stopped");
    let target = fixture.aft;
    fixture.backend.create_rollback_copy(target).unwrap();
    fixture.backend.replace_destination(target).unwrap();
    fixture.backend.initiate_module_restart(target).unwrap();
    assert!(fixture.backend.module_left_stopped(target));
    // Nothing starts this program now, so only its digest can show the change.
    write_executable(
        &fixture.root.join("bin").join(target.label()),
        b"#!/bin/sh\necho 'fixture 0.2.0' # changed\n",
    );
    let error = fixture.backend.post_verify(target).unwrap_err();
    assert!(
        error.contains("no longer matches the verified replacement"),
        "{error}"
    );
}
