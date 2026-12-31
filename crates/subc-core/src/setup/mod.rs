mod app_bundle;
#[cfg(target_os = "macos")]
pub(crate) use app_bundle::introduce_new as introduce_new_apps;
pub use app_bundle::{damaged_apps, AppDamage, DamagedApp};
pub(crate) use app_bundle::{is_module_app, launch_path, module_app_program, remove_empty_home};
#[cfg(unix)]
pub(crate) use daemon_bundle::exchange;
#[cfg(target_os = "macos")]
pub(crate) use install_journal::desktop_bundle::{
    remove_empty_folder as remove_empty_desktop_folder, touch as touch_desktop_folder,
};
mod app_glibc;
mod app_lock;
mod apply;
mod archive_cache;
mod archive_source;
#[doc(hidden)]
pub mod bootstrap_archive;
mod bootstrap_error;
mod bootstrap_handoff;
mod bootstrap_index;
pub mod bus;
mod bus_monitoring;
pub(crate) use bus::ports::configured_listener as occupied_message_bus_port;
pub(crate) use bus_monitoring::NATS_SERVER_MODULE;
#[doc(hidden)]
pub mod callosum;
mod ckni;
mod cli_faces;
mod comeback;
#[doc(hidden)]
pub use comeback::StillDown;
pub use parts_off::PartsOff;
mod components;
pub(crate) use components::ck_candidates;
pub(crate) use components::display_home_path;
mod config;
mod conversion;
mod daemon_bundle;
mod definition;
mod desktop;
mod desktop_computer;
mod desktop_session;
mod download_batch;
mod download_clock;
mod download_watch;
pub(crate) mod file_modes;
#[doc(hidden)]
pub mod first_app;
#[doc(hidden)]
pub mod fresh_start;
#[doc(hidden)]
pub mod in_place;
pub(crate) mod index_publication;
pub(crate) mod install_journal;
#[doc(hidden)]
pub use install_journal::with_plan_digest;
pub(crate) mod install_lock;
pub(crate) mod listed_formats;
mod local_mcp;
pub(crate) mod macos_version;
pub(crate) mod messages;
pub use install_lock::{InstallHold, BUSY as INSTALLER_BUSY};
pub(crate) mod inspected_network;
#[doc(hidden)]
pub mod internet;
mod interrupted;
#[doc(hidden)]
pub use interrupted::{unfinished, waits_for_setup, CutOff, Unfinished};
#[doc(hidden)]
pub mod installation_use;
mod intel;
mod inventory;
#[doc(hidden)]
pub use intel::{preflight as intel_setup_preflight, report_engine_omission};
pub(crate) mod kept_app;
mod key_list;
pub(crate) mod known_digests;
pub(crate) use inventory::{path_for_people, undo_rows, UndoRow};
#[doc(hidden)]
pub use key_list::daemon_key_list_source;
#[cfg(unix)]
mod menu_bundle;
pub(crate) mod menu_lifecycle;
mod message_plane;
mod model;
mod nats_migration;
pub mod needs_approval;
#[allow(dead_code, reason = "the own-apps switch is not wired into setup yet")]
#[doc(hidden)]
pub mod own_apps;
pub(crate) mod owner_control;
mod path_entries;
#[doc(hidden)]
pub use owner_control::protection as settings_protection;
mod parts_off;
mod planner;
mod plexus_catalog;
pub mod presentation;
mod prompt;
#[doc(hidden)]
pub mod proxy;
pub(crate) mod release_index;
#[doc(hidden)]
pub use release_index::SignedIndex;
mod release_list_cache;
mod release_notices;
#[doc(hidden)]
pub mod release_stores;
mod release_zip;
#[doc(hidden)]
pub mod restart_wait;
mod retained_binary;
pub(crate) mod runtime;
#[doc(hidden)]
pub use runtime::user_manager::find_runtime_folder;
pub(crate) mod start_failure;
#[allow(dead_code, reason = "backed upgrade execution is not wired yet")]
mod store_snapshot;
mod synapse;
pub(crate) use store_snapshot::{canonical_store_file, open_store_reader};
#[doc(hidden)]
pub use synapse::{marked_search_embedding, SynapseBackendCheck};
pub(crate) mod systemd_unit;
#[cfg(test)]
mod test_downloads;
#[cfg(all(test, unix))]
pub(crate) mod test_exec;
pub mod text;
mod uninstall;
#[doc(hidden)]
pub use uninstall::BEFORE_REMOVAL;
mod update_cache;
mod update_check;
mod update_first;
#[doc(hidden)]
pub use update_first::{row_component as update_row_component, UpdateFirst};
#[path = "upgrade/after_self_update.rs"]
mod after_self_update;
#[doc(hidden)]
pub mod keeper;
mod upgrade;
#[doc(hidden)]
pub use after_self_update::updates_left_for_next_ck;
pub mod upgrade_changelog;
mod upgrade_check_report;
#[doc(hidden)]
pub mod upgrade_chrome;
#[doc(hidden)]
pub mod upgrade_service;
pub use index_publication::{refresh_damaged_release_list, repair_checked_release_list};
pub(crate) use install_journal::{move_install_image, moves_mapped_image};
pub(crate) use upgrade::unfinished_install;
#[doc(hidden)]
pub use upgrade_check_report::check_upgrade_report;
mod upgrade_backup;
pub(crate) use upgrade_backup::progress as backup_file_progress;
#[doc(hidden)]
pub use upgrade_backup::progress::BackupProgress;
pub(crate) use upgrade_backup::{carries_helpers, write_update_metadata};
pub use upgrade_backup::{
    plan_backup, undo_deadline, undo_refusal, with_upgrade_output, BackupExecution,
    UpgradeBackupPlan,
};
pub mod update_run;
pub(crate) mod upgrade_assets;
mod upgrade_prefetch;
#[doc(hidden)]
pub use upgrade_prefetch::{prefetch, prefetch_for_run, Downloading};
mod upgrade_executor;
#[doc(hidden)]
pub mod upgrade_preview;
mod upgrade_verification;
mod upgrade_workspace;
mod validation;
mod vault_key_file;
#[doc(hidden)]
pub mod vault_password;
#[doc(hidden)]
pub mod waiting_app;
pub mod wizard;

#[doc(hidden)]
pub use apply::app_offer::AppOffer;
pub use apply::data_directory;
#[doc(hidden)]
pub use apply::joining::{joins_other_computers, remember_computer};
#[doc(hidden)]
pub use apply::share_keys::share_keys;
pub(crate) use apply::user_home;
#[doc(hidden)]
pub use apply::SetupApplyError;
pub use apply::{
    default_claustrum_key_path, installed_service_facts, start_installed_service, SetupBackend,
};
#[doc(hidden)]
pub use bootstrap_error::{BootstrapError, BootstrapErrorClass, SETUP_RUNNING};
#[doc(hidden)]
pub use bootstrap_handoff::{continue_after_setup, run as run_desktop_bootstrap};
pub(crate) use components::digest_file;
pub use components::{component_binaries_for_target, module_program, supervised_module_ids};
#[doc(hidden)]
pub use conversion::{is_bare_setup, renews_vault};
#[doc(hidden)]
pub use install_journal::bootstrap::desktop::{place_desktop_bootstrap, DesktopBootstrapError};
#[doc(hidden)]
pub use install_journal::bootstrap::freshness::{
    preflight as desktop_bootstrap_preflight, FreshInstall, FreshInstallError,
};
#[doc(hidden)]
pub use install_journal::bootstrap::installed::replaced_ck_note;
#[doc(hidden)]
pub use install_journal::bootstrap_entry;
#[doc(hidden)]
pub use local_mcp::{damaged_programs, DamagedProgram};
#[doc(hidden)]
pub use macos_version::{macos_too_old, unreadable_macos, MacosTooOld};
#[doc(hidden)]
pub use model::UpgradeObserved;
pub use model::{
    programs_emulated, version_transition, AlphaTarget, Component, ComponentState, PlanOutcome,
    PlatformObservation, SetupComputer, SetupObserved, SetupOperation, SetupRequest,
    UpgradeOperation, UpgradeState, UpgradeTarget,
};
#[doc(hidden)]
pub use planner::{parts_waiting_for_update, plan_setup_for_stream};
pub use planner::{
    plan_setup, plan_upgrade, SetupChecklist, SetupChecklistRow, SetupChoiceError, SetupPlan,
    UpgradePlan,
};
#[doc(hidden)]
pub use runtime::{CommandResult, CommandRunner, SystemCommandRunner};
pub use update_cache::{cache_directory, UpdateCache};
pub use update_check::{
    check_update_metadata, dashboard_update, not_checked_from_cache, IndexReleaseSource,
    UpdateCheckError, BARE_REFRESH_BUDGET, TARGET_CHECK_BUDGET,
};
pub use upgrade::{
    authorize_cli_upgrade, current_install, dashboard_installed_binaries, discover_cli_upgrade,
    discover_current_upgrade_targets, lock_and_discover_upgrade_targets,
    lock_and_discover_upgrade_targets_with_catalog, module_is_switched_off,
    observed_upgrade_targets, render_execution_report, replaces_service_in_place,
    upgrade_ownership_outcomes, DaemonCatalogBuild, ManagedUpgradeTarget, Recovered,
    SystemUpgradeBackend, UpgradeDiscovery, UpgradeOutput,
};
// Production announces completion from inside the executor after verification;
// only the fixture CLI's simulated apply renders the completion line directly.
#[doc(hidden)]
pub use owner_control::ModuleControl;
pub(crate) use upgrade::sentence_for_person;
#[doc(hidden)]
pub use upgrade::upgrade_retired_notice;
#[cfg(feature = "test-support")]
pub use upgrade::upgraded_line;
pub use upgrade_executor::{
    execute_upgrade, RollbackDecision, UpgradeEvidence, UpgradeExecutionBackend,
    UpgradeExecutionFailure, UpgradeExecutionReport,
};
#[doc(hidden)]
pub use upgrade_verification::destination_inode;
pub mod app_protection;
pub mod left_over;
pub mod operator_prompt;
pub mod setup_steps;

use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, Instant},
};

#[cfg(test)]
fn bus_control(executable: &Path) -> Box<dyn bus::BusControl> {
    bus_control_for_setup(executable, None, None)
}

fn bus_control_for_setup(
    executable: &Path,
    connection: Option<&Path>,
    module_control: Option<ModuleControl>,
) -> Box<dyn bus::BusControl> {
    let connection = module_control
        .as_ref()
        .and_then(ModuleControl::connection)
        .or_else(|| connection.map(Path::to_owned))
        .unwrap_or_else(subc_daemon::bootstrap::connection_file_path);
    #[cfg(feature = "test-support")]
    if std::env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some() {
        return Box::new(StubBusControl {
            data_dir: std::env::var_os("CK_TEST_SETUP_BUS_PORTS").map(PathBuf::from),
            ..Default::default()
        });
    }
    Box::new(SystemBusControl {
        executable: executable.to_owned(),
        connection,
        module_control,
    })
}

struct SystemBusControl {
    executable: PathBuf,
    connection: PathBuf,
    module_control: Option<ModuleControl>,
}

impl SystemBusControl {
    fn run(&self, args: &[&str]) -> Result<Output, String> {
        let output = Command::new(&self.executable)
            .args(args)
            .arg("--subc")
            .arg(&self.connection)
            .output()
            .map_err(|error| error.to_string())?;
        let mut logged = args
            .iter()
            .map(|arg| (*arg).to_string())
            .collect::<Vec<_>>();
        logged.push("--subc".into());
        logged.push(self.connection.to_string_lossy().into_owned());
        presentation::command_output(&self.executable.to_string_lossy(), &logged, &output);
        Ok(output)
    }

    fn failure(output: &Output) -> String {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.trim().is_empty() {
            output.status.to_string()
        } else {
            stderr.trim().to_string()
        }
    }

    fn json(output: Output) -> Result<serde_json::Value, String> {
        if !output.status.success() {
            return Err(Self::failure(&output));
        }
        serde_json::from_slice(&output.stdout).map_err(|error| format!("invalid JSON: {error}"))
    }
}

impl bus::BusControl for SystemBusControl {
    fn account(&self) -> u32 {
        subc_os::account_number()
    }

    fn port_is_free(&mut self, port: u16) -> bool {
        TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok()
    }

    fn listener(&mut self, port: u16) -> Option<bus::ports::Listener> {
        bus::ports::listener(port)
    }

    fn can_retry_ports(&self) -> bool {
        self.module_control.as_ref().is_none_or(|control| {
            matches!(
                control.protection(),
                Some(
                    settings_protection::Protection::Off
                        | settings_protection::Protection::TurnedOff
                )
            )
        })
    }

    fn status(&mut self, module: &str) -> Result<Option<bus::BusStatus>, String> {
        let output = self.run(&["--json", "module", "status", module])?;
        if !output.status.success()
            && Self::failure(&output).ends_with(&format!("module_id '{module}' is not supervised"))
        {
            return Ok(None);
        }
        let value = Self::json(output)?;
        let health = &value["health"];
        let live = value["module"]["live"]
            .as_bool()
            .ok_or("status omitted module.live")?;
        if live
            && module == bus_monitoring::CKBUS_MODULE
            && health["metrics"]["startup_refusal"] == "bus_in_roaming_folder"
        {
            return Err(health["summary"]
                .as_str()
                .unwrap_or("The message bus store is still in the Windows Roaming folder. Run `ck hub help windows-roaming`")
                .into());
        }
        Ok(Some(bus::BusStatus {
            enabled: value["module"]["enabled"].as_bool().unwrap_or(true),
            live,
            healthy: matches!(health["status"].as_str(), Some("ok" | "healthy")),
            waiting_for_previous: !value["module"]["waiting_for_previous_pid"].is_null()
                || !value["module"]["waiting_for_previous_detail"].is_null(),
        }))
    }

    fn full_status(&mut self, module: &str) -> Option<serde_json::Value> {
        let output = self.run(&["--json", "module", "status", module]).ok()?;
        Self::json(output).ok()
    }

    fn provenance(&mut self, module: &str) -> Result<Option<u32>, String> {
        let value = Self::json(self.run(&["--json", "provenance", module])?)?;
        let module = value["modules"].get(0).ok_or("provenance omitted module")?;
        Ok(module["daemon_observed"]["pid"]
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok()))
    }

    fn rescan(&mut self) -> Result<bus::BusRescan, String> {
        if let Some(control) = self.module_control.clone() {
            let modules = [
                bus_monitoring::NATS_SERVER_MODULE,
                bus_monitoring::CKBUS_MODULE,
            ];
            let report = control.rescan_for(&modules).map_err(|error| error.text)?;
            let mut report = parse_rescan(report)?;
            if control.protection() == Some(settings_protection::Protection::On) {
                // An ordinary rescan also starts what is switched off. Approving
                // the files doesn't when they hold nothing new.
                for id in modules {
                    if self.status(id)?.is_some_and(|status| !status.enabled) {
                        control.set_enabled(id, true).map_err(|error| error.text)?;
                        report.enabled_changes.push(id.into());
                    }
                }
            }
            return Ok(report);
        }
        parse_rescan(Self::json(self.run(&["--json", "module", "rescan"])?)?)
    }

    fn restart(&mut self, module: &str, drain: Duration) -> Result<(), String> {
        if let Some(control) = &self.module_control {
            return control
                .restart(
                    module,
                    Some(u64::try_from(drain.as_millis()).map_err(|error| error.to_string())?),
                )
                .map_err(|error| error.text);
        }
        let output = self.run(&[
            "module",
            "restart",
            module,
            "--drain-ms",
            &drain.as_millis().to_string(),
        ])?;
        if !output.status.success() {
            return Err(Self::failure(&output));
        }
        Ok(())
    }

    fn now(&mut self) -> Instant {
        Instant::now()
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// Reads the module lists setup acts on from `ck --json module rescan`. The
/// daemon leaves `enabled_changes` out when no module's enabled flag changed,
/// which is the usual case on a fresh install, so an absent list is empty.
fn parse_rescan(mut value: serde_json::Value) -> Result<bus::BusRescan, String> {
    let mut ids = |field: &str, optional: bool| -> Result<Vec<String>, String> {
        match value[field].take() {
            serde_json::Value::Null if optional => Ok(Vec::new()),
            list => {
                serde_json::from_value(list).map_err(|error| format!("invalid {field}: {error}"))
            }
        }
    };
    Ok(bus::BusRescan {
        added: ids("added", false)?,
        enabled_changes: ids("enabled_changes", true)?,
    })
}

fn check_removal_rescan_preview(
    value: serde_json::Value,
    removals: &BTreeSet<Component>,
) -> Result<(), String> {
    let preview: subc_control::SupervisorRescanResult = serde_json::from_value(value)
        .map_err(|error| format!("Invalid service rescan preview: {error}"))?;
    if !preview.preview {
        return Err(
            "The CortexKit service did not confirm the module rescan was a preview.".into(),
        );
    }
    // The preview reads the config before setup edits it. Changes to entries
    // that setup is about to delete won't be applied by the forward rescan.
    let mut changed = preview
        .removed
        .iter()
        .chain(&preview.changed_pending_reload)
        .chain(&preview.enabled_changes)
        .map(String::as_str)
        .chain(
            preview
                .changed_pending
                .iter()
                .map(|row| row.module_id.as_str()),
        )
        .chain(
            preview
                .changed_live
                .iter()
                .map(|row| row.module_id.as_str()),
        );
    if !preview.added.is_empty()
        || changed.any(|id| {
            !removals
                .iter()
                .any(|component| component.module_id() == Some(id))
                // Removing Service Connections also removes the module that
                // runs local MCP servers.
                && !(id == local_mcp::MODULE && removals.contains(&Component::Plexus))
        })
    {
        return Err(text::PENDING_MODULE_CHANGES.into());
    }
    Ok(())
}

#[cfg(test)]
mod rescan_tests {
    use super::{check_removal_rescan_preview, parse_rescan, text, Component};
    use serde_json::json;

    #[test]
    fn rescan_without_enabled_changes_reads_as_empty() {
        let rescan = parse_rescan(json!({
            "added": ["ckbus"], "removed": [], "changed_pending_reload": [], "unchanged": 3
        }))
        .unwrap();
        assert_eq!(rescan.added, ["ckbus"]);
        assert!(rescan.enabled_changes.is_empty());
        let rescan = parse_rescan(json!({"added": [], "enabled_changes": ["basal"]})).unwrap();
        assert_eq!(rescan.enabled_changes, ["basal"]);
        assert!(parse_rescan(json!({"enabled_changes": []})).is_err());
    }

    fn no_module_changes() -> serde_json::Value {
        json!({
            "preview": true,
            "added": [],
            "removed": [],
            "changed_pending_reload": [],
            "unchanged": 2,
        })
    }

    #[test]
    fn setup_removal_preview_accepts_no_module_changes_or_changes_only_to_deleted_entries() {
        let removals = [Component::Occipital, Component::Engram].into();
        let mut preview = no_module_changes();
        check_removal_rescan_preview(preview.clone(), &removals).unwrap();
        preview["removed"] = json!(["engram"]);
        preview["enabled_changes"] = json!(["occipital"]);
        preview["changed_pending_reload"] = json!(["occipital"]);
        preview["changed_live"] = json!([{"module_id": "occipital", "fields": ["health"]}]);
        preview["restart_required"] = json!(["port"]);
        check_removal_rescan_preview(preview, &removals).unwrap();
    }

    #[test]
    fn setup_removal_preview_refuses_changes_to_any_other_module() {
        let removals = [Component::Occipital].into();
        for (field, rows) in [
            ("added", json!(["occipital"])),
            ("removed", json!(["insula"])),
            ("enabled_changes", json!(["insula"])),
            ("changed_pending_reload", json!(["insula"])),
            (
                "changed_pending",
                json!([{"module_id": "insula", "fields": []}]),
            ),
            (
                "changed_live",
                json!([{"module_id": "insula", "fields": ["health"]}]),
            ),
        ] {
            let mut preview = no_module_changes();
            preview[field] = rows;
            assert_eq!(
                check_removal_rescan_preview(preview, &removals).unwrap_err(),
                text::PENDING_MODULE_CHANGES,
                "{field}"
            );
        }
    }

    #[test]
    fn setup_removal_preview_requires_the_daemon_to_confirm_preview() {
        let removals = [Component::Occipital].into();
        let mut preview = no_module_changes();
        preview.as_object_mut().unwrap().remove("preview");
        assert!(check_removal_rescan_preview(preview, &removals).is_err());
    }
}

#[cfg(feature = "test-support")]
#[derive(Default)]
struct StubBusControl {
    pids: std::collections::BTreeMap<String, u32>,
    data_dir: Option<PathBuf>,
}

#[cfg(feature = "test-support")]
impl StubBusControl {
    fn live(&self, module: &str) -> bool {
        module != NATS_SERVER_MODULE
            || self
                .data_dir
                .as_deref()
                .and_then(occupied_message_bus_port)
                .is_none()
    }
}

#[cfg(feature = "test-support")]
impl bus::BusControl for StubBusControl {
    fn account(&self) -> u32 {
        subc_os::FIRST_ACCOUNT
    }

    fn port_is_free(&mut self, port: u16) -> bool {
        self.data_dir.is_none() || TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok()
    }

    fn listener(&mut self, port: u16) -> Option<bus::ports::Listener> {
        self.data_dir.as_ref()?;
        bus::ports::listener(port)
    }

    fn can_retry_ports(&self) -> bool {
        self.data_dir.is_some()
    }

    fn status(&mut self, module: &str) -> Result<Option<bus::BusStatus>, String> {
        if self.data_dir.is_some() && module == "nats-hub" {
            return Ok(None);
        }
        let live = self.live(module);
        Ok(Some(bus::BusStatus {
            enabled: true,
            live,
            healthy: live,
            waiting_for_previous: false,
        }))
    }

    fn provenance(&mut self, module: &str) -> Result<Option<u32>, String> {
        Ok(self
            .live(module)
            .then(|| *self.pids.get(module).unwrap_or(&1)))
    }

    fn rescan(&mut self) -> Result<bus::BusRescan, String> {
        Ok(bus::BusRescan::default())
    }

    fn restart(&mut self, module: &str, _drain: Duration) -> Result<(), String> {
        *self.pids.entry(module.to_owned()).or_insert(1) += 1;
        Ok(())
    }

    fn now(&mut self) -> Instant {
        Instant::now()
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

#[cfg(all(test, unix))]
mod bus_control_tests {
    use super::*;

    #[test]
    fn system_bus_control_sends_the_chosen_connection_to_ck() {
        let root = cortexkit_test_support::ScratchDir::new("bus-control-connection");
        let executable = root.join("ck");
        let connection = root.join("custom daemon.json");
        test_exec::write_executable(&executable, b"#!/bin/sh\nprintf '%s\\n' \"$@\"\n");
        let control = SystemBusControl {
            executable,
            connection: connection.clone(),
            module_control: None,
        };
        for args in [
            &["--json", "module", "status", "ckbus"][..],
            &["--json", "module", "rescan"][..],
            &["module", "restart", "ckbus", "--drain-ms", "30000"][..],
        ] {
            let output = control.run(args).unwrap();
            assert!(output.status.success());
            let stdout = String::from_utf8(output.stdout).unwrap();
            let expected = args
                .iter()
                .copied()
                .chain(["--subc", connection.to_str().unwrap()]);
            assert_eq!(
                stdout.lines().collect::<Vec<_>>(),
                expected.collect::<Vec<_>>()
            );
        }
    }
}
#[doc(hidden)]
pub mod protected;
#[doc(hidden)]
pub use protected::Decision;
