use std::time::Duration;
use std::{
    ffi::OsString,
    io::Write,
    sync::{Arc, Mutex},
};

use cortexkit_doctor::runner::FixProgress;
use serde::Serialize;
use subc_core::doctor::{
    self, DoctorOptions, DoctorReport, DoctorRun, FixSkip, Interrupt, LogFallback, LogFallbackRead,
    LogTail, LogTailRecord, ModuleFix, ModuleFixDecision, ModuleFixOutcome, ModuleFixSkip,
    ModuleRestart, Programs, Prompter, ReportFile,
};
use subc_core::setup;

use super::{log_tail, response_budget, Command};

mod agent;
mod agent_talk;
mod fix_stream;
mod from;
mod full_stream;
mod interrupt;
mod invocation;
mod issue;
mod nested;
mod plain;
pub(crate) mod presence;
mod report_file;
mod stream;
pub(super) use invocation::exit_on_stream_invocation;
use report_file::ReportTarget;

// Keep triage in its own source file without widening the helpers' visibility.
include!("triage.rs");

pub(super) const HELP: &str = "ck doctor — diagnose the stack, even when the CortexKit service is down

usage:
  ck doctor [--verbose] [--json] [--report <file>] [--full] [--fix] [--subc <connection-file>]
  ck doctor --issue [--report <file>]
  ck doctor --agent [--forget]
  ck doctor --agent --stream [--from <file>] [--parent-window <handle>]
  ck doctor --json --stream [--from <file>] [--evidence]
  ck doctor --full --json --stream --module <id> [--evidence] [--parent-window <handle>]
  ck doctor --fix --json --stream --only <key>@<digest>[,...] [--force] [--evidence] [--parent-window <handle>]
  ck doctor --issue --json --preview [--words-stdin]
  ck doctor --issue --json --stream --submit <digest> [--parent-window <handle>]

  --verbose        include every diagnostic note in plain text
  --json           print one JSON document; for a completed run, stderr is used only if the report cannot be written
  --report <file>  save a private, unsanitized report with module log lines, which can contain names of folders and projects
  --full           run deep checks one module at a time (up to 30 minutes each)
  --fix            attempt to undo an update when offered, or ask to apply module fixes
  --issue          save sanitized module reports and ask before filing publicly
  --preview        save and print the sanitized issue send set without filing
  --words-stdin    read the reporter's UTF-8 words from stdin for the issue preview
  --submit         ask for approval and file a saved send set by digest
  --agent          open the standalone Pi rescue agent for the local stack
  --forget         with --agent, remove only the local rescue login and exit
  --subc <file>    check a specific CortexKit service; cannot be used with --fix or an interactive rescue
  --stream         write live JSON events instead of one report
  --from <file>    check the module named in a failure file first
  --evidence       include structured evidence in stream findings
  --module <id>    check just this module in the full stream
  --only           select fixes by finding key and plan digest
  --force          allow selected risky fixes (fix stream only)
  --parent-window  Windows owner window handle in decimal";

#[derive(Debug, Default)]
pub(super) struct Options {
    report: Option<PathBuf>,
    fix: bool,
    full: bool,
    verbose: bool,
    issue: bool,
    pub(super) agent: bool,
    forget: bool,
}

pub(super) fn parse(
    tail: Vec<OsString>,
    json: &mut bool,
    subc: &mut Option<PathBuf>,
) -> Result<Command, CkError> {
    if subc
        .as_deref()
        .is_some_and(|path| !valid_path_arg(path.as_os_str()))
    {
        return Err(CkError::Usage("doctor --subc requires a path".into()));
    }
    let mut options = Options::default();
    let mut help = false;
    let mut args = tail.into_iter();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--json") => *json = true,
            Some("--subc") => *subc = Some(path_value(&mut args, "--subc")?),
            Some("--report") if options.report.is_none() => {
                options.report = Some(path_value(&mut args, "--report")?);
            }
            Some("--fix") if !options.fix => options.fix = true,
            Some("--full") if !options.full => options.full = true,
            Some("--verbose") if !options.verbose => options.verbose = true,
            Some("--issue") if !options.issue => options.issue = true,
            Some("--agent") if !options.agent => options.agent = true,
            Some("--forget") if !options.forget => options.forget = true,
            Some("--force") => {
                return Err(CkError::Usage("doctor --force is not available".into()))
            }
            Some("-h" | "--help" | "help") => help = true,
            _ => {
                return Err(CkError::Usage(format!(
                    "unknown or repeated doctor argument {arg:?}"
                )))
            }
        }
    }
    if help {
        Ok(Command::Help(HELP.into()))
    } else {
        Ok(Command::Doctor(options))
    }
}

fn path_value(args: &mut impl Iterator<Item = OsString>, flag: &str) -> Result<PathBuf, CkError> {
    args.next()
        .filter(|value| valid_path_arg(value))
        .map(PathBuf::from)
        .ok_or_else(|| CkError::Usage(format!("doctor {flag} requires a path")))
}

fn valid_path_arg(value: &OsStr) -> bool {
    !value.is_empty() && !value.to_string_lossy().starts_with('-')
}

struct LocalLogs;

impl LogFallback for LocalLogs {
    fn tail(&self, module_id: &str) -> LogFallbackRead {
        let (tail, run_folder_warning) = log_tail::read_bounded_tail(module_id);
        LogFallbackRead {
            tail: tail.map_err(|error| error.to_string()).map(|tail| {
                tail.map(|tail| LogTail {
                    module_id: module_id.into(),
                    entries: tail.entries.into_iter().map(|entry| entry.line).collect(),
                    truncated: tail.truncated,
                })
            }),
            run_folder_warning,
        }
    }
}

#[derive(Default)]
struct Terminal {
    tty: Option<Arc<Tty>>,
    show_fix_progress: bool,
    fix_line: Mutex<Option<Arc<Mutex<FixLine>>>>,
}

#[derive(Default)]
struct FixLine {
    showing: bool,
    finished: bool,
}

#[cfg(unix)]
struct Tty {
    reader: std::sync::Mutex<io::BufReader<fs::File>>,
    writer: fs::File,
}

#[cfg(windows)]
struct Tty {
    // Use console stderr for Unicode output when available; otherwise open the
    // console directly so prompts cannot end up in a redirected report.
    output: Option<fs::File>,
}

impl Terminal {
    fn open(ckni: bool, show_fix_progress: bool) -> Self {
        Self {
            tty: (!ckni && env::var_os("CK_RESCUE_SESSION").is_none())
                .then(Tty::open)
                .flatten()
                .map(Arc::new),
            show_fix_progress,
            ..Self::default()
        }
    }

    fn write(&self, text: &str) -> io::Result<()> {
        self.tty
            .as_ref()
            .ok_or_else(|| io::Error::other("no terminal"))?
            .write(text)
    }

    fn ask(&self, text: &str) -> Option<String> {
        self.write(text).ok()?;
        let mut line = String::new();
        let read = self.tty.as_ref()?.read_line(&mut line).ok()?;
        (read > 0).then(|| line.trim().to_owned())
    }

    fn yes(&self, question: &str) -> bool {
        self.ask(question).is_some_and(|answer| {
            answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes")
        })
    }
}

impl Tty {
    #[cfg(unix)]
    fn open() -> Option<Self> {
        let writer = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .ok()?;
        let reader = writer.try_clone().ok()?;
        Some(Self {
            reader: std::sync::Mutex::new(io::BufReader::new(reader)),
            writer,
        })
    }

    #[cfg(windows)]
    fn open() -> Option<Self> {
        use io::IsTerminal;

        // Unix reads /dev/tty even with redirected stdin. On Windows, require
        // console stdin so Rust uses the Unicode console API and never reads a pipe.
        if !io::stdin().is_terminal() {
            return None;
        }
        let output = if io::stderr().is_terminal() {
            None
        } else {
            Some(
                fs::OpenOptions::new()
                    .write(true)
                    .open(r"\\.\CONOUT$")
                    .ok()?,
            )
        };
        Some(Self { output })
    }

    #[cfg(unix)]
    fn write(&self, text: &str) -> io::Result<()> {
        (&self.writer).write_all(text.as_bytes())
    }

    #[cfg(windows)]
    fn write(&self, text: &str) -> io::Result<()> {
        let text = text.replace('\n', "\r\n");
        match &self.output {
            Some(output) => {
                let mut output = output;
                output.write_all(text.as_bytes())
            }
            None => io::stderr().write_all(text.as_bytes()),
        }
    }

    #[cfg(unix)]
    fn read_line(&self, line: &mut String) -> io::Result<usize> {
        use io::BufRead;
        self.reader
            .lock()
            .map_err(|_| io::Error::other("terminal reader lock was poisoned"))?
            .read_line(line)
    }

    #[cfg(windows)]
    fn read_line(&self, line: &mut String) -> io::Result<usize> {
        io::stdin().read_line(line)
    }
}

impl Prompter for Terminal {
    fn interactive(&self) -> bool {
        self.tty.is_some()
    }

    fn confirm(&self, module: &str, finding: &cortexkit_doctor::Finding) -> bool {
        let fix = finding.fix();
        let Some(plan) = fix.plan() else { return false };
        let mut prompt = format!("\n{module}: {}\n", finding.summary());
        for step in plan.steps() {
            prompt.push_str(&format!("  - {step}\n"));
        }
        prompt.push_str(if fix.needs_stop() {
            "The module must be stopped before applying this fix.\n"
        } else {
            "No module stop is needed.\n"
        });
        prompt.push_str(if fix.class() == cortexkit_doctor::FixClass::Risky {
            "Apply this risky fix? [y/N] "
        } else {
            "Apply this fix? [y/N] "
        });
        self.yes(&prompt)
    }

    fn confirm_deep_stop(&self, module: &str) -> bool {
        self.yes(&format!(
            "Stop {module} for up to 30 minutes to finish its deep checks? Fonsos that use it wait until it is back. [y/N] "
        ))
    }

    fn full_progress(&self, module: &str, elapsed: Duration, limit: Duration) {
        let elapsed = elapsed.as_secs();
        let mins = elapsed / 60;
        let seconds = elapsed % 60;
        let elapsed = if mins == 0 {
            format!("{seconds} s")
        } else if seconds == 0 {
            format!("{mins} min")
        } else {
            format!("{mins} min {seconds} s")
        };
        let line = format!(
            "Checking {module} in full, {elapsed} of up to {} min\n",
            limit.as_secs() / 60
        );
        if self.write(&line).is_err() {
            let _ = io::stderr().write_all(line.as_bytes());
        }
    }

    fn fix_progress(&self) -> Option<Box<dyn FnMut(FixProgress) + Send>> {
        if !self.show_fix_progress {
            return None;
        }
        let tty = self.tty.clone()?;
        let line = Arc::new(Mutex::new(FixLine::default()));
        *self.fix_line.lock().ok()? = Some(Arc::clone(&line));
        Some(Box::new(move |step| {
            let Ok(mut line) = line.lock() else { return };
            if !line.finished {
                let counts = step.counts().map(|(done, of)| format!("{done} of {of}"));
                let text = if let Some(counts) = &counts {
                    format!("{} {counts}", step.sentence())
                } else {
                    step.sentence().to_owned()
                };
                line.showing = true;
                let _ = tty.write(&setup::presentation::waiting_line(
                    &text,
                    counts.as_deref(),
                    false,
                ));
            }
        }))
    }

    fn finish_fix_progress(&self) {
        let line = self.fix_line.lock().ok().and_then(|mut slot| slot.take());
        if let (Some(tty), Some(line)) = (&self.tty, line) {
            if let Ok(mut line) = line.lock() {
                // A progress callback may still be finishing after the part exits.
                line.finished = true;
                if line.showing {
                    let _ = tty.write(&setup::presentation::waiting_line("", None, false));
                }
            }
        }
    }
}

// The test executable can substitute a local GitHub API and simulate failed
// signal registration. The shipped ck never reads those settings from its environment.
pub(crate) fn test_settings() -> (Option<OsString>, bool) {
    (None, false)
}

pub(crate) fn confirm_full_check(
    text: &str,
    owner: Option<u64>,
    interrupt: &Interrupt,
) -> presence::Confirmation {
    presence::confirm_full(text, owner, interrupt)
}

pub(super) async fn run(
    options: Options,
    explicit_connection: Option<PathBuf>,
    output: JsonOutput,
) -> Result<(), CkError> {
    let env_connection = env::var_os("SUBC_CONNECTION_FILE");
    if options.issue {
        let conflict = [
            (options.fix, "--fix"),
            (options.full, "--full"),
            (output.ckni, "ckni"),
            (output.enabled, "--json"),
            (options.agent, "--agent"),
            (options.forget, "--forget"),
            (explicit_connection.is_some(), "--subc"),
            (env_connection.is_some(), "SUBC_CONNECTION_FILE"),
        ];
        if let Some((_, flag)) = conflict.into_iter().find(|(present, _)| *present) {
            return Err(CkError::Usage(format!(
                "doctor --issue cannot be used with {flag}"
            )));
        }
    }
    if options.agent || options.forget {
        if options.full {
            return Err(CkError::Usage(
                "doctor --full cannot be used with --agent or --forget".into(),
            ));
        }
        return agent::run(&options, explicit_connection.is_some(), output.ckni);
    }
    let connection_override = explicit_connection.or_else(|| {
        env_connection
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    });
    if options.fix && connection_override.is_some() {
        return Err(CkError::Usage(
            "doctor --fix cannot be used with --subc or SUBC_CONNECTION_FILE".into(),
        ));
    }
    #[cfg(any(windows, target_os = "linux"))]
    let app_launch =
        (options.verbose && !output.enabled && !options.issue).then(|| connection_override.clone());
    let report = options
        .report
        .as_deref()
        .map(ReportTarget::create)
        .transpose()?;
    let terminal = Arc::new(Terminal::open(output.ckni, !output.enabled));
    let interrupt = Arc::new(Interrupt::default());
    let (github_api, fail_secondary_event) = crate::doctor_cli::test_settings();
    interrupt::listen(
        Arc::clone(&interrupt),
        Arc::clone(&terminal),
        fail_secondary_event,
    );
    let logs = Arc::new(LocalLogs);
    let (doctor::ProgramRun { run, checked }, running_modules) =
        doctor::run_with_programs_and_summary(
            DoctorOptions {
                connection_override,
                fix: options.fix,
            },
            Programs {
                prompter: terminal.as_ref(),
                interrupt: &interrupt,
                operator_budget: response_budget::operator(),
                mode: if options.full {
                    cortexkit_doctor::Mode::Full
                } else {
                    cortexkit_doctor::Mode::Quick
                },
                full_feedback: !output.enabled,
            },
            logs.clone(),
        );
    let issues = options
        .issue
        .then(|| issue::file(checked, &terminal, &interrupt, logs.as_ref(), github_api));
    let exit_code = complete(
        Completion {
            run,
            issues,
            interrupt: Some(&interrupt),
            plain: plain::Options {
                running_modules,
                verbose: options.verbose,
                columns: terminal_size::terminal_size().map(|(width, _)| width.0.into()),
            },
        },
        report,
        output,
        &mut io::stdout().lock(),
        &mut io::stderr().lock(),
        write_full_report,
    )?;
    #[cfg(any(windows, target_os = "linux"))]
    if let Some(connection) = app_launch {
        let line = app_launch_line(connection.as_deref()).await;
        writeln!(io::stdout().lock(), "{line}").map_err(stdout_error)?;
    }
    if exit_code == 0 {
        Ok(())
    } else {
        Err(CkError::StackWindowExit {
            exit_code: i32::from(exit_code),
        })
    }
}

#[cfg(any(windows, target_os = "linux"))]
async fn app_launch_line(connection: Option<&Path>) -> String {
    use super::{discover_connection_file, CkClient};
    use subc_control::{AppBuildEntry, AppTrustedReply, AppTrustedRequest};

    let check = tokio::time::timeout(Duration::from_secs(5), async {
        let file = discover_connection_file(connection).ok()?;
        let mut client = CkClient::connect_owner_local(file, "doctor.app")
            .await
            .ok()?;
        let reply = client
            .rpc_value_with_timeout(
                AppTrustedRequest::new().with_launch_check(),
                Duration::from_secs(5),
            )
            .await
            .ok()?;
        let reply: AppTrustedReply<AppBuildEntry> = serde_json::from_value(reply).ok()?;
        reply.launch_check
    })
    .await
    .ok()
    .flatten();
    match check {
        Some(check) => format!(
            "Alfonso Desktop (service): {} — {}",
            check.reason.escape_debug(),
            check.message.escape_debug()
        ),
        None => "Alfonso Desktop (service): could not determine app launch trust from the service."
            .into(),
    }
}

#[derive(Serialize)]
struct FullReport<'a> {
    #[serde(flatten)]
    document: &'a DoctorReport,
    log_tails: &'a [LogTailRecord],
}

fn write_full_report(file: &mut impl Write, report: &FullReport<'_>) -> io::Result<()> {
    // A saved problem report is copied to other people and tools. A pending
    // account deletion is private, so it stays out of the file even though
    // the live plain and `--json` reports above show it to the person here.
    let mut document = serde_json::to_value(report.document)?;
    strip_account_deletion_value(&mut document);
    if let Some(map) = document.as_object_mut() {
        map.insert("log_tails".into(), serde_json::to_value(report.log_tails)?);
    }
    serde_json::to_writer_pretty(&mut *file, &document)?;
    writeln!(file)
}

fn strip_account_deletion(findings: &mut Vec<subc_core::doctor::Finding>) {
    findings.retain(|finding| finding.id != "account.deletion_pending");
}

fn strip_account_deletion_value(document: &mut serde_json::Value) {
    if let Some(findings) = document.get_mut("findings").and_then(|v| v.as_array_mut()) {
        findings.retain(|finding| finding["id"] != "account.deletion_pending");
    }
    if let Some(before) = document
        .pointer_mut("/fix/findings_before")
        .and_then(|v| v.as_array_mut())
    {
        before.retain(|finding| finding["id"] != "account.deletion_pending");
    }
}

struct Completion<'a> {
    run: DoctorRun,
    issues: Option<issue::Rows>,
    interrupt: Option<&'a Interrupt>,
    plain: plain::Options,
}

impl From<DoctorRun> for Completion<'_> {
    fn from(run: DoctorRun) -> Self {
        Self {
            run,
            issues: None,
            interrupt: None,
            plain: plain::Options::default(),
        }
    }
}

fn complete<'a>(
    completion: impl Into<Completion<'a>>,
    target: Option<ReportTarget>,
    output: JsonOutput,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
    write_report: impl FnOnce(&mut fs::File, &FullReport<'_>) -> io::Result<()>,
) -> Result<u8, CkError> {
    let Completion {
        run: mut result,
        issues,
        interrupt,
        plain,
    } = completion.into();
    let mut incomplete = None;
    if let Some(mut target) = target {
        result.document.report = Some(ReportFile {
            path: target.path.clone(),
            sanitized: false,
        });
        let full = FullReport {
            document: &result.document,
            log_tails: &result.log_tails,
        };
        if let Err(error) = target.write(|file| write_report(file, &full)) {
            result.document.report = None;
            result.exit_code = 1;
            incomplete = Some(target.path.clone());
            let message = error.to_string().lines().collect::<Vec<_>>().join(" ");
            // Failure to print a diagnostic must not suppress the completion document.
            let _ = writeln!(
                stderr,
                "Could not write doctor report {:?}: {message}",
                target.path
            );
        }
    }
    if issues.is_some() {
        strip_account_deletion(&mut result.document.findings);
        if let Some(fix) = result.document.fix.as_mut() {
            strip_account_deletion(&mut fix.findings_before);
        }
    }
    let stdout = &mut UntilClosed(stdout);
    let printed = (|| {
        if output.enabled {
            let document = output.value(&serde_json::to_value(&result.document)?);
            serde_json::to_writer_pretty(&mut *stdout, &document)?;
            writeln!(stdout).map_err(stdout_error)?;
        } else {
            write_human(stdout, &result.document, incomplete.as_deref(), plain)
                .map_err(stdout_error)?;
            if let Some(issues) = issues {
                if issues.failed() {
                    result.exit_code = 1;
                }
                issues.write(stdout).map_err(stdout_error)?;
            }
        }
        stdout.flush().map_err(stdout_error)
    })();
    if let Some(signal) = interrupt.and_then(Interrupt::signal) {
        return Ok((128 + signal) as u8);
    }
    printed?;
    Ok(result.exit_code)
}

/// Drops what comes after a reader has closed early, as `ck doctor | head` does. The exit
/// code then still says how the computer is, not that printing failed.
struct UntilClosed<'a, W>(&'a mut W);

impl<W: Write> Write for UntilClosed<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self.0.write(bytes) {
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(bytes.len()),
            written => written,
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        subc_core::cli_output::stdout_result(self.0.flush())
    }
}

fn stdout_error(error: io::Error) -> CkError {
    CkError::Message(format!("could not print doctor report: {error}"))
}

fn write_human(
    out: &mut impl Write,
    report: &DoctorReport,
    incomplete: Option<&Path>,
    options: plain::Options,
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let verbose = options.verbose;
    plain::write_summary(out, report, options, &chrono::Local::now().format("%H:%M"))?;
    #[cfg(target_os = "linux")]
    if verbose {
        writeln!(out, "\n{}", doctor::linux_app_host_line())?;
    } else if let Some(advice) = doctor::linux_app_host_advice() {
        writeln!(out, "\n{advice}")?;
    }
    if let Some(fix) = &report.fix {
        if let Some(result) = &fix.result {
            writeln!(out, "{}", result.human())?;
        } else {
            match fix.skipped {
                Some(FixSkip::NothingToFix) if fix.module_fixes.is_empty() => {
                    writeln!(out, "Nothing to fix.")?
                }
                Some(FixSkip::ManagerObservationOverdue) => {
                    writeln!(
                        out,
                        "Fix skipped: the service manager observation is still running."
                    )?;
                }
                Some(FixSkip::Interrupted) => writeln!(out, "Fix skipped: interrupted.")?,
                Some(FixSkip::NothingToFix) | None => (),
            }
        }
        for module in &fix.module_fixes {
            write_module_fix(out, module)?;
        }
        if fix
            .module_fixes
            .iter()
            .any(|row| row.skip_reason == Some(ModuleFixSkip::RevertFirst))
        {
            writeln!(out, "Run `ck doctor --fix` again to apply module fixes.")?;
        }
    }
    if let Some(saved) = &report.report {
        writeln!(out, "Saved unsanitized report to {}", saved.path.display())?;
        writeln!(
            out,
            "It holds module log lines, which can contain names of folders and projects."
        )?;
    } else if let Some(path) = incomplete {
        writeln!(out, "Report at {} is incomplete.", path.display())?;
    }
    if report.connection_override.is_some() {
        writeln!(out, "Undo offer withheld: rerun without --subc or SUBC_CONNECTION_FILE to check the local stack.")?;
    }
    plain::write_footer(out)
}

fn write_module_fix(out: &mut impl Write, fix: &ModuleFix) -> io::Result<()> {
    let decision = match fix.decision {
        ModuleFixDecision::Applied => "applied",
        ModuleFixDecision::Declined => "declined",
        ModuleFixDecision::Skipped => "skipped",
    };
    let part_sentence = fix
        .result
        .as_ref()
        .and_then(|result| result.part_sentence.as_deref());
    let label = if part_sentence.is_some() {
        "Part"
    } else {
        "Module"
    };
    write!(
        out,
        "{label} fix {} [{}]: {decision}",
        fix.finding, fix.module
    )?;
    if let Some(reason) = fix.skip_reason {
        let reason = match reason {
            ModuleFixSkip::NoTerminal => "no_terminal",
            ModuleFixSkip::RevertFirst => "revert_first",
            ModuleFixSkip::ManagerObservationOverdue => "manager_observation_overdue",
            ModuleFixSkip::StopFailed => "stop_failed",
            ModuleFixSkip::OperatorPresenceUnavailable => "operator_presence_unavailable",
            ModuleFixSkip::ProgramChanged => "program_changed",
            ModuleFixSkip::Interrupted => "interrupted",
            ModuleFixSkip::SignalSetupFailed => "signal_setup_failed",
        };
        write!(out, " {reason}")?;
        if let Some(why) = fix.not_asked {
            write!(out, "; {why}")?;
        }
        #[cfg(windows)]
        if fix.skip_reason == Some(ModuleFixSkip::NoTerminal) {
            write!(out, "; the answer must be typed in a console window")?;
        }
    }
    if let Some(sentence) = part_sentence {
        write!(out, "; {sentence}")?;
    } else if let Some(result) = &fix.result {
        let outcome = match result.outcome {
            ModuleFixOutcome::Fixed => "fixed",
            ModuleFixOutcome::Refused => "refused",
            ModuleFixOutcome::Failed => "failed",
            ModuleFixOutcome::NoResult => "no_result",
        };
        write!(out, "; {outcome}")?;
        if let Some(code) = &result.code {
            write!(out, " {code}")?;
            if result.outcome == ModuleFixOutcome::Refused {
                match code.as_str() {
                    "plan_changed" => write!(out, " (run `ck doctor` again)")?,
                    // Module fixes are confirmed only through the system's own
                    // prompt; a computer without one can't approve them here.
                    "no_presence_prompt" => write!(
                        out,
                        " (this computer can't show the Verify it's you prompt; do the fix steps by hand)"
                    )?,
                    _ => {}
                }
            }
        }
    }
    if let Some(restart) = fix.restart {
        let restart = match restart {
            ModuleRestart::Enabled => "enabled",
            ModuleRestart::Failed => "failed",
        };
        write!(out, "; restart: {restart}")?;
    }
    writeln!(out)
}

#[cfg(test)]
mod tests {
    use cortexkit_causes::{Cause, Causes};
    use cortexkit_test_support::ScratchDir;

    use super::*;

    pub(super) fn diagnostic(exit_code: u8) -> DoctorRun {
        DoctorRun {
            document: DoctorReport {
                schema: "ck.doctor.report/v1",
                ok: exit_code == 0,
                daemon_answered: false,
                connection_override: None,
                findings: Vec::new(),
                offer: None,
                report: None,
                fix: None,
                modules: None,
                module_names: Default::default(),
            },
            log_tails: Vec::new(),
            exit_code,
        }
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn a_named_port_in_use_is_shown_instead_of_the_start_command() {
        use subc_core::doctor::{Finding, Layer, Severity};
        let reason = "Another program uses port 9000: change or remove \"port\"";
        let mut report = diagnostic(1).document;
        report.findings = [
            (
                "service.not_running",
                Layer::Service,
                serde_json::json!({"port_in_use": reason}),
            ),
            ("daemon.not_running", Layer::Daemon, serde_json::json!({})),
        ]
        .map(|(id, layer, evidence)| {
            Finding::sample_observation(id, layer, Severity::Error, "ck", reason, evidence)
        })
        .into();
        let mut out = Vec::new();
        plain::write_summary(&mut out, &report, plain::Options::default(), &"09:00").unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains(reason), "{out}");
        assert!(!out.contains("ck stack start"), "{out}");
    }

    /// A count alone doesn't tell a team member why the project's setting does nothing.
    #[cfg(feature = "test-support")]
    #[test]
    fn a_project_setting_that_is_left_out_is_named_without_verbose() {
        use subc_core::doctor::{Finding, Layer, Severity};
        let note = |id: &'static str, summary: &str| {
            Finding::sample_observation(
                id,
                Layer::Module,
                Severity::Info,
                "aft",
                summary,
                serde_json::json!({}),
            )
        };
        let left_out = "in the settings file of project pj-1, `/later`: This version doesn't know this setting.";
        let more = "this computer doesn't use 3 more lines of projects' settings files.";
        let mut report = diagnostic(0).document;
        report.findings = vec![
            note("module.project_setting_unused", left_out),
            note("module.project_settings_unused_partial", more),
            note("module.another_note", "only with --verbose"),
        ];
        let mut out = Vec::new();
        plain::write_summary(&mut out, &report, plain::Options::default(), &"09:00").unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains(left_out) && out.contains(more), "{out}");
        assert!(!out.contains("only with --verbose"), "{out}");
        assert!(!out.contains("needs attention"), "{out}");
    }

    #[test]
    fn unfinished_install_and_disk_checks_show_their_notes_without_verbose() {
        use subc_core::doctor::{Finding, Layer, Severity};

        let mut report = diagnostic(0).document;
        report.findings = [
            ("install.timed_out", Layer::Install),
            ("disk.timed_out", Layer::Disk),
        ]
        .map(|(id, layer)| {
            Finding::sample_observation(id, layer, Severity::Info, "ck", "", serde_json::json!({}))
        })
        .into();
        let mut out = Vec::new();
        plain::write_summary(&mut out, &report, plain::Options::default(), &"09:00").unwrap();
        let out = String::from_utf8(out).unwrap();
        for subject in ["the installation", "the disk"] {
            assert!(
                out.contains(&format!(
                    "  Couldn't finish checking {subject} in time. Run ck doctor again."
                )),
                "{out}"
            );
        }
        assert!(!out.contains("needs attention"), "{out}");
    }

    #[test]
    fn doctor_problem_report_outputs_omit_account_deletion_but_live_outputs_keep_it() {
        use subc_core::doctor::{Finding, Layer, Severity};

        let deletion = || {
            Finding::sample_observation(
                "account.deletion_pending",
                Layer::Service,
                Severity::Warning,
                "ck",
                "Your CortexKit account will be deleted, not before Friday 14:00. To keep it: `ck account delete --cancel`",
                serde_json::json!({"execute_after_ms": 1_800_172_800_000_u64, "when": "Friday 14:00", "command": "ck account delete --cancel"}),
            )
        };
        let mut doc = diagnostic(0).document;
        doc.findings = vec![
            deletion(),
            Finding::sample_observation(
                "disk.folder_permissions",
                Layer::Disk,
                Severity::Warning,
                "ck",
                "folder permissions",
                serde_json::json!({}),
            ),
        ];

        // The full report file written by `--report` and rescue sessions.
        let mut saved = Vec::new();
        write_full_report(
            &mut saved,
            &FullReport {
                document: &doc,
                log_tails: &[],
            },
        )
        .unwrap();
        let saved_text = String::from_utf8(saved.clone()).unwrap();
        assert!(
            !saved_text.contains("account.deletion_pending"),
            "{saved_text}"
        );
        assert!(!saved_text.contains("will be deleted"), "{saved_text}");
        assert!(
            saved_text.contains("disk.folder_permissions"),
            "{saved_text}"
        );
        let saved_value: Value = serde_json::from_slice(&saved).unwrap();
        assert_eq!(saved_value["log_tails"], serde_json::json!([]));

        // Live plain doctor keeps it, at the top.
        let mut plain_out = Vec::new();
        let mut stderr = Vec::new();
        let run = DoctorRun {
            document: doc,
            log_tails: Vec::new(),
            exit_code: 0,
        };
        complete(
            run,
            None,
            JsonOutput::for_command(&Command::Doctor(Options::default()), false, false).unwrap(),
            &mut plain_out,
            &mut stderr,
            |_, _| unreachable!("no report target"),
        )
        .unwrap();
        let plain_text = String::from_utf8(plain_out).unwrap();
        assert!(
            plain_text.contains("Your CortexKit account will be deleted"),
            "{plain_text}"
        );

        // `--issue` output (`issues` present) strips it from its plain summary too.
        let mut issue_doc = diagnostic(0).document;
        issue_doc.findings = vec![deletion()];
        let mut issue_out = Vec::new();
        complete(
            Completion {
                run: DoctorRun {
                    document: issue_doc,
                    log_tails: Vec::new(),
                    exit_code: 0,
                },
                issues: Some(issue::Rows::default()),
                interrupt: None,
                plain: plain::Options::default(),
            },
            None,
            JsonOutput::for_command(&Command::Doctor(Options::default()), false, false).unwrap(),
            &mut issue_out,
            &mut stderr,
            |_, _| unreachable!("no report target"),
        )
        .unwrap();
        let issue_text = String::from_utf8(issue_out).unwrap();
        assert!(!issue_text.contains("will be deleted"), "{issue_text}");
        assert!(!issue_text.contains("--cancel"), "{issue_text}");
    }

    fn locked_vault_run() -> DoctorRun {
        use subc_core::doctor::{Finding, Layer, Severity};
        let row = |id: &str, layer, severity, owner: &str, evidence| {
            Finding::sample_observation(
                id,
                layer,
                severity,
                owner,
                &format!("{owner} says {id}"),
                evidence,
            )
        };
        let health = serde_json::json!({"health": "degraded", "summary": "Waits for the vault"});
        let mut run = diagnostic(1);
        run.document.findings = vec![
            row(
                "vault.locked",
                Layer::Service,
                Severity::Error,
                "ck",
                serde_json::json!({"command": "ck auth unlock"}),
            ),
            row(
                "module.degraded",
                Layer::Module,
                Severity::Warning,
                "claustrum",
                health.clone(),
            ),
            row(
                "module.degraded",
                Layer::Module,
                Severity::Warning,
                "broca",
                health.clone(),
            ),
            row(
                "broca.no_key",
                Layer::ModuleProgram,
                Severity::Error,
                "broca",
                serde_json::json!([]),
            ),
            // This one doesn't read the vault.
            row(
                "module.degraded",
                Layer::Module,
                Severity::Warning,
                "insula",
                health,
            ),
            // This one has a problem that no password solves.
            row(
                "module.crash_loop",
                Layer::Module,
                Severity::Error,
                "plexus",
                serde_json::json!({}),
            ),
        ];
        run
    }

    fn shown(run: DoctorRun, json: bool, verbose: bool) -> String {
        let mut out = Vec::new();
        let output =
            JsonOutput::for_command(&Command::Doctor(Options::default()), json, false).unwrap();
        complete(
            Completion {
                run,
                issues: None,
                interrupt: None,
                plain: plain::Options {
                    verbose,
                    ..plain::Options::default()
                },
            },
            None,
            output,
            &mut out,
            &mut Vec::new(),
            |_, _| unreachable!("no report target"),
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_locked_vault_does_not_hide_a_damaged_database() {
        use subc_core::doctor::{Finding, Layer, Severity};
        let damaged = || {
            Causes::new(vec![
                Cause::new("module_unhealthy", "defect").with_module("ck"),
                Cause::new("database_damaged", "disk").with_module("cortexkit-store"),
            ])
            .unwrap()
        };
        let health = serde_json::json!({
            "health": "failing",
            "summary": "Your connections can't be read, because the database is damaged",
        });
        for with_causes in [true, false] {
            let mut run = locked_vault_run();
            let mut unhealthy = Finding::sample_observation(
                "module.unhealthy",
                Layer::Module,
                Severity::Error,
                "plexus",
                "Module plexus is unhealthy",
                health.clone(),
            );
            let mut corrupt = Finding::sample_observation(
                "store.corrupt",
                Layer::ModuleProgram,
                Severity::Error,
                "plexus",
                "Service Connections' database is damaged. Move it away",
                serde_json::json!([]),
            );
            if with_causes {
                unhealthy.causes = Some(damaged());
                corrupt.causes = Some(damaged());
            }
            run.document.findings.extend([unhealthy, corrupt]);
            let text = shown(run, false, false);
            assert!(
                text.contains("Service Connections' database is damaged. Move it away"),
                "{with_causes}: {text}"
            );
            assert_eq!(
                text.contains("because the database is damaged"),
                with_causes,
                "{text}"
            );
            let count = if with_causes { 5 } else { 4 };
            assert!(
                text.contains(&format!("{count} things need attention")),
                "{text}"
            );
            // What only waits for the vault stays out.
            assert!(!text.contains("Model Runner"), "{text}");
        }
    }

    #[test]
    fn a_locked_vault_leads_the_plain_text_and_hides_what_waits_for_it() {
        let text = shown(locked_vault_run(), false, false);
        assert!(
            text.contains(
                "3 things need attention\n  ! Your vault is locked since this computer started.\n      Enter its password: ck auth unlock\n  ! "
            ),
            "{text}"
        );
        for hidden in ["Model Runner", "Credential Vault", "broca"] {
            assert!(!text.contains(hidden), "{hidden}: {text}");
        }
        assert!(text.contains("Waits for the vault"), "insula stays: {text}");
        assert!(text.contains("has crashed at least three times"), "{text}");
        assert!(!text.contains("--fix"), "{text}");

        let all = shown(locked_vault_run(), false, true);
        assert!(all.contains("6 things need attention"), "{all}");
        assert!(
            all.contains("Model Runner") && all.contains("Credential Vault"),
            "{all}"
        );
        let document: Value =
            serde_json::from_str(&shown(locked_vault_run(), true, false)).unwrap();
        assert_eq!(document["findings"].as_array().unwrap().len(), 6);
        assert_eq!(document["findings"][0]["id"], "vault.locked");

        // With an open vault, the same modules have problems of their own.
        let mut open = locked_vault_run();
        open.document.findings.remove(0);
        let text = shown(open, false, false);
        assert!(text.contains("5 things need attention"), "{text}");
    }

    #[test]
    fn a_closed_vault_shows_its_summary_and_hides_what_waits_for_it() {
        let mut run = locked_vault_run();
        run.document.findings[0].summary = "The vault's key is missing.".into();
        run.document.findings[0].evidence = serde_json::json!({"locked": "key_missing"});
        let text = shown(run, false, false);
        assert!(text.contains("3 things need attention"), "{text}");
        assert!(text.contains("The vault's key is missing."), "{text}");
        assert!(!text.contains("ck auth unlock"), "{text}");
        assert!(!text.contains("Model Runner"), "{text}");
    }

    #[tokio::test]
    async fn precheck_refusals_do_not_create_a_report() {
        let dir = ScratchDir::new("doctor-argument-refusals");
        let target = dir.join("report.json");
        for tail in [
            &["--unknown"][..],
            &["--force"],
            &["--fix", "--force"],
            &["--fix", "--subc", "override.json"],
            &["--subc", "--fix"],
            &["--report", "--json"],
        ] {
            let argv = ["ck", "doctor", "--report"]
                .into_iter()
                .map(OsString::from)
                .chain([target.clone().into_os_string()])
                .chain(tail.iter().map(OsString::from));
            let error = super::super::run(argv).await.unwrap_err();
            assert_eq!(error.exit_code(), 2, "{tail:?}");
            assert!(!target.exists(), "{tail:?}");
        }
    }

    #[test]
    fn report_help_and_saved_line_disclose_module_log_folder_and_project_names() {
        assert!(HELP.contains("module log lines"), "{HELP}");
        assert!(HELP.contains("names of folders and projects"), "{HELP}");
        let mut document = diagnostic(0).document;
        document.report = Some(ReportFile {
            path: PathBuf::from("private-doctor.json"),
            sanitized: false,
        });
        let mut out = Vec::new();
        write_human(&mut out, &document, None, plain::Options::default()).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(
                "It holds module log lines, which can contain names of folders and projects."
            ),
            "{text}"
        );
    }

    #[test]
    fn diagnostic_result_with_exit_one_emits_one_json_document_and_no_stderr() {
        let output =
            JsonOutput::for_command(&Command::Doctor(Options::default()), true, true).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = complete(
            diagnostic(1),
            None,
            output,
            &mut stdout,
            &mut stderr,
            |_, _| {
                panic!("there is no report file to write");
            },
        )
        .unwrap();
        assert_eq!(code, 1);
        assert!(stderr.is_empty());
        let document: Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(document["schema"], "ck.doctor.report/v1");
        assert_eq!(document["ok"], false);
        assert_eq!(document["report"], Value::Null);
        assert!(document.get("log_tails").is_none());
    }

    #[test]
    fn a_reader_that_closes_early_is_no_failure() {
        struct Head(usize);
        impl Write for Head {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let taken = bytes.len().min(self.0);
                self.0 -= taken;
                match taken {
                    0 => Err(io::ErrorKind::BrokenPipe.into()),
                    taken => Ok(taken),
                }
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }
        for json in [false, true] {
            let command = Command::Doctor(Options::default());
            let output = JsonOutput::for_command(&command, json, false).unwrap();
            let mut stderr = Vec::new();
            let code = complete(
                diagnostic(1),
                None,
                output,
                &mut Head(20),
                &mut stderr,
                |_, _| Ok(()),
            );
            assert_eq!(code.unwrap(), 1);
            assert!(stderr.is_empty());
        }
    }

    #[test]
    fn latched_interrupt_overrides_a_report_write_failure() {
        let dir = ScratchDir::new("doctor-signal-write-error");
        let target = ReportTarget::create(&dir.join("report.json")).unwrap();
        let output =
            JsonOutput::for_command(&Command::Doctor(Options::default()), true, false).unwrap();
        let interrupt = Interrupt::default();
        let guard = interrupt
            .protect("a module fix", std::time::Instant::now())
            .unwrap();
        assert!(interrupt.on_signal(15).is_some());
        drop(guard);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = complete(
            Completion {
                run: diagnostic(0),
                issues: None,
                interrupt: Some(&interrupt),
                plain: plain::Options::default(),
            },
            Some(target),
            output,
            &mut stdout,
            &mut stderr,
            |_, _| Err(io::Error::other("simulated write failure")),
        )
        .unwrap();
        assert_eq!(code, 143);
        assert!(String::from_utf8(stderr)
            .unwrap()
            .contains("simulated write failure"));
        let document: Value = serde_json::from_slice(&stdout).unwrap();
        assert!(document["report"].is_null());
    }
}

// Shared byte comparison and SHA256SUMS support for the doctor stream samples.
#[cfg(test)]
mod vector_support {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/doctor_stream_vectors/support.rs"
    ));
}
