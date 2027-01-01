use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    future::Future,
    path::{Path, PathBuf},
};

use serde::Serialize;
use sha2::{Digest, Sha256};
use subc_control::{
    CatalogEntry, UpgradeCheckApp, UpgradeCheckHeld, UpgradeCheckIndex, UpgradeCheckIndexState,
    UpgradeCheckReason, UpgradeCheckReport, UpgradeCheckRow, UpgradeCheckSchema,
    UpgradeCheckUnmanaged,
};

use super::{
    components::{
        component_binaries, desired_binary_path, installed_binary_path, OWNED_BINARY_KINDS,
    },
    index_publication,
    inventory::Inventory,
    local_mcp,
    model::UpgradeObserved,
    release_index::{IndexRefusal, SignedIndex},
    update_cache::UpdateMetadata,
    update_check::check_report_metadata,
    upgrade::{
        app_state, discover_snapshot_with_catalog, inventory_string, load_current_inventory,
        ownership_outcomes,
    },
    upgrade_service::{replacement_refusal, UNMANAGED_SERVICE},
    waiting_app::{self, APP_NEEDS_NEWER_SYSTEM},
    Component, IndexReleaseSource, MacosTooOld, ManagedUpgradeTarget, PlanOutcome,
    PlatformObservation, UpdateCache, UpdateCheckError, UpgradeOperation, UpgradePlan,
    UpgradeState,
};

/// Observe the managed install and run the apply planner without executing its
/// operations. The service asks for this report every ten minutes. It changes
/// only the kept release list, if it is absent or damaged, and the notes cache.
pub async fn check_upgrade_report(
    executable: Result<PathBuf, String>,
    catalog: &[CatalogEntry],
    roster: impl Future<Output = Result<BTreeSet<String>, String>>,
    running_build: impl Future<Output = Option<serde_json::Value>>,
) -> UpgradeCheckReport {
    let now_ms = super::upgrade_backup::now_ms();
    let mut report = UpgradeCheckReport {
        schema: UpgradeCheckSchema::V1,
        checked_at_ms: now_ms,
        index: UpgradeCheckIndex {
            state: UpgradeCheckIndexState::Ok,
            signed_at_ms: None,
            reason: None,
            extra: BTreeMap::new(),
        },
        plan_digest: None,
        updates: Vec::new(),
        held: Vec::new(),
        app: None,
        unmanaged: Vec::new(),
        extra: BTreeMap::new(),
    };
    let inventory = match load_current_inventory() {
        Ok(inventory) => inventory,
        Err(error) => return unavailable(report, "discovery_failed", error),
    };
    let bin = inventory.manifest().with_file_name("bin");
    let root = inventory
        .manifest()
        .parent()
        .expect("the install manifest has a folder");
    report.app = Some(UpgradeCheckApp::observed(
        inventory_string(
            &inventory,
            &installed_binary_path(&bin, Component::AlfonsoDesktop.label(), &inventory),
            "version",
        ),
        waiting_app::find(root).map(|waiting| waiting.staged()),
    ));
    report.set_app_placement(waiting_app::current_result(root));
    report.set_apply(subc_daemon::update_runs::newest_value(root).ok().flatten());
    report.unmanaged = unmanaged(&inventory, &bin);

    if let Some(old) = super::macos_too_old() {
        return unavailable(report, MacosTooOld::CODE, old.for_update());
    }
    let executable = match executable {
        Ok(path) => path,
        Err(error) => return unavailable(report, "discovery_failed", error),
    };
    // Only look at a journal, and never recover it. As long as one is there, the
    // files and their records don't fit together.
    match super::unfinished(root) {
        Ok(None) => {}
        Ok(Some(unfinished)) => return unfinished_report(report, &unfinished),
        Err(error) => return unavailable(report, "discovery_failed", error),
    }
    let discovered =
        match discover_snapshot_with_catalog(&inventory, &executable, catalog, &mut Vec::new()) {
            Ok(discovered) => discovered,
            Err(error) => return unavailable(report, "discovery_failed", error),
        };
    let ownership = ownership_outcomes(
        &executable,
        &discovered,
        &inventory,
        &bin,
        PlatformObservation::current(),
    );
    if let Some(message) = super::text::upgrade_ownership_refusal(&ownership) {
        return unavailable(report, "check_refused", message);
    }

    let source = IndexReleaseSource::for_report(now_ms);
    let targets: Vec<_> = discovered.iter().map(|item| item.target).collect();
    let metadata =
        check_report_metadata(&UpdateCache::from_environment(), &source, &targets, now_ms).await;
    let cached = source.peek_index();
    let (metadata, index) = match metadata {
        Ok(metadata) => (metadata, cached.and_then(Result::ok)),
        Err(error) => return index_unavailable(report, error, cached.and_then(Result::err)),
    };
    report.index.signed_at_ms = index.as_ref().map(|index| index.generated_at_ms);
    if let Some(index) = &index {
        match index_publication::keep_first(inventory.manifest(), index) {
            Ok(false) => {
                if let Err(error) =
                    index_publication::repair_if_damaged(inventory.manifest(), index)
                {
                    return unavailable(report, "index_invalid", error);
                }
            }
            Ok(true) => {}
            Err(error) => tracing::debug!(%error, "could not keep the first release list"),
        }
    }
    // The review of an update that follows answers from this list.
    if !targets.is_empty() {
        source.checked_at_ms(&UpdateCache::from_environment());
    }
    let observed = super::observed_upgrade_targets(
        &metadata,
        &discovered,
        Ok(roster.await.unwrap_or_default()),
        index.as_ref().map(|index| &index.index),
    );
    let plan = super::plan_upgrade(&observed);
    if let Some(detail) = replacement_refusal(&plan, &discovered, running_build).await {
        tracing::debug!(%detail, "service replacement refused");
        let (sentence, cause) =
            super::upgrade_preview::plan_error_description(UNMANAGED_SERVICE, &detail);
        let mut report = unavailable(report, UNMANAGED_SERVICE, sentence.into_owned());
        if let Some(reason) = &mut report.index.reason {
            reason
                .extra
                .insert("retry".into(), serde_json::Value::Bool(false));
            reason.extra.insert(
                "causes".into(),
                crate::causes::wire(&crate::causes::one(cause.with_started("no"))),
            );
        }
        return report;
    }
    match describe_plan(&plan, &observed, &discovered, &metadata, index.as_ref()) {
        Ok(planned) => {
            if !planned.updates.is_empty() {
                if let Some(backup) = index.as_ref().and_then(|index| {
                    super::upgrade_backup::plan_backup_at(
                        root.into(),
                        &inventory,
                        &plan,
                        &discovered,
                        &index.index,
                        None,
                        false,
                    )
                    .ok()
                }) {
                    report
                        .extra
                        .insert("backup_fits".into(), backup.fits().into());
                }
            }
            report.updates = planned.updates;
            report.plan_digest = Some(planned.digest);
            report.held = planned.held;
            if let Some(index) = &index {
                if let Some(note) = discovered
                    .iter()
                    .find(|item| item.target.binary == super::upgrade_chrome::PROGRAM)
                    .and_then(|item| {
                        super::upgrade_chrome::Refresh::installed(
                            &inventory,
                            &index.index,
                            &item.destination,
                        )
                    })
                    .and_then(|refresh| refresh.check_note())
                {
                    report
                        .extra
                        .insert("still_to_do".into(), serde_json::json!([note]));
                }
                super::upgrade_changelog::annotate_report(index, &mut report.updates).await;
            }
            report
        }
        Err((code, message)) => unavailable(report, code, message),
    }
}

/// What a plan changes, as the report and the review of an update show it.
pub(super) struct Planned {
    pub(super) digest: String,
    pub(super) updates: Vec<UpgradeCheckRow>,
    /// The programs and files that each row stands for.
    pub(super) labels: Vec<Vec<&'static str>>,
    pub(super) held: Vec<UpgradeCheckHeld>,
}

/// Describe `plan`, or give the code and the technical cause why it can't run.
pub(super) fn describe_plan(
    plan: &UpgradePlan,
    observed: &UpgradeObserved,
    discovered: &[ManagedUpgradeTarget],
    metadata: &UpdateMetadata,
    index: Option<&SignedIndex>,
) -> Result<Planned, (&'static str, String)> {
    if let Some(blocked) = blocking_outcome(plan) {
        return Err(blocked);
    }
    // Without discovered targets, the planner refuses the unsupported host
    // before we need the signed index. No fallback fetch is allowed.
    let index = index.ok_or_else(|| ("offline", "no signed index was fetched".into()))?;
    // A plan the report can't describe is refused as a whole, never printed
    // in part: a panic here would leave the daemon with no report at all.
    let (updates, digest_targets) = planned_updates(plan, observed, discovered, metadata, index)
        .map_err(|message| ("check_refused", message))?;
    let labels = digest_targets
        .iter()
        .map(|targets| targets.iter().map(|target| target.label).collect())
        .collect();
    let preimage = digest_preimage(&updates, digest_targets);
    Ok(Planned {
        digest: format!("{:x}", Sha256::digest(preimage)),
        updates,
        labels,
        held: held(plan, observed),
    })
}

fn unavailable(mut report: UpgradeCheckReport, code: &str, message: String) -> UpgradeCheckReport {
    report.index.state = UpgradeCheckIndexState::Unavailable;
    report.index.reason = Some(UpgradeCheckReason {
        code: code.into(),
        message,
        extra: BTreeMap::new(),
    });
    report
}

/// The report while an install journal is there. Its reason has the same members
/// as the error in the review of an update.
pub(super) fn unfinished_report(
    report: UpgradeCheckReport,
    unfinished: &super::Unfinished,
) -> UpgradeCheckReport {
    let mut report = unavailable(report, unfinished.code(), unfinished.sentence().to_owned());
    if let (Some(reason), serde_json::Value::Object(error)) =
        (&mut report.index.reason, unfinished.error())
    {
        reason.extra.extend(
            error
                .into_iter()
                .filter(|(key, _)| key != "code" && key != "sentence"),
        );
    }
    report
}

fn index_unavailable(
    mut report: UpgradeCheckReport,
    error: UpdateCheckError,
    refusal: Option<IndexRefusal>,
) -> UpgradeCheckReport {
    if let Some(IndexRefusal::Stale {
        generated_at_ms, ..
    }) = &refusal
    {
        if !matches!(error, UpdateCheckError::ExpiredTarget { .. }) {
            report.index.signed_at_ms = Some(*generated_at_ms);
        }
    }
    let (code, message) = index_failure(&error, refusal.as_ref());
    if let Some(clock) =
        super::download_clock::ClockWrong::from_downloader(&message).filter(|_| code == "offline")
    {
        tracing::debug!(detail = %message, "release list download failed");
        report = unavailable(report, code, clock.sentence());
        if let Some(reason) = &mut report.index.reason {
            reason.extra.insert(
                "causes".into(),
                crate::causes::wire(&crate::causes::one(clock.cause())),
            );
        }
        return report;
    }
    unavailable(report, code, message)
}

/// The code and the technical cause for a release list that can't be used.
pub(super) fn index_failure(
    error: &UpdateCheckError,
    refusal: Option<&IndexRefusal>,
) -> (&'static str, String) {
    if matches!(error, UpdateCheckError::ExpiredTarget { .. }) {
        return ("offline", error.to_string());
    }
    let code = match refusal {
        None | Some(IndexRefusal::Unreachable { .. }) => "offline",
        Some(IndexRefusal::Stale { .. }) => "index_stale",
        Some(IndexRefusal::SignatureInvalid { .. }) => "signature_invalid",
        Some(IndexRefusal::Malformed { .. }) => "index_invalid",
    };
    let message = refusal.map_or_else(|| error.to_string(), ToString::to_string);
    (code, message)
}

fn blocking_outcome(plan: &UpgradePlan) -> Option<(&'static str, String)> {
    plan.outcomes
        .iter()
        .filter_map(|outcome| {
            let (rank, code) = match outcome {
                PlanOutcome::UnsupportedPlatform { .. } => (0, "unsupported_platform"),
                PlanOutcome::ReleaseIncomplete { .. } => (1, "release_incomplete"),
                PlanOutcome::ReleaseUnresolvable { .. } | PlanOutcome::Refusal { .. } => {
                    (2, "check_refused")
                }
                _ => return None,
            };
            Some((rank, code, outcome))
        })
        .min_by_key(|(rank, _, _)| *rank)
        .map(|(_, code, outcome)| (code, outcome.to_string()))
}

fn name(component: Component) -> String {
    component.display_name().unwrap_or(component.label()).into()
}

fn unmanaged(inventory: &Inventory, bin: &Path) -> Vec<UpgradeCheckUnmanaged> {
    let mut programs = BTreeMap::new();
    for component in Component::ALL {
        for &label in component_binaries(component) {
            let path = if component == Component::AlfonsoDesktop {
                installed_binary_path(bin, label, inventory)
            } else {
                desired_binary_path(bin, label)
            };
            if fs::symlink_metadata(&path).is_ok()
                && !OWNED_BINARY_KINDS
                    .iter()
                    .any(|kind| inventory.owns_path(kind, &path))
            {
                programs
                    .entry(label)
                    .or_insert_with(|| UpgradeCheckUnmanaged {
                        id: label.into(),
                        name: name(component),
                        version: None,
                        extra: BTreeMap::new(),
                    });
            }
        }
    }
    // Setup's record is there, but another program took the app's place.
    if app_state(inventory) == Some(super::desktop::Managed::Changed) {
        programs
            .entry(Component::AlfonsoDesktop.label())
            .or_insert_with(|| UpgradeCheckUnmanaged {
                id: Component::AlfonsoDesktop.label().into(),
                name: name(Component::AlfonsoDesktop),
                version: None,
                extra: BTreeMap::new(),
            });
    }
    programs.into_values().collect()
}

fn held(plan: &UpgradePlan, observed: &UpgradeObserved) -> Vec<UpgradeCheckHeld> {
    let mut components = BTreeMap::new();
    for target in observed.skipped_for_unknown_version.keys() {
        components.insert(target.component, "version_unknown");
    }
    for outcome in &plan.outcomes {
        if let PlanOutcome::DeclaredUnavailable { component, .. } = outcome {
            components.insert(*component, "declared_unavailable");
        }
    }
    for outcome in &plan.outcomes {
        if let PlanOutcome::TargetRefused { component, .. } = outcome {
            let code = if *component == Component::AlfonsoDesktop
                && observed.app_needs_newer_system.is_some()
            {
                APP_NEEDS_NEWER_SYSTEM
            } else {
                "target_refused"
            };
            components.insert(*component, code);
        }
    }
    let mut held: Vec<_> = components
        .into_iter()
        .map(|(component, code)| UpgradeCheckHeld {
            id: component.label().into(),
            name: name(component),
            code: code.into(),
            extra: BTreeMap::new(),
        })
        .collect();
    held.sort_by(|left, right| left.id.cmp(&right.id));
    held
}

fn planned_updates(
    plan: &UpgradePlan,
    observed: &UpgradeObserved,
    discovered: &[ManagedUpgradeTarget],
    metadata: &UpdateMetadata,
    index: &SignedIndex,
) -> Result<(Vec<UpgradeCheckRow>, Vec<Vec<DigestTarget<'static>>>), String> {
    let mut groups = BTreeMap::new();
    for operation in &plan.operations {
        if let UpgradeOperation::ReplaceDestination { target }
        | UpgradeOperation::RefreshPlexusCatalog { target }
        | UpgradeOperation::KeepApp { target } = operation
        {
            let (_, targets) = groups
                .entry(target.component.label())
                .or_insert_with(|| (target.component, BTreeSet::new()));
            targets.insert(target.label());
        }
    }
    let mut updates = Vec::new();
    let mut digest_targets = Vec::new();
    let row_targets = |labels: BTreeSet<&'static str>| {
        labels
            .into_iter()
            .map(|label| {
                let sha256 = metadata
                    .targets
                    .get(label)
                    .and_then(|release| release.sha256.as_ref())
                    .ok_or_else(|| format!("{label}: planned without a signed archive digest"))?;
                Ok(DigestTarget {
                    label,
                    sha256: sha256.to_ascii_lowercase(),
                })
            })
            .collect::<Result<Vec<_>, String>>()
    };
    // The programs for local MCP servers carry CortexKit's release version, not
    // the one of Service Connections, so they get a row of their own.
    if plan
        .operations
        .iter()
        .any(|operation| matches!(operation, UpgradeOperation::InstallLocalMcp { .. }))
    {
        let targets = observed
            .roster
            .iter()
            .filter(|target| target.is_local_mcp())
            .collect::<Vec<_>>();
        let to = targets
            .iter()
            .find_map(|target| match observed.target_state(**target) {
                UpgradeState::UpdateAvailable { to, .. } => Some(to),
                _ => None,
            })
            .ok_or("local MCP servers: planned for replacement without a pending release")?;
        updates.push(UpgradeCheckRow {
            id: local_mcp::MODULE.into(),
            name: local_mcp::DISPLAY_NAME.into(),
            from: None,
            to,
            finish: "module_restart".into(),
            notes_url: index
                .components
                .get(Component::Core.label())
                .and_then(|entry| release_notes_url(entry.repository.as_deref()?, &entry.release)),
            extra: BTreeMap::new(),
        });
        digest_targets.push(row_targets(
            targets.iter().map(|target| target.label()).collect(),
        )?);
    }
    for (id, (component, targets)) in groups {
        // A grouped replacement can keep a current catalog or program in
        // the transaction. The member that triggered it supplies the version.
        let to = observed
            .roster
            .iter()
            .filter(|target| target.component == component)
            .find_map(|target| match observed.target_state(*target) {
                UpgradeState::UpdateAvailable { to, .. } | UpgradeState::FirstPlacement { to } => {
                    Some(to)
                }
                _ => None,
            })
            .ok_or_else(|| format!("{id}: planned for replacement without a pending release"))?;
        let from = discovered
            .iter()
            .filter(|item| {
                item.target.component == component
                    && !item.version_is_unknown()
                    && !matches!(item.installed_version.as_str(), "" | "version not reported")
                    && metadata
                        .targets
                        .get(item.target.label())
                        .is_some_and(|release| release.reports_release_version)
            })
            .min_by_key(|item| item.target.label())
            .map(|item| item.installed_version.clone());
        let finish = match component {
            Component::Core => "service_restart",
            Component::AlfonsoDesktop => "app_restart",
            _ => "module_restart",
        };
        let notes_url = index
            .components
            .get(id)
            .and_then(|entry| release_notes_url(entry.repository.as_deref()?, &entry.release));
        updates.push(UpgradeCheckRow {
            id: id.into(),
            name: name(component),
            from,
            to,
            finish: finish.into(),
            notes_url,
            extra: BTreeMap::new(),
        });
        digest_targets.push(row_targets(targets)?);
    }

    let mut rows: BTreeMap<_, _> = updates
        .into_iter()
        .zip(digest_targets)
        .map(|(row, targets)| (row.id.clone(), (row, targets)))
        .collect();
    // A row can cover several programs. Put it where the first of those
    // programs is replaced, and keep the local MCP update in its own row.
    Ok(plan
        .operations
        .iter()
        .filter_map(|operation| {
            let id = match operation {
                UpgradeOperation::ReplaceDestination { target }
                | UpgradeOperation::RefreshPlexusCatalog { target }
                | UpgradeOperation::KeepApp { target } => target.component.label(),
                UpgradeOperation::InstallLocalMcp { .. } => local_mcp::MODULE,
                _ => return None,
            };
            rows.remove(id)
        })
        .unzip())
}

fn release_notes_url(repository: &str, release: &str) -> Option<String> {
    let project = repository.strip_prefix("cortexkit/")?;
    let path_byte = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-');
    if matches!(project, "" | "." | "..") || !project.bytes().all(path_byte) {
        return None;
    }
    if matches!(release, "" | "." | "..")
        || !release.bytes().all(|byte| path_byte(byte) || byte == b'+')
    {
        return None;
    }
    Some(format!(
        "https://github.com/{repository}/releases/tag/{release}"
    ))
}

#[derive(Clone, Serialize)]
struct DigestTarget<'a> {
    label: &'a str,
    sha256: String,
}

#[derive(Serialize)]
struct DigestRow<'a> {
    id: &'a str,
    from: &'a Option<String>,
    to: &'a str,
    finish: &'a str,
    targets: Vec<DigestTarget<'a>>,
}

/// What a person's yes to a plan covers: the versions and the exact files of the
/// parts that it changes, whose digests come from the signed list. The list as a
/// whole stays out. Every release of any part renews it, so a plan that is still
/// the same would be refused as out of date.
fn digest_preimage(updates: &[UpgradeCheckRow], targets: Vec<Vec<DigestTarget<'_>>>) -> Vec<u8> {
    let mut rows: Vec<_> = updates
        .iter()
        .zip(targets)
        .map(|(row, targets)| DigestRow {
            id: &row.id,
            from: &row.from,
            to: &row.to,
            finish: &row.finish,
            targets,
        })
        .collect();
    // The digest approves files and versions, not the order they are shown in.
    // Keep the existing digest order so checks made by older ck still match.
    rows.sort_unstable_by_key(|row| (row.id != local_mcp::MODULE, row.id));
    let envelope = serde_json::json!({
        "schema": "ck.upgrade.plan/v2",
        "rows": rows,
    });
    subc_config::canonical_json(&envelope).expect("plan digest contains only strings and nulls")
}

#[cfg(test)]
mod tests;
