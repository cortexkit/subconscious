//! What `ck upgrade` would do, in the words of the person's review: the `plan`
//! member of `ck --json upgrade --dry-run` and the `plan` line of a run.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use serde_json::{json, Value};
use subc_control::UpgradeCheckHeld;

use super::{
    local_mcp,
    model::{Component, UpgradeObserved, UpgradeOperation, UpgradeState, UpgradeTarget},
    needs_approval::{NeedsApproval, NEEDS_APPROVAL},
    presentation::part_plain_name,
    proxy,
    release_index::{IndexAsset, SignedIndex},
    update_cache::UpdateMetadata,
    update_check::upgrade_target_index_path,
    upgrade_backup::UpgradeBackupPlan,
    upgrade_check_report::{describe_plan, index_failure, Planned},
    upgrade_chrome::{self, Refresh, StillToDo},
    upgrade_prefetch::Asset,
    IndexReleaseSource, ManagedUpgradeTarget, UpdateCheckError, UpgradePlan,
};

/// One row: a part that changes.
#[derive(Clone, Debug)]
pub struct Part {
    /// The id of the part, the same as in the check report.
    pub(super) component: String,
    pub(super) name: String,
    pub(super) module_id: Option<String>,
    from: Option<String>,
    to: String,
    finish: String,
    notes_url: Option<String>,
    pub(super) download_bytes: u64,
    /// The programs and files that this row stands for.
    pub(super) labels: Vec<&'static str>,
}

impl Part {
    /// How much an update of this part downloads.
    pub fn download_bytes(&self) -> u64 {
        self.download_bytes
    }

    fn value(&self) -> Value {
        // A row without program labels is an extension-only repair.
        let (action, planned) = if self.labels.is_empty() {
            ("configure", "would refresh the Chrome extension")
        } else {
            ("update", "would update")
        };
        json!({
            "component": self.component, "name": self.name, "module_id": self.module_id,
            "action": action, "planned": planned, "limit": null,
            "from_version": self.from, "version": self.to,
            "download_bytes": self.download_bytes, "finish": self.finish,
        })
    }
}

/// Whether this update can be backed up, and what that takes.
#[derive(Clone, Debug, Default)]
pub struct BackupReview {
    pub bytes: u64,
    pub free_bytes: Option<u64>,
    /// Why no backup is possible: the sentence for the person and the technical
    /// cause.
    pub refusal: Option<(String, String)>,
    /// The size of the backup when lack of space prevents it.
    pub(crate) no_space: Option<u64>,
    /// The run first completes the record of an update that stopped between two
    /// parts.
    pub finishes_last: bool,
}

impl BackupReview {
    pub fn refusal_cause(&self) -> cortexkit_causes::Cause {
        use crate::causes::{self, setup as words};
        match self.no_space {
            Some(needed) => causes::new(words::DISK_TOO_FULL)
                .with_value("needed", cortexkit_causes::Value::size(needed)),
            None => causes::new(words::BACKUP_NOT_POSSIBLE),
        }
    }
}

/// What the review says about that.
pub const FINISHES_LAST: &str =
    "The last update stopped halfway. This one finishes it first and keeps its undo copy.";

/// Modules that are off now.
#[derive(Clone, Debug, Default)]
pub struct OffModules {
    pub stay_off: BTreeSet<String>,
    pub start_again: BTreeSet<String>,
}

#[derive(Clone, Debug)]
pub struct UpgradePreview {
    pub digest: String,
    pub parts: Vec<Part>,
    pub(super) assets: Vec<Asset>,
    /// The version of CortexKit in the release list.
    pub version: Option<String>,
    pub(super) held: Vec<UpgradeCheckHeld>,
    /// Parts that the service won't start in their new version, as far as the
    /// release list can tell.
    pub needs_approval: Vec<NeedsApproval>,
    pub(super) still_to_do: Vec<StillToDo>,
}

#[cfg(test)]
pub(super) mod sample;

impl UpgradePreview {
    /// Describe `plan`, or give the code and the technical cause why nothing can
    /// be planned.
    pub fn new(
        plan: &UpgradePlan,
        observed: &UpgradeObserved,
        discovered: &[ManagedUpgradeTarget],
        metadata: &UpdateMetadata,
        index: &SignedIndex,
    ) -> Result<Self, (&'static str, String)> {
        let Planned {
            digest,
            updates,
            labels,
            held,
        } = describe_plan(plan, observed, discovered, metadata, Some(index))?;
        let mut parts: Vec<_> = updates
            .into_iter()
            .zip(labels)
            .map(|(row, labels)| {
                let component = Component::ALL.into_iter().find(|c| c.label() == row.id);
                let (name, module_id) = match component {
                    Some(Component::Core) => ("CortexKit".into(), Some("subconscious")),
                    Some(component) => {
                        (part_plain_name(component).to_owned(), component.module_id())
                    }
                    // The programs for local MCP servers are a module of their
                    // own and no component.
                    None => (row.name, Some(local_mcp::MODULE)),
                };
                Part {
                    component: row.id,
                    name,
                    module_id: module_id.map(str::to_owned),
                    from: row.from,
                    to: row.to,
                    finish: row.finish,
                    notes_url: row.notes_url,
                    download_bytes: 0,
                    labels,
                }
            })
            .collect();
        parts.sort_by_key(|part| {
            let place = |id: &str| Component::ALL.iter().position(|c| c.label() == id);
            place(&part.component).map_or((place("plexus"), true), |at| (Some(at), false))
        });
        let assets = assets(plan, observed, index, &parts);
        for (at, part) in parts.iter_mut().enumerate() {
            part.download_bytes = assets
                .iter()
                .filter(|asset| asset.part == at)
                .map(|asset| asset.bytes)
                .sum();
        }
        Ok(Self {
            digest,
            parts,
            assets,
            version: index
                .components
                .get(Component::Core.label())
                .and_then(|core| core.version.clone()),
            held,
            needs_approval: Vec::new(),
            still_to_do: Vec::new(),
        })
    }

    pub fn with_needs_approval(mut self, parts: Vec<NeedsApproval>) -> Self {
        self.needs_approval = parts;
        self
    }

    pub fn with_chrome(mut self, refresh: Option<&Refresh>) -> Self {
        let Some(refresh) = refresh else { return self };
        self.still_to_do.push(refresh.note.clone());
        let Some(zip) = &refresh.download else {
            return self;
        };
        if self
            .assets
            .iter()
            .any(|asset| asset.sha256.eq_ignore_ascii_case(&zip.sha256))
        {
            return self;
        }
        let component = Component::Cerebellum;
        let part = self
            .parts
            .iter()
            .position(|part| part.component == component.label())
            .unwrap_or_else(|| {
                self.parts.push(Part {
                    component: component.label().into(),
                    name: part_plain_name(component).into(),
                    module_id: component.module_id().map(str::to_owned),
                    from: Some(refresh.version.clone()),
                    to: refresh.version.clone(),
                    finish: "app_restart".into(),
                    notes_url: None,
                    download_bytes: 0,
                    labels: Vec::new(),
                });
                self.parts.len() - 1
            });
        self.parts[part].download_bytes += zip.bytes;
        self.assets.push(Asset {
            target: upgrade_chrome::TARGET,
            part,
            name: format!(
                "{}-{}.zip",
                upgrade_chrome::TARGET.label(),
                super::components::host_alpha_target().label()
            ),
            url: zip.url.clone(),
            source_url: zip.source_url.clone(),
            sha256: zip.sha256.clone(),
            bytes: zip.bytes,
            required: false,
        });
        self
    }

    pub fn total_download_bytes(&self) -> u64 {
        self.parts.iter().map(|part| part.download_bytes).sum()
    }

    /// The rows of a run's `plan` line.
    pub(super) fn rows(&self) -> Vec<Value> {
        self.parts.iter().map(Part::value).collect()
    }

    /// The `plan` member of the dry run.
    pub fn plan(
        &self,
        checked_at_ms: u64,
        backup: &BackupReview,
        off: &OffModules,
        service: ServiceStep,
    ) -> Value {
        let parts: Vec<_> = self
            .parts
            .iter()
            .map(|part| {
                let mut row = part.value();
                row["notes_url"] = json!(part.notes_url);
                row
            })
            .collect();
        let modules = |ids: &BTreeSet<String>| -> Vec<_> {
            ids.iter()
                .map(|id| json!({"module_id": id, "name": Component::module_name(None, id)}))
                .collect()
        };
        let mut plan = json!({
            "digest": self.digest, "checked_at_ms": checked_at_ms, "parts": parts,
            "total_download_bytes": self.total_download_bytes(),
            "backup": {
                "bytes": backup.bytes, "free_bytes": backup.free_bytes,
                "possible": backup.refusal.is_none(),
                "reason": backup.refusal.as_ref().map(|(sentence, _)| sentence),
            },
            "stays_off": modules(&off.stay_off), "starts_again": modules(&off.start_again),
            "held": self.held, "asks": service.asks, "asks_again": service.asks_again,
            "note": backup.finishes_last.then_some(FINISHES_LAST),
        });
        if service.in_place {
            plan["in_place"] = json!(true);
        }
        if backup.refusal.is_some() {
            plan["backup"]["causes"] =
                crate::causes::wire(&crate::causes::one(backup.refusal_cause()));
        }
        if let Some(held) = plan["held"].as_array_mut() {
            for row in held
                .iter_mut()
                .filter(|row| row["code"] == super::waiting_app::APP_NEEDS_NEWER_SYSTEM)
            {
                let cause = crate::causes::setup::system_too_old("linux", None, None);
                row["causes"] = crate::causes::wire(&crate::causes::one(cause));
            }
        }
        name_waiting(&mut plan, &self.needs_approval);
        upgrade_chrome::name_pending(&mut plan, &self.still_to_do);
        plan
    }
}

/// What an update means for the running service.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ServiceStep {
    pub asks: bool,
    pub asks_again: bool,
    /// The new service takes over while the old one runs, so chats go on.
    pub in_place: bool,
}

/// Name the parts that need an approval first. The member is only there when
/// there are some.
pub(super) fn name_waiting(answer: &mut Value, parts: &[NeedsApproval]) {
    if !parts.is_empty() {
        use crate::causes;
        answer[NEEDS_APPROVAL] = parts
            .iter()
            .map(|part| causes::one(part.cause()).add_to_object(Some(json!(part))))
            .collect::<Vec<_>>()
            .into();
    }
}

/// Every download of `plan`, in the order in which the plan needs them.
fn assets(
    plan: &UpgradePlan,
    observed: &UpgradeObserved,
    index: &SignedIndex,
    parts: &[Part],
) -> Vec<Asset> {
    let platform = super::components::host_alpha_target();
    let mut assets = Vec::new();
    let mut digests = BTreeSet::new();
    let mut add = |target: UpgradeTarget, required: bool| {
        let (component, binary) = upgrade_target_index_path(target);
        let asset: Option<&IndexAsset> = index
            .components
            .get(component)
            .and_then(|entry| entry.assets.get(platform.label())?.get(binary));
        let part = parts
            .iter()
            .position(|part| part.labels.contains(&target.label()));
        if let (Some(asset), Some(part)) = (asset, part) {
            // Count each archive once in the plan as well as in the downloads.
            if !digests.insert(asset.sha256.to_ascii_lowercase()) {
                return;
            }
            assets.push(Asset {
                target,
                part,
                name: format!("{binary}-{}.zip", platform.label()),
                url: asset.url.clone(),
                source_url: asset.source_url.clone(),
                sha256: asset.sha256.clone(),
                bytes: asset.bytes,
                required,
            });
        }
    };
    for operation in &plan.operations {
        match operation {
            UpgradeOperation::DownloadAndVerify { target } => add(*target, true),
            // A failed download of these doesn't stop the other parts.
            UpgradeOperation::KeepApp { target } => add(*target, false),
            UpgradeOperation::InstallLocalMcp { .. } => {
                for target in observed.roster.iter().filter(|t| t.is_local_mcp()) {
                    add(*target, false);
                }
            }
            UpgradeOperation::RefreshPlexusCatalog { target }
                if matches!(
                    observed.target_state(*target),
                    UpgradeState::UpdateAvailable { .. } | UpgradeState::FirstPlacement { .. }
                ) =>
            {
                add(*target, true);
            }
            _ => {}
        }
    }
    assets
}

/// Whether the plan asks the person a second time on a computer that confirms
/// module control: the approval ends with the old service, and a part that
/// restarts later needs a new one.
pub fn restarts_modules_after_the_service(plan: &UpgradePlan) -> bool {
    plan.operations
        .iter()
        .skip_while(|operation| {
            !matches!(
                operation,
                UpgradeOperation::RestartDaemonViaServiceManager { .. }
            )
        })
        .any(|operation| {
            matches!(
                operation,
                UpgradeOperation::InitiateModuleRestart { .. }
                    | UpgradeOperation::StopModule { .. }
                    | UpgradeOperation::InstallLocalMcp { .. }
            )
        })
}

/// Whether the service on this computer asks "Verify it's you" before it stops
/// or starts a module.
pub fn confirms_module_control(connection: Option<&Path>) -> bool {
    super::owner_control::confirms_module_control(connection)
}

/// The code and the technical cause for a release list that can't be used.
pub fn list_failure(
    error: &UpdateCheckError,
    source: &IndexReleaseSource,
) -> (&'static str, String) {
    let refusal = source.peek_index().and_then(Result::err);
    index_failure(error, refusal.as_ref())
}

/// What a person reads when nothing can be planned. `detail` is the technical
/// cause, which can name a proxy.
pub fn plan_error_sentence(code: &str, detail: &str) -> Cow<'static, str> {
    plan_error_description(code, detail).0
}

/// A clock failure must lead the terminal error even when no review is printed.
#[doc(hidden)]
pub fn clock_error_sentence(detail: &str) -> Option<String> {
    Some(super::download_clock::ClockWrong::from_downloader(detail)?.sentence())
}

pub(super) fn plan_error_description(
    code: &str,
    detail: &str,
) -> (Cow<'static, str>, cortexkit_causes::Cause) {
    if let Some(clock) =
        super::download_clock::ClockWrong::from_downloader(detail).filter(|_| code == "offline")
    {
        return (clock.sentence().into(), clock.cause());
    }
    (
        plain_plan_error_sentence(code, detail),
        plan_error_cause(code),
    )
}

fn plain_plan_error_sentence(code: &str, detail: &str) -> Cow<'static, str> {
    if let Some(proxy) = proxy::explained(detail).filter(|_| code == "offline") {
        return format!("The list of updates couldn't be downloaded. {proxy}").into();
    }
    if code == "offline" && detail.contains(super::release_index::DOWNLOADER_NOT_STARTED) {
        let program = if cfg!(windows) {
            "Windows PowerShell"
        } else {
            "curl"
        };
        return format!(
            "The list of updates couldn't be downloaded, because {program} didn't start on this computer. Run ck upgrade in a terminal."
        )
        .into();
    }
    let sentence = match code {
        "offline" => {
            "The list of updates couldn't be downloaded. Check the network connection, then try again."
        }
        "index_stale" => "The list of updates is out of date. Try again later.",
        "signature_invalid" | "index_invalid" => {
            "The list of updates couldn't be verified. Nothing was changed. Try again later."
        }
        "unsupported_platform" => "Updates aren't available for this system.",
        "release_incomplete" => {
            "An update hasn't been published for this system yet. Try again later."
        }
        "discovery_failed" => "The records of this installation couldn't be read.",
        super::upgrade_service::UNMANAGED_SERVICE => super::upgrade_service::UNMANAGED_SENTENCE,
        super::upgrade_service::EDITED_DEFINITION => {
            return super::upgrade_service::edited_definition_sentence(detail).into();
        }
        _ => "No safe update plan could be made for this installation. Nothing was changed.",
    };
    sentence.into()
}

/// The answer of `ck --json upgrade`. `review` is what a dry run found: its
/// `plan` or its `error`. `running` is the run that goes on already.
pub fn answer(
    backup: bool,
    backup_bytes: u64,
    left_stopped: &BTreeSet<String>,
    needs_approval: &[NeedsApproval],
    review: Option<Result<Value, Value>>,
    running: Option<(&str, bool)>,
) -> Value {
    let mut answer = json!({
        "schema": "ck.upgrade/v1", "backup": backup, "backup_bytes": backup_bytes,
        "left_stopped": left_stopped,
    });
    name_waiting(&mut answer, needs_approval);
    match review {
        Some(Ok(plan)) => answer["plan"] = plan,
        Some(Err(error)) => {
            answer["plan"] = Value::Null;
            answer["error"] = error;
        }
        None => {}
    }
    if let Some((run_id, can_stop)) = running {
        answer["error"] = json!({
            "code": "upgrade_running", "sentence": super::update_run::running_sentence(),
            "run_id": run_id, "can_stop": can_stop,
            "causes": crate::causes::wire(&crate::causes::one(crate::causes::new(crate::causes::setup::OTHER_INSTALLER_RUNNING).with_started("no"))),
        });
    }
    answer
}

/// The `error` member of a dry run whose `plan` is null.
pub fn plan_error(code: &str, detail: &str) -> Value {
    let (sentence, cause) = plan_error_description(code, detail);
    let mut fields = json!({"code": code, "sentence": sentence});
    if code == super::upgrade_service::UNMANAGED_SERVICE {
        fields["retry"] = json!(false);
    }
    crate::causes::one(cause).add_to_object(Some(fields))
}

#[cfg(test)]
#[test]
fn clock_failure_in_an_upgrade_review_uses_the_same_code_for_the_app() {
    let detail = "curl: (60) SSL certificate problem: certificate has expired";
    let error = plan_error("offline", detail);
    crate::causes::tests::pin(&error, "network_clock_wrong");
    let sentence = error["sentence"].as_str().unwrap();
    assert!(sentence.starts_with("This computer's clock may be wrong. It says "));
    assert!(!sentence.contains(detail));
    assert!(clock_error_sentence(detail)
        .unwrap()
        .starts_with("This computer's clock may be wrong."));
    crate::causes::tests::pin(
        &plan_error(
            "offline",
            "curl: (60) SSL: no alternative certificate subject name matches target hostname",
        ),
        "download_failed",
    );
}

fn plan_error_cause(code: &str) -> cortexkit_causes::Cause {
    use crate::causes::{self, setup as words};
    causes::new(match code {
        "offline" => words::DOWNLOAD_FAILED,
        "index_stale" => words::RELEASE_LIST_TOO_OLD,
        "signature_invalid" | "index_invalid" => words::LIST_NOT_USABLE,
        "unsupported_platform" => words::COMPUTER_NOT_SUPPORTED,
        "release_incomplete" => words::RELEASE_NOT_PUBLISHED,
        "discovery_failed" => words::INSTALL_RECORDS_UNREADABLE,
        super::upgrade_service::UNMANAGED_SERVICE => words::SERVICE_NOT_INSTALLED_BY_SETUP,
        // A new release-check code may be returned by a newer service.
        _ => words::UPDATE_PLAN_NOT_POSSIBLE,
    })
}

pub(super) fn no_space_sentence(needed_bytes: u64) -> String {
    let megabytes = needed_bytes.div_ceil(1_000_000).max(1);
    let size = if megabytes < 1000 {
        format!("{megabytes} MB")
    } else {
        format!("{:.1} GB", needed_bytes as f64 / 1e9)
    };
    format!(
        "There isn't enough free space for a backup. It needs {size}, and 1 GB has to stay free."
    )
}

impl UpgradeBackupPlan {
    /// Whether this backup can be taken. This may ask the service.
    pub fn review(&self, connection: Option<&Path>) -> BackupReview {
        let mut review = BackupReview {
            bytes: self.bytes,
            free_bytes: self.free_bytes(),
            refusal: None,
            no_space: None,
            finishes_last: false,
        };
        let open = self.check_open_updates(connection);
        review.finishes_last = open == Ok(true);
        if !self.changes_install() {
            return review;
        }
        let refusal = if !self.fits() {
            review.no_space = Some(self.needed_bytes());
            Some((
                no_space_sentence(self.needed_bytes()),
                "the backup does not fit".to_owned(),
            ))
        } else if let Err(error) = open {
            Some((
                "An earlier update is still being finished or undone, so no backup can be taken now."
                    .into(),
                error,
            ))
        } else if let Err(error) = self.protection(connection) {
            Some((
                "The CortexKit service couldn't say whether its settings are in order.".into(),
                error,
            ))
        } else {
            self.capture_error().map(|error| {
                (
                    "Some files of this installation couldn't be read for a backup.".into(),
                    error.to_owned(),
                )
            })
        };
        review.refusal = refusal;
        review
    }
}

/// Which row stands for a program or file.
pub(super) fn part_of(parts: &[Part]) -> BTreeMap<&'static str, usize> {
    parts
        .iter()
        .enumerate()
        .flat_map(|(at, part)| part.labels.iter().map(move |label| (*label, at)))
        .collect()
}

#[cfg(test)]
mod sentence_tests {
    use super::*;

    #[test]
    fn a_download_program_that_does_not_start_is_not_blamed_on_the_network() {
        let said = |detail: &str| plan_error_sentence("offline", detail).into_owned();
        assert!(said("curl: (6) could not resolve host").contains("network"));
        let missing = format!(
            "could not download the list: {}: program not found",
            super::super::release_index::DOWNLOADER_NOT_STARTED
        );
        assert!(!said(&missing).contains("network"), "{}", said(&missing));
        assert!(said(&missing).contains("didn't start"));
    }
}
