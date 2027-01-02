use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use subc_control::{
    ChildResourceUnavailableReason, ChildResourceUsage, ObservedHealth, ObservedHealthReason,
    StderrCaptureState, StderrTail, StderrTailEntry, SupervisorEntry, SupervisorHealthReport,
    SupervisorHealthStatus, TerminalDisposition, TerminalEntry, TerminalExitKind, TerminalHistory,
};

use crate::machine::Held;
use crate::setup::{
    callosum::{self, Hub},
    restart_wait::AFTER_DRAIN,
    Component,
};

use super::{
    host::{DoctorDaemon, RpcError, RpcResult, SettingNotes},
    report::{
        one_line, Finding, Layer, LogTailRecord, Severity, TailEntry, TailSource, TailStatus,
    },
    DoctorHost, LogFallback, LogFallbackRead,
};

pub(super) const LIST: &str = "supervisor.list";
pub(super) const HEALTH: &str = "supervisor.health";
pub(super) const VAULT_LOCKED: &str = "vault.locked";
const TERMINALS: &str = "supervisor.terminals";
const TAIL: &str = "supervisor.stderr_tail";
const LOG_FALLBACK: &str = "log fallback";

pub(super) fn settings_view_problems(
    rows: Vec<subc_control::config::ConfigModule>,
) -> Vec<Finding> {
    use subc_protocol::config::ConfigViewScope;

    let mut findings = Vec::new();
    // The project folders are the same for every module, so a scan that wasn't
    // complete is one fact about this computer and gets one finding.
    let mut unscanned = std::collections::BTreeSet::new();
    for row in rows {
        let module = &row.module_id;
        let name = Component::module_name(None, module);
        let mut sources = std::collections::BTreeSet::new();
        let problems = row.problems.view_problems;
        for problem in &problems {
            // Report the user view, not the projects that inherit its refusal.
            // A different file is a different source, even for the same key.
            if problem.scope == ConfigViewScope::Project
                && (problem.file.is_some() || problem.pointer.is_some())
                && problems.iter().any(|user| {
                    user.scope == ConfigViewScope::User
                        && user.file == problem.file
                        && user.pointer == problem.pointer
                        && user.code == problem.code
                        && user.rule == problem.rule
                        && user.detail == problem.detail
                })
            {
                continue;
            }
            // Inherited problems can repeat across many project views.
            if let Some(file) = &problem.file {
                if !sources.insert((
                    file.clone(),
                    problem.pointer.clone(),
                    problem.code.clone(),
                    problem.detail.clone(),
                )) {
                    continue;
                }
            }
            let scope = problem.scope.as_str();
            let reason = match problem.code.as_str() {
                "value_invalid" => "has a value this version refuses".to_owned(),
                "unknown_key" => "is no longer a setting".to_owned(),
                code => format!("no longer fits this version ({code})"),
            };
            let location = match (problem.file.as_deref(), problem.project_id.as_deref()) {
                (Some(file), _) => format!("`{file}`"),
                (None, Some(project)) => format!("the saved settings in project {project}"),
                (None, None) => "the saved settings".to_owned(),
            };
            let summary = if let Some(detail) = problem.detail.as_deref() {
                match problem.file.as_deref() {
                    Some(file) => format!("{name}: in `{file}`, {detail}."),
                    None => format!("{name}: {detail}."),
                }
            } else {
                match (problem.pointer.as_deref(), problem.file.as_deref()) {
                    (Some(key), Some(file)) => format!(
                        "{name}: the saved {scope} setting `{key}` {reason}. Remove or rename `{key}` in `{file}`."
                    ),
                    (Some(key), None) => format!(
                        "{name}: the saved {scope} setting `{key}` {reason}. Check {location}."
                    ),
                    (None, _) => {
                        let what = match problem.code.as_str() {
                            "value_invalid" => "a value this version refuses".to_owned(),
                            "unknown_key" => "a setting this version doesn't have".to_owned(),
                            code => format!("something this version doesn't accept ({code})"),
                        };
                        format!("{name}: the saved {scope} settings were refused because they contain {what}. Check {location}.")
                    }
                }
            };
            findings.push(
                Finding::new(
                    "module.config_view_problem",
                    Layer::Module,
                    Severity::Warning,
                    summary,
                    problem,
                )
                .for_module(module),
            );
        }
        if row.problems.project_scan_incomplete {
            unscanned.insert(module.clone());
        }
        if let Some(more) = row.problems.more_view_problems {
            findings.push(Finding::new(
                "module.config_view_problems_partial", Layer::Module, Severity::Warning,
                format!("{name}: not all settings problems fit in the report; fix the listed problems and check again."),
                json!({"more_view_problems": more}),
            ).for_module(module));
        }
    }
    if !unscanned.is_empty() {
        findings.push(Finding::new(
            "module.config_project_scan_incomplete", Layer::Module, Severity::Warning,
            "Some project settings could not be checked; check Settings again when the project folders are available.",
            json!({"modules": unscanned}),
        ));
    }
    findings
}

/// The report names this many lines of a module's settings files. The rest is in
/// `ck config status`.
const MOST_UNUSED_LINES: usize = 10;

/// Lines of settings files that this computer leaves out. A lost limit
/// is a warning; the others only say why a setting has no effect here.
pub(super) fn unused_project_settings(notes: SettingNotes) -> Vec<Finding> {
    use subc_config::Layer as SettingsLayer;
    let mut findings = Vec::new();
    for (module, notes) in notes {
        let mut notes: Vec<_> = notes
            .into_iter()
            .filter(|note| {
                matches!(
                    note.layer,
                    Some(SettingsLayer::User | SettingsLayer::Workspace | SettingsLayer::Project)
                )
            })
            .collect();
        notes.sort_by_key(|note| !note.warning);
        let name = Component::module_name(None, &module);
        let severity = |warning| {
            if warning {
                Severity::Warning
            } else {
                Severity::Info
            }
        };
        let rest = notes.split_off(notes.len().min(MOST_UNUSED_LINES));
        for note in notes {
            let (code, file) = match note.layer {
                Some(SettingsLayer::User) => (
                    "module.user_setting_unused",
                    format!("your {module}.jsonc file"),
                ),
                Some(SettingsLayer::Workspace) => (
                    "module.workspace_setting_unused",
                    match &note.workspace_id {
                        Some(id) => {
                            format!("the .cortexkit/{module}.jsonc file for workspace {id}")
                        }
                        None => format!("a workspace's .cortexkit/{module}.jsonc file"),
                    },
                ),
                _ => (
                    "module.project_setting_unused",
                    format!(
                        "the settings file of project {}",
                        note.project_id.as_deref().unwrap_or("a project")
                    ),
                ),
            };
            let place = if note.path.is_empty() {
                String::new()
            } else {
                format!(", `{}`", note.path)
            };
            findings.push(
                Finding::new(
                    code,
                    Layer::Module,
                    severity(note.warning),
                    format!("{name}: in {file}{place}: {}", note.message),
                    &note,
                )
                .for_module(&module),
            );
        }
        if !rest.is_empty() {
            let projects_only = rest
                .iter()
                .all(|note| note.layer == Some(SettingsLayer::Project));
            let files = if projects_only {
                "projects' settings files"
            } else {
                "settings files"
            };
            findings.push(
                Finding::new(
                    if projects_only {
                        "module.project_settings_unused_partial"
                    } else {
                        "module.settings_unused_partial"
                    },
                    Layer::Module,
                    severity(rest.iter().any(|note| note.warning)),
                    format!(
                        "{name}: this computer doesn't use {} more lines of {files}. See `ck config status`.",
                        rest.len()
                    ),
                    json!({"more_unused_lines": rest.len()}),
                )
                .for_module(&module),
            );
        }
    }
    findings
}

/// The vault's own health metric says that it can't open. That is
/// one problem of this computer, and the modules that read the vault follow from
/// it.
pub(super) fn locked_vault(
    modules: &[SupervisorEntry],
    health: &[SupervisorHealthReport],
) -> Option<Finding> {
    const COMMAND: &str = "ck auth unlock";
    let vault = Component::Claustrum.module_id()?;
    modules
        .iter()
        .find(|module| module.module_id == vault && module.enabled && module.live)?;
    let health = health
        .iter()
        .find(|health| health.entry().module_id == vault)?;
    let report = health.entry();
    let locked = report.metrics.as_ref()?.get("locked")?.as_str()?;
    let (summary, evidence) = if locked == crate::setup::vault_password::PASSWORD_NEEDED {
        (
            format!(
                "{} Enter its password: `{COMMAND}`",
                crate::setup::left_over::VAULT_LOCKED
            ),
            json!({"locked": locked, "command": COMMAND}),
        )
    } else {
        (
            crate::setup::vault_password::closed_summary(locked, report.summary.as_deref()),
            json!({"locked": locked}),
        )
    };
    Some(
        Finding::new(
            VAULT_LOCKED,
            Layer::Service,
            Severity::Error,
            summary,
            evidence,
        )
        .with_origin(health.causes(), vault),
    )
}

pub(super) const COMPUTER_COPIED: &str = "service.copied_computer";
pub(super) const COMPUTER_REPLACED: &str = "service.replaced_computer";
pub(super) const COMPUTER_NEEDS_SIGN_IN: &str = "service.computer_needs_sign_in";

/// A computer decision or sign-in can stop multiple modules for one reason.
pub(super) fn held_computer(modules: &[SupervisorEntry]) -> Option<Finding> {
    let held = Held::in_entries(modules)?;
    let id = match held {
        Held::Copied => COMPUTER_COPIED,
        Held::Replaced => COMPUTER_REPLACED,
        Held::NeedsSignIn => COMPUTER_NEEDS_SIGN_IN,
    };
    let evidence = json!({"code": held.code(), "command": held.command()});
    let finding = Finding::new(id, Layer::Service, Severity::Error, held.line(), evidence);
    Some(finding.because(held.cause()))
}

pub(super) fn is_held_computer(finding: &Finding) -> bool {
    [COMPUTER_COPIED, COMPUTER_REPLACED, COMPUTER_NEEDS_SIGN_IN].contains(&finding.id.as_str())
}

pub(super) fn hub_finding(
    daemon: &dyn DoctorDaemon,
    deadline: Instant,
) -> RpcResult<Option<Finding>> {
    let body = daemon.callosum_devices(deadline)?;
    match callosum::hub(&body) {
        Ok(Hub::Missing) => (),
        Ok(hub @ (Hub::ThisComputer | Hub::Other)) => {
            return Ok(daemon
                .hub_reconcile_status(deadline)
                .ok()
                .filter(|reply| reply["result"]["state"] == "pending_review")
                .and_then(|_| split_list(&body, hub)));
        }
        _ => return Ok(None),
    }
    let paired = callosum::has_other_computer(&body).ok();
    let remedy = match paired {
        Some(false) => "ck upgrade",
        Some(true) => "ck callosum hub set <computer>",
        None => {
            "ck upgrade if no other computer is paired, or ck callosum hub set <computer> otherwise"
        }
    };
    Ok(Some(Finding::new(
        "module.hub_not_set_up",
        Layer::Module,
        Severity::Info,
        format!("No main computer yet. Shared rooms, Fonso locations, and memory sharing are waiting for one. Run {remedy}."),
        json!({"other_computer_paired": paired, "remedy": remedy}),
    ).for_module(callosum::MODULE)))
}

fn split_list(roster: &Value, hub: Hub) -> Option<Finding> {
    let roster = roster.get("result").unwrap_or(roster);
    let (summary, remedy) = if hub == Hub::ThisComputer {
        // The fingerprint also works when this computer has no name or shares one.
        let fingerprint = roster["self"]["fingerprint"].as_str().filter(|fp| {
            fp.len() == 32 && fp.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })?;
        (
            callosum::out_of_sync_with_earlier_state(fingerprint),
            callosum::split_list_remedy(Some(fingerprint)),
        )
    } else {
        let fingerprint = roster["hub"]["fingerprint"].as_str();
        let name = roster["devices"]
            .as_array()
            .and_then(|devices| {
                devices
                    .iter()
                    .find(|row| fingerprint.is_some() && row["fingerprint"].as_str() == fingerprint)
            })
            .and_then(|row| row["name"].as_str());
        (
            callosum::out_of_sync(name),
            callosum::split_list_remedy(name),
        )
    };
    Some(
        Finding::new(
            "module.shared_list_split",
            Layer::Module,
            Severity::Warning,
            summary,
            json!({"remedy": remedy}),
        )
        .for_module("entorhinal"),
    )
}

pub(super) fn collect_modules(
    daemon: Arc<dyn DoctorDaemon>,
    modules: &[SupervisorEntry],
    cutoff: Instant,
    budget: Duration,
) -> ModuleReads {
    let mut reads = ModuleReads(modules.iter().map(|_| ModuleRead::default()).collect());
    if modules.is_empty() {
        return reads;
    }

    let (sender, receiver) = mpsc::channel();
    let mut jobs = Vec::new();
    for (index, module) in modules.iter().enumerate() {
        if module.enabled {
            jobs.push((index, module.module_id.clone(), JobKind::Terminals));
        }
    }
    let max_bytes = (64 * 1024 / modules.len()) as u32;
    for (index, module) in modules.iter().enumerate() {
        jobs.push((index, module.module_id.clone(), JobKind::Tail));
    }
    let (jobs, next) = (Arc::new(jobs), Arc::new(AtomicUsize::new(0)));
    for _ in 0..8.min(jobs.len()) {
        let (sender, jobs, next, daemon) =
            (sender.clone(), jobs.clone(), next.clone(), daemon.clone());
        thread::spawn(move || {
            while Instant::now() < cutoff {
                let Some((index, module, kind)) = jobs.get(next.fetch_add(1, Ordering::Relaxed))
                else {
                    break;
                };
                let start = Instant::now();
                if start >= cutoff {
                    break;
                }
                let deadline = cutoff.min(start + budget);
                let result = match kind {
                    JobKind::Terminals => JobResult::Terminals(daemon.terminals(module, deadline)),
                    JobKind::Tail => {
                        JobResult::Tail(daemon.stderr_tail(module, 20, max_bytes, deadline))
                    }
                };
                if Instant::now() <= deadline && sender.send((*index, result)).is_err() {
                    break;
                }
            }
        });
    }
    drop(sender);
    while let Ok((index, result)) =
        receiver.recv_timeout(cutoff.saturating_duration_since(Instant::now()))
    {
        match result {
            JobResult::Terminals(result) => reads.0[index].terminals = Some(result),
            JobResult::Tail(result) => reads.0[index].tail = Some(result),
        }
    }
    reads
}

enum JobKind {
    Terminals,
    Tail,
}
enum JobResult {
    Terminals(RpcResult<TerminalHistory>),
    Tail(RpcResult<StderrTail>),
}

#[derive(Default)]
pub(super) struct ModuleReads(Vec<ModuleRead>);

#[derive(Default)]
struct ModuleRead {
    terminals: Option<RpcResult<TerminalHistory>>,
    tail: Option<RpcResult<StderrTail>>,
}

pub(super) struct ModuleFindings {
    pub(super) findings: Vec<Finding>,
    pub(super) tails: Vec<LogTailRecord>,
    pub(super) lost_at: Option<&'static str>,
}

impl ModuleReads {
    pub(super) fn findings(
        self,
        modules: &[SupervisorEntry],
        health: &[SupervisorHealthReport],
        now_ms: u64,
    ) -> ModuleFindings {
        let mut result = ModuleFindings {
            findings: Vec::new(),
            tails: Vec::new(),
            lost_at: None,
        };
        let health = health
            .iter()
            .map(|health| (health.entry().module_id.as_str(), health))
            .collect::<std::collections::BTreeMap<_, _>>();
        for (module, reads) in modules.iter().zip(self.0) {
            let id = module.module_id.as_str();
            let tail = match reads.tail.unwrap_or(Err(RpcError::TimedOut)) {
                Ok(tail) => stderr_tail(id, tail),
                Err(error) => {
                    let (status, reason) = match error {
                        RpcError::TimedOut => (TailStatus::RequestTimedOut, None),
                        RpcError::Failed(message) | RpcError::Refused(message, _) => {
                            (TailStatus::RequestFailed, Some(message))
                        }
                        RpcError::ConnectionLost => {
                            result.lost_at.get_or_insert(TAIL);
                            (
                                TailStatus::RequestFailed,
                                Some("The pass's daemon connection was lost".into()),
                            )
                        }
                    };
                    LogTailRecord {
                        reason,
                        ..LogTailRecord::empty(id, TailSource::StderrTail, status)
                    }
                }
            };
            let history = if module.enabled {
                match reads.terminals.unwrap_or(Err(RpcError::TimedOut)) {
                    Ok(history) => Some(history),
                    Err(error) => {
                        if matches!(error, RpcError::ConnectionLost) {
                            result.lost_at = Some(TERMINALS);
                        }
                        result
                            .findings
                            .push(rpc_finding(TERMINALS, Some(id), error));
                        None
                    }
                }
            } else {
                None
            };
            result.findings.extend(classify(
                module,
                health.get(id).copied(),
                history.as_ref(),
                &tail,
                now_ms,
            ));
            result.tails.push(tail);
        }
        result
    }
}

pub(super) fn rpc_finding(check: &'static str, module: Option<&str>, error: RpcError) -> Finding {
    let mut severity = if check == LIST {
        Severity::Error
    } else {
        Severity::Warning
    };
    let mut origin = None;
    let (timed_out, message) = match error {
        RpcError::TimedOut => {
            if check != HEALTH {
                severity = Severity::Error;
            }
            (
                check != HEALTH,
                "The check did not answer before its deadline".into(),
            )
        }
        RpcError::Failed(error) => (false, error),
        RpcError::Refused(message, causes) => {
            origin = Some(causes);
            (false, message)
        }
        RpcError::ConnectionLost => (false, "The pass's daemon connection was lost".into()),
    };
    Finding::check(Layer::Module, severity, timed_out, check, module, message)
        .with_origin(origin.as_ref(), "subc")
}

pub(super) fn stopped_by_operator(module: &SupervisorEntry) -> bool {
    !module.enabled && module.configured_enabled == Some(true)
}

pub(super) fn bus_server_failed(modules: &[SupervisorEntry]) -> bool {
    modules.iter().any(|module| {
        module.module_id == crate::setup::NATS_SERVER_MODULE
            && module.enabled
            && !module.live
            && matches!(module.state.as_str(), "failed" | "restarting")
            && module.admission_refused.is_none()
            && module.waiting_for_previous_pid.is_none()
    })
}

pub(super) fn bus_port_in_use(port: u16, program: Option<String>) -> Finding {
    let cause = match program.as_deref() {
        Some(program) => format!("{program} uses port {port}"),
        None => format!("port {port} is in use"),
    };
    Finding::new(
        "module.bus_port_in_use",
        Layer::Module,
        Severity::Error,
        format!("The message bus cannot start: {cause}. Run `ck setup` again."),
        json!({"port": port, "program": program}),
    )
    .for_module(crate::setup::NATS_SERVER_MODULE)
}

/// What helps against a part that is stuck. The service owns the old process and
/// waits for its end, so `ck module restart` would wait behind it.
pub(super) const RESTART_ALL: &str = "ck stack restart";

/// How long the service has seen a part not ready before it calls that a
/// problem, which is when `since_ms` begins.
const NOT_READY_BEFORE_REPORT_MS: u64 = 120_000;

/// Whether the service waits for a part that won't come back by itself: its stop
/// takes longer than it may, or it isn't ready and has no process.
fn is_stuck(module: &SupervisorEntry, observed: Option<&ObservedHealth>, now_ms: u64) -> bool {
    // It still works and may take minutes.
    if module.accepting_drain == Some(true) {
        return false;
    }
    let not_ready_ms = observed
        .filter(|observed| observed.reason == Some(ObservedHealthReason::NotReady))
        .map(|observed| {
            now_ms
                .saturating_sub(observed.since_ms)
                .saturating_add(NOT_READY_BEFORE_REPORT_MS)
        });
    let no_process = matches!(
        module.resources,
        Some(ChildResourceUsage::Unavailable {
            reason: ChildResourceUnavailableReason::NotRunning
        })
    );
    let stop_ms = module
        .drain_timeout_ms
        .unwrap_or(subc_daemon::DEFAULT_DRAIN_TIMEOUT.as_millis() as u64)
        .saturating_add(AFTER_DRAIN.as_millis() as u64);
    match module.state.as_str() {
        "draining" => not_ready_ms.is_some_and(|ms| ms > stop_ms),
        "restarting" => {
            // Between two starts, the service waits for this long at most.
            let start_ms = stop_ms.max(module.restart_max_backoff_ms.unwrap_or(0));
            not_ready_ms.is_some_and(|ms| ms > start_ms)
                || module
                    .last_exit_ms
                    .is_some_and(|at| now_ms.saturating_sub(at) > start_ms)
        }
        _ => not_ready_ms.is_some() && no_process,
    }
}

pub(super) fn classify(
    module: &SupervisorEntry,
    health: Option<&SupervisorHealthReport>,
    history: Option<&TerminalHistory>,
    tail: &LogTailRecord,
    now_ms: u64,
) -> Vec<Finding> {
    let id = module.module_id.as_str();
    let name = Component::module_name(None, id);
    let origin = health
        .filter(|report| report.entry().status != SupervisorHealthStatus::Ok)
        .and_then(SupervisorHealthReport::causes);
    let finding = |key, severity, summary: String, mut evidence: Value| {
        evidence["tail"] = json!(tail.preview());
        Finding::new(key, Layer::Module, severity, one_line(&summary), evidence).for_module(id)
    };

    if let Some(stopped) = module
        .stopped
        .as_ref()
        .filter(|reason| reason.code == subc_control::stopped_codes::RESTORE_RECORD_LOST)
    {
        return vec![finding(
            "module.restore_record_lost",
            Severity::Error,
            stopped.message.clone(),
            json!({
                "code": stopped.code,
            }),
        )];
    }
    if Held::of_entry(module).is_some() {
        // One finding speaks for all of them.
        return Vec::new();
    }
    if !module.enabled {
        return if stopped_by_operator(module) {
            vec![finding(
                "module.stopped_by_operator",
                Severity::Info,
                format!("{name} was stopped by an operator; a service restart undoes the stop"),
                json!({"state": module.state, "enabled": false, "configured_enabled": true}),
            )]
        } else {
            Vec::new()
        };
    }

    let mut findings = Vec::new();
    let observed = health
        .and_then(SupervisorHealthReport::observed)
        .or(module.observed.as_ref())
        .filter(|entry| entry.state == subc_control::ObservedHealthState::Unhealthy);
    let stuck = is_stuck(module, observed, now_ms);
    if let Some(observed) = observed {
        let detail = observed
            .detail
            .as_deref()
            .unwrap_or("the CortexKit service observed calls not working");
        let mut evidence =
            json!({"state": module.state, "health": module.health, "observed": observed});
        if stuck {
            evidence["remedy"] = json!(RESTART_ALL);
        }
        findings.push(
            finding(
                "module.observed_unhealthy",
                Severity::Error,
                format!("{name}: {}", without_zero(detail)),
                evidence,
            )
            .with_origin(origin, id),
        );
    }

    let recent = history
        .into_iter()
        .flat_map(|history| &history.entries)
        .filter(|entry| (now_ms.saturating_sub(10 * 60 * 1000)..=now_ms).contains(&entry.at_ms))
        .collect::<Vec<_>>();
    if let (Some(count @ 3..), Some(window)) = (module.restart_count, module.restart_window_secs) {
        if recent
            .iter()
            .filter(|entry| is_crash(entry))
            .take(3)
            .count()
            == 3
        {
            let exits: Vec<_> = recent.iter().map(|entry| {
                json!({"at_ms": entry.at_ms, "code": entry.exit_code, "signal": entry.exit_signal, "kind": entry.exit_kind})
            }).collect();
            findings.push(finding(
                "module.crash_loop",
                Severity::Error,
                format!("{name} crashed at least three times in ten minutes"),
                json!({
                    "restart_count": count, "max_restarts": module.max_restarts, "restart_window_secs": window,
                    "exits": exits, "lifetime_restarts": module.lifetime_restarts,
                }),
            ));
            return findings;
        }
    }

    let refused = module.stopped.as_ref().filter(|stopped| {
        stopped.is_refusal()
            && stopped.code != subc_control::stopped_codes::REGISTRATION_CHANNEL_UNSUPPORTED
    });
    if let Some(stopped) = refused {
        findings.push(finding(
            "module.refused",
            Severity::Error,
            format!("{name} is stopped. {}", stopped.message),
            json!({"code": stopped.code, "message": stopped.message}),
        ));
    }
    if let Some(reason) = &module.admission_refused {
        let explanation = if reason == "registration_channel_unsupported" {
            " (the module lacks its support declaration)"
        } else {
            ""
        };
        findings.push(finding(
            "module.admission_refused",
            Severity::Error,
            format!("CortexKit service refused to admit {name}: {reason}{explanation}"),
            json!({"reason": reason}),
        ));
    }

    let state = module.state.as_str();
    let state_finding = match state {
        "running" | "stopped" | "disabled" => None,
        "failed" if module.admission_refused.is_some() || refused.is_some() => None,
        "failed" => Some(("module.failed", Severity::Error)),
        "unresponsive" => Some(("module.unresponsive", Severity::Error)),
        "starting" => Some(("module.starting", Severity::Info)),
        "restarting" => Some(("module.restarting", Severity::Info)),
        "draining" => Some(("module.draining", Severity::Info)),
        _ => Some(("module.unknown_state", Severity::Warning)),
    };
    if let Some((code, mut severity)) = state_finding {
        let summary = if code == "module.unknown_state" {
            format!("{name} reported an unknown state {state:?}")
        } else {
            format!("{name} is {state}")
        };
        let mut evidence = json!({"state": state});
        // The service's own observation is an error already and names the way out.
        if stuck && observed.is_none() {
            severity = Severity::Warning;
            evidence["remedy"] = json!(RESTART_ALL);
        }
        findings.push(finding(code, severity, summary, evidence));
    }

    if state == "running" && module.last_probe_ms.is_some() {
        let health = health.map(SupervisorHealthReport::entry);
        let reported = module
            .observed
            .as_ref()
            .and_then(|observed| observed.module_status)
            .unwrap_or(module.health);
        let verdict = match reported {
            SupervisorHealthStatus::Failing | SupervisorHealthStatus::Unresponsive => {
                Some(("module.unhealthy", Severity::Error, "unhealthy"))
            }
            SupervisorHealthStatus::Degraded => {
                Some(("module.degraded", Severity::Warning, "degraded"))
            }
            _ => None,
        };
        if let Some((code, severity, description)) = verdict {
            let mut evidence = json!({
                "state": state, "health": reported, "last_probe_ms": module.last_probe_ms,
                "detail": health.and_then(|entry| entry.detail.as_ref()),
                "consecutive_failures": health.map(|entry| entry.consecutive_failures),
                "last_action": health.and_then(|entry| entry.last_action.as_ref()).map(snake_case_value),
            });
            // Only a module that sent a summary adds the key, so other reports
            // keep their shape.
            if let Some(summary) = health.and_then(|entry| entry.summary.as_ref()) {
                evidence["summary"] = json!(summary);
            }
            findings.push(
                finding(code, severity, format!("{name} is {description}"), evidence)
                    .with_origin(origin, id),
            );
        }
    }

    if !module.live && state != "starting" && findings.is_empty() {
        let last_exit = module.last_exit_ms.map(|at_ms| {
            json!({
                "at_ms": at_ms, "code": module.last_exit_code, "signal": module.last_exit_signal,
                "kind": module.last_exit_kind,
            })
        });
        findings.push(finding(
            "module.not_serving",
            Severity::Warning,
            format!("{name} is not serving"),
            json!({"state": state, "last_exit": last_exit}),
        ));
    }
    findings
}

/// The service counts the calls that a part refused. Nobody has to read that
/// there were none.
pub(super) fn without_zero(detail: &str) -> &str {
    detail.strip_suffix("; 0 calls refused").unwrap_or(detail)
}

fn snake_case_value(value: impl serde::Serialize) -> Value {
    match json!(value) {
        Value::String(text) => Value::String(text.replace('-', "_")),
        other => other,
    }
}

fn is_crash(entry: &TerminalEntry) -> bool {
    if matches!(
        entry.disposition,
        TerminalDisposition::Stopped
            | TerminalDisposition::Disabled
            | TerminalDisposition::DaemonShutdown
    ) {
        return false;
    }
    match entry.exit_kind.as_ref() {
        Some(TerminalExitKind::Crash) => true,
        None => matches!(
            entry.disposition,
            TerminalDisposition::Restarting | TerminalDisposition::Failed
        ),
        _ => false,
    }
}

pub(super) fn stderr_tail(module: &str, tail: StderrTail) -> LogTailRecord {
    let (status, reason) = match tail.capture {
        StderrCaptureState::Captured => (TailStatus::Captured, None),
        StderrCaptureState::Incomplete { reason } => (TailStatus::Incomplete, Some(reason)),
        StderrCaptureState::NotCaptured { reason } => (TailStatus::NotCaptured, Some(reason)),
        StderrCaptureState::Unknown { tag, .. } => (TailStatus::Unknown, Some(tag)),
    };
    let entries = tail
        .entries
        .into_iter()
        .map(|entry| match entry {
            StderrTailEntry::Line {
                text,
                at_ms,
                truncated,
            } => TailEntry::Line {
                text,
                at_ms,
                truncated,
            },
            StderrTailEntry::ProcessStart => TailEntry::ProcessStart,
            StderrTailEntry::Unknown { .. } => TailEntry::Unknown,
        })
        .collect();
    LogTailRecord {
        reason,
        dropped_lines: Some(tail.dropped_lines),
        entries,
        ..LogTailRecord::empty(module, TailSource::StderrTail, status)
    }
}

pub(super) struct OfflineLogs {
    receiver: mpsc::Receiver<(Instant, LogEvent)>,
    deadline: Instant,
}

enum LogEvent {
    Modules(Vec<String>),
    Tail(LogTailRecord),
    Failed(String),
    Done,
}

impl OfflineLogs {
    pub(super) fn start(
        host: Arc<dyn DoctorHost>,
        logs: Arc<dyn LogFallback>,
        budget: Duration,
    ) -> Self {
        let deadline = Instant::now() + budget;
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let send = |event| sender.send((Instant::now(), event)).is_ok();
            let mut modules = match host.configured_modules() {
                Ok(modules) => modules,
                Err(error) => {
                    send(LogEvent::Failed(error));
                    return;
                }
            };
            modules.sort_unstable();
            modules.dedup();
            if !send(LogEvent::Modules(modules.clone())) {
                return;
            }
            for module in modules {
                if Instant::now() >= deadline {
                    return;
                }
                if !send(LogEvent::Tail(log_record(&module, logs.tail(&module)))) {
                    return;
                }
            }
            send(LogEvent::Done);
        });
        Self { receiver, deadline }
    }

    #[cfg(test)]
    pub(super) fn limit_collection_for_test(mut self, budget: Duration) -> Self {
        self.deadline = Instant::now() + budget;
        self
    }

    fn collect(self) -> (Vec<LogTailRecord>, Option<Finding>) {
        let mut records = std::collections::BTreeMap::new();
        let mut completed = false;
        while let Ok((finished, event)) = self
            .receiver
            .recv_timeout(self.deadline.saturating_duration_since(Instant::now()))
        {
            if finished > self.deadline {
                break;
            }
            match event {
                LogEvent::Modules(modules) => {
                    for module in modules {
                        let record =
                            LogTailRecord::empty(&module, TailSource::LogFile, TailStatus::NotRead);
                        records.insert(module, record);
                    }
                }
                LogEvent::Tail(record) => {
                    records.insert(record.module.clone(), record);
                }
                LogEvent::Failed(error) => {
                    return (
                        Vec::new(),
                        Some(Finding::check(
                            Layer::Module,
                            Severity::Warning,
                            false,
                            LOG_FALLBACK,
                            None,
                            error,
                        )),
                    )
                }
                LogEvent::Done => {
                    completed = true;
                    break;
                }
            }
        }
        let finding = (!completed).then(|| {
            let timed_out = Instant::now() >= self.deadline || !records.is_empty();
            Finding::check(
                Layer::Module,
                if timed_out {
                    Severity::Error
                } else {
                    Severity::Warning
                },
                timed_out,
                LOG_FALLBACK,
                None,
                if timed_out {
                    "The log fallback did not finish before its deadline"
                } else {
                    "The log fallback worker did not finish"
                },
            )
        });
        (records.into_values().collect(), finding)
    }
}

pub(super) fn offline(logs: Option<OfflineLogs>) -> ModuleFindings {
    let (tails, failure) = logs.map_or_else(|| (Vec::new(), None), OfflineLogs::collect);
    let previews = tails.iter().map(LogTailRecord::preview).collect::<Vec<_>>();
    let mut findings = vec![Finding::new(
        "module.daemon_unavailable",
        Layer::Module,
        Severity::Info,
        "The CortexKit service did not answer; module status is unavailable",
        json!({"tails": previews}),
    )];
    findings.extend(failure);
    ModuleFindings {
        findings,
        tails,
        lost_at: None,
    }
}

fn log_record(module: &str, read: LogFallbackRead) -> LogTailRecord {
    let mut record = LogTailRecord::empty(module, TailSource::LogFile, TailStatus::Absent);
    record.reason = read.run_folder_warning;
    match read.tail {
        Ok(Some(tail)) => {
            record.status = TailStatus::Read;
            record.truncated = tail.truncated;
            record.entries = tail
                .entries
                .into_iter()
                .map(|text| TailEntry::Line {
                    text,
                    at_ms: None,
                    truncated: false,
                })
                .collect();
        }
        Ok(None) => (),
        Err(error) => {
            record.status = TailStatus::Unreadable;
            record.reason = Some(match record.reason {
                Some(warning) => format!("{error}; {warning}"),
                None => error,
            });
        }
    }
    record
}
