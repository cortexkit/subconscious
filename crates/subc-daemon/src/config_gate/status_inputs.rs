use super::super::{GateSnapshot, InputKey};
use crate::config_store::{ConfigStore, StoreState};
use subc_control::config::ConfigApproval;

/// Whether settings approval is on, and since when. `None` while the approved
/// settings can't be read, because then nothing here knows.
pub(super) fn approval(store: &ConfigStore) -> Option<ConfigApproval> {
    let (state, body) = store.loaded_admission_state();
    matches!(state, StoreState::Stamped | StoreState::Unstamped).then(|| {
        let switched = body
            .approval_switch
            .map(|switch| (switch.since_ms, switch.channel));
        ConfigApproval::new(body.stamped, switched)
    })
}

/// Environment overrides are not among the configuration-file bytes a person
/// approves. Retain their names as diagnostics, never potentially secret values.
const STARTUP_BEHAVIOR_ENV: &[&str] = &[
    "SUBC_PORT",
    "SUBC_CGROUP_PLACEMENT",
    "INVOCATION_ID",
    "SUBC_TEST_OPERATOR_SCRIPT",
    // The guarded config test switch has no reader in release builds.
    #[cfg(feature = "test-support")]
    "SUBC_TEST_CONFIG_GATE",
    "SUBC_TEST_OPERATOR_EVENTS",
    "SUBC_TEST_OPERATOR_QUEUE_WAIT_MS",
    "SUBC_TEST_OPERATOR_TIMEOUT_MS",
    "SUBC_TEST_OPERATOR_STUCK_MS",
    "SUBC_TEST_SHUTDOWN_INTENT_WINDOW_MS",
    "SUBC_TEST_SYSTEM_ID",
];

pub(super) fn present_overrides(mut present: impl FnMut(&str) -> bool) -> Vec<String> {
    STARTUP_BEHAVIOR_ENV
        .iter()
        .filter(|name| present(name))
        .map(|name| (*name).into())
        .collect()
}

pub(super) fn report_snapshot(
    snapshot: &GateSnapshot,
    status: &mut subc_control::config::ConfigStatus,
) {
    status.ungated_modules = snapshot
        .inputs
        .keys()
        .filter_map(|key| match key {
            InputKey::Entry(module)
                if !snapshot
                    .inputs
                    .contains_key(&InputKey::Declaration(module.clone())) =>
            {
                Some(module.clone())
            }
            _ => None,
        })
        .collect();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_status_startup_environment_reads_are_classified() {
        // Even diagnostics must not look up this fixture on other executables.
        const TEST_FIXTURE_ENV: &str = "SUBC_TEST_OPERATOR_APP_HARNESS";
        const PATH_ENV: &[&str] = &[
            "HOME",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "XDG_RUNTIME_DIR",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
        ];
        for source in [
            include_str!("../bootstrap.rs"),
            include_str!("../daemon_config.rs"),
            include_str!("safety_asked.rs"),
            include_str!("../systemd_kill_mode.rs"),
            include_str!("../../../subc-core/src/main.rs"),
        ] {
            let source = source.split("mod tests {").next().unwrap();
            let env_read = ["env", "::var"].concat();
            for needle in [
                format!("{env_read}("),
                format!("{env_read}_os("),
                "non_empty_os_var(".into(),
            ] {
                for rest in source.split(&needle).skip(1) {
                    let arg = rest.split(')').next().unwrap().trim();
                    // The two environment helpers and the operator-duration loop
                    // use dynamic names; their callers/literal inventory are checked below.
                    if matches!(arg, "key" | "key: &str" | "name" | "SUBC_PORT_ENV") {
                        continue;
                    }
                    let name = arg
                        .strip_prefix('"')
                        .and_then(|v| v.strip_suffix('"'))
                        .unwrap_or_else(|| {
                            panic!("classify new startup environment expression: {arg}")
                        });
                    assert!(
                        STARTUP_BEHAVIOR_ENV.contains(&name)
                            || PATH_ENV.contains(&name)
                            || name == TEST_FIXTURE_ENV
                            || (name == "SUBC_TEST_CONFIG_GATE" && !cfg!(feature = "test-support")),
                        "classify startup environment variable {name}"
                    );
                }
            }
            for literal in source
                .split('"')
                .skip(1)
                .step_by(2)
                .filter(|name| name.starts_with("SUBC_TEST_OPERATOR_") || *name == "SUBC_PORT")
            {
                assert!(
                    STARTUP_BEHAVIOR_ENV.contains(&literal) || literal == TEST_FIXTURE_ENV,
                    "classify startup override {literal}"
                );
            }
        }
        assert_eq!(present_overrides(|name| name == "SUBC_PORT"), ["SUBC_PORT"]);
    }

    #[test]
    fn config_status_environment_read_inventory_is_pinned() {
        use std::{collections::BTreeMap, path::Path};
        fn inventory(root: &Path, path: &Path, found: &mut BTreeMap<String, usize>) {
            for entry in std::fs::read_dir(path).unwrap() {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_str().unwrap();
                if name == "tests" || name == "tests.rs" || name.ends_with("_tests.rs") {
                    continue;
                }
                if path.is_dir() {
                    inventory(root, &path, found);
                } else if path.extension().is_some_and(|extension| extension == "rs") {
                    let source = std::fs::read_to_string(&path).unwrap();
                    let prefix = ["env", "::var"].concat();
                    let count = source.matches(&format!("{prefix}(")).count()
                        + source.matches(&format!("{prefix}_os(")).count();
                    if count != 0 {
                        found.insert(
                            path.strip_prefix(root)
                                .unwrap()
                                .to_string_lossy()
                                .replace('\\', "/"),
                            count,
                        );
                    }
                }
            }
        }
        // Pin all non-test source files, including their inline test reads. This
        // intentionally conservative inventory catches reads in new startup
        // modules too: classify an added read as an override, path input or test
        // fixture before updating the inventory, rather than silently omitting it.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut found = BTreeMap::new();
        inventory(&root, &root, &mut found);
        let expected = BTreeMap::from([
            // `SUBC_TEST_NO_PEER_PIDFD` plays an older Linux kernel, compiled only
            // with `test-support`.
            ("accept_fence.rs", 1),
            // `test-support` fixtures that pause or rewrite a launch.
            ("app_open.rs", 2),
            // Resource-accounting helper inputs, never daemon startup overrides.
            ("bin/ckdev-resource-helper.rs", 2),
            // The named operator-app harness and the system id of a copied computer
            // (`SUBC_TEST_SYSTEM_ID`) are read only by a ckdev test daemon.
            ("bootstrap.rs", 12),
            // Only the daemon fixture can pause an adoption during resume.
            ("bootstrap/resume.rs", 1),
            // The isolated process CPU/memory reader fixture is test-only.
            ("child_resources.rs", 1),
            // Test-only: regenerating the fleet settings vectors.
            ("config_gate/fleet/test_support.rs", 2),
            ("config_gate/program.rs", 1),
            // HOME tells which folders macOS guards; a file there isn't opened.
            ("config_gate/program_check.rs", 1),
            // Tests without release lists of their own must not read this
            // computer's; test-only.
            ("config_gate/release_rule.rs", 1),
            ("config_gate/runtime.rs", 1),
            // LOCALAPPDATA locates the existing per-user safety answer on Windows.
            ("config_gate/safety_asked.rs", 1),
            ("config_store/writer_lock.rs", 1),
            // CK_STAGING adds the staged-program folder to the containment floor:
            // the folders app launch refuses. It cannot remove a refused folder.
            ("control/module_app_launch/windows.rs", 1),
            // `UPDATE_GOLDEN` rewrites the permission setup sample; test-only.
            ("control/permission_setup/service/installation/facts.rs", 1),
            // `SUPERVISOR_READS_VECTOR_OUTPUT` and `UPDATE_GOLDEN` regenerate the
            // supervisor-reads samples; test-only.
            ("control/supervisor_reads_vectors.rs", 2),
            // The environment of an update that runs beside the service, and whether
            // the service runs in a systemd unit. Never overrides of a setting.
            ("control/update_consent/launch.rs", 4),
            ("daemon_config.rs", 4),
            // `UPDATE_SERVICE_CAUSES` rewrites the samples of the service's causes; test-only.
            ("causes.rs", 1),
            // `UPDATE_HEALTH_CAUSES_VECTORS` rewrites the health samples; test-only.
            ("health_causes.rs", 1),
            ("live_children.rs", 1),
            // LOCALAPPDATA locates the installed Alfonso on Windows. The other,
            // `SUBC_TEST_WINDOWS_APP_KEEP_JOB`, is compiled only with `test-support`.
            ("operator_apps.rs", 2),
            // `SUBC_TEST_YAMA_PTRACE_SCOPE`, compiled only with `test-support`.
            ("operator_apps/linux_stamp.rs", 1),
            // `UPDATE_GOLDEN` rewrites the app-trust samples; test-only.
            ("operator_apps/vectors.rs", 4),
            // Windows `COMPUTERNAME` names this computer on an any-device
            // confirmation; display only, never an override.
            ("operator_confirm/any_device.rs", 1),
            // The Desktop review flow fixture (compiled only in tests) reads its
            // child's scratch runtime folder and the case it replays.
            ("operator_confirm/operator_review_desktop.rs", 3),
            // `UPDATE_GOLDEN` rewrites the setup state samples; test-only.
            ("operator_prompt.rs", 1),
            // HOME or USERPROFILE, which a question shows as `~`; display only. The
            // other names the socket of a test's helper program.
            ("privileged_prompt.rs", 2),
            // LC_ALL, LC_MESSAGES and LANG choose the language of a question; display only.
            ("prompt_words.rs", 1),
            // LOCALAPPDATA, XDG_DATA_HOME and HOME locate the kept release index.
            ("program_origin/unstamped.rs", 1),
            // `CK_TEST_KEY_LIST_BASE_URL` and `CK_TEST_RELEASE_INDEX_PUBKEY`, compiled
            // only with `test-support`.
            ("release_trust.rs", 2),
            // Ignored benchmark inputs, not startup overrides.
            ("resource_totals/latency_bench.rs", 2),
            // `CK_TEST_RESTORE_CUTS`, compiled only with `test-support`.
            ("restore_cut.rs", 1),
            ("run_dir_lock.rs", 2),
            // The stale-PID adoption probe reads its sibling PID only in tests.
            ("supervise/live_upgrade.rs", 1),
            // Executable path resolution uses PATH and Windows SystemRoot.
            ("supervise/spawn.rs", 4),
            ("systemd_kill_mode.rs", 1),
        ])
        .into_iter()
        .map(|(path, count)| (path.into(), count))
        .collect();
        assert_eq!(
            found, expected,
            "classify the new daemon environment read and update startup status coverage"
        );
    }
}
