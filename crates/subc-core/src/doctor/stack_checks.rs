use std::{
    collections::BTreeMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use serde::Serialize;
use serde_json::json;
use subc_control::operator_prompt::{OperatorPrompt, OperatorPromptState, SETUP_COMMAND};
use subc_os::{MemoryKind, ResourceUsage};

use crate::{
    setup::{
        inspected_network::Obstacle,
        left_over::without_protection,
        presentation::alfonso_is_installed,
        proxy::{OfTerminal, Place, SIGN_IN_ISNT_SAVED},
        runtime::RuntimePlatform,
        AppDamage, DamagedApp,
    },
    stack::{manager::Job, named_port::PortConflict, ManagerState, MarkerState},
};

use super::{
    host::{DescribeOutcome, DoctorHost, SafetyLevelState},
    report::{one_line, Finding, Layer, Severity},
    run::{launch, Check},
};

pub(crate) use signatures::SignatureProbes;

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ProcessEntry {
    pub(crate) pid: u32,
    pub(crate) start_time_ms: Option<u64>,
}

pub(crate) fn classify_service_and_daemon(
    manager: Result<Job, String>,
    marker: MarkerState,
    describe: &DescribeOutcome,
    process_entry: Option<ProcessEntry>,
) -> Vec<Finding> {
    let state = manager
        .as_ref()
        .map_or(ManagerState::Unknown, |job| job.state);
    let manager_error = manager.as_ref().err();
    let recorded_pid = manager.as_ref().ok().and_then(|job| job.pid);
    let mut findings = Vec::new();

    let service = if state == ManagerState::Unknown || marker == MarkerState::Unknown {
        Some((
            "service.unknown",
            Severity::Warning,
            manager_error.map_or("The stopped marker could not be read".into(), |error| {
                one_line(error)
            }),
        ))
    } else {
        match (state, marker) {
            (_, MarkerState::Present) => Some((
                "service.stopped",
                Severity::Warning,
                "The service was stopped deliberately; run `ck stack start`".into(),
            )),
            (_, MarkerState::Stale) => Some((
                "service.stale_marker",
                Severity::Info,
                "The service is running despite a stopped marker".into(),
            )),
            (ManagerState::NotLoaded, MarkerState::Absent) => Some((
                "service.not_loaded",
                Severity::Error,
                "The service is not loaded".into(),
            )),
            (ManagerState::Loaded, MarkerState::Absent) => Some((
                "service.not_running",
                Severity::Error,
                "The service is loaded but not running".into(),
            )),
            _ => None,
        }
    };
    if let Some((id, severity, summary)) = service {
        let mut finding = Finding::new(
            id,
            Layer::Service,
            severity,
            &summary,
            json!({
                "manager": state, "marker": marker, "recorded_pid": recorded_pid,
                "message": (id == "service.unknown").then_some(&summary),
            }),
        );
        if manager_error.is_some() {
            finding.evidence["hint"] = crate::setup::runtime::user_manager::help().into();
        }
        findings.push(finding);
    }

    if !describe.answered {
        let (state, manager_error, recorded_pid, process_entry) =
            if describe.override_path.is_some() {
                (ManagerState::Unknown, None, None, None)
            } else {
                (state, manager_error, recorded_pid, process_entry)
            };
        let (id, summary) = match (&describe.override_path, state) {
            (Some(path), _) => (
                "daemon.unreachable",
                format!(
                    "The CortexKit service named by {} did not answer",
                    path.display()
                ),
            ),
            (_, ManagerState::Loaded | ManagerState::NotLoaded) => (
                "daemon.not_running",
                "The CortexKit service is not running".into(),
            ),
            (_, ManagerState::Running) => (
                "daemon.unreachable",
                "The CortexKit service is running but did not answer in time; it may be busy"
                    .into(),
            ),
            (_, ManagerState::Unknown) => (
                "daemon.unreachable",
                "The CortexKit service did not answer".into(),
            ),
        };
        findings.push(Finding::new(
            id,
            Layer::Daemon,
            Severity::Error,
            summary,
            json!({
                "manager": state, "manager_error": manager_error, "recorded_pid": recorded_pid,
                "process_entry": process_entry, "connection_pid_hint": describe.connection_pid_hint,
                "override_path": describe.override_path.as_deref().map(Path::to_string_lossy),
            }),
        ));
    }
    findings
}

/// Starting the service again can't help while another program has the port that the
/// settings name. Report the port and keep the existing explanation for plain output.
pub(super) fn explain_port(
    findings: &mut [Finding],
    conflict: impl FnOnce() -> Option<PortConflict>,
) {
    let Some(finding) = findings
        .iter_mut()
        .find(|f| ["service.not_running", "service.not_loaded"].contains(&f.id.as_str()))
    else {
        return;
    };
    if let Some(PortConflict { port, reason }) = conflict() {
        finding.evidence["port_in_use"] = json!(reason);
        finding.evidence["port"] = json!(port);
        finding.summary = one_line(&reason);
        finding.refresh_cause();
    }
}

pub(super) fn advise_start(findings: &mut [Finding], blocker: Option<(&str, &str)>) {
    if let Some((id, subject)) = blocker {
        for finding in findings.iter_mut().filter(|f| f.id == "service.stopped") {
            finding.summary = format!("The service was stopped deliberately; resolve {id} for {subject} before starting it");
            finding.evidence["start_blocked_by"] = json!({"id": id, "window_id": subject});
            finding.refresh_cause();
        }
    }
}

pub(crate) struct Binary {
    pub(super) name: &'static str,
    pub(super) path: PathBuf,
    pub(super) signature: Option<PathBuf>,
    pub(super) legacy_path: Option<PathBuf>,
}

impl Binary {
    pub(super) fn ck(root: &Path, sign: bool) -> Self {
        let [path, legacy_path] = crate::setup::ck_candidates(root);
        Self {
            name: "ck",
            signature: sign.then(|| path.clone()),
            path,
            legacy_path: Some(legacy_path),
        }
    }

    fn locate(&self, host: &dyn DoctorHost) -> Result<Option<(&Path, bool)>, (&Path, String)> {
        let preferred = std::iter::once((self.path.as_path(), false));
        let legacy = self.legacy_path.as_deref().map(|path| (path, true));
        for (path, legacy) in preferred.chain(legacy) {
            if host.binary_present(path).map_err(|error| (path, error))? {
                return Ok(Some((path, legacy)));
            }
        }
        Ok(None)
    }
}

pub(super) fn install(
    host: &dyn DoctorHost,
    deadline: Instant,
    probes: SignatureProbes,
) -> Vec<Finding> {
    let mut findings = Vec::new();
    let binaries = host.binaries();
    let mut signatures = Vec::new();
    match binaries {
        Ok(binaries) => {
            for binary in binaries {
                match binary.locate(host) {
                    Ok(None) => findings.push(
                        Finding::new(
                            "install.binary_missing",
                            Layer::Install,
                            Severity::Error,
                            format!(
                                "The installed {} is missing at {}",
                                binary.name,
                                binary.path.display()
                            ),
                            json!({"binary": binary.name, "path": binary.path.to_string_lossy()}),
                        )
                        .for_subject(binary.path.to_string_lossy()),
                    ),
                    Err((path, error)) => findings.push(
                        check_failed(Layer::Install, "binary_metadata", error)
                            .for_subject(path.to_string_lossy()),
                    ),
                    Ok(Some((path, legacy))) => {
                        if legacy {
                            findings.push(
                                Finding::new(
                                    "install.old_layout",
                                    Layer::Install,
                                    Severity::Info,
                                    format!(
                                        "The installed ck uses the older layout at {}",
                                        path.display()
                                    ),
                                    json!({"path": path.to_string_lossy()}),
                                )
                                .for_subject(path.to_string_lossy()),
                            );
                        }
                        if let Some(target) = &binary.signature {
                            let target = if legacy {
                                path.to_path_buf()
                            } else {
                                target.clone()
                            };
                            let probes = probes.clone();
                            let probe_path = target.clone();
                            let probe =
                                launch(deadline, move || probes.verify(&probe_path, deadline));
                            signatures.push((binary.name, target, probe));
                        }
                    }
                }
            }
        }
        Err(error) => findings.push(check_failed(Layer::Install, "runtime_paths", error)),
    }
    // The daemon keeps running an adapter whose file is gone, and never starts
    // the launcher itself, so only the installed files show the problem.
    match host.damaged_programs() {
        Ok(programs) => findings.extend(programs.into_iter().map(|program| {
            let path = program.path.to_string_lossy().into_owned();
            let (id, state) = if program.missing {
                ("install.binary_missing", "is missing at")
            } else {
                (
                    "install.binary_changed",
                    "was changed after installation at",
                )
            };
            Finding::new(
                id,
                Layer::Install,
                Severity::Error,
                format!("The installed {} {state} {path}", program.binary),
                json!({"binary": program.binary, "path": path, "component": program.component.label()}),
            )
            .for_subject(path)
        })),
        Err(error) => findings.push(check_failed(Layer::Install, "inventory", error)),
    }
    match host.damaged_apps() {
        Ok(apps) => findings.extend(apps.into_iter().map(app_finding)),
        Err(error) => findings.push(check_failed(Layer::Install, "inventory", error)),
    }
    if crate::setup::installation_use::OWN_APPS_OFFERED {
        if let Ok(root) = host.data_directory() {
            findings.extend(setup_use_findings(&root));
            findings.extend(own_apps_findings(&root));
        }
    }
    let versions = match host.versions() {
        Ok(versions) => versions,
        Err(error) => {
            findings.push(check_failed(Layer::Install, "inventory", error));
            BTreeMap::new()
        }
    };
    findings.push(versions_finding(&versions));

    for (binary, path, probe) in signatures {
        let subject = path.to_string_lossy();
        match probe.receive() {
            Check::Finished(Ok(true)) => (),
            Check::Finished(Ok(false)) => findings.push(
                Finding::new(
                    "install.signature_invalid",
                    Layer::Install,
                    Severity::Error,
                    format!("Signature verification failed for {}", path.display()),
                    json!({"binary": binary, "path": subject}),
                )
                .for_subject(subject),
            ),
            Check::Finished(Err(error)) => {
                findings.push(check_failed(Layer::Install, "codesign", error).for_subject(subject))
            }
            Check::TimedOut => (), // The enclosing install check owns this deadline.
            Check::Failed => findings.push(
                check_failed(Layer::Install, "codesign", "Signature probe did not finish")
                    .for_subject(subject),
            ),
        }
    }
    findings
}

fn own_apps_findings(root: &std::path::Path) -> Vec<Finding> {
    use crate::setup::own_apps::{self, App, Diagnostic};

    own_apps::doctor(root).into_iter().map(|finding| match finding {
        Diagnostic::Between(step) => Finding::new(
            "install.own_apps_between_steps", Layer::Install, Severity::Warning,
            "Between the two: run `ck connect` again", json!({"step":step,"command":"ck connect"}),
        ),
        Diagnostic::GoingBack(sentence) => Finding::new(
            "install.own_apps_disconnecting", Layer::Install, Severity::Warning, sentence, json!({}),
        ),
        Diagnostic::WentBackPending(sentence) => Finding::new(
            "install.own_apps_went_back_pending", Layer::Install, Severity::Warning, sentence, json!({}),
        ),
        Diagnostic::Unrecorded(app) => {
            let (app, cmd) = match app {
                App::OpenCode => ("OpenCode", "ck connect opencode"),
                App::Pi => ("Pi", "ck connect pi"),
            };
            let mut finding = Finding::new(
                "install.own_apps_unrecorded", Layer::Install, Severity::Warning,
                format!("{app} uses the CortexKit plugin, but `ck` has no record of it. Run `{cmd}`."),
                json!({"app":app,"command":cmd}),
            ).for_subject(app);
            finding.setup_command = Some(cmd);
            finding
        }
        Diagnostic::Unreadable => Finding::new(
            "install.own_apps_unreadable", Layer::Install, Severity::Warning,
            "CortexKit couldn't read or save its notes about this move.", json!({}),
        ),
        Diagnostic::ProjectPlugin(sentence) => Finding::new(
            "install.own_apps_project_plugin", Layer::Install, Severity::Warning, sentence, json!({}),
        ),
    }).collect()
}

fn setup_use_findings(root: &Path) -> Vec<Finding> {
    use crate::setup::{installation_use, presentation::part_name};

    match installation_use::missing_small_parts(root) {
        Ok(parts) => parts
            .into_iter()
            .map(|part| {
                let name = part_name(part);
                Finding::new(
                    "install.part_missing",
                    Layer::Install,
                    Severity::Warning,
                    format!("This installation is missing {name}."),
                    json!({"component": part.label(), "name": name}),
                )
                .for_subject(part.label())
            })
            .collect(),
        Err(error) => {
            let path = installation_use::use_path(root);
            vec![Finding::new(
                "install.setup_choices_unreadable",
                Layer::Install,
                Severity::Warning,
                error,
                json!({"path": path}),
            )
            .for_subject(path.to_string_lossy())]
        }
    }
}

#[cfg(test)]
#[test]
fn setup_use_doctor_names_missing_small_parts_and_an_unreadable_setup_choice() {
    use crate::setup::installation_use::use_path;
    use cortexkit_test_support::ScratchDir;

    let root = ScratchDir::new("doctor-setup-use");
    let path = use_path(root.path());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        r#"{"schema":"ck.use/v1","alfonso":false,"own_apps":true}"#,
    )
    .unwrap();
    let missing = setup_use_findings(root.path());
    assert!(missing
        .iter()
        .any(|finding| finding.evidence["component"] == "striatum"));
    for outside in [
        "broca",
        "prefrontal",
        "colliculus",
        "synapse",
        "alfonso-desktop",
    ] {
        assert!(
            !missing
                .iter()
                .any(|finding| finding.evidence["component"] == outside),
            "{outside}"
        );
    }

    fs::write(
        &path,
        r#"{"schema":"ck.use/v2","alfonso":false,"own_apps":true}"#,
    )
    .unwrap();
    let findings = setup_use_findings(root.path());
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].id, "install.setup_choices_unreadable");
    assert!(findings[0].summary.contains(&*path.to_string_lossy()));
}

/// A macOS that CortexKit doesn't support explains many other findings. No
/// repair of ours helps, only an update of macOS.
pub(super) fn macos_too_old(host: &dyn DoctorHost) -> Option<Finding> {
    host.macos_too_old().map(|old| {
        Finding::new(
            "install.macos_too_old",
            Layer::Install,
            Severity::Warning,
            old.fact(),
            old.evidence(),
        )
    })
}

/// `ck` is installed with the other programs, so it answers for all of them.
/// Setup can't exchange them in place: an installation keeps its platform.
pub(super) fn programs_emulated(host: &dyn DoctorHost) -> Option<Finding> {
    host.programs_emulated().then(|| {
        Finding::new(
            "install.programs_emulated",
            Layer::Install,
            Severity::Warning,
            "CortexKit's programs for x64 are installed on this computer, but it has an Arm processor. Some parts don't work that way, for example Automations.",
            json!({
                "hint": "Install the Arm programs: in a PowerShell window, run ck setup --uninstall, which keeps your settings and data, and then install CortexKit again.",
            }),
        )
    })
}

fn app_finding(app: DamagedApp) -> Finding {
    let path = app.path.to_string_lossy().into_owned();
    let name = app.name;
    let (id, summary) = match app.damage {
        AppDamage::Missing => (
            "install.app_missing",
            format!("The app of {name} is missing, so {path} leads nowhere"),
        ),
        AppDamage::Changed => (
            "install.app_changed",
            format!(
                "The app of {name} was changed after installation, so macOS can refuse to start it"
            ),
        ),
        AppDamage::LinkedElsewhere => (
            "install.app_link",
            format!("{path} is a link that setup didn't make, so {name} may run another program"),
        ),
    };
    Finding::new(
        id,
        Layer::Install,
        Severity::Error,
        summary,
        json!({"name": name, "path": path, "component": app.component}),
    )
    .for_subject(path)
}

pub(super) fn versions_finding(versions: &BTreeMap<String, String>) -> Finding {
    let versions_text = versions
        .iter()
        .map(|(binary, version)| format!("{binary} {version}"))
        .collect::<Vec<_>>()
        .join(", ");
    Finding::new(
        "install.versions",
        Layer::Install,
        Severity::Info,
        if versions.is_empty() {
            "No installed binary versions were recorded".into()
        } else {
            format!("Installed versions: {}", one_line(&versions_text))
        },
        json!({"binaries": versions}),
    )
}

/// Report each known obstacle separately so the person can fix them in order.
pub(super) fn operator_prompt(host: &dyn DoctorHost) -> Vec<Finding> {
    if host.platform() != RuntimePlatform::Linux {
        return Vec::new();
    }
    let Some(missing) = host.operator_prompt() else {
        return Vec::new();
    };
    const CANNOT_APPROVE: &str =
        "This computer can't ask \"Verify it's you\" yet, so it can't approve changes.";
    let note = |id, prompt: &OperatorPrompt, severity, summary: &str| {
        Finding::new(
            id,
            Layer::Service,
            severity,
            summary,
            json!({"state": prompt.state, "reason": prompt.reason, "command": prompt.command()}),
        )
    };
    let mut findings = Vec::new();
    let prompt = &missing.prompt;
    match prompt.state {
        OperatorPromptState::PasswordMissing => findings.push(note(
            "account.password_missing",
            prompt,
            Severity::Info,
            CANNOT_APPROVE,
        )),
        OperatorPromptState::NotPossible => findings.push(note(
            "service.operator_prompt",
            prompt,
            Severity::Warning,
            &prompt.message,
        )),
        _ => {}
    }
    if missing.rule {
        let (rule, summary) = if missing.outdated {
            (
                OperatorPrompt::rule_outdated(),
                "This computer can ask \"Verify it's you\" only at its own screen.",
            )
        } else {
            (OperatorPrompt::rule_missing(), CANNOT_APPROVE)
        };
        findings.push(note(
            "service.operator_prompt",
            &rule,
            Severity::Info,
            summary,
        ));
    }
    findings
}

/// The same setting that setup offers to change, also on a computer without Alfonso.
pub(super) fn program_protection(host: &dyn DoctorHost) -> Option<Finding> {
    let alfonso = host.programs_unprotected()?;
    Some(Finding::new(
        "service.program_protection",
        Layer::Service,
        Severity::Warning,
        format!(
            "Other programs on this computer may look into a running one. Until that's off, {}.",
            without_protection(alfonso)
        ),
        json!({"alfonso": alfonso, "command": SETUP_COMMAND}),
    ))
}

/// Without a safety level nothing limits what agents may do beyond each module's
/// built-in values, and the person who chose one believes otherwise.
pub(super) fn safety_level(state: SafetyLevelState) -> Option<Finding> {
    let (reason, summary, command) = match state {
        SafetyLevelState::InForce => return None,
        SafetyLevelState::NeverSet => (
            "never_set",
            "No safety level is in force on this computer",
            "ck safety set balanced",
        ),
        SafetyLevelState::Refused => (
            "refused",
            "No safety level can be in force: the CortexKit service refuses every change of a setting, because it can't tell that the request comes from your account",
            "ck doctor --issue",
        ),
    };
    Some(Finding::new(
        "service.no_safety_level",
        Layer::Service,
        Severity::Warning,
        summary,
        json!({"reason": reason, "command": command}),
    ))
}

pub(super) fn network(host: &dyn DoctorHost) -> Vec<Finding> {
    // Both can take seconds.
    let (obstacle, only_here) = thread::scope(|scope| {
        let only_here = scope.spawn(|| host.proxy_only_here());
        (host.network(), only_here.join().ok().flatten())
    });
    // A proxy that doesn't work is nothing to save for the parts.
    let only_here = only_here.filter(|_| !matches!(obstacle, Some(Obstacle::Proxy(_))));
    let mut findings: Vec<_> = obstacle.map(obstacle_finding).into_iter().collect();
    let alfonso = alfonso_is_installed();
    findings.extend(only_here.map(|proxy| only_here_finding(proxy, alfonso)));
    findings.extend(host.unusable_proxy_setting().map(|sentence| {
        Finding::new(
            "network.proxy_unusable",
            Layer::Service,
            Severity::Warning,
            sentence,
            json!({"hint": unusable_proxy_hint(alfonso)}),
        )
    }));
    findings
}

fn unusable_proxy_hint(alfonso: bool) -> &'static str {
    if alfonso {
        "CortexKit goes online as if the file named none, or with the last proxy that you approved. Correct it in Alfonso: Settings, CortexKit service."
    } else {
        "CortexKit goes online as if the file named none, or with the last proxy that you approved. Correct the proxy in the daemon.jsonc settings file."
    }
}

fn only_here_hint(alfonso: bool) -> &'static str {
    if alfonso {
        "Setup can save it for them, or you do it in Alfonso: Settings, CortexKit service."
    } else {
        "Setup can save it for them."
    }
}

/// The service isn't started from this terminal, so it doesn't have its variables.
fn only_here_finding(proxy: OfTerminal, alfonso: bool) -> Finding {
    let OfTerminal {
        address, variable, ..
    } = &proxy;
    let mut evidence = json!({"proxy": address.to_string(), "set_in": variable});
    evidence["hint"] = json!(if proxy.has_sign_in {
        SIGN_IN_ISNT_SAVED
    } else if subc_daemon::proxy_setting::check_address(&address.to_string()).is_ok() {
        evidence["command"] = json!("ck setup");
        only_here_hint(alfonso)
    } else {
        "CortexKit's settings take only a proxy that starts with http:// or socks5://. Ask your network's administrator for one."
    });
    Finding::new(
        "network.proxy_only_here",
        Layer::Service,
        Severity::Warning,
        format!("Only this terminal uses the proxy {address}, from {variable}. CortexKit's parts go online without it."),
        evidence,
    )
}

#[test]
fn doctor_names_proxy_remedies_for_the_app_and_terminal() {
    assert!(
        unusable_proxy_hint(true).ends_with("Correct it in Alfonso: Settings, CortexKit service.")
    );
    assert!(unusable_proxy_hint(false)
        .ends_with("Correct the proxy in the daemon.jsonc settings file."));
    assert_eq!(
        only_here_hint(true),
        "Setup can save it for them, or you do it in Alfonso: Settings, CortexKit service."
    );
    assert_eq!(only_here_hint(false), "Setup can save it for them.");
}

fn obstacle_finding(obstacle: Obstacle) -> Finding {
    let (sentence, hint) = obstacle.message();
    let mut evidence = json!({"hint": hint, "reason": obstacle.reason()});
    let (id, severity) = match &obstacle {
        Obstacle::Inspected(inspected) if inspected.accepted => {
            ("network.inspected", Severity::Info)
        }
        Obstacle::Inspected(_) => ("network.inspected", Severity::Warning),
        Obstacle::Proxy(failure) => {
            evidence["proxy"] = json!(failure.address.to_string());
            evidence["set_in"] = json!(match failure.place {
                Place::Variable(name) => name,
                Place::CortexKitSettings => "cortexkit_settings",
                Place::ComputerSettings => "computer_settings",
            });
            ("network.proxy_failed", Severity::Error)
        }
        Obstacle::Script { .. } => ("network.proxy_script", Severity::Warning),
    };
    Finding::new(id, Layer::Service, severity, sentence, evidence)
}

pub(super) fn disk(host: &dyn DoctorHost) -> Vec<Finding> {
    let mut findings = Vec::new();
    let data = host.data_directory();
    match data
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|path| nearest_existing(path))
    {
        Err(error) => findings.push(check_failed(Layer::Disk, "disk_space", error)),
        Ok(path) => match host.disk_space(&path) {
            None => findings.push(check_failed(
                Layer::Disk,
                "disk_space",
                format!("Could not read the free space at {}", path.display()),
            )),
            Some(space) => {
                // Doctor is a one-shot read, so it uses the entry thresholds.
                let severity =
                    if subc_control::disk::is_low(space.free_bytes, space.total_bytes, false) {
                        Some(Severity::Error)
                    } else {
                        (space.free_bytes < crate::window::sweep::LOW_SPACE_BYTES)
                            .then_some(Severity::Warning)
                    };
                if let Some(severity) = severity {
                    findings.push(Finding::new(
                        "disk.low_space", Layer::Disk, severity,
                        format!("Only {} bytes remain on the volume holding {}", space.free_bytes, path.display()),
                        json!({"path": path.to_string_lossy(), "free_bytes": space.free_bytes, "total_bytes": space.total_bytes}),
                    ).for_subject(path.to_string_lossy()));
                }
            }
        },
    }
    findings.extend(permissions(host, data.ok()));
    findings
}

fn nearest_existing(path: &Path) -> Result<PathBuf, String> {
    for ancestor in path.ancestors() {
        let ancestor = if ancestor.as_os_str().is_empty() {
            Path::new(".")
        } else {
            ancestor
        };
        match fs::metadata(ancestor) {
            Ok(_) => return Ok(ancestor.to_path_buf()),
            Err(error) if error.kind() == ErrorKind::NotFound => (),
            Err(error) => return Err(format!("{}: {error}", ancestor.display())),
        }
    }
    Err(format!("{} has no existing ancestor", path.display()))
}

#[cfg(unix)]
fn permissions(host: &dyn DoctorHost, data: Option<PathBuf>) -> Vec<Finding> {
    use std::os::unix::fs::PermissionsExt;

    let mut paths = BTreeMap::new();
    for path in [data, host.settings_directory()].into_iter().flatten() {
        paths.insert(path, (Severity::Warning, 0o022, false));
    }
    match host.local_connection_file() {
        Ok(Some(path)) => {
            if let Some(parent) = path.parent() {
                paths.insert(parent.to_path_buf(), (Severity::Error, 0o022, true));
            }
            paths.insert(path, (Severity::Error, 0o066, false));
        }
        Ok(None) => (),
        Err(error) => return vec![check_failed(Layer::Disk, "folder_permissions", error)],
    }

    paths
        .into_iter()
        .filter_map(|(path, (severity, mask, allow_sticky))| {
            let mode = match fs::metadata(&path) {
                Ok(metadata) => metadata.permissions().mode() & 0o7777,
                Err(error) if error.kind() == ErrorKind::NotFound => return None,
                Err(error) => {
                    return Some(
                        check_failed(
                            Layer::Disk,
                            "folder_permissions",
                            format!("{}: {error}", path.display()),
                        )
                        .for_subject(path.to_string_lossy()),
                    )
                }
            };
            (mode & mask != 0 && (!allow_sticky || mode & 0o1000 == 0)).then(|| {
                Finding::new(
                    "disk.folder_permissions",
                    Layer::Disk,
                    severity,
                    format!(
                        "{} has group or other access (mode {mode:04o})",
                        path.display()
                    ),
                    json!({"path": path.to_string_lossy(), "mode": mode}),
                )
                .for_subject(path.to_string_lossy())
            })
        })
        .collect()
}

#[cfg(windows)]
fn permissions(host: &dyn DoctorHost, data: Option<PathBuf>) -> Vec<Finding> {
    use std::os::windows::fs::OpenOptionsExt;
    use subc_os::windows_acl::{verify_owner_only, verify_private_dir};

    let mut paths = BTreeMap::new();
    for path in [data, host.settings_directory()].into_iter().flatten() {
        paths.insert(path, (Severity::Warning, true));
    }
    match host.local_connection_file() {
        Ok(Some(path)) => {
            if let Some(parent) = path.parent() {
                paths.insert(parent.to_path_buf(), (Severity::Error, true));
            }
            paths.insert(path, (Severity::Error, false));
        }
        Ok(None) => (),
        Err(error) => return vec![check_failed(Layer::Disk, "folder_permissions", error)],
    }

    paths
        .into_iter()
        .filter_map(|(path, (severity, directory))| {
            // SYSTEM and Administrators can take ownership regardless of the access
            // control list, so the verifier accepts grants to them and the user running ck.
            let result = if directory {
                verify_private_dir(&path)
            } else {
                const READ_CONTROL: u32 = 0x0002_0000;
                const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
                fs::OpenOptions::new()
                    .access_mode(READ_CONTROL)
                    .custom_flags(OPEN_REPARSE_POINT)
                    .open(&path)
                    .and_then(|file| verify_owner_only(&file))
            };
            let error = result.err()?;
            let subject = path.to_string_lossy();
            match error.kind() {
                ErrorKind::NotFound => None,
                ErrorKind::PermissionDenied if error.raw_os_error().is_none() => Some(
                    Finding::new(
                        "disk.folder_permissions",
                        Layer::Disk,
                        severity,
                        format!(
                            "{} does not have private permissions: {error}",
                            path.display()
                        ),
                        json!({"path": subject, "reason": error.to_string()}),
                    )
                    .for_subject(subject),
                ),
                _ => Some(
                    check_failed(
                        Layer::Disk,
                        "folder_permissions",
                        format!("{}: {error}", path.display()),
                    )
                    .for_subject(subject),
                ),
            }
        })
        .collect()
}

fn check_failed(layer: Layer, check: &'static str, error: impl Into<String>) -> Finding {
    Finding::check(layer, Severity::Warning, false, check, None, error)
}

pub(super) fn sample_cpu(
    host: &dyn DoctorHost,
    pid: u32,
    start_time_ms: u64,
) -> Result<CpuSample, &'static str> {
    let native = host.process_start_time(pid).ok_or("process changed")?;
    if host.process_start_time_ms(pid) != Some(start_time_ms)
        || host.process_start_time(pid) != Some(native)
    {
        return Err("process changed");
    }
    let start = Instant::now();
    let first = host.resource_usage(pid);
    host.wait_for_cpu_sample();
    let second = host.resource_usage(pid);
    let elapsed = start.elapsed();
    if host.process_start_time(pid) != Some(native) {
        return Err("process changed");
    }
    cpu_delta(first, second, elapsed).ok_or("process resources could not be read")
}

pub(super) fn cpu_delta(
    first: Option<ResourceUsage>,
    second: Option<ResourceUsage>,
    elapsed: Duration,
) -> Option<CpuSample> {
    let (first, second) = (first?, second?);
    let cpu = second.cpu_user.checked_sub(first.cpu_user)?
        + second.cpu_system.checked_sub(first.cpu_system)?;
    (!elapsed.is_zero()).then_some(CpuSample {
        cpu,
        elapsed,
        cores: cpu.as_secs_f64() / elapsed.as_secs_f64(),
        memory_bytes: second.memory_bytes,
        memory_kind: second.memory_kind,
    })
}

pub(super) struct CpuSample {
    cpu: Duration,
    elapsed: Duration,
    cores: f64,
    memory_bytes: u64,
    memory_kind: MemoryKind,
}

pub(super) fn resources(sample: Result<CpuSample, &str>) -> Vec<Finding> {
    let (evidence, summary, cores) = match sample {
        Ok(sample) => {
            let kind = match sample.memory_kind {
                MemoryKind::PhysFootprint => "phys_footprint",
                MemoryKind::ResidentSet => "resident_set",
                MemoryKind::WindowsWorkingSet => "windows_working_set",
            };
            (
                json!({"cpu_ms": sample.cpu.as_millis(), "elapsed_ms": sample.elapsed.as_millis(), "cores": sample.cores,
                "memory_bytes": sample.memory_bytes, "memory_kind": kind, "reason": null}),
                format!(
                    "CortexKit service used {:.2} cores and {} bytes ({kind})",
                    sample.cores, sample.memory_bytes
                ),
                sample.cores,
            )
        }
        Err(reason) => (
            json!({"cpu_ms": null, "elapsed_ms": null, "cores": null,
                "memory_bytes": null, "memory_kind": null, "reason": reason}),
            format!(
                "CortexKit service resources not measured: {}",
                one_line(reason)
            ),
            0.0,
        ),
    };
    let mut findings = vec![Finding::new(
        "daemon.resources",
        Layer::Daemon,
        Severity::Info,
        summary,
        &evidence,
    )];
    if cores > 1.0 {
        findings.push(Finding::new(
            "daemon.cpu_high",
            Layer::Daemon,
            if cores > 2.0 {
                Severity::Error
            } else {
                Severity::Warning
            },
            format!("The CortexKit service used {cores:.2} CPU cores"),
            evidence,
        ));
    }
    findings
}

#[cfg(target_os = "macos")]
mod signatures {
    use std::{
        collections::BTreeMap,
        path::Path,
        process::{Child, Command, Stdio},
        sync::{Arc, Mutex},
        thread,
        time::{Duration, Instant},
    };

    #[derive(Clone, Default)]
    pub(crate) struct SignatureProbes(Arc<Mutex<Children>>);

    #[derive(Default)]
    struct Children {
        closed: bool,
        live: BTreeMap<u32, Child>,
    }

    impl SignatureProbes {
        pub(super) fn verify(
            &self,
            path: &Path,
            install_deadline: Instant,
        ) -> Result<bool, String> {
            let mut command = Command::new("/usr/bin/codesign");
            command.args(["--verify", "--strict"]).arg(path);
            self.run(&mut command, install_deadline)
                .map_err(|error| format!("{}: {error}", path.display()))
        }

        pub(in crate::doctor) fn run(
            &self,
            command: &mut Command,
            install_deadline: Instant,
        ) -> Result<bool, String> {
            let (pid, deadline) = {
                let mut children = self.0.lock().unwrap();
                let now = Instant::now();
                if children.closed || now >= install_deadline {
                    return Err(
                        "signature probe could not start before the install deadline".into(),
                    );
                }
                let deadline = install_deadline.min(now + Duration::from_secs(3));
                let child = command
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|error| error.to_string())?;
                let pid = child.id();
                children.live.insert(pid, child);
                (pid, deadline)
            };
            loop {
                {
                    let mut children = self.0.lock().unwrap();
                    let Some(child) = children.live.get_mut(&pid) else {
                        return Err("signature probe exceeded the install deadline".into());
                    };
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            children.live.remove(&pid);
                            return Ok(status.success());
                        }
                        Ok(None) if Instant::now() < deadline => (),
                        outcome => {
                            let error = outcome.err().map_or_else(
                                || "signature probe timed out".into(),
                                |error| error.to_string(),
                            );
                            let mut child = children.live.remove(&pid).unwrap();
                            kill_and_reap(&mut child);
                            return Err(error);
                        }
                    }
                }
                thread::sleep(
                    Duration::from_millis(10)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
        }

        // Synchronize with starts so a worker delayed past the install deadline
        // cannot launch a child after the main pass has cleaned up.
        pub(crate) fn close(&self) {
            let mut children = self.0.lock().unwrap();
            children.closed = true;
            for (_, mut child) in std::mem::take(&mut children.live) {
                kill_and_reap(&mut child);
            }
        }

        #[cfg(test)]
        pub(in crate::doctor) fn active_pid(&self) -> Option<u32> {
            self.0.lock().unwrap().live.keys().next().copied()
        }
    }

    fn kill_and_reap(child: &mut Child) {
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(not(target_os = "macos"))]
mod signatures {
    use std::{path::Path, time::Instant};

    #[derive(Clone, Default)]
    pub(crate) struct SignatureProbes(());

    impl SignatureProbes {
        pub(super) fn verify(&self, _: &Path, _: Instant) -> Result<bool, String> {
            Ok(true)
        }

        pub(crate) fn close(&self) {}
    }
}
