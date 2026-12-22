use super::*;
use crate::setup::{
    model::{PlanOutcome, UpgradeOperation},
    planner::plan_upgrade,
    update_cache::CachedRelease,
};

#[test]
fn plexus_catalog_only_change_upgrades_both_programs_before_catalog_and_restart() {
    let roster = upgrade_roster([Component::Plexus])
        .into_iter()
        .filter(|target| !target.is_local_mcp())
        .collect::<Vec<_>>();
    let [module, admin, catalog] = roster.as_slice() else {
        panic!("{roster:?}")
    };
    assert_eq!(module.module_id(), Some("plexus"));
    assert_eq!(admin.label(), "ck-plexus-admin");
    assert_eq!(admin.module_id(), None);
    assert_eq!(catalog.label(), "ck-plexus-catalog");
    let discovered = roster
        .iter()
        .map(|&target| ManagedUpgradeTarget {
            target,
            destination: PathBuf::from(target.label()),
            installed_version: "1.0.0".into(),
            installed_archive_sha256: Some("12".repeat(32)),
            registration_channel_missing: false,
            waiting_archive_sha256: None,
        })
        .collect::<Vec<_>>();
    let mut metadata = UpdateMetadata {
        format_version: 1,
        checked_at_unix_secs: 1,
        targets: roster
            .iter()
            .map(|&target| {
                (
                    target.label().into(),
                    CachedRelease {
                        version: "1.0.0".into(),
                        sha256: Some(
                            if target.is_plexus_catalog() {
                                "34"
                            } else {
                                "12"
                            }
                            .repeat(32),
                        ),
                        reports_release_version: !target.is_plexus_catalog(),
                    },
                )
            })
            .collect(),
    };
    let observe = |metadata: &UpdateMetadata| {
        observed_upgrade_targets(
            metadata,
            &discovered,
            Ok(BTreeSet::from(["plexus".into()])),
            None,
        )
    };
    let observed = observe(&metadata);
    let operations = plan_upgrade(&observed).operations;
    let at = |op: UpgradeOperation| {
        operations
            .iter()
            .position(|candidate| *candidate == op)
            .unwrap()
    };
    let placement = at(UpgradeOperation::RefreshPlexusCatalog { target: *catalog });
    assert!(at(UpgradeOperation::ReplaceDestination { target: *module }) < placement);
    assert!(at(UpgradeOperation::PostVerify { target: *admin }) < placement);
    assert!(placement < at(UpgradeOperation::InitiateModuleRestart { target: *module }));
    assert!(!operations.contains(&UpgradeOperation::WarmExecute { target: *catalog }));

    metadata
        .targets
        .get_mut("ck-plexus-catalog")
        .unwrap()
        .sha256 = None;
    let plan = plan_upgrade(&observe(&metadata));
    assert!(plan.outcomes.iter().any(|outcome| matches!(outcome, PlanOutcome::ReleaseIncomplete { component: Component::Plexus, missing_asset, .. } if missing_asset.starts_with("ck-plexus-catalog-"))));
    assert_eq!(plan.operations, [UpgradeOperation::ObservePlatform]);

    metadata
        .targets
        .get_mut("ck-plexus-catalog")
        .unwrap()
        .sha256 = Some("12".repeat(32));
    assert_eq!(
        plan_upgrade(&observe(&metadata)).operations,
        [UpgradeOperation::ObservePlatform]
    );
}

/// Core and Service Connections installed at the listed releases, and the
/// programs for local MCP servers as `installed` says.
fn plan_with_local_mcp(
    installed: Option<&str>,
    listed: Option<&str>,
    core: (&str, &str),
) -> (
    crate::setup::planner::UpgradePlan,
    Vec<ManagedUpgradeTarget>,
) {
    let (installed_core, listed_core) = core;
    let discovered = upgrade_roster([Component::Core, Component::Plexus])
        .into_iter()
        .map(|target| {
            let (version, digest) = if target.is_local_mcp() {
                (
                    installed.map_or("", |_| "0.10.1"),
                    installed.map(str::to_owned),
                )
            } else if target.component == Component::Core && installed_core != listed_core {
                (installed_core, Some("old".into()))
            } else {
                (installed_core, Some("same".into()))
            };
            ManagedUpgradeTarget {
                target,
                destination: PathBuf::from(target.label()),
                installed_version: version.into(),
                installed_archive_sha256: digest,
                registration_channel_missing: false,
                waiting_archive_sha256: None,
            }
        })
        .collect::<Vec<_>>();
    let metadata = UpdateMetadata {
        format_version: 1,
        checked_at_unix_secs: 1,
        targets: discovered
            .iter()
            .map(|item| {
                (
                    item.target.label().into(),
                    CachedRelease {
                        version: listed_core.into(),
                        sha256: if item.target.is_local_mcp() {
                            listed.map(str::to_owned)
                        } else {
                            Some("same".into())
                        },
                        reports_release_version: matches!(item.target.label(), "ck" | "ck-subc"),
                    },
                )
            })
            .collect(),
    };
    let observed = observed_upgrade_targets(&metadata, &discovered, Ok(BTreeSet::new()), None);
    (plan_upgrade(&observed), discovered)
}

fn installs_local_mcp(plan: &crate::setup::planner::UpgradePlan) -> bool {
    plan.operations
        .iter()
        .any(|operation| matches!(operation, UpgradeOperation::InstallLocalMcp { .. }))
}

#[test]
fn local_mcp_upgrade_is_one_step_apart_from_the_plexus_release() {
    // Added to an installation that has Service Connections but not the pair.
    let (plan, _) = plan_with_local_mcp(None, Some("new"), ("1.0.0", "1.0.0"));
    assert!(plan.is_authorized(), "{}", plan.render());
    assert!(installs_local_mcp(&plan), "{}", plan.render());
    assert!(
        !plan
            .operations
            .iter()
            .any(|operation| matches!(operation, UpgradeOperation::ReplaceDestination { .. })),
        "Service Connections is current and stays untouched: {}",
        plan.render()
    );
    // Both programs are named, with the CortexKit version they come from.
    let offered = plan
        .outcomes
        .iter()
        .filter_map(|outcome| match outcome {
            PlanOutcome::UpgradeAvailable { target, to, .. } => Some((target.label(), to.as_str())),
            _ => None,
        })
        .collect::<Vec<_>>();
    let programs = local_mcp::programs(components::host_alpha_target());
    assert_eq!(
        offered,
        programs
            .iter()
            .map(|binary| (*binary, "1.0.0"))
            .collect::<Vec<_>>()
    );

    // An installed pair from another release is replaced; a current one isn't.
    let (plan, _) = plan_with_local_mcp(Some("old"), Some("new"), ("1.0.0", "1.0.0"));
    assert!(installs_local_mcp(&plan));
    let (plan, _) = plan_with_local_mcp(Some("new"), Some("new"), ("1.0.0", "1.0.0"));
    assert!(!installs_local_mcp(&plan));
}

#[test]
fn local_mcp_upgrade_follows_the_daemon_and_precedes_ck() {
    let (plan, _) = plan_with_local_mcp(None, Some("new"), ("1.0.0", "1.1.0"));
    let at = |wanted: &dyn Fn(&UpgradeOperation) -> bool| {
        plan.operations
            .iter()
            .position(wanted)
            .unwrap_or_else(|| panic!("{}", plan.render()))
    };
    let pair = at(&|op| matches!(op, UpgradeOperation::InstallLocalMcp { .. }));
    assert!(
        at(&|op| matches!(op, UpgradeOperation::PostVerify { target } if target.is_daemon()))
            < pair
    );
    assert!(
        pair < at(
            &|op| matches!(op, UpgradeOperation::ReplaceDestination { target } if target.is_self_replacing())
        )
    );
}

#[test]
fn local_mcp_upgrade_changes_nothing_without_a_matching_core_release() {
    // An older core release lists neither program: the installed pair stays.
    for installed in [None, Some("old")] {
        let (plan, discovered) = plan_with_local_mcp(installed, None, ("1.0.0", "1.0.0"));
        assert!(plan.is_authorized(), "{}", plan.render());
        assert!(!installs_local_mcp(&plan), "{}", plan.render());
        let summary = crate::setup::text::upgrade_current_summary(&discovered);
        assert_eq!(
            summary.contains("ck-mcp-stdio-adapter"),
            installed.is_some()
        );
    }
    // A development daemon is newer than the listed release and is never moved
    // back, so its adapter isn't either.
    let (plan, _) = plan_with_local_mcp(Some("dev"), Some("new"), ("2.0.0", "1.0.0"));
    assert!(!installs_local_mcp(&plan), "{}", plan.render());
    // A daemon that can't say its version is left as it is, and so is the pair.
    let (plan, _) = plan_with_local_mcp(Some("old"), Some("new"), (VERSION_UNKNOWN, "1.1.0"));
    assert!(!installs_local_mcp(&plan), "{}", plan.render());
}
