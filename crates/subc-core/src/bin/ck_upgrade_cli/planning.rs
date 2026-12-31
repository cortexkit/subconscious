//! What an upgrade would do. The check, the dry run and the upgrade itself all
//! plan here.

use std::path::{Path, PathBuf};

use subc_core::setup::{
    self,
    update_run::{self, UpdateRun},
    upgrade_preview::{list_failure, plan_error_sentence, OffModules, UpgradePreview},
    upgrade_service::{replacement_refusal, UNMANAGED_SERVICE},
};

use super::{
    super::connection_choice::{
        discover_connection_file, discover_connection_file_quiet, supervised_roster,
        SupervisedRoster,
    },
    planned_module_stops, upgrade_catalog, CkClient, CkError, ResolvedConnection,
};

pub(super) async fn running_build(
    connection: Result<ResolvedConnection, CkError>,
) -> Option<serde_json::Value> {
    let mut client = CkClient::connect(connection.ok()?).await.ok()?;
    client
        .rpc_value(subc_control::ClientControlRequest::ServerDescribe {})
        .await
        .ok()
}

/// Where the lines for the person go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Out {
    Terminal,
    /// Stdout has the JSON answer.
    Stderr,
    /// This plan is only looked at.
    Nobody,
}

impl Out {
    pub(super) fn text(self, text: impl std::fmt::Display) {
        match self {
            Self::Terminal => print!("{text}"),
            Self::Stderr => eprint!("{text}"),
            Self::Nobody => {}
        }
    }

    pub(super) fn line(self, line: impl std::fmt::Display) {
        self.text(format_args!("{line}\n"));
    }

    fn json(self) -> bool {
        self != Self::Terminal
    }
}

pub(super) struct Request<'a> {
    pub executable: &'a Path,
    pub subc: Option<&'a Path>,
    pub check: bool,
    /// Take no lock and change nothing, also not for an interrupted upgrade.
    pub read_only: bool,
    pub out: Out,
    /// Shared by several plans of one command, so that they see one list.
    pub source: &'a setup::IndexReleaseSource,
    pub run: Option<&'a UpdateRun>,
    /// The approval that an earlier plan of this command got. Asking for each
    /// plan would show the person the same question again.
    pub authorization: Option<(setup::Decision, setup::ModuleControl)>,
}

pub(super) struct Planned {
    pub hold: Option<setup::InstallHold>,
    pub authorization: Option<(setup::Decision, setup::ModuleControl)>,
    pub connection: Option<PathBuf>,
    pub discovered: Vec<setup::ManagedUpgradeTarget>,
    pub index: setup::SignedIndex,
    pub observed: setup::UpgradeObserved,
    pub plan: setup::UpgradePlan,
    pub off: OffModules,
    /// Parts that the update will leave out, as far as the release list tells.
    pub waiting: Vec<setup::needs_approval::NeedsApproval>,
    /// The update brings a new Browser and Computer Use, and the Chrome extension
    /// in CortexKit's folder is older than the one in the list.
    pub old_extension: bool,
    pub has_vault: bool,
    pub backup: setup::UpgradeBackupPlan,
    /// The same plan in the words of a review, or why there is none.
    pub preview: Result<UpgradePreview, (&'static str, String)>,
    /// What an earlier command left was finished or undone on the way.
    pub recovered: Option<setup::Recovered>,
    /// The record of an update that stopped between two parts was completed on
    /// the way.
    pub completed: bool,
}

pub(super) enum Planning {
    Planned(Box<Planned>),
    /// An interrupted upgrade was finished or undone first, and maybe has a
    /// backup.
    Recovered {
        backup: bool,
        recovered: Option<setup::Recovered>,
        authorization: Option<(setup::Decision, setup::ModuleControl)>,
    },
}

/// Why nothing was planned: the error of the command, and the code of the check
/// report for it.
pub(super) struct Stopped {
    pub error: Box<CkError>,
    pub code: &'static str,
    pub detail: String,
}

impl Stopped {
    fn new(code: &'static str, error: CkError) -> Self {
        Self {
            code,
            detail: error.to_string(),
            error: Box::new(error),
        }
    }

    fn installation(error: String) -> Self {
        Self::new("discovery_failed", CkError::rejected(error))
    }
}

pub(super) fn may_refuse_edit_before_approval() -> bool {
    setup::current_install()
        .is_some_and(|root| setup::unfinished(&root).is_ok_and(|state| state.is_none()))
        && setup::upgrade_service::edited_definition().is_some()
}

pub(super) async fn refuse_edit_before_approval(request: &Request<'_>) -> Result<(), CkError> {
    // Nothing to approve while an interrupted update still needs recovery.
    if !setup::current_install()
        .is_some_and(|root| setup::unfinished(&root).is_ok_and(|state| state.is_none()))
    {
        return Ok(());
    }
    let candidate = plan(&Request {
        read_only: true,
        out: Out::Nobody,
        authorization: None,
        ..*request
    })
    .await;
    let Err(stopped) = candidate else {
        return Ok(());
    };
    if stopped.code != setup::upgrade_service::EDITED_DEFINITION {
        return Ok(());
    }
    request
        .out
        .line(plan_error_sentence(stopped.code, &stopped.detail));
    if let Some(run) = request.run {
        run.start(None, None);
        run.stop_unplanned(stopped.code, &stopped.detail);
    }
    Err(*stopped.error)
}

pub(super) async fn plan(request: &Request<'_>) -> Result<Planning, Stopped> {
    let &Request {
        executable,
        subc,
        check,
        read_only,
        out,
        source,
        ..
    } = request;
    // Keep the discovered path for post-restart verification.
    let discover = if out == Out::Nobody {
        discover_connection_file_quiet
    } else {
        discover_connection_file
    };
    let connection = discover(subc).ok().map(|found| found.path);
    let connection = subc.map(Path::to_path_buf).or(connection);
    let mut diagnostics = Vec::new();
    let catalog = super::while_planning(
        request.run,
        upgrade_catalog(discover(connection.as_deref())),
    )
    .await
    .map_err(|error| Stopped::new("stopped", error))?
    .unwrap_or_else(|error| {
        diagnostics.push(format!("Module catalog: {error}"));
        Vec::new()
    });
    let discovery = UpdateRun::with_installer_output(request.run, out.json(), || {
        let mut lock = None;
        let authorization = if read_only {
            None
        } else if let Some(authorization) = request.authorization.clone() {
            Some(authorization)
        } else {
            let (hold, decision, control) =
                setup::authorize_cli_upgrade(connection.as_deref(), request.run)?;
            lock = Some(hold);
            Some((decision, control))
        };
        let discovery = setup::discover_cli_upgrade(
            executable,
            connection.as_deref(),
            read_only,
            out.json(),
            &catalog,
            &mut diagnostics,
            authorization
                .as_ref()
                .map(|(decision, control)| (*decision, control.clone())),
        )?;
        drop(lock);
        Ok::<_, String>((discovery, authorization))
    });
    for detail in diagnostics {
        tracing::debug!(%detail, "Installed version discovery");
    }
    let (discovery, authorization) = discovery.map_err(Stopped::installation)?;
    let person_stopped = authorization
        .as_ref()
        .is_some_and(|(decision, _)| decision.person_stopped());
    let (hold, discovered, recovered, completed) = match discovery {
        setup::UpgradeDiscovery::Ready {
            hold,
            discovered,
            recovered,
            completed,
        } => (hold, discovered, recovered, completed),
        setup::UpgradeDiscovery::Recovered(finished, recovered) => {
            return Ok(Planning::Recovered {
                backup: finished.is_some(),
                recovered,
                authorization,
            });
        }
    };
    if completed {
        out.line(update_run::FINISHING_LAST);
    }
    let ownership = setup::upgrade_ownership_outcomes(executable, &discovered)
        .map_err(Stopped::installation)?;
    for outcome in &ownership {
        if let setup::PlanOutcome::SetupNote { message } = outcome {
            out.line(message);
        }
    }
    if let Some(refusal) = setup::text::upgrade_ownership_refusal(&ownership) {
        out.line(&refusal);
        return Err(Stopped {
            error: Box::new(CkError::RenderedExit { exit_code: 1 }),
            code: "check_refused",
            detail: refusal,
        });
    }
    let has_vault = discovered
        .iter()
        .any(|item| item.target.binary == "ck-auth");
    if !has_vault {
        out.line("the vault and message bus are not installed yet; run ck setup");
    }
    let cache = setup::UpdateCache::from_environment();
    let targets = discovered
        .iter()
        .map(|item| item.target)
        .collect::<Vec<setup::UpgradeTarget>>();
    let metadata = match setup::check_update_metadata(&cache, source, &targets).await {
        Ok(metadata) => metadata,
        Err(error) => {
            if request.run.is_some_and(UpdateRun::stop_requested) {
                return Err(Stopped::new(
                    "stopped",
                    CkError::RenderedExit { exit_code: 1 },
                ));
            }
            let (code, detail) = list_failure(&error, source);
            if code == "offline" {
                if let Some(sentence) = setup::upgrade_preview::clock_error_sentence(&detail) {
                    tracing::debug!(%detail, "release list download failed");
                    return Err(Stopped {
                        error: Box::new(CkError::Message(sentence)),
                        code,
                        detail,
                    });
                }
            }
            match &error {
                setup::UpdateCheckError::IndexStale { .. } => out.line(&error),
                setup::UpdateCheckError::IndexUnreachable { .. } => {
                    out.line(setup::not_checked_from_cache(&cache).render());
                }
                _ => {}
            }
            return Err(Stopped {
                error: Box::new(CkError::UpdateCheck(error)),
                code,
                detail,
            });
        }
    };
    // Availability is a signed-index observation, not an activation attempt.
    // A stopped daemon must not prevent a read-only update check.
    let roster = if check || person_stopped {
        Ok(SupervisedRoster::default())
    } else {
        super::while_planning(request.run, supervised_roster(subc, discover))
            .await
            .map_err(|error| Stopped::new("stopped", error))?
    };
    let index = source
        .cloned_index()
        .map_err(|error| Stopped::new("index_invalid", CkError::Message(error.to_string())))?;
    if check {
        setup::repair_checked_release_list(&index)
            .map_err(|error| Stopped::new("index_invalid", CkError::Message(error)))?;
    }
    if check || out == Out::Nobody || request.run.is_some() {
        // The review answers with the last list this command accepted, not a
        // download refused because it is older than a verified kept list.
        source.checked_at_ms(&cache);
    }
    let supervised = roster
        .as_ref()
        .map(|roster| roster.modules.clone())
        .map_err(Clone::clone);
    let reachable = supervised.is_ok();
    let observe = |supervised, index| {
        setup::observed_upgrade_targets(&metadata, &discovered, supervised, index)
    };
    let observed = observe(supervised, (!check).then_some(&index.index));
    let plan = setup::plan_upgrade(&observed);
    let without_service = (!reachable).then(|| {
        let observed = observe(Ok(Default::default()), Some(&index.index));
        (setup::plan_upgrade(&observed), observed)
    });
    let preflight = without_service.as_ref().map_or(&plan, |(plan, _)| plan);
    if !check && setup::upgrade_service::touches_definition(preflight) {
        if let Some(path) = tokio::task::block_in_place(setup::upgrade_service::edited_definition) {
            let code = setup::upgrade_service::EDITED_DEFINITION;
            let detail = path.display().to_string();
            out.line(plan_error_sentence(code, &detail));
            return Err(Stopped {
                error: Box::new(CkError::RenderedExit { exit_code: 1 }),
                code,
                detail,
            });
        }
    }
    if let Some(detail) = replacement_refusal(preflight, &discovered, async {
        running_build(discover_connection_file_quiet(connection.as_deref())).await
    })
    .await
    {
        out.line(plan_error_sentence(UNMANAGED_SERVICE, &detail));
        return Err(Stopped {
            error: Box::new(CkError::RenderedExit { exit_code: 1 }),
            code: UNMANAGED_SERVICE,
            detail,
        });
    }
    let describe = |plan: &setup::UpgradePlan, observed: &setup::UpgradeObserved| {
        let preview = UpgradePreview::new(plan, observed, &discovered, &metadata, &index);
        let waiting = if check || preview.is_err() {
            Vec::new()
        } else {
            setup::needs_approval::waiting_parts(plan, observed, &discovered, &index)
        };
        (preview, waiting)
    };
    let (preview, waiting) = if let Some((plan, observed)) = &without_service {
        // The check report also plans without a running service. The upgrade
        // starts it before it does anything else.
        describe(plan, observed)
    } else {
        describe(&plan, &observed)
    };
    let preview = preview.map(|preview| preview.with_needs_approval(waiting.clone()));
    let (stay_off, start_again) = roster
        .as_ref()
        .ok()
        .filter(|_| plan.is_authorized())
        .map(|roster| planned_module_stops(&plan, roster))
        .unwrap_or_default();
    let cerebellum = discovered
        .iter()
        .find(|item| item.target.module_id() == Some("cerebellum"));
    let updates_cerebellum = plan.is_authorized()
        && plan.operations.iter().any(|operation| {
            matches!(operation, setup::UpgradeOperation::ReplaceDestination { target }
                if target.module_id() == Some("cerebellum"))
        });
    let old_extension = match cerebellum.filter(|_| updates_cerebellum) {
        Some(module) => module
            .chrome_extension_refresh_needed(&index)
            .map_err(Stopped::installation)?,
        None => false,
    };
    let backup = setup::plan_backup(&plan, &discovered, &index, connection.as_deref(), check)
        .map_err(Stopped::installation)?;
    Ok(Planning::Planned(Box::new(Planned {
        hold,
        authorization,
        connection,
        discovered,
        index,
        observed,
        plan,
        off: OffModules {
            stay_off,
            start_again,
        },
        waiting,
        old_extension,
        has_vault,
        backup,
        preview,
        recovered,
        completed,
    })))
}
