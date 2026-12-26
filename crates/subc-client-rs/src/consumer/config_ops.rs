//! Typed channel-0 settings calls. Use these only when `server.describe`
//! advertises `config.settings/v1`, over [`SubcConsumer::connect_local`]: the
//! daemon requires a kernel-observed local owner, not just the connection key.
//!
//! Daemon refusals are [`CallError::Module`], with codes available through
//! [`CallError::code`]. Reads retry transport failures within the call deadline;
//! planning, discarding and applying are sent once, because an unknown outcome
//! may already have created, removed or applied the plan.

use std::{collections::BTreeMap, sync::Arc};

use subc_control::config::{
    ConfigApplyWaiting, ConfigControlRequest, ConfigControlResponse, ConfigShowReply,
    ConfigWatchResponse,
};
pub use subc_control::config::{
    ConfigApproval, ConfigDifference, ConfigEdit, ConfigEditAction, ConfigFileError,
    ConfigFileErrorLayer, ConfigFleetPlan, ConfigFleetRenewal, ConfigFleetSubject, ConfigModule,
    ConfigModuleSet, ConfigNewProgram, ConfigPlanRefusal, ConfigPlanView, ConfigProgram,
    ConfigProgramChange, ConfigProgramCheck, ConfigProgramOrigin, ConfigProgramSigner,
    ConfigProgramVerdict, ConfigSafetyLevelDifference, ConfigSafetyLevelEntry,
    ConfigSafetyLevelText, ConfigSafetyLevelValue, ConfigSafetyLevelValues, ConfigSettingNote,
    ConfigSettingsLayer, ConfigSignerState, ConfigStatus, ConfigThrough, ConfigWaitingModule,
    ConfigWatchEvent, Digest, FleetRecordState, SafetyLevel,
};
use tokio::{sync::Semaphore, time::Instant};

use super::{
    check_request_body, is_retryable_catalog_transport_error, AdmissionClass, CallError, Priority,
    RoutePermit, SubcConsumer, Subscription, SubscriptionEnd, SubscriptionSend, TerminalFrame,
    OPERATOR_RESPONSE_BUDGET,
};

const CONFIG_EVENT_BUFFER: usize = 256;

/// Settings module rows and whether the install has an approval stamp.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigModulesResponse {
    pub modules: Vec<ConfigModule>,
    pub stamped: bool,
}

/// How user settings compare with the presets. The daemon reads approved
/// settings on an install with an approval stamp, and user files otherwise.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[non_exhaustive]
pub struct ConfigSafetyLevelsResponse {
    pub entries: Vec<ConfigSafetyLevelEntry>,
    pub stamped: bool,
    pub matches: Option<SafetyLevel>,
    pub nearest: Option<SafetyLevel>,
    pub differs: Vec<ConfigSafetyLevelDifference>,
}

impl ConfigSafetyLevelsResponse {
    pub fn new(
        entries: Vec<ConfigSafetyLevelEntry>,
        stamped: bool,
        matches: Option<SafetyLevel>,
        nearest: Option<SafetyLevel>,
        differs: Vec<ConfigSafetyLevelDifference>,
    ) -> Self {
        Self {
            entries,
            stamped,
            matches,
            nearest,
            differs,
        }
    }
}

/// Whether the safety question was answered, and the card copy for each preset.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[non_exhaustive]
pub struct ConfigSafetyQuestionResponse {
    pub asked: bool,
    pub texts: BTreeMap<SafetyLevel, ConfigSafetyLevelText>,
    /// The level the question starts on. `None` from a daemon that doesn't send it.
    pub default: Option<SafetyLevel>,
    /// Lines naming what no level changes. `None` from a daemon that doesn't send them.
    pub never_changes: Option<Vec<String>>,
}

/// Whether settings approval is on, and whether modules could start with new
/// program files.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConfigProgramCheckResponse {
    /// Whether settings approval is on. While it's off, every start is admitted.
    pub stamped: bool,
    /// One row for each module that was asked about, in the same order.
    pub modules: Vec<ConfigProgramVerdict>,
}

/// The admitted module schema, including its settings annotations.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigSchemaResponse {
    pub module_id: String,
    pub schema_digest: Digest,
    pub schema: serde_json::Value,
    pub dependencies: Vec<subc_control::config::ConfigSettingDependency>,
}

/// Effective settings and the layer documents that supplied them.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigShowResponse {
    pub declaration_pending: Option<subc_control::config::ConfigDeclarationPending>,
    pub module_id: String,
    pub project_id: Option<String>,
    pub through: Option<ConfigThrough>,
    pub stamped: bool,
    pub base_generation: u64,
    pub effective: serde_json::Value,
    pub sources: BTreeMap<String, subc_config::Layer>,
    pub layers: Vec<ConfigSettingsLayer>,
    pub pending_plan: Option<Digest>,
    pub file_error: Option<ConfigFileError>,
    pub dependencies: Vec<subc_control::config::ConfigSettingDependency>,
}

/// A completed apply; a stamped generation may still await activation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigApplyResponse {
    pub generation: u64,
    pub restart_required: bool,
}

/// What became of a `config.apply`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConfigApplyOutcome {
    Applied(ConfigApplyResponse),
    /// The caller is a process of a module, and settings approval is on. The
    /// change stands in the settings files and counts once the person approves
    /// the card that comes for everything that waits.
    Waiting {
        message: String,
    },
}

/// The code of the error that [`SubcConsumer::config_apply`] returns for a change
/// that waits for approval.
pub const WAITING_FOR_APPROVAL: &str = "waiting_for_approval";

impl SubcConsumer {
    async fn config_request(
        &self,
        request: ConfigControlRequest,
        retry: bool,
    ) -> Result<ConfigControlResponse, CallError> {
        let op = request.op();
        let body = self.config_request_body(request, retry).await?;
        serde_json::from_slice(&body).map_err(|err| {
            CallError::invalid_response(format!("failed to decode {op} response: {err}"))
        })
    }

    /// Send one settings request and return the raw reply body.
    async fn config_request_body(
        &self,
        request: ConfigControlRequest,
        retry: bool,
    ) -> Result<Vec<u8>, CallError> {
        let op = request.op();
        let timeout = if matches!(request, ConfigControlRequest::Apply { .. }) {
            self.shared
                .opts
                .call_timeout
                .saturating_add(OPERATOR_RESPONSE_BUDGET)
        } else {
            self.shared.opts.call_timeout
        };
        let deadline = Instant::now() + timeout;
        let body = serde_json::to_vec(&request)
            .map_err(|err| CallError::not_sent(format!("failed to encode {op}: {err}")))?;
        let mut attempt = 0usize;
        loop {
            attempt = attempt.saturating_add(1);
            match self.shared.control_call(body.clone(), deadline).await {
                Ok(TerminalFrame::Response { body, .. }) => return Ok(body),
                Ok(TerminalFrame::Error { body, .. }) => return Err(CallError::Module(body)),
                Ok(TerminalFrame::StreamEnd) => {
                    return Err(CallError::invalid_response(format!(
                        "{op} returned StreamEnd"
                    )))
                }
                Err(err)
                    if retry
                        && is_retryable_catalog_transport_error(&err)
                        && Instant::now() < deadline =>
                {
                    let delay = self.shared.jittered(
                        self.shared
                            .opts
                            .reconnect_backoff
                            .delay_after_attempt(attempt),
                    );
                    self.shared.sleep_until_retry(deadline, delay).await?;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Read configuration protection and its diagnostics without prompting (`config.status`).
    /// Use [`Self::connect_local`] for the daemon's owner-user check.
    pub async fn config_status(&self) -> Result<ConfigStatus, CallError> {
        match self
            .config_request(ConfigControlRequest::Status {}, true)
            .await?
        {
            ConfigControlResponse::Status { status } => Ok(status),
            _ => Err(unexpected("config.status")),
        }
    }

    /// List gated and ungated modules without prompting (`config.modules`).
    /// Status strings are open; display unknown statuses as raw text. Like all
    /// settings calls, this can refuse with `owner_required` on a nonlocal connection.
    pub async fn config_modules(&self) -> Result<ConfigModulesResponse, CallError> {
        match self
            .config_request(ConfigControlRequest::Modules {}, true)
            .await?
        {
            ConfigControlResponse::Modules { modules, stamped } => {
                Ok(ConfigModulesResponse { modules, stamped })
            }
            _ => Err(unexpected("config.modules")),
        }
    }

    /// Read safety presets and the daemon's match for the user settings
    /// (`config.safety_levels`), without prompting. Use [`Self::connect_local`].
    pub async fn config_safety_levels(&self) -> Result<ConfigSafetyLevelsResponse, CallError> {
        match self
            .config_request(ConfigControlRequest::SafetyLevels {}, true)
            .await?
        {
            ConfigControlResponse::SafetyLevels {
                entries,
                stamped,
                matches,
                nearest,
                differs,
            } => Ok(ConfigSafetyLevelsResponse::new(
                entries, stamped, matches, nearest, differs,
            )),
            _ => Err(unexpected("config.safety_levels")),
        }
    }

    /// Read the safety question's answer state and card copy without prompting.
    /// Use [`Self::connect_local`] on a daemon that advertises `config.safety_question`.
    pub async fn config_safety_question(&self) -> Result<ConfigSafetyQuestionResponse, CallError> {
        match self
            .config_request(ConfigControlRequest::SafetyQuestion {}, true)
            .await?
        {
            ConfigControlResponse::SafetyQuestion {
                asked,
                texts,
                default,
                never_changes,
                ..
            } => Ok(ConfigSafetyQuestionResponse {
                asked,
                texts,
                default,
                never_changes,
            }),
            _ => Err(unexpected("config.safety_question")),
        }
    }

    /// Record that the safety question was answered, without prompting. Use
    /// [`Self::connect_local`] on a daemon that advertises `config.safety_asked`.
    pub async fn config_safety_asked(&self) -> Result<bool, CallError> {
        match self
            .config_request(ConfigControlRequest::SafetyAsked {}, true)
            .await?
        {
            ConfigControlResponse::SafetyAsked { asked, .. } => Ok(asked),
            _ => Err(unexpected("config.safety_asked")),
        }
    }

    /// Read an admitted schema (`config.schema`), never prompting. Expect
    /// `unknown_module` for an unknown id or `module_ungated` for one without a schema.
    pub async fn config_schema(
        &self,
        module_id: impl Into<String>,
    ) -> Result<ConfigSchemaResponse, CallError> {
        match self
            .config_request(
                ConfigControlRequest::Schema {
                    module_id: module_id.into(),
                },
                true,
            )
            .await?
        {
            ConfigControlResponse::Schema {
                module_id,
                schema_digest,
                schema,
                dependencies,
            } => Ok(ConfigSchemaResponse {
                module_id,
                schema_digest,
                schema,
                dependencies,
            }),
            _ => Err(unexpected("config.schema")),
        }
    }

    /// Read approved settings, or current file settings at generation zero when
    /// unstamped (`config.show`). `through` limits the merged layers. Expect
    /// `unknown_module`, `module_ungated`, or `unknown_project` for unavailable selectors.
    pub async fn config_show(
        &self,
        module_id: impl Into<String>,
        project_id: Option<String>,
        through: Option<ConfigThrough>,
    ) -> Result<ConfigShowResponse, CallError> {
        let shown = self.config_show_with_notes(module_id, project_id, through);
        Ok(shown.await?.0)
    }

    /// Like [`Self::config_show`], with what the module's last update means for
    /// its settings. Without settings approval there are no notes.
    pub async fn config_show_with_notes(
        &self,
        module_id: impl Into<String>,
        project_id: Option<String>,
        through: Option<ConfigThrough>,
    ) -> Result<(ConfigShowResponse, Vec<ConfigSettingNote>), CallError> {
        let request = ConfigControlRequest::Show {
            module_id: module_id.into(),
            project_id,
            through,
        };
        let body = self.config_request_body(request, true).await?;
        let ConfigShowReply { show, notes, .. } = serde_json::from_slice(&body).map_err(|err| {
            CallError::invalid_response(format!("failed to decode config.show response: {err}"))
        })?;
        match *show {
            ConfigControlResponse::Show {
                module_id,
                project_id,
                through,
                stamped,
                base_generation,
                effective,
                sources,
                layers,
                pending_plan,
                file_error,
                declaration_pending,
                dependencies,
            } => Ok((
                ConfigShowResponse {
                    module_id,
                    project_id,
                    through,
                    stamped,
                    base_generation,
                    effective,
                    sources,
                    layers,
                    pending_plan,
                    file_error,
                    declaration_pending,
                    dependencies,
                },
                notes,
            )),
            _ => Err(unexpected("config.show")),
        }
    }

    /// Prepare a reviewable plan without prompting (`config.plan`). Pass both
    /// arguments as `None` to plan file drift (requires a stamp, otherwise
    /// `config_gated`), or supply edits and each touched
    /// module's `config.show` base generation. Missing bases are `invalid_params`;
    /// moved bases are `config_changed_since_review`. Field refusals (including
    /// `layer_not_served` for workspace/project edits) are in `view.refusals` and
    /// block the whole plan. Sent once, never retried.
    pub async fn config_plan(
        &self,
        base_generations: Option<BTreeMap<String, u64>>,
        edits: Option<Vec<ConfigEdit>>,
    ) -> Result<ConfigPlanView, CallError> {
        match self
            .config_request(
                ConfigControlRequest::Plan {
                    base_generations,
                    edits,
                },
                false,
            )
            .await?
        {
            ConfigControlResponse::Plan { view } => Ok(view),
            _ => Err(unexpected("config.plan")),
        }
    }

    /// Plan a fleet-wide value for one setting marked `x-ck-fleet`
    /// (`config.plan` with one edit on the `fleet` layer). `edit.layer` must be
    /// `"fleet"` and `edit.path` the marked setting itself; `remove: true`
    /// clears the fleet value. The reply is the unsigned setting record: sign
    /// it with the person's device and publish it to the fleet. Planning
    /// changes nothing on this computer. `fleet_unavailable` means the daemon
    /// has not received the fleet's records yet. Sent once, never retried.
    pub async fn config_plan_fleet(
        &self,
        base_generations: BTreeMap<String, u64>,
        edit: ConfigEdit,
    ) -> Result<ConfigFleetPlan, CallError> {
        let body = self
            .config_request_body(
                ConfigControlRequest::Plan {
                    base_generations: Some(base_generations),
                    edits: Some(vec![edit]),
                },
                false,
            )
            .await?;
        ConfigFleetPlan::from_reply(&body).map_err(|err| {
            CallError::invalid_response(format!("failed to decode config.plan fleet reply: {err}"))
        })
    }

    /// What this computer did with each fleet setting record it holds
    /// (`config.fleet_status`), for one module or all modules.
    pub async fn config_fleet_status(
        &self,
        module_id: Option<String>,
    ) -> Result<Vec<ConfigFleetSubject>, CallError> {
        match self
            .config_request(ConfigControlRequest::FleetStatus { module_id }, true)
            .await?
        {
            ConfigControlResponse::FleetStatus { subjects } => Ok(subjects),
            _ => Err(unexpected("config.fleet_status")),
        }
    }

    /// Prepare the shared values that the device key `signer` signed for
    /// signing with a new key (`config.fleet_renew`). `signer` is the old
    /// key's fingerprint. The service lists the values that apply on this
    /// computer, in several replies when there are many: call again with the
    /// second item of the result as `after` until it is `None`. Each call makes
    /// new record ids, so sign what one round of calls returned, and only the
    /// values that the person confirmed. Nothing changes on this computer. An
    /// older service answers `unknown_control_op`.
    pub async fn config_fleet_renew(
        &self,
        signer: impl Into<String>,
        after: Option<String>,
    ) -> Result<(Vec<ConfigFleetRenewal>, Option<String>), CallError> {
        let request = ConfigControlRequest::FleetRenew {
            signer: signer.into(),
            after,
        };
        match self.config_request(request, true).await? {
            ConfigControlResponse::FleetRenew { renewals, next } => Ok((renewals, next)),
            _ => Err(unexpected("config.fleet_renew")),
        }
    }

    /// Prepare plans for a safety preset without prompting or applying it
    /// (`config.plan_level`). The daemon returns no plans when nothing needs
    /// changing. On an install without an approval stamp, it plans each affected
    /// file separately. Check all views for refusals before applying any, and
    /// discard plans you will not apply. Sent once, never retried.
    pub async fn config_plan_level(
        &self,
        level: SafetyLevel,
    ) -> Result<Vec<ConfigPlanView>, CallError> {
        match self
            .config_request(ConfigControlRequest::PlanLevel { level }, false)
            .await?
        {
            ConfigControlResponse::PlanLevel { plans } => Ok(plans),
            _ => Err(unexpected("config.plan_level")),
        }
    }

    /// Prepare plans to save a safety preset, including values supplied only
    /// by defaults that already match. Use this when a person chooses a level;
    /// use [`Self::config_plan_level`] for differences only or with services
    /// that don't advertise `config-level-all/v1`. Neither call applies the
    /// plans or prompts. Check all views for refusals before applying any.
    pub async fn config_plan_level_all(
        &self,
        level: SafetyLevel,
    ) -> Result<Vec<ConfigPlanView>, CallError> {
        match self
            .config_request(ConfigControlRequest::PlanLevelAll { level }, false)
            .await?
        {
            ConfigControlResponse::PlanLevelAll { plans } => Ok(plans),
            _ => Err(unexpected("config.plan_level_all")),
        }
    }

    /// Prepare a plan that turns settings approval on and approves everything
    /// as it is now (`config.stamp`). `programs` in the view names every program
    /// file that this approves, so tell the person which of them aren't
    /// CortexKit releases. Only the desktop app can apply it. Sent once, never
    /// retried.
    pub async fn config_stamp(&self) -> Result<ConfigPlanView, CallError> {
        match self
            .config_request(ConfigControlRequest::Stamp {}, false)
            .await?
        {
            ConfigControlResponse::Stamp { view } => Ok(view),
            _ => Err(unexpected("config.stamp")),
        }
    }

    /// Prepare a plan that turns settings approval off (`config.unstamp`).
    /// Sent once, never retried.
    pub async fn config_unstamp(&self) -> Result<ConfigPlanView, CallError> {
        match self
            .config_request(ConfigControlRequest::Unstamp {}, false)
            .await?
        {
            ConfigControlResponse::Unstamp { view } => Ok(view),
            _ => Err(unexpected("config.unstamp")),
        }
    }

    /// Prepare a plan that approves the program files of one module as they are
    /// now, and nothing else (`config.plan_program`). `program_changes` in the
    /// view has every changed file. A daemon that serves it lists the name in
    /// `subc_ops` of `server.describe`. Expect `unknown_module`, `not_stamped`
    /// while settings approval is off, or `nothing_to_approve`. If a file
    /// changes later, [`Self::config_apply`] refuses with `plan_stale`. Sent
    /// once, never retried.
    pub async fn config_plan_program(
        &self,
        module_id: impl Into<String>,
    ) -> Result<ConfigPlanView, CallError> {
        let module_id = module_id.into();
        match self
            .config_request(ConfigControlRequest::PlanProgram { module_id }, false)
            .await?
        {
            ConfigControlResponse::PlanProgram { view } => Ok(view),
            _ => Err(unexpected("config.plan_program")),
        }
    }

    /// Ask whether modules could start with program files that aren't
    /// installed yet (`config.program_check`). This changes nothing and never
    /// prompts. With no modules it only tells whether settings approval is on.
    pub async fn config_program_check(
        &self,
        modules: Vec<ConfigProgramCheck>,
    ) -> Result<ConfigProgramCheckResponse, CallError> {
        match self
            .config_request(ConfigControlRequest::ProgramCheck { modules }, true)
            .await?
        {
            ConfigControlResponse::ProgramCheck { stamped, modules } => {
                Ok(ConfigProgramCheckResponse { stamped, modules })
            }
            _ => Err(unexpected("config.program_check")),
        }
    }

    /// Retrieve the pending review view by its full digest (`config.plan_get`).
    /// `unknown_plan` means it was applied, discarded, expired or superseded.
    pub async fn config_plan_get(&self, digest: Digest) -> Result<ConfigPlanView, CallError> {
        match self
            .config_request(ConfigControlRequest::PlanGet { digest }, true)
            .await?
        {
            ConfigControlResponse::PlanGet { view } => Ok(view),
            _ => Err(unexpected("config.plan_get")),
        }
    }

    /// Drop a pending plan without applying or prompting (`config.plan_discard`).
    /// Expect `unknown_plan` if gone or `plan_in_review` while being approved.
    /// Sent once, never retried.
    pub async fn config_plan_discard(&self, digest: Digest) -> Result<(), CallError> {
        match self
            .config_request(ConfigControlRequest::PlanDiscard { digest }, false)
            .await?
        {
            ConfigControlResponse::PlanDiscard {} => Ok(()),
            _ => Err(unexpected("config.plan_discard")),
        }
    }

    /// Restore the approved settings files covered by a pending capture plan.
    /// A file changed since capture is not overwritten. Sent once, never retried.
    pub async fn config_revert(&self, digest: Digest) -> Result<(), CallError> {
        match self
            .config_request(ConfigControlRequest::Revert { digest }, false)
            .await?
        {
            ConfigControlResponse::Revert { .. } => Ok(()),
            _ => Err(unexpected("config.revert")),
        }
    }

    /// Apply exactly the reviewed digest (`config.apply`). Unstamped installs
    /// apply immediately; stamped installs wait for trusted operator approval.
    /// The timeout adds the daemon's 290-second `OPERATOR_RESPONSE_BUDGET` to the
    /// consumer's control-call timeout, as `ck config apply` does. Expect
    /// `plan_unknown`, `plan_refused`, `config_changed_since_review`, or approval
    /// refusal codes. Sent once: after a timeout or connection loss, re-read
    /// settings before deciding what to do, because the apply may have committed.
    ///
    /// A module's process gets [`WAITING_FOR_APPROVAL`] as an error if its change
    /// waits for the person: nothing was applied, and sending it again doesn't
    /// help. [`Self::config_apply_outcome`] tells the two apart without an error.
    pub async fn config_apply(&self, digest: Digest) -> Result<ConfigApplyResponse, CallError> {
        match self.config_apply_outcome(digest).await? {
            ConfigApplyOutcome::Applied(applied) => Ok(applied),
            ConfigApplyOutcome::Waiting { message } => Err(CallError::Module(
                subc_protocol::ErrorBody::new(WAITING_FOR_APPROVAL, message),
            )),
        }
    }

    /// [`Self::config_apply`] for a caller that may be a module's process.
    pub async fn config_apply_outcome(
        &self,
        digest: Digest,
    ) -> Result<ConfigApplyOutcome, CallError> {
        let body = self
            .config_request_body(ConfigControlRequest::Apply { digest }, false)
            .await?;
        if let Some(waiting) = ConfigApplyWaiting::from_reply(&body) {
            return Ok(ConfigApplyOutcome::Waiting {
                message: waiting.message,
            });
        }
        match serde_json::from_slice(&body).map_err(|err| {
            CallError::invalid_response(format!("failed to decode config.apply response: {err}"))
        })? {
            ConfigControlResponse::Applied {
                generation,
                restart_required,
            } => Ok(ConfigApplyOutcome::Applied(ConfigApplyResponse {
                generation,
                restart_required,
            })),
            _ => Err(unexpected("config.apply")),
        }
    }

    /// Watch module settings rows (`config.watch`), optionally filtered by id.
    /// Every watch starts with a resync; any later resync replaces all state.
    /// Re-read settings/schema on changes. A reconnect ends the subscription;
    /// open another watch for a fresh resync. Daemon refusals arrive through
    /// [`ConfigSubscription::next`] and retain their code; inspect
    /// [`ConfigSubscription::ended`] for the complete terminal reason.
    pub async fn config_watch(
        &self,
        modules: Option<Vec<String>>,
    ) -> Result<ConfigSubscription, CallError> {
        self.config_watch_with_projects(modules, None).await
    }

    /// Watch settings rows including projects, optionally filtered by module id.
    /// The daemon must advertise `config.settings.projects/v1` to include project
    /// rows. A resync replaces every row, including project rows; key the rows by
    /// `(module_id, project_id)`. See [`Self::config_watch`] for stream semantics.
    pub async fn config_watch_projects(
        &self,
        modules: Option<Vec<String>>,
    ) -> Result<ConfigSubscription, CallError> {
        self.config_watch_with_projects(modules, Some(true)).await
    }

    async fn config_watch_with_projects(
        &self,
        modules: Option<Vec<String>>,
        projects: Option<bool>,
    ) -> Result<ConfigSubscription, CallError> {
        let deadline = Instant::now() + self.shared.opts.call_timeout;
        let body = serde_json::to_vec(&ConfigControlRequest::Watch { modules, projects })
            .map_err(|err| CallError::not_sent(format!("failed to encode config.watch: {err}")))?;
        check_request_body(&body)?;
        loop {
            self.shared.ensure_connected_for_call(deadline).await?;
            // Keep a permit alive until this watch ends, as route subscriptions do.
            let permit = Arc::new(Semaphore::new(1))
                .acquire_owned()
                .await
                .map_err(|_| CallError::not_sent("config subscription permit closed"))?;
            match self
                .shared
                .send_subscription(SubscriptionSend {
                    expected_handle: None,
                    channel: 0,
                    epoch: 0,
                    body: body.clone(),
                    priority: Priority::Interactive,
                    admission_class: AdmissionClass::Normal,
                    event_buffer: CONFIG_EVENT_BUFFER,
                    deadline,
                    permit: RoutePermit::legacy(permit),
                })
                .await
            {
                Ok(inner) => {
                    return Ok(ConfigSubscription {
                        inner,
                        finished: false,
                    })
                }
                Err(err) if err.is_not_sent() && Instant::now() < deadline => continue,
                Err(err) => return Err(err),
            }
        }
    }
}

fn unexpected(op: &str) -> CallError {
    CallError::invalid_response(format!("{op} returned an unexpected control response"))
}

/// A held settings watch. Dropping it sends a best-effort cancellation.
pub struct ConfigSubscription {
    inner: Subscription,
    finished: bool,
}

impl ConfigSubscription {
    /// Yield queued events before reporting a terminal error. `Ok(None)` means
    /// a clean daemon end or caller cancellation; use [`Self::ended`] to tell
    /// them apart. A malformed event cancels the watch and returns a decode error.
    pub async fn next(&mut self) -> Result<Option<ConfigWatchEvent>, CallError> {
        if self.finished {
            return Ok(None);
        }
        if let Some(body) = self.inner.events().recv().await {
            return serde_json::from_slice::<ConfigWatchResponse>(&body)
                .map(|response| Some(response.event))
                .map_err(|err| {
                    self.finished = true;
                    let _ = self.inner.unsubscribe();
                    CallError::invalid_response(format!(
                        "failed to decode config.watch event: {err}"
                    ))
                });
        }
        let result = self.inner.closed().await;
        self.finished = true;
        result.map(|()| None)
    }

    /// Wait for the terminal outcome, independently of draining events. A daemon
    /// refusal/closure retains its code, message and detail in `Error`; a lost
    /// connection is `ConnectionLost`, and local unsubscribe is `Cancelled`.
    /// Clean daemon endings are `StreamEnd` or `Response` (with its body).
    pub async fn ended(&mut self) -> SubscriptionEnd {
        self.inner.ended().await
    }

    /// Cancel the held request; [`Self::ended`] reports `Cancelled` promptly.
    pub fn unsubscribe(&self) -> Result<(), CallError> {
        self.inner.unsubscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::super::{dispatch_frame, ConsumerOptions, Shared, WriteCommand};
    use super::*;
    use serde_json::{json, Value};
    use std::time::Duration;
    use subc_protocol::{ErrorBody, Flags, Frame, FrameType};
    use tokio::sync::mpsc;

    fn consumer() -> (SubcConsumer, mpsc::Receiver<WriteCommand>) {
        let shared = Arc::new(Shared::new(
            "unused-config-test-connection".into(),
            ConsumerOptions::default(),
        ));
        let (writer, rx) = mpsc::channel(32);
        shared.lock_inner().writer = Some(writer);
        shared.lock_inner().daemon_ver = "0.50.0".into();
        (SubcConsumer { shared }, rx)
    }

    fn frame(kind: FrameType, corr: u64, body: Value) -> Frame {
        Frame::build(
            kind,
            Flags::new(false, Priority::Interactive, false),
            0,
            0,
            corr,
            if kind == FrameType::StreamEnd {
                vec![]
            } else {
                serde_json::to_vec(&body).unwrap()
            },
        )
        .unwrap()
    }

    async fn request(rx: &mut mpsc::Receiver<WriteCommand>, expected: Value) -> Frame {
        let command = rx.recv().await.unwrap();
        assert_eq!(command.frame.header.channel, 0);
        assert_eq!(command.frame.header.ty, FrameType::Request);
        assert_eq!(
            serde_json::from_slice::<Value>(&command.frame.body).unwrap(),
            expected
        );
        command.frame
    }

    async fn respond(shared: &Arc<Shared>, request: &Frame, reply: Value) {
        assert!(
            dispatch_frame(
                shared,
                1,
                frame(FrameType::Response, request.header.corr, reply)
            )
            .await
        );
    }

    fn plan() -> ConfigPlanView {
        ConfigPlanView::new(subc_config::Plan::new(
            0,
            0,
            "test-daemon",
            Default::default(),
            subc_config::Changeset::new(),
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn config_safety_levels_retries_and_preserves_wire_status() {
        let (consumer, mut rx) = consumer();
        let shared = consumer.shared.clone();
        let call = tokio::spawn(async move { consumer.config_safety_levels().await });
        let expected = json!({"op":"config.safety_levels"});
        let first = rx.recv().await.unwrap();
        assert!(shared
            .lock_inner()
            .pending
            .remove(&first.pending.unwrap())
            .is_some());
        let second = tokio::time::timeout(Duration::from_secs(5), request(&mut rx, expected))
            .await
            .expect("a read is retried after losing its reply");
        assert_eq!(first.frame.body, second.body);
        assert_ne!(first.frame.header.corr, second.header.corr);

        let fields = json!({
            "entries": [{
                "module_id": "demo", "display_name": "Demo", "path": "/items",
                "levels": {"balanced": {"value": [1, 2], "line": "Limit the items"}},
                "current": [2, 1], "matched_levels": ["balanced"], "delivery_pending": true
            }],
            "stamped": true, "matches": "balanced", "nearest": null, "differs": []
        });
        let mut reply = fields.clone();
        reply["op"] = json!("config.safety_levels");
        reply["future_extension"] = json!(true);
        respond(&shared, &second, reply).await;
        let status = call.await.unwrap().unwrap();
        assert_eq!(status.matches, Some(SafetyLevel::Balanced));
        assert_eq!(status.entries[0].matched_levels, [SafetyLevel::Balanced]);
        assert_eq!(serde_json::to_value(status).unwrap(), fields);
    }

    #[tokio::test]
    async fn config_safety_question_preserves_card_copy_and_marker_state() {
        let (consumer, mut rx) = consumer();
        let shared = consumer.shared.clone();
        let call = tokio::spawn(async move { consumer.config_safety_question().await });
        let sent = request(&mut rx, json!({"op":"config.safety_question"})).await;
        respond(
            &shared,
            &sent,
            json!({
                "op":"config.safety_question", "asked":true, "extra":42,
                "texts":{"balanced":{"sentence":"Choose the middle preset.",
                    "nutshell":["One detail"], "headline":[{"module_id":"demo", "path":"/items"}]}}
            }),
        )
        .await;
        let answer = call.await.unwrap().unwrap();
        assert!(answer.asked);
        let card = &answer.texts[&SafetyLevel::Balanced];
        assert_eq!(card.sentence, "Choose the middle preset.");
        assert_eq!(card.nutshell, ["One detail"]);
        assert_eq!(
            card.headline,
            [ConfigSafetyLevelDifference::new(
                "demo".into(),
                "/items".into()
            )]
        );
        assert_eq!(answer.default, None);
        assert_eq!(answer.never_changes, None);
    }

    #[tokio::test]
    async fn config_safety_question_keeps_the_default_level_and_never_changes() {
        let mut reply: Value = serde_json::from_str(include_str!(
            "../../../../vectors/config-settings-v1/safety-question-defaults.reply.json"
        ))
        .unwrap();
        reply["op"] = json!("config.safety_question");
        let expected: Vec<String> = serde_json::from_value(reply["never_changes"].clone()).unwrap();
        let (consumer, mut rx) = consumer();
        let shared = consumer.shared.clone();
        let call = tokio::spawn(async move { consumer.config_safety_question().await });
        let sent = request(&mut rx, json!({"op":"config.safety_question"})).await;
        respond(&shared, &sent, reply).await;
        let answer = call.await.unwrap().unwrap();
        assert_eq!(answer.default, Some(SafetyLevel::Balanced));
        assert!(!expected.is_empty());
        assert_eq!(answer.never_changes, Some(expected));
    }

    #[tokio::test]
    async fn config_safety_asked_records_the_answer_on_channel_zero() {
        let (consumer, mut rx) = consumer();
        let shared = consumer.shared.clone();
        let call = tokio::spawn(async move { consumer.config_safety_asked().await });
        let sent = request(&mut rx, json!({"op":"config.safety_asked"})).await;
        respond(
            &shared,
            &sent,
            json!({"op":"config.safety_asked","asked":true}),
        )
        .await;
        assert!(call.await.unwrap().unwrap());
    }

    #[tokio::test]
    async fn config_plan_level_returns_ordered_plans_and_empty_batch() {
        let (consumer, mut rx) = consumer();
        let shared = consumer.shared.clone();
        let first = plan();
        let mut second = ConfigPlanView::new(subc_config::Plan::new(
            1,
            1,
            "test-daemon",
            Default::default(),
            subc_config::Changeset::new(),
        ))
        .unwrap();
        second.refusals.push(ConfigPlanRefusal {
            module_id: "demo".into(),
            path: "/limit".into(),
            code: "value_invalid".into(),
            message: "invalid limit".into(),
            project_id: None,
            workspace_id: None,
        });
        let call = tokio::spawn(async move {
            let plans = consumer
                .config_plan_level(SafetyLevel::Locked)
                .await
                .unwrap();
            let empty = consumer.config_plan_level(SafetyLevel::Open).await.unwrap();
            (plans, empty)
        });
        let req = request(&mut rx, json!({"op":"config.plan_level","level":"locked"})).await;
        respond(
            &shared,
            &req,
            json!({"op":"config.plan_level","plans":[first, second]}),
        )
        .await;
        let req = request(&mut rx, json!({"op":"config.plan_level","level":"open"})).await;
        respond(&shared, &req, json!({"op":"config.plan_level","plans":[]})).await;
        let (plans, empty) = call.await.unwrap();
        assert_eq!(plans, [first, second]);
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn config_plan_level_does_not_retry_lost_reply() {
        let (consumer, mut rx) = consumer();
        let consumer = Arc::new(consumer);
        let c = Arc::clone(&consumer);
        let call = tokio::spawn(async move { c.config_plan_level(SafetyLevel::Careful).await });
        let sent = rx.recv().await.unwrap();
        assert!(consumer
            .shared
            .lock_inner()
            .pending
            .remove(&sent.pending.unwrap())
            .is_some());
        let error = tokio::select! {
            result = call => result.unwrap().unwrap_err(),
            Some(command) = rx.recv() => panic!("unexpected frame after lost level plan reply: {:?}", command.frame.header),
        };
        assert!(error.outcome_cause().is_some(), "{error:?}");
    }

    #[tokio::test]
    async fn config_plan_replies_round_trip_every_plan_vector() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../vectors/config-settings-v1");
        let paths: std::collections::BTreeSet<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                let name = path.file_name().unwrap().to_str().unwrap();
                (name.starts_with("plan-") || name.starts_with("project-plan-"))
                    && name.ends_with(".json")
            })
            .collect();
        for name in [
            "plan-edit.json",
            "plan-level-stamped.json",
            "plan-level-all-stamped.json",
            "plan-level-all-only-written.json",
            "plan-level-all-unstamped.json",
            "plan-program.changed.json",
            "plan-program.new-file.json",
            "plan-program.nothing-to-approve.error.json",
            "project-plan-root-refusals.json",
        ] {
            assert!(
                paths.iter().any(|path| path.ends_with(name)),
                "missing {name}"
            );
        }
        for path in paths {
            let sample: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let expected_request = &sample["request"];
            let expected_reply = &sample["reply"];
            let (consumer, mut rx) = consumer();
            let shared = consumer.shared.clone();
            let operation = serde_json::from_value(expected_request.clone()).unwrap();
            let call = tokio::spawn(async move {
                match operation {
                    ConfigControlRequest::Plan {
                        base_generations,
                        edits,
                    } => consumer
                        .config_plan(base_generations, edits)
                        .await
                        .map(|view| ConfigControlResponse::Plan { view }),
                    ConfigControlRequest::PlanGet { digest } => consumer
                        .config_plan_get(digest)
                        .await
                        .map(|view| ConfigControlResponse::PlanGet { view }),
                    ConfigControlRequest::PlanDiscard { digest } => consumer
                        .config_plan_discard(digest)
                        .await
                        .map(|()| ConfigControlResponse::PlanDiscard {}),
                    ConfigControlRequest::PlanLevel { level } => consumer
                        .config_plan_level(level)
                        .await
                        .map(|plans| ConfigControlResponse::PlanLevel { plans }),
                    ConfigControlRequest::PlanLevelAll { level } => consumer
                        .config_plan_level_all(level)
                        .await
                        .map(|plans| ConfigControlResponse::PlanLevelAll { plans }),
                    ConfigControlRequest::PlanProgram { module_id } => consumer
                        .config_plan_program(module_id)
                        .await
                        .map(|view| ConfigControlResponse::PlanProgram { view }),
                    other => panic!("unexpected plan request: {other:?}"),
                }
            });
            let req = request(&mut rx, expected_request.clone()).await;
            let kind = if expected_reply.get("code").is_some() {
                FrameType::Error
            } else {
                FrameType::Response
            };
            assert!(
                dispatch_frame(
                    &shared,
                    1,
                    frame(kind, req.header.corr, expected_reply.clone()),
                )
                .await
            );
            let reply = match call.await.unwrap() {
                Ok(response) => serde_json::to_value(response),
                Err(CallError::Module(error)) => serde_json::to_value(error),
                Err(other) => panic!("{}: {other}", path.display()),
            };
            assert_eq!(&reply.unwrap(), expected_reply, "{}", path.display());
        }
    }

    #[tokio::test]
    async fn config_approval_calls_replay_the_daemon_samples() {
        fn sample(folder: &str, name: &str) -> Value {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../vectors")
                .join(folder)
                .join(name);
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
        }
        let (consumer, mut rx) = consumer();
        let shared = consumer.shared.clone();
        let call = tokio::spawn(async move {
            let on = consumer.config_stamp().await.unwrap();
            let rows: Vec<_> = on
                .programs
                .iter()
                .map(|row| (row.name.as_str(), row.origin, row.version.as_deref()))
                .collect();
            assert_eq!(
                rows,
                [
                    (
                        "Agent Foundational Toolkit",
                        ConfigProgramOrigin::Development,
                        None
                    ),
                    ("Automations", ConfigProgramOrigin::Release, Some("0.1.12")),
                    ("notes", ConfigProgramOrigin::Other, None),
                ]
            );
            let off = consumer.config_unstamp().await.unwrap();
            assert!(off.programs.is_empty());

            let checked = consumer.config_program_check(vec![]).await.unwrap();
            assert!(checked.stamped && checked.modules.is_empty());
            let program = ConfigNewProgram::new("/home/example/program", "/tmp/new");
            let checked = consumer
                .config_program_check(vec![ConfigProgramCheck {
                    module_id: "a".into(),
                    programs: vec![program],
                }])
                .await
                .unwrap();
            assert!(!checked.modules[0].admitted);
            assert_eq!(
                checked.modules[0].stopped.as_ref().unwrap().code,
                subc_control::stopped_codes::NEEDS_APPROVAL
            );

            let approval = consumer.config_status().await.unwrap().approval.unwrap();
            assert!(!approval.on);
            assert_eq!(approval.since_ms, Some(1_798_099_343_400));
            assert_eq!(
                approval.channel,
                Some(subc_config::ApprovalChannel::OsPrompt)
            );
            let approval = consumer.config_status().await.unwrap().approval.unwrap();
            assert_eq!(approval, ConfigApproval::new(true, None));
            // An older daemon says nothing about it.
            assert_eq!(consumer.config_status().await.unwrap().approval, None);

            let update = consumer.config_status().await.unwrap();
            assert!(!update.setting_notes["a"].is_empty());
        });
        let check = |code: &str| sample("config-program-check-v1", code);
        let status_update: Value = sample("config-settings-v1", "status-update.reply.json");
        for (expected, reply) in [
            ("config-stamp-v1", "stamp-plan.programs.json"),
            ("config-stamp-v1", "unstamp.json"),
        ]
        .map(|(folder, name)| sample(folder, name))
        .into_iter()
        .chain([
            check("approval-on.json"),
            check("needs-approval.json"),
            sample("config-stamp-v1", "status.approval-off-by-terminal.json"),
            sample("config-stamp-v1", "status.approval-unknown-since.json"),
            sample("config-stamp-v1", "status-stamped.json"),
            json!({"request": {"op": "config.status"}, "reply": status_update}),
        ])
        .map(|sample| (sample["request"].clone(), sample["reply"].clone()))
        {
            let command = rx.recv().await.unwrap();
            let sent: Value = serde_json::from_slice(&command.frame.body).unwrap();
            assert_eq!(sent["op"], expected["op"]);
            if expected["modules"] == json!([]) {
                assert_eq!(sent, expected);
            }
            respond(&shared, &command.frame, reply).await;
        }
        call.await.unwrap();
    }

    #[tokio::test]
    async fn config_fleet_plan_and_status_replay_the_daemon_samples() {
        let plan: Value = serde_json::from_str(include_str!(
            "../../../../vectors/config-settings-v1/fleet-plan.json"
        ))
        .unwrap();
        let status: Value = serde_json::from_str(include_str!(
            "../../../../vectors/config-settings-v1/fleet-status.json"
        ))
        .unwrap();
        let (consumer, mut rx) = consumer();
        let shared = consumer.shared.clone();
        let expected_plan = plan.clone();
        let call = tokio::spawn(async move {
            let edit: ConfigEdit =
                serde_json::from_value(expected_plan["request"]["edits"][0].clone()).unwrap();
            let reply = consumer
                .config_plan_fleet(BTreeMap::from([("spend".into(), 3)]), edit)
                .await
                .unwrap();
            assert_eq!(reply.record, expected_plan["reply"]["record"]);
            assert_eq!(reply.subject_key, expected_plan["reply"]["subject_key"]);
            let subjects = consumer
                .config_fleet_status(Some("a".into()))
                .await
                .unwrap();
            assert_eq!(subjects.len(), 1);
            assert_eq!(subjects[0].state, FleetRecordState::Applied);
            assert_eq!(subjects[0].pointer, "/limit");
            let pending = subjects[0].pending.as_ref().unwrap();
            assert_eq!(
                (pending.state, pending.reason.as_deref()),
                (FleetRecordState::Refused, Some("value_invalid"))
            );
        });
        let req = request(&mut rx, plan["request"].clone()).await;
        respond(&shared, &req, plan["reply"].clone()).await;
        let req = request(&mut rx, status["request"].clone()).await;
        respond(&shared, &req, status["reply"].clone()).await;
        call.await.unwrap();
    }

    #[tokio::test]
    async fn config_fleet_renew_replays_the_daemon_sample() {
        let sample: Value = serde_json::from_str(include_str!(
            "../../../../vectors/config-settings-v1/fleet-renew.json"
        ))
        .unwrap();
        let (consumer, mut rx) = consumer();
        let shared = consumer.shared.clone();
        let expected = sample.clone();
        let call = tokio::spawn(async move {
            let signer = expected["request"]["signer"].as_str().unwrap();
            let mut after = None;
            for reply in ["reply", "next_reply"] {
                let (renewals, next) = consumer.config_fleet_renew(signer, after).await.unwrap();
                assert_eq!(
                    serde_json::to_value(&renewals).unwrap(),
                    expected[reply]["renewals"]
                );
                assert_eq!(next.as_deref(), expected[reply]["next"].as_str());
                after = next;
            }
            assert_eq!(after, None);
            let other = expected["empty_request"]["signer"].as_str().unwrap();
            let empty = consumer.config_fleet_renew(other, None).await.unwrap();
            assert_eq!(empty, (Vec::new(), None));
        });
        for (body, reply) in [
            ("request", "reply"),
            ("next_request", "next_reply"),
            ("empty_request", "empty_reply"),
        ] {
            let req = request(&mut rx, sample[body].clone()).await;
            respond(&shared, &req, sample[reply].clone()).await;
        }
        call.await.unwrap();
    }

    #[tokio::test]
    async fn config_reads_send_selectors_and_decode_typed_responses() {
        let (consumer, mut rx) = consumer();
        let shared = consumer.shared.clone();
        let call = tokio::spawn(async move {
            let modules = consumer.config_modules().await.unwrap();
            assert!(!modules.stamped);
            assert_eq!(modules.modules[0].status, "future_status");
            let schema = consumer.config_schema("demo").await.unwrap();
            assert_eq!(schema.module_id, "demo");
            assert_eq!(schema.schema, json!({"type":"object"}));
            let show = consumer
                .config_show(
                    "demo",
                    Some("project-a".into()),
                    Some(ConfigThrough::Default),
                )
                .await
                .unwrap();
            assert_eq!(show.project_id.as_deref(), Some("project-a"));
            assert_eq!(show.through, Some(ConfigThrough::Default));
            assert_eq!(show.base_generation, 7);
            assert_eq!(show.effective, json!({"limit":1}));
            assert_eq!(show.sources["/limit"], subc_config::Layer::Default);
            assert_eq!(show.layers[0].document, json!({"limit":1}));
            assert!(show.pending_plan.is_some());
        });
        let req = request(&mut rx, json!({"op":"config.modules"})).await;
        respond(&shared, &req, json!({"op":"config.modules","stamped":false,"modules":[{"module_id":"demo","gated":true,"status":"future_status"}]})).await;
        let req = request(&mut rx, json!({"op":"config.schema","module_id":"demo"})).await;
        respond(&shared, &req, json!({"op":"config.schema","module_id":"demo","schema_digest":subc_config::raw_digest(b"schema"),"schema":{"type":"object"}})).await;
        let req = request(&mut rx, json!({"op":"config.show","module_id":"demo","project_id":"project-a","through":"default"})).await;
        respond(&shared, &req, json!({"op":"config.show","module_id":"demo","project_id":"project-a","through":"default","stamped":true,"base_generation":7,"effective":{"limit":1},"sources":{"/limit":"default"},"layers":[{"layer":"default","document":{"limit":1}}],"pending_plan":subc_config::raw_digest(b"pending")})).await;
        call.await.unwrap();
    }

    #[tokio::test]
    async fn config_plans_send_edits_bases_and_digests_and_preserve_refusals() {
        let (consumer, mut rx) = consumer();
        let shared = consumer.shared.clone();
        let mut view = plan();
        view.refusals.push(ConfigPlanRefusal {
            module_id: "demo".into(),
            path: "/limit".into(),
            code: "value_invalid".into(),
            message: "invalid limit".into(),
            project_id: None,
            workspace_id: None,
        });
        let expected = view.clone();
        let call = tokio::spawn(async move {
            let edits = vec![ConfigEdit {
                module_id: "demo".into(),
                layer: "user".into(),
                workspace_id: None,
                project_id: None,
                path: "/limit".into(),
                action: ConfigEditAction::Set { set: json!(4) },
            }];
            let planned = consumer
                .config_plan(Some(BTreeMap::from([("demo".into(), 7)])), Some(edits))
                .await
                .unwrap();
            assert_eq!(planned, expected);
            assert_eq!(
                consumer
                    .config_plan_get(planned.digest.clone())
                    .await
                    .unwrap(),
                planned
            );
            consumer.config_plan_discard(planned.digest).await.unwrap();
            consumer.config_plan(None, None).await.unwrap();
        });
        let req = request(&mut rx, json!({"op":"config.plan","base_generations":{"demo":7},"edits":[{"module_id":"demo","layer":"user","path":"/limit","set":4}]})).await;
        respond(&shared, &req, json!({"op":"config.plan","view":view})).await;
        let req = request(
            &mut rx,
            json!({"op":"config.plan_get","digest":view.digest}),
        )
        .await;
        respond(&shared, &req, json!({"op":"config.plan_get","view":view})).await;
        let req = request(
            &mut rx,
            json!({"op":"config.plan_discard","digest":view.digest}),
        )
        .await;
        respond(&shared, &req, json!({"op":"config.plan_discard"})).await;
        let req = request(&mut rx, json!({"op":"config.plan"})).await;
        respond(&shared, &req, json!({"op":"config.plan","view":plan()})).await;
        call.await.unwrap();
    }

    #[tokio::test]
    async fn config_revert_sends_the_exact_pending_digest() {
        let (consumer, mut rx) = consumer();
        let shared = consumer.shared.clone();
        let digest = subc_config::raw_digest(b"settings capture");
        let expected = digest.clone();
        let call = tokio::spawn(async move { consumer.config_revert(digest).await });
        let req = request(&mut rx, json!({"op":"config.revert","digest":expected})).await;
        respond(&shared, &req, json!({"op":"config.revert", "files":[{"path":"/settings/a.jsonc", "status":"restored", "future_extension":true}]})).await;
        call.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn config_apply_waits_for_the_operator_response_budget() {
        let (consumer, mut rx) = consumer();
        let shared = consumer.shared.clone();
        let digest = subc_config::raw_digest(b"apply");
        let expected_digest = digest.clone();
        let call = tokio::spawn(async move { consumer.config_apply(digest).await });
        let req = request(
            &mut rx,
            json!({"op":"config.apply","digest":expected_digest}),
        )
        .await;
        // Even a reply near the end of the daemon's review budget must be accepted.
        tokio::time::advance(Duration::from_secs(319)).await;
        assert!(!call.is_finished());
        respond(
            &shared,
            &req,
            json!({"op":"config.apply","generation":8,"restart_required":true}),
        )
        .await;
        assert_eq!(
            call.await.unwrap().unwrap(),
            ConfigApplyResponse {
                generation: 8,
                restart_required: true
            }
        );
    }

    #[tokio::test]
    async fn config_apply_never_takes_a_waiting_change_for_an_applied_one() {
        let sample: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../vectors/config-settings-v1/apply-waiting.json"
        ))
        .unwrap();
        for with_outcome in [true, false] {
            let (consumer, mut rx) = consumer();
            let shared = consumer.shared.clone();
            let digest = subc_config::raw_digest(b"apply");
            let expected = json!({"op":"config.apply","digest":digest});
            let call = tokio::spawn(async move {
                if with_outcome {
                    consumer.config_apply_outcome(digest).await
                } else {
                    consumer
                        .config_apply(digest)
                        .await
                        .map(ConfigApplyOutcome::Applied)
                }
            });
            let req = request(&mut rx, expected).await;
            respond(&shared, &req, sample["reply"].clone()).await;
            match call.await.unwrap() {
                Ok(ConfigApplyOutcome::Waiting { message }) if with_outcome => {
                    assert!(message.starts_with("This change waits for approval."));
                }
                Err(error) if !with_outcome => {
                    assert_eq!(error.code(), Some(WAITING_FOR_APPROVAL));
                }
                other => panic!("unexpected outcome {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn config_refusals_keep_codes_and_mutations_are_not_retried_after_loss() {
        for op in ["config.plan", "config.plan_discard", "config.apply"] {
            let (consumer, mut rx) = consumer();
            let shared = consumer.shared.clone();
            let call = tokio::spawn(async move {
                match op {
                    "config.plan" => consumer.config_plan(None, None).await.map(|_| ()),
                    "config.plan_discard" => {
                        consumer
                            .config_plan_discard(subc_config::raw_digest(b"plan"))
                            .await
                    }
                    _ => consumer
                        .config_apply(subc_config::raw_digest(b"plan"))
                        .await
                        .map(|_| ()),
                }
            });
            rx.recv().await.unwrap();
            shared.handle_generation_drop(1, "test connection lost".into());
            assert!(call.await.unwrap().is_err());
            assert!(rx.try_recv().is_err());
        }
        let (consumer, mut rx) = consumer();
        let shared = consumer.shared.clone();
        let call = tokio::spawn(async move { consumer.config_schema("missing").await });
        let req = request(&mut rx, json!({"op":"config.schema","module_id":"missing"})).await;
        let body = ErrorBody::new("unknown_module", "no such module");
        dispatch_frame(
            &shared,
            1,
            frame(FrameType::Error, req.header.corr, json!(body)),
        )
        .await;
        assert_eq!(
            call.await.unwrap().unwrap_err().code(),
            Some("unknown_module")
        );
    }

    #[tokio::test]
    async fn config_reads_retry_a_lost_reply_with_the_same_request() {
        let (consumer, mut rx) = consumer();
        let shared = consumer.shared.clone();
        let call = tokio::spawn(async move { consumer.config_modules().await });
        let first = rx.recv().await.unwrap();
        let key = first.pending.unwrap();
        assert!(shared.lock_inner().pending.remove(&key).is_some());
        let second = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.frame.body, second.frame.body);
        assert_ne!(first.frame.header.corr, second.frame.header.corr);
        respond(
            &shared,
            &second.frame,
            json!({"op":"config.modules","modules":[],"stamped":false}),
        )
        .await;
        assert!(call.await.unwrap().unwrap().modules.is_empty());
    }

    #[tokio::test]
    async fn config_reads_reject_mismatched_malformed_and_stream_end_replies() {
        for (kind, reply) in [
            (FrameType::Response, json!({"op":"config.plan_discard"})),
            (
                FrameType::Response,
                json!({"op":"config.modules","modules":"bad"}),
            ),
            (FrameType::StreamEnd, Value::Null),
        ] {
            let (consumer, mut rx) = consumer();
            let shared = consumer.shared.clone();
            let call = tokio::spawn(async move { consumer.config_modules().await });
            let req = request(&mut rx, json!({"op":"config.modules"})).await;
            dispatch_frame(&shared, 1, frame(kind, req.header.corr, reply)).await;
            assert!(call.await.unwrap().is_err());
        }
    }

    #[tokio::test]
    async fn config_watch_yields_resync_change_and_daemon_closure_reason() {
        let (consumer, mut rx) = consumer();
        let mut watch = consumer
            .config_watch(Some(vec!["demo".into()]))
            .await
            .unwrap();
        let req = request(&mut rx, json!({"op":"config.watch","modules":["demo"]})).await;
        let events = [
            json!({"op":"config.watch","event":"resync","modules":[],"stamped":false}),
            json!({"op":"config.watch","event":"change","module_id":"demo","status":"pending_activation","approved_generation":8}),
            json!({"op":"config.watch","event":"resync","modules":[],"stamped":true}),
        ];
        for event in &events {
            dispatch_frame(
                &consumer.shared,
                1,
                frame(FrameType::StreamData, req.header.corr, event.clone()),
            )
            .await;
        }
        let error = ErrorBody::new(
            "config_store_unavailable",
            "the settings store is unavailable",
        );
        dispatch_frame(
            &consumer.shared,
            1,
            frame(FrameType::Error, req.header.corr, json!(error)),
        )
        .await;
        assert_eq!(watch.ended().await, SubscriptionEnd::Error(error.clone()));
        for event in events {
            let expected: ConfigWatchResponse = serde_json::from_value(event).unwrap();
            assert_eq!(watch.next().await.unwrap(), Some(expected.event));
        }
        assert_eq!(
            watch.next().await.unwrap_err().code(),
            Some(error.code.as_str())
        );
        assert_eq!(watch.next().await.unwrap(), None);
        assert_eq!(watch.ended().await, SubscriptionEnd::Error(error));
    }

    #[tokio::test]
    async fn config_watch_projects_streams_project_vectors_and_replaces_rows() {
        let (consumer, mut rx) = consumer();
        let mut watch = consumer.config_watch_projects(None).await.unwrap();
        let expected: Value = serde_json::from_str(include_str!(
            "../../../../vectors/config-settings-v1/project-watch.request.json"
        ))
        .unwrap();
        let req = request(&mut rx, expected).await;
        let events = [
            include_str!("../../../../vectors/config-settings-v1/project-watch.resync.json"),
            include_str!("../../../../vectors/config-settings-v1/project-watch.change.json"),
            include_str!("../../../../vectors/config-settings-v1/project-watch.drop.resync.json"),
        ];
        let mut rows = Vec::new();
        for (index, event) in events.into_iter().enumerate() {
            let body: Value = serde_json::from_str(event).unwrap();
            assert!(
                dispatch_frame(
                    &consumer.shared,
                    1,
                    frame(FrameType::StreamData, req.header.corr, body.clone()),
                )
                .await
            );
            let event = watch.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::to_value(ConfigWatchResponse::new(event.clone())).unwrap(),
                body
            );
            match event {
                ConfigWatchEvent::Resync { modules, .. } => {
                    rows = modules;
                    if index == 0 {
                        assert_eq!(rows.len(), 4);
                        assert_eq!(rows[2].project_id.as_deref(), Some("B"));
                        assert_eq!(rows[2].workspace_id.as_deref(), Some("W"));
                        assert_eq!(rows[3].module_id, "daemon");
                        assert_eq!(rows[3].project_id, None);
                    }
                }
                ConfigWatchEvent::Change {
                    project_id,
                    workspace_id,
                    file_error,
                    ..
                } => {
                    assert_eq!(project_id.as_deref(), Some("B"));
                    assert_eq!(workspace_id.as_deref(), Some("W"));
                    assert_eq!(file_error.unwrap().code, "bound_violated");
                }
                other => panic!("unexpected settings watch event: {other:?}"),
            }
        }
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].project_id, None);
        assert_eq!(rows[1].project_id.as_deref(), Some("A"));
        assert_eq!(rows[1].workspace_id.as_deref(), Some("W"));
        assert_eq!(rows[1].file_error.as_ref().unwrap().code, "value_invalid");
        assert_eq!(rows[2].module_id, "daemon");
        assert_eq!(rows[2].project_id, None);
    }

    #[tokio::test]
    async fn config_watch_projects_exposes_file_error_layer_and_path() {
        let (consumer, mut rx) = consumer();
        let mut watch = consumer.config_watch_projects(None).await.unwrap();
        let req = request(&mut rx, json!({"op":"config.watch","projects":true})).await;
        let path = "/home/example/workspace/project/.cortexkit/demo.jsonc";
        dispatch_frame(
            &consumer.shared,
            1,
            frame(
                FrameType::StreamData,
                req.header.corr,
                json!({
                    "op":"config.watch", "event":"resync", "stamped":false, "modules":[
                        {"module_id":"demo","gated":true,"status":"unstamped","project_id":"p",
                         "file_error":{"code":"value_invalid","message":"invalid settings",
                                       "layer":"project","path":path,"future":true}}
                    ]
                }),
            ),
        )
        .await;
        let Some(ConfigWatchEvent::Resync { modules, .. }) = watch.next().await.unwrap() else {
            panic!("expected project watch resync");
        };
        let error = modules[0].file_error.as_ref().unwrap();
        assert_eq!(error.layer, Some(ConfigFileErrorLayer::Project));
        assert_eq!(error.path.as_deref(), Some(path));
    }

    #[tokio::test]
    async fn config_show_gives_notes_only_to_a_caller_that_asks_for_them() {
        let (consumer, mut rx) = consumer();
        let shared = consumer.shared.clone();
        let call = tokio::spawn(async move {
            let plain = consumer.config_show("demo", None, None).await.unwrap();
            let noted = consumer.config_show_with_notes("demo", None, None).await;
            (plain, noted.unwrap())
        });
        for _ in 0..2 {
            let req = request(&mut rx, json!({"op":"config.show","module_id":"demo"})).await;
            respond(&shared, &req, json!({"op":"config.show","module_id":"demo","stamped":true,"base_generation":7,"effective":{"limit":8},"sources":{},"layers":[],
                "notes":[{"path":"/limit","code":"new","message":"New in version 2."}]})).await;
        }
        let (plain, (noted, notes)) = call.await.unwrap();
        assert_eq!(plain, noted);
        assert_eq!(plain.effective, json!({"limit": 8}));
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].message, "New in version 2.");
    }

    #[tokio::test]
    async fn config_file_errors_are_exposed_in_reads_and_watch_recovery() {
        let (consumer, mut rx) = consumer();
        let shared = consumer.shared.clone();
        let call = tokio::spawn(async move {
            let modules = consumer.config_modules().await.unwrap();
            let show = consumer.config_show("demo", None, None).await.unwrap();
            (consumer, modules, show)
        });
        let error = json!({"code":"input_unavailable","message":"configuration input could not be captured","future":true});
        let req = request(&mut rx, json!({"op":"config.modules"})).await;
        respond(&shared, &req, json!({"op":"config.modules","stamped":true,"modules":[{"module_id":"demo","gated":true,"status":"adopted","file_error":error}]})).await;
        let req = request(&mut rx, json!({"op":"config.show","module_id":"demo"})).await;
        respond(&shared, &req, json!({"op":"config.show","module_id":"demo","stamped":true,"base_generation":7,"effective":{"limit":8},"sources":{},"layers":[],"file_error":error})).await;
        let (consumer, modules, shown) = call.await.unwrap();
        let expected = ConfigFileError::new(
            "input_unavailable",
            "configuration input could not be captured",
        );
        assert_eq!(modules.modules[0].file_error.as_ref(), Some(&expected));
        assert_eq!(shown.file_error.as_ref(), Some(&expected));
        assert_eq!(shown.effective, json!({"limit":8}));
        let mut watch = consumer.config_watch(None).await.unwrap();
        let req = request(&mut rx, json!({"op":"config.watch"})).await;
        dispatch_frame(&consumer.shared, 1, frame(FrameType::StreamData, req.header.corr, json!({"op":"config.watch","event":"change","module_id":"demo","status":"adopted","file_error":error}))).await;
        assert!(
            matches!(watch.next().await.unwrap(), Some(ConfigWatchEvent::Change {file_error:Some(found), ..}) if found == expected)
        );
        dispatch_frame(
            &consumer.shared,
            1,
            frame(
                FrameType::StreamData,
                req.header.corr,
                json!({"op":"config.watch","event":"change","module_id":"demo","status":"adopted"}),
            ),
        )
        .await;
        assert!(matches!(
            watch.next().await.unwrap(),
            Some(ConfigWatchEvent::Change {
                file_error: None,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn config_watch_distinguishes_connection_loss_cancellation_and_clean_end() {
        let (consumer, mut rx) = consumer();
        let mut watch = consumer.config_watch(None).await.unwrap();
        request(&mut rx, json!({"op":"config.watch"})).await;
        consumer
            .shared
            .handle_generation_drop(1, "test connection lost".into());
        assert_eq!(watch.ended().await, SubscriptionEnd::ConnectionLost);
        assert!(watch.next().await.is_err());

        let (consumer, mut rx) = self::consumer();
        let mut watch = consumer.config_watch(None).await.unwrap();
        let req = request(&mut rx, json!({"op":"config.watch"})).await;
        watch.unsubscribe().unwrap();
        assert_eq!(watch.ended().await, SubscriptionEnd::Cancelled);
        assert_eq!(watch.next().await.unwrap(), None);
        let cancel = rx.recv().await.unwrap().frame;
        assert_eq!(cancel.header.ty, FrameType::Cancel);
        assert_eq!(cancel.header.channel, 0);
        assert_eq!(cancel.header.corr, req.header.corr);

        let mut watch = consumer.config_watch(None).await.unwrap();
        let req = request(&mut rx, json!({"op":"config.watch"})).await;
        dispatch_frame(
            &consumer.shared,
            1,
            frame(FrameType::StreamEnd, req.header.corr, Value::Null),
        )
        .await;
        assert_eq!(watch.ended().await, SubscriptionEnd::StreamEnd);
        assert_eq!(watch.next().await.unwrap(), None);

        let watch = consumer.config_watch(None).await.unwrap();
        let req = request(&mut rx, json!({"op":"config.watch"})).await;
        drop(watch);
        let cancel = rx.recv().await.unwrap().frame;
        assert_eq!(cancel.header.ty, FrameType::Cancel);
        assert_eq!(cancel.header.corr, req.header.corr);
    }

    #[tokio::test]
    async fn config_watch_rejects_malformed_events_and_cancels() {
        let (consumer, mut rx) = consumer();
        let mut watch = consumer.config_watch(None).await.unwrap();
        let req = request(&mut rx, json!({"op":"config.watch"})).await;
        dispatch_frame(
            &consumer.shared,
            1,
            frame(
                FrameType::StreamData,
                req.header.corr,
                json!({"op":"another.watch","event":"resync","modules":[],"stamped":false}),
            ),
        )
        .await;
        assert!(watch.next().await.is_err());
        assert_eq!(watch.ended().await, SubscriptionEnd::Cancelled);
        assert_eq!(rx.recv().await.unwrap().frame.header.ty, FrameType::Cancel);
    }
}
