use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Display,
    io::{self, Write},
};

use ck_ui::screens::upgrade::wrap_verbatim;
use cortexkit_causes::Group;
use subc_core::{machine::Held, setup::text::INSTALL_COMMAND};

use super::doctor::{
    DoctorReport, Finding, Layer, ModuleCheckMode, ModuleOutcome, RunningModules, Severity,
};

#[derive(Default, Clone, Copy)]
pub(super) struct Options {
    pub running_modules: Option<RunningModules>,
    pub verbose: bool,
    /// The terminal's width, or `None` when the output has none.
    pub columns: Option<usize>,
}

/// Stands before every line of a module's own text. It is deeper than the indent
/// of `ck`'s next steps, so a module that writes "Run: …" can't imitate one.
const MODULE_TEXT_INDENT: &str = "        ";

pub(super) fn write_summary(
    out: &mut impl Write,
    report: &DoctorReport,
    options: Options,
    local_time: &impl Display,
) -> io::Result<()> {
    if let Some(held) = report
        .findings
        .iter()
        .find_map(|finding| Held::from_code(finding.id.strip_prefix("service.")?))
    {
        writeln!(out, "{}\n", held.line())?;
    }
    writeln!(out, "ck doctor · this computer · {local_time}\n")?;

    let waiting = if options.verbose {
        BTreeSet::new()
    } else {
        waiting_for_vault(report)
    };
    let (notes, attention): (Vec<_>, Vec<_>) = report
        .findings
        .iter()
        .filter(|finding| !follows_from_locked_vault(finding, &waiting))
        .partition(|f| section(f) == "fine");
    match attention.len() {
        0 => (),
        1 => writeln!(out, "1 thing needs attention")?,
        count => writeln!(out, "{count} things need attention")?,
    }
    for finding in &attention {
        write_finding(out, report, finding, "  ! ", options)?;
    }
    if !attention.is_empty() {
        writeln!(out)?;
    }

    writeln!(out, "Fine")?;
    if let Some(summary) = daemon_summary(report) {
        writeln!(out, "  {summary}")?;
    }
    if let Some(running) = options.running_modules {
        writeln!(out, "  {}", running_summary(running))?;
    }
    let mut local_notes = 0;
    let mut module_notes = BTreeMap::new();
    for note in &notes {
        if module_note(note) {
            *module_notes.entry(note.owner.as_str()).or_insert(0) += 1;
        } else {
            local_notes += 1;
        }
    }
    if options.verbose {
        writeln!(out, "  {}", notes_summary(local_notes))?;
        for (owner, count) in module_notes {
            writeln!(
                out,
                "  {}",
                module_summary(report_module_name(report, owner), count)
            )?;
        }
    } else {
        // A running module usually has a note that its store is in use. A list
        // of them would hide what matters, and the footer names --verbose.
        let all = local_notes + module_notes.values().sum::<usize>();
        writeln!(out, "  {}", notes_summary(all))?;
    }
    for note in notes {
        if options.verbose
            || matches!(
                note.id.as_str(),
                "network.inspected"
                    | "account.password_missing"
                    | "service.operator_prompt"
                    | "install.timed_out"
                    | "disk.timed_out"
                    | "window.closed_low_space"
                    | "window.low_space_blocked"
                    // Otherwise nobody learns why a project's setting does nothing.
                    | "module.project_setting_unused"
                    | "module.project_settings_unused_partial"
            )
        {
            write_finding(out, report, note, "  ", options)?;
        }
    }

    let modules = report.modules.as_deref().unwrap_or_default();
    let mut no_checks = modules
        .iter()
        .filter(|row| row.outcome == ModuleOutcome::NoChecks);
    let names = no_checks
        .by_ref()
        .take(4)
        .map(|row| report_module_name(report, &row.id))
        .collect::<Vec<_>>();
    if !names.is_empty() {
        write!(out, "\nNo checks yet: {}", names.join(", "))?;
        let remaining = no_checks.count();
        if remaining > 0 {
            write!(out, ", and {remaining} more")?;
        }
        writeln!(out)?;
    }
    for module in modules {
        if module.outcome == ModuleOutcome::Interrupted {
            writeln!(
                out,
                "{}: full check interrupted.",
                report_module_name(report, &module.id)
            )?;
        } else if module.mode == Some(ModuleCheckMode::Quick)
            && module.outcome != ModuleOutcome::NoChecks
        {
            writeln!(
                out,
                "{}: full checks are not supported by its helper; ran the quick check instead.",
                report_module_name(report, &module.id)
            )?;
        }
    }
    Ok(())
}

/// The modules that can't work before the person opens the locked vault: each
/// needs the vault and reports a health problem. Empty when the vault is open.
fn waiting_for_vault(report: &DoctorReport) -> BTreeSet<&str> {
    if !report.findings.iter().any(|f| f.id == "vault.locked") {
        return BTreeSet::new();
    }
    report
        .findings
        .iter()
        .filter(|finding| is_health_problem(finding))
        .map(|finding| finding.owner.as_str())
        .filter(|owner| super::setup::vault_password::waits_for_vault(owner))
        .collect()
}

fn is_health_problem(finding: &Finding) -> bool {
    finding.layer == Layer::Module
        && matches!(
            finding.id.as_str(),
            "module.degraded"
                | "module.unhealthy"
                | "module.observed_unhealthy"
                | "module.not_serving"
        )
}

/// Whether a finding isn't a problem of its own for the person: a waiting
/// module's health, and what its own check found without a way to fix it.
/// A trouble that lasts after the vault is opened, such as a damaged database,
/// is one.
fn follows_from_locked_vault(finding: &Finding, waiting: &BTreeSet<&str>) -> bool {
    waiting.contains(finding.owner.as_str())
        && finding.severity != Severity::Info
        && !lasts_after_unlock(finding)
        && (is_health_problem(finding)
            || (finding.layer == Layer::ModuleProgram && finding.stream_fix().is_none()))
}

/// Whether the finding names a trouble that a locked vault can't cause.
fn lasts_after_unlock(finding: &Finding) -> bool {
    // A module that gives no causes still has the shared store check, whose id
    // is the same in every module.
    finding.id == "store.corrupt"
        || finding.causes.as_ref().is_some_and(|causes| {
            causes.as_slice().iter().any(|cause| {
                [Group::DISK, Group::SETTINGS, Group::UPDATE].contains(&cause.group_for_reader())
            })
        })
}

/// The name for module `id` when no catalog names were read: ck's built-in
/// name, else the id.
pub(super) fn module_name(id: &str) -> &str {
    super::setup::Component::module_name(None, id)
}

/// The name for module `id`: the name it declared in the catalog this pass
/// read, else ck's built-in name, else the id.
pub(super) fn report_module_name<'a>(report: &'a DoctorReport, id: &'a str) -> &'a str {
    super::setup::Component::module_name(report.module_names.get(id).map(String::as_str), id)
}

pub(super) fn section(finding: &Finding) -> &'static str {
    if finding.severity == Severity::Info {
        "fine"
    } else {
        "attention"
    }
}

pub(super) fn module_note(finding: &Finding) -> bool {
    finding.severity == Severity::Info
        && finding.layer == Layer::ModuleProgram
        && finding.fix.is_some()
}

pub(super) fn daemon_summary(report: &DoctorReport) -> Option<String> {
    (report.daemon_answered
        && !report
            .findings
            .iter()
            .any(|f| f.id == "daemon.connection_lost" && f.severity != Severity::Info))
    .then(|| {
        daemon_resources(report).map_or_else(
            || "CortexKit service running".into(),
            |(cores, memory)| {
                format!("CortexKit service running ({cores:.2} cores, {memory:.0} MB)")
            },
        )
    })
}

pub(super) fn running_summary(running: RunningModules) -> String {
    let RunningModules { count, unreported } = running;
    let line = format!("{count} {} running", plural(count, "module", "modules"));
    match unreported {
        0 => line,
        some => format!("{line}, {some} without a health report yet"),
    }
}

pub(super) fn notes_summary(count: usize) -> String {
    format!("{count} {}", plural(count, "note", "notes"))
}

pub(super) fn module_summary(name: &str, count: usize) -> String {
    format!("{name} checked: {}", notes_summary(count))
}

pub(super) fn write_footer(out: &mut impl Write) -> io::Result<()> {
    writeln!(out, "\nMore: ck doctor --verbose   every note, in sentences\n      ck doctor --json      the full report for scripts\n      ck doctor --report <file>   a private report with log tails")
}

fn plural<'a>(count: usize, singular: &'a str, plural: &'a str) -> &'a str {
    if count == 1 {
        singular
    } else {
        plural
    }
}

fn daemon_resources(report: &DoctorReport) -> Option<(f64, f64)> {
    let row = report
        .findings
        .iter()
        .find(|f| f.id == "daemon.resources")?;
    Some((
        row.evidence["cores"].as_f64()?,
        row.evidence["memory_bytes"].as_f64()? / 1_000_000.0,
    ))
}

fn write_finding(
    out: &mut impl Write,
    report: &DoctorReport,
    finding: &Finding,
    prefix: &str,
    options: Options,
) -> io::Result<()> {
    let Presentation {
        message,
        hint,
        commands,
    } = present(report, finding);
    writeln!(out, "{prefix}{}", sentence(&message))?;
    if let Some(hint) = hint {
        writeln!(out, "      {}", sentence(&hint))?;
    }
    // A module's text for a milder finding can wait until somebody asks for it.
    let module_text = options.verbose || finding.severity == Severity::Error;
    if let Some(detail) = finding.detail.as_deref().filter(|_| module_text) {
        let room = options.columns.unwrap_or(80);
        for line in wrap_verbatim(detail, room.saturating_sub(MODULE_TEXT_INDENT.len())) {
            writeln!(out, "{MODULE_TEXT_INDENT}{}", line.trim_end())?;
        }
    }
    for (label, command) in &commands {
        writeln!(out, "      {label}: {command}")?;
    }
    if module_text {
        let mut suggested = finding
            .commands
            .iter()
            .filter(|suggested| !commands.iter().any(|(_, own)| own == *suggested))
            .peekable();
        if suggested.peek().is_some() {
            let name = report_module_name(report, &finding.owner);
            writeln!(out, "      {name} suggests:")?;
        }
        // Not wrapped: a line break inside a command would break copying it.
        for command in suggested {
            writeln!(out, "{MODULE_TEXT_INDENT}{command}")?;
        }
    }
    // The module's operator text stays out of the readable line and is shown
    // only on request.
    if options.verbose {
        if finding.layer == Layer::Module
            && report_module_name(report, &finding.owner) != finding.owner
        {
            writeln!(out, "      Module: {}", finding.owner)?;
        }
        if let Some(detail) = operator_detail(finding) {
            writeln!(
                out,
                "      Details: {}",
                detail.lines().collect::<Vec<_>>().join(" ")
            )?;
        }
    }
    Ok(())
}

/// The module's own operator `detail` on a health finding, if it gave one, or
/// the technical reason behind a finding whose sentence leaves it out.
fn operator_detail(finding: &Finding) -> Option<&str> {
    let key = match finding.id.as_str() {
        "module.unhealthy" | "module.degraded" => "detail",
        "network.inspected" | "network.proxy_failed" | "network.proxy_script" => "reason",
        _ => return None,
    };
    finding.evidence[key]
        .as_str()
        .filter(|detail| !detail.trim().is_empty())
}

/// The readable health line for a module health finding: the module's
/// `summary` when it sent one, then its cause in words, otherwise the fixed
/// line for its status.
fn health_line(finding: &Finding) -> String {
    finding.evidence["summary"]
        .as_str()
        .filter(|summary| !summary.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            // The finding's own code comes first and has no sentence for a person.
            let causes = finding.causes.as_ref()?;
            let theirs: Vec<_> = causes
                .iter()
                .filter(|cause| cause.module.as_deref() == Some(&finding.owner))
                .cloned()
                .collect();
            subc_core::prompt_words::cause_line(&finding.owner, &theirs)
        })
        .unwrap_or_else(|| {
            serde_json::from_value::<subc_control::SupervisorHealthStatus>(
                finding.evidence["health"].clone(),
            )
            .unwrap_or(subc_control::SupervisorHealthStatus::Unknown)
            .plain_line()
            .to_owned()
        })
}

pub(super) fn sentence(message: &str) -> String {
    let message = message.lines().collect::<Vec<_>>().join(" ");
    let message = message.trim_end();
    let end = if message.ends_with(['.', '!', '?']) {
        ""
    } else {
        "."
    };
    format!("{message}{end}")
}

pub(super) struct Presentation {
    pub message: String,
    /// What to do about the finding when no command can fix it.
    pub hint: Option<String>,
    pub commands: Vec<(&'static str, String)>,
}

impl Presentation {
    fn say(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            hint: None,
            commands: Vec::new(),
        }
    }

    fn hint(mut self, hint: Option<&str>) -> Self {
        self.hint = hint.map(str::to_owned);
        self
    }

    fn command(mut self, label: &'static str, command: impl Into<String>) -> Self {
        self.commands.push((label, command.into()));
        self
    }

    fn run(self, command: impl Into<String>) -> Self {
        self.command("Run", command)
    }
}

fn health_commands(mut detail: &str) -> Vec<&str> {
    let mut commands = Vec::new();
    // Match paired backticks so an ordinary mention of ck is not a next step.
    while let Some((_, after_open)) = detail.split_once('`') {
        let Some((span, remaining)) = after_open.split_once('`') else {
            break;
        };
        if span.starts_with("ck ") && span != "ck doctor" && !commands.contains(&span) {
            commands.push(span);
            if commands.len() == 3 {
                break;
            }
        }
        detail = remaining;
    }
    commands
}

pub(super) fn present(report: &DoctorReport, finding: &Finding) -> Presentation {
    let mut presentation = present_base(report, finding);
    if finding.layer == Layer::ModuleProgram {
        if let Some(command) = finding.setup_command {
            presentation = presentation.run(command);
        }
        let mut commands = finding
            .evidence
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| {
                if item["kind"].as_str()? != "ref" {
                    return None;
                }
                let name = item["name"].as_str()?;
                let number = if name == "command" {
                    ""
                } else {
                    let number = name.strip_prefix("command_")?;
                    if number.starts_with('0')
                        || number.is_empty()
                        || !number.bytes().all(|b| b.is_ascii_digit())
                    {
                        return None;
                    }
                    number
                };
                let value = item["value"].as_str()?;
                value.starts_with("ck ").then_some((number, value))
            })
            .collect::<Vec<_>>();
        commands.sort_by(|(a, _), (b, _)| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        for (_, command) in commands {
            if Some(command) != finding.setup_command {
                presentation = presentation.run(command);
            }
        }
    }
    presentation
}

/// Puts back a program: the component's own files when the finding names one.
fn setup_command(component: Option<&str>) -> String {
    component.map_or_else(
        || "ck setup".into(),
        |component| format!("ck setup {component}"),
    )
}

fn present_base(report: &DoctorReport, finding: &Finding) -> Presentation {
    use Presentation as P;
    let id = &finding.owner;
    let owner = report_module_name(report, id);
    let evidence = &finding.evidence;
    let text = |key| evidence[key].as_str();
    let local = report.connection_override.is_none();
    let start = |message, command| {
        if local
            && !report.findings.iter().any(|f| {
                ["start_blocked_by", "port_in_use"]
                    .iter()
                    .any(|key| !f.evidence[key].is_null())
            })
        {
            P::say(message).run(command)
        } else {
            P::say(message)
        }
    };
    let module_status = || format!("ck module status {id}");
    let module_logs = || format!("ck module stderr {id}");
    let module_restart = || format!("ck module restart {id}");
    // Only a start of everything brings back a part whose old process the service
    // waits for. That is no advice for another computer's service.
    let restart_all = || text("remedy").filter(|_| local);
    let with_restart_all = |row: Presentation, command: &str| {
        row.hint(Some(
            "Start CortexKit again. Your Fonsos pause for about a minute",
        ))
        .run(command)
    };
    let undo = |message: &str| {
        let row = P::say(message);
        // As a note, it says that the part's own finding explains the trouble.
        match &report.offer {
            Some(offer)
                if finding.severity != Severity::Info
                    && text("window_id") == Some(offer.window_id.as_str()) =>
            {
                row.command("Undo it", &offer.command)
            }
            _ => row,
        }
    };

    if finding.layer == Layer::ModuleProgram {
        if let Some(fix) = &finding.fix {
            let row = P::say(format!("{owner}: {}", finding.summary));
            return if matches!(
                fix.class(),
                cortexkit_doctor::FixClass::Safe | cortexkit_doctor::FixClass::Risky
            ) {
                let full = report
                    .modules
                    .iter()
                    .flatten()
                    .any(|m| m.id == *id && m.mode == Some(ModuleCheckMode::Full));
                row.run(if full {
                    "ck doctor --full --fix"
                } else {
                    "ck doctor --fix"
                })
            } else {
                row
            };
        }
    }

    match (finding.layer, finding.id.as_str()) {
        (Layer::Install, "install.part_missing") => P::say(&finding.summary).run("ck setup"),
        (Layer::Install, "install.setup_choices_unreadable") => P::say(&finding.summary),
        // Setup installs every part but the program that runs it.
        (Layer::Install, "install.binary_missing") if text("binary") == Some("ck") => P::say("The ck command isn't installed on this computer").run(INSTALL_COMMAND),
        (Layer::Install, "install.binary_missing") => P::say(format!("This installation is missing {}", text("binary").unwrap_or("a required program"))).run(setup_command(text("component"))),
        (Layer::Install, "install.binary_changed") => P::say(format!("{} was changed after it was installed", text("binary").unwrap_or("An installed program"))).run(setup_command(text("component"))),
        (Layer::Install, "install.app_missing") => P::say(format!("The app of {} is missing, so it can't start", text("name").unwrap_or("a module"))).run(setup_command(text("component"))),
        (Layer::Install, "install.app_changed") => P::say(format!("The app of {} was changed after it was installed. macOS can refuse to start it", text("name").unwrap_or("a module"))).run(setup_command(text("component"))),
        (Layer::Install, "install.app_link") => P::say(format!("{} is a link that CortexKit didn't make. Move it aside, then install {} again", text("path").unwrap_or("A program"), text("name").unwrap_or("the module"))).run(setup_command(text("component"))),
        (Layer::Install, "install.macos_too_old" | "install.programs_emulated") => P::say(&finding.summary).hint(text("hint")),
        (Layer::Install, "install.old_layout") => P::say("Your copy of ck is installed in the old location. The next upgrade can move it").run("ck upgrade"),
        (Layer::Install, "install.signature_invalid") => P::say(format!("The system couldn't verify the signature on {}", text("binary").unwrap_or("an installed program"))).run("ck setup"),
        (Layer::Install, "install.versions") => {
            let versions = evidence["binaries"].as_object().into_iter().flatten().filter_map(|(name, version)| Some(format!("{name} {}", version.as_str()?))).collect::<Vec<_>>();
            if versions.is_empty() {
                P::say("No installed program versions were recorded")
            } else {
                P::say(format!("You have {} installed", versions.join(", ")))
            }
        }
        (Layer::Service, "service.stopped") if !evidence["start_blocked_by"].is_null() =>
            P::say("The stack was stopped on purpose. Resolve the update problem before starting it"),
        (Layer::Service, "service.stopped") => start("The stack was stopped on purpose", "ck stack start"),
        (Layer::Service, "service.not_running" | "service.not_loaded") if text("port_in_use").is_some() =>
            P::say(finding.summary.trim_end_matches('.')),
        (Layer::Service, "service.not_loaded") => start("The stack's background service isn't installed in the service manager", "ck stack start"),
        (Layer::Service, "service.not_running") => start("The stack's background service is loaded but isn't running", "ck stack start"),
        (Layer::Service, "service.unknown") if text("hint").is_some() => P::say("Couldn't tell whether the stack's background service is running").hint(text("hint")),
        (Layer::Service, "service.unknown") => P::say("Couldn't tell whether the stack's background service is running").run("ck stack status"),
        (Layer::Service, "service.stale_marker") => P::say("The stack is running, but the last stop is still recorded"),
        (Layer::Service, "account.password_missing" | "service.operator_prompt" | "service.program_protection") => {
            let row = P::say(finding.summary.trim_end_matches('.').replace('`', ""));
            match text("command") {
                Some(command) => row.run(command),
                None => row,
            }
        }
        (Layer::Service, "account.deletion_pending") => {
            // Keep the command on its own line, as `Presentation` does for
            // other findings: `sentence` must never put a full stop after it.
            let message = match text("when") {
                Some(when) => format!("Your CortexKit account will be deleted, not before {when}"),
                None => finding
                    .summary
                    .split(". To keep it")
                    .next()
                    .unwrap_or(&finding.summary)
                    .to_owned(),
            };
            P::say(message).command("To keep it", text("command").unwrap_or("ck account delete --cancel"))
        }
        (Layer::Service, "vault.locked") => match text("command") {
            Some(command) => P::say("Your vault is locked since this computer started")
                .command("Enter its password", command),
            None => P::say(&finding.summary),
        },
        (Layer::Service, "service.copied_computer" | "service.replaced_computer") => {
            // The command stands below, where every finding has its own.
            let message = finding.summary.trim_end_matches(": ck machine");
            P::say(message).run(text("command").unwrap_or("ck machine"))
        }
        (Layer::Service, "service.computer_needs_sign_in") => P::say(&finding.summary),
        (Layer::Service, "service.no_safety_level") => {
            P::say(&finding.summary).run(text("command").unwrap_or("ck safety"))
        }
        (Layer::Service, "network.inspected" | "network.proxy_failed" | "network.proxy_script" | "network.proxy_unusable") => P::say(&finding.summary).hint(text("hint")),
        (Layer::Service, "network.proxy_only_here") => {
            let said = P::say(&finding.summary).hint(text("hint"));
            match text("command") {
                Some(command) => said.run(command),
                None => said,
            }
        }
        (Layer::Daemon, "daemon.not_running") => start("The CortexKit service isn't running", "ck stack start"),
        (Layer::Daemon, "daemon.unreachable") if !local => P::say("The CortexKit service selected with a connection override didn't answer"),
        (Layer::Daemon, "daemon.unreachable") if text("manager") == Some("running") => P::say("The CortexKit service is running but didn't answer in time. It may be busy, for example right after a start. Run ck doctor again in a minute").run("ck daemon triage"),
        (Layer::Daemon, "daemon.unreachable") => P::say("The CortexKit service didn't answer").run("ck daemon triage"),
        (Layer::Daemon, "daemon.connection_lost") => P::say("The CortexKit service disconnected before the checks could finish").run("ck stack status"),
        (Layer::Daemon, "daemon.resources") => match daemon_resources(report) {
            Some((cores, memory)) => P::say(format!("The CortexKit service was using {cores:.2} CPU cores and {memory:.0} MB of memory")),
            None => P::say("This check couldn't measure CPU and memory use for the CortexKit service"),
        },
        (Layer::Daemon, "daemon.cpu_high") => P::say("The CortexKit service is using more CPU than expected").run("ck daemon triage"),
        (Layer::Disk, "disk.low_space") => {
            let space = evidence["free_bytes"].as_f64().unwrap_or_default() / 1_000_000_000.0;
            P::say(format!("Only {space:.1} GB is free on the disk holding the stack's data. Free some space before updating"))
        }
        (Layer::Disk, "disk.folder_permissions") => P::say("The stack's data, settings or connection files are accessible to other users. Restrict access to the affected location"),
        (Layer::Window, "window.unhealthy_update") => {
            let module = text("module").map_or(owner, |module| report_module_name(report, module));
            let title = text("title").unwrap_or_default();
            undo(&format!("{module} was unhealthy after an update ({title})"))
        }
        (Layer::Window, "window.interrupted" | "window.revert_interrupted") => undo(&finding.summary),
        (Layer::Window, "window.reverting") if finding.severity == Severity::Warning => P::say(&finding.summary).run("ck upgrade --undo --list"),
        (Layer::Module, "module.hub_not_set_up") => {
            let row = P::say("This computer has no main computer yet, so rooms, Fonso locations and memory can't be shared");
            match evidence["other_computer_paired"].as_bool() {
                Some(true) => row.run("ck callosum hub set <computer>"),
                Some(false) => row.run("ck upgrade"),
                None => row.run("ck hub status"),
            }
        }
        (Layer::Module, "module.stopped_by_operator") => P::say(format!("An operator stopped {owner}. Restarting the CortexKit service will start it again")).run(format!("ck module start {id}")),
        (Layer::Module, "module.crash_loop") => P::say(format!("{owner} has crashed at least three times in ten minutes")).run(module_logs()),
        (Layer::Module, "module.admission_refused") if text("reason") == Some("registration_channel_unsupported") => P::say(format!("The CortexKit service refused to run {owner} because it doesn't declare support for registration")).run("ck upgrade"),
        (Layer::Module, "module.admission_refused") => P::say(format!("The CortexKit service refused to admit {owner}")).run(module_status()),
        (Layer::Module, "module.refused") => P::say(format!("{owner} is stopped. {}", text("message").unwrap_or_default())),
        (Layer::Module, "module.failed") => P::say(format!("{owner} stopped after a failure")).run(module_logs()),
        (Layer::Module, "module.unresponsive") => P::say(format!("{owner} isn't responding")).run(module_restart()),
        (Layer::Module, "module.starting") => P::say(format!("{owner} is starting")),
        (Layer::Module, "module.restarting" | "module.draining") if text("remedy").is_some() => {
            let row = P::say(format!("{owner} is off and doesn't start again by itself"));
            match restart_all() {
                Some(command) => with_restart_all(row, command),
                None => row,
            }
        }
        (Layer::Module, "module.restarting") => P::say(format!("{owner} is restarting")),
        (Layer::Module, "module.draining") => P::say(format!("{owner} is finishing work before it stops")),
        (Layer::Module, "module.unknown_state") => P::say(format!("{owner} reported a state this version of ck doesn't recognize")).run(module_status()),
        (Layer::Module, "module.unhealthy" | "module.degraded") => {
            // Never the module's operator `detail`: that is shown only with
            // --verbose and in --json.
            // A module sends the person here from other places, too. In this report that
            // would lead in a circle.
            let line = health_line(finding);
            let line = match line.rfind(". ") {
                Some(end) if line.trim_end_matches('.').ends_with("un `ck doctor`") => &line[..=end],
                _ => &line,
            };
            let row = P::say(format!("{owner}: {}", line.trim_end()));
            let commands = text("summary").map(health_commands).unwrap_or_default();
            if commands.is_empty() && line.len() < health_line(finding).len() {
                row
            } else if commands.is_empty() && finding.id == "module.unhealthy" && text("summary").is_none() {
                row.run(module_restart())
            } else if commands.is_empty() {
                // What it says about itself, or that it works, speaks against a restart.
                row.run(module_status())
            } else {
                commands.into_iter().fold(row, |row, command| row.run(command))
            }
        }
        (Layer::Module, "module.not_serving") => P::say(format!("{owner} isn't accepting requests")).run(module_restart()),
        (Layer::Module, "module.not_recognized") => match text("remedy") {
            Some(command) => P::say(format!("{owner} isn't running the version that CortexKit installed. Some of its functions may be refused")).run(command),
            None => P::say(&finding.summary),
        },
        (Layer::Module, "module.observed_unhealthy") => {
            let observed = &evidence["observed"];
            let row = match observed["detail"].as_str() {
                Some(detail) => P::say(format!("{owner}: {}", detail.trim_end_matches("; 0 calls refused"))),
                None => P::say(&finding.summary),
            };
            match restart_all() {
                Some(command) => with_restart_all(row, command),
                // It was restarted several times already.
                None if observed["reason"] == "restart_loop" => row.run(module_logs()),
                None => row.run(module_restart()),
            }
        }
        (Layer::Module, "module.daemon_unavailable") => P::say("Module status isn't available because the CortexKit service didn't answer"),
        (Layer::ModuleProgram, "module_program.connection_override") => P::say("Local module checks were skipped because you selected a different connection"),
        (Layer::ModuleProgram, "module_program.config_unreadable") => P::say("Couldn't read the module settings needed to run local checks").run("ck daemon lint"),
        (Layer::ModuleProgram, "module_program.identity_unreadable") => P::say(format!("Couldn't verify which program ran the check for {owner}, so its results weren't used")).run("ck upgrade"),
        (Layer::ModuleProgram, "module_program.crashed") => P::say(format!("{owner}'s check exited without a report")).run("ck upgrade"),
        // A check that can't launch usually means the module's program file is missing or
        // changed; `ck setup <module>` puts back the installed release's files.
        (Layer::ModuleProgram, "module_program.spawn_failed") => match super::setup::Component::setup_name(id) {
            Some(name) => P::say(format!("Couldn't start the check for {owner}; its program may be missing or changed")).run(format!("ck setup {name}")),
            None => P::say(format!("Couldn't start the check for {owner}")).run("ck upgrade"),
        },
        (Layer::ModuleProgram, "module_program.invalid_output") => P::say(format!("{owner}'s check didn't return a readable report")).run("ck upgrade"),
        (Layer::ModuleProgram, "module_program.timed_out") => P::say(format!("{owner}'s check took too long to finish")).run("ck doctor --full"),
        (Layer::ModuleProgram, "module_program.not_started") => P::say(format!("{owner}'s check didn't get a chance to start")).run("ck doctor --full"),
        (Layer::ModuleProgram, "module_program.restart_failed") => P::say(format!("Couldn't start {owner} again after its check or repair")).run(format!("ck module start {id}")),
        (Layer::Install, "install.timed_out") => P::say("Couldn't finish checking the installation in time. Run ck doctor again."),
        (Layer::Disk, "disk.timed_out") => P::say("Couldn't finish checking the disk in time. Run ck doctor again."),
        (_, id) if id.ends_with(".check_failed") || id.ends_with(".timed_out") => {
            let subject = match text("check") {
                Some("runtime_paths" | "binary_metadata") => "the installed programs".into(),
                Some("inventory") => "installed program versions".into(),
                Some("codesign") => "program signatures".into(),
                Some("disk_space") => "free disk space".into(),
                Some("folder_permissions") => "file permissions".into(),
                Some("manager observation") => "the background service".into(),
                Some("CPU sample") => "the service's CPU use".into(),
                Some("window read") => "the saved updates".into(),
                Some("supervisor.list") => "the list of supervised modules".into(),
                Some("supervisor.health") => "the modules' reported health".into(),
                Some("supervisor.terminals") => format!("recent exits for {owner}"),
                Some("log fallback") => "local module logs".into(),
                _ => match finding.layer {
                    Layer::Install => "the installation",
                    Layer::Disk => "the disk holding the stack's data",
                    _ => "this part of the stack",
                }.into(),
            };
            if id.ends_with(".timed_out") {
                P::say(format!("Checking {subject} took too long"))
            } else {
                P::say(format!("Couldn't check {subject}"))
            }
        }
        _ => P::say(&finding.summary),
    }
}
