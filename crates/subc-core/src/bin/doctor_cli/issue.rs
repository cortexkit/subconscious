use std::io::{self, Write};

use subc_core::doctor::{CheckedProgram, Interrupt, LogFallback};

use super::Terminal;

#[derive(Default)]
pub(super) struct Rows(Vec<Row>);

struct Row {
    module: String,
    outcome: String,
    path: Option<std::path::PathBuf>,
    notice: Option<&'static str>,
    failed: bool,
}

impl Rows {
    pub(super) fn failed(&self) -> bool {
        self.0.iter().any(|row| row.failed)
    }

    pub(super) fn write(&self, out: &mut impl Write) -> io::Result<()> {
        if self.0.is_empty() {
            return writeln!(out, "No module findings to file.");
        }
        for row in &self.0 {
            write!(out, "{}: {}", row.module, row.outcome)?;
            if let Some(path) = &row.path {
                write!(out, " [{}]", path.display())?;
            }
            writeln!(out)?;
            if let Some(notice) = row.notice {
                writeln!(out, "  {notice}")?;
            }
        }
        Ok(())
    }
}

pub(super) use filing::{file, preview, submit};

mod filing {
    use std::{
        collections::HashMap,
        ffi::{OsStr, OsString},
        fs::File,
        io::Read,
        path::{Path, PathBuf},
        process::{Output, Stdio},
        sync::Arc,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    use cortexkit_doctor::{
        build_local_report, build_report, redact_secrets, runner, Manifest, ModuleId,
        ReportContext, ReportInput, Severity,
    };
    #[cfg(unix)]
    use std::os::fd::OwnedFd;
    use tokio::io::AsyncWriteExt;

    #[cfg(unix)]
    use rustix::{
        fs::{
            fchmod, fstat, mkdirat, open, openat, renameat, unlinkat, AtFlags, FileType, Mode,
            OFlags,
        },
        io::Errno,
        process::geteuid,
    };
    use serde::{Deserialize, Serialize};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use subc_control::ModuleProtocol;
    use subc_core::{
        causes::{doctor::*, new},
        doctor::{self, run_program_pool, DoctorOptions, Programs, Prompter},
        setup::{self, internet, proxy},
    };
    use subc_daemon::daemon_config;
    use ureq::http::header;

    use super::super::super::utc_parts_from_epoch_secs;
    use super::super::{interrupt, invocation, presence, response_budget, stream, LocalLogs};
    use super::*;

    #[cfg(test)]
    mod tests;

    // The issue sample generator freezes preview time and the log-template hash key.
    #[cfg(test)]
    thread_local! {
        static SAMPLE_REPORT: std::cell::Cell<Option<(Duration, [u8; 32])>> = const { std::cell::Cell::new(None) };
    }

    const PUBLIC_CHECK_LIMIT: Duration = Duration::from_secs(10);
    const GH_LIMIT: Duration = Duration::from_secs(60);
    const REPORT_BYTES: usize = 64 * 1024;
    const WORDS_CHARS: usize = 4_000;
    const FALLBACK_URL_CHARS: usize = 8_000;
    #[cfg(unix)]
    const DIRECTORY_FLAGS: OFlags = OFlags::DIRECTORY
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    #[cfg(unix)]
    const DIRECTORY_MODE: Mode = Mode::from_bits_truncate(0o700);
    #[cfg(unix)]
    const FILE_MODE: Mode = Mode::from_bits_truncate(0o600);

    const PREVIEW_SCHEMA: &str = "ck.doctor.issue_preview/v1";
    const CHANGED: &str = "The report changed since you saw it; show it again.";

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Snapshot {
        schema: String,
        digest: String,
        targets: Vec<Target>,
        kept_local: Vec<KeptLocal>,
    }

    #[derive(Serialize)]
    struct Preview<'a> {
        #[serde(flatten)]
        snapshot: &'a Snapshot,
        gh: GhState,
    }

    #[derive(Serialize)]
    #[serde(tag = "state", rename_all = "snake_case")]
    enum GhState {
        Missing,
        SignedOut,
        SignedIn {
            #[serde(skip_serializing_if = "Option::is_none")]
            login: Option<String>,
        },
        Unknown,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Target {
        // The digest uses compact JSON with these ASCII keys in sorted order.
        owner: String,
        public: bool,
        repository: String,
        text: String,
        title: String,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct KeptLocal {
        owner: String,
        sentence: String,
    }

    fn digest(targets: &[Target]) -> io::Result<String> {
        let canonical = serde_json::to_vec(targets)?;
        Ok(format!("sha256:{:x}", Sha256::digest(canonical)))
    }

    fn read_words(input: impl Read) -> io::Result<String> {
        const MAX_BYTES: usize = WORDS_CHARS * 4;
        let too_long = || io::Error::other("words_too_long: Use at most 4,000 characters.");
        let mut bytes = Vec::new();
        // Bound memory even when the pipe contains more data than a report can use.
        input
            .take((MAX_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| io::Error::other("words_input: Could not read words from stdin."))?;
        if bytes.len() > MAX_BYTES {
            return Err(too_long());
        }
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| io::Error::other("words_input: Words from stdin must be UTF-8."))?;
        if text.chars().count() > WORDS_CHARS {
            return Err(too_long());
        }
        let scrubbed = redact_secrets(text);
        let words = scrubbed.trim();
        // The scrubber leaves a marker even if it removed all the reporter's words.
        if words.is_empty()
            || (scrubbed != text && words.split_whitespace().all(|word| word == "[redacted]"))
        {
            return Ok(String::new());
        }
        Ok(format!("In the person's own words:\n{words}"))
    }

    pub(in super::super) fn preview(
        out: &mut impl Write,
        words: Option<impl Read>,
    ) -> io::Result<()> {
        let description = words.map(read_words).transpose()?.unwrap_or_default();
        let data = setup::data_directory().map_err(io::Error::other)?;
        let terminal = Arc::new(Terminal::default());
        let interrupt = Arc::new(Interrupt::default());
        let (github_api, fail_secondary) = crate::doctor_cli::test_settings();
        interrupt::listen(interrupt.clone(), terminal.clone(), fail_secondary);
        let logs = Arc::new(LocalLogs);
        let run = doctor::run_with_programs(
            DoctorOptions::default(),
            Programs {
                prompter: terminal.as_ref(),
                interrupt: &interrupt,
                operator_budget: response_budget::operator(),
                mode: cortexkit_doctor::Mode::Quick,
                full_feedback: false,
            },
            logs.clone(),
        );
        let mut checked = run.checked;
        let manifests = manifests(&mut checked, &interrupt);
        let snapshot = prepare_preview(
            &data,
            manifests,
            logs.as_ref(),
            &description,
            |repository| public_now(repository, github_api.as_deref(), &interrupt),
        )?;
        let gh = preview_gh(gh(), |command| {
            run_gh(&interrupt, "gh auth status", command, None)
        });
        if interrupt.signal().is_some() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        write_preview(&data, &snapshot, gh, out)
    }

    fn prepare_preview<'a>(
        data: &Path,
        manifests: impl IntoIterator<Item = (&'a CheckedProgram, ManifestOutcome)>,
        logs: &dyn LogFallback,
        description: &str,
        mut public: impl FnMut(&str) -> bool,
    ) -> io::Result<Snapshot> {
        let mut targets = Vec::new();
        let mut kept_local = Vec::new();
        for (program, manifest) in manifests {
            let (path, reason) = match manifest {
                ManifestOutcome::Valid(manifest) => {
                    let title = redact_secrets(&default_title(program)).into_owned();
                    let now = report_time()?;
                    let text =
                        report_text(data, now, program, &manifest, logs, &title, description)?;
                    if let Some(repository) =
                        github_repository(manifest.repository()).filter(|repo| public(repo))
                    {
                        targets.push(Target {
                            owner: program.module_id.clone(),
                            public: true,
                            repository: format!("https://github.com/{repository}"),
                            text,
                            title,
                        });
                        continue;
                    }
                    (
                        save(data, now.as_secs(), "md", text.as_bytes())?,
                        "The repository could not be verified as public.",
                    )
                }
                _ => {
                    let id = program
                        .module_id
                        .parse::<ModuleId>()
                        .map_err(io::Error::other)?;
                    (
                        save_local_at(data, program, &id)?,
                        "The module did not provide a valid manifest.",
                    )
                }
            };
            kept_local.push(KeptLocal {
                owner: program.module_id.clone(),
                sentence: stream::sentence(&format!(
                    "{reason} The report was saved at {}.",
                    path.display()
                )),
            });
        }
        Ok(Snapshot {
            schema: PREVIEW_SCHEMA.into(),
            digest: digest(&targets)?,
            targets,
            kept_local,
        })
    }

    fn write_preview(
        data: &Path,
        snapshot: &Snapshot,
        gh: GhState,
        out: &mut impl Write,
    ) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(snapshot)?;
        bytes.push(b'\n');
        save_snapshot(data, &snapshot.digest, &bytes)?;
        // Sign-in can change before approval and is not part of the saved send set.
        serde_json::to_writer(&mut *out, &Preview { snapshot, gh })?;
        out.write_all(b"\n")?;
        out.flush()
    }

    pub(in super::super) fn submit(
        events: &mut stream::Events<impl Write>,
        digest: &str,
        owner: Option<u64>,
    ) -> io::Result<i32> {
        let (github_api, fail_secondary) = crate::doctor_cli::test_settings();
        let interrupt = Arc::new(Interrupt::default());
        interrupt::listen(
            interrupt.clone(),
            Arc::new(Terminal::default()),
            fail_secondary,
        );
        let data = setup::data_directory().map_err(io::Error::other);
        submit_snapshot(
            events,
            || {
                data.as_ref()
                    .ok()
                    .and_then(|data| load_snapshot(data, digest).ok())
            },
            |targets| destinations_current(targets, github_api.as_deref(), &interrupt),
            |text| presence::confirm(text, owner),
            |target| {
                file_target(target, |operation, command, body| {
                    run_gh(&interrupt, operation, command, body)
                })
            },
        )
    }

    fn submit_snapshot(
        events: &mut stream::Events<impl Write>,
        load: impl FnOnce() -> Option<Snapshot>,
        mut current: impl FnMut(&[Target]) -> bool,
        confirm: impl FnOnce(&str) -> presence::Confirmation,
        mut file_target: impl FnMut(&Target) -> Result<String, FilingFailure>,
    ) -> io::Result<i32> {
        events.emit("start", json!({"mode":invocation::Mode::Issue}))?;
        let Some(snapshot) = load() else {
            return submit_error(events, "report_changed", CHANGED);
        };
        if snapshot.targets.is_empty() {
            return submit_error(
                events,
                "no_targets",
                "There are no public issue reports to file.",
            );
        }
        if !current(&snapshot.targets) {
            return submit_error(events, "report_changed", CHANGED);
        }
        let prompt = presence::batch_prompt(
            "File CortexKit reports as public issues: ",
            snapshot.targets.len(),
            |index, budget| {
                let target = &snapshot.targets[index];
                let repo = target
                    .repository
                    .strip_prefix("https://")
                    .unwrap_or(&target.repository);
                let title = target.title.escape_debug().to_string();
                let room = budget - 4; // `: ` and two quotes
                let title_share = title.encode_utf16().count().min(room / 2);
                let repo = presence::prompt_label(repo, room - title_share);
                let title = presence::prompt_label(&title, room - repo.encode_utf16().count());
                format!("{repo}: \"{title}\"")
            },
        );
        events.emit("confirm_wait", json!({"prompt":prompt}))?;
        let confirmation = confirm(&prompt);
        events.emit("confirm_result", confirmation.fields())?;
        if confirmation != presence::Confirmation::Approved {
            return submit_end(events, 2);
        }
        // The destinations may have changed while the person was deciding.
        if !current(&snapshot.targets) {
            return submit_error(events, "report_changed", CHANGED);
        }
        let mut filed = Vec::new();
        let mut failed = Vec::new();
        for target in &snapshot.targets {
            match file_target(target) {
                Ok(url) => filed.push(json!({"owner":target.owner,"url":url})),
                Err(failure) => failed.push(stream::with_cause(
                    json!({"owner":target.owner,"sentence":failure.sentence}),
                    failure.cause(),
                )),
            }
        }
        let outcome = if failed.is_empty() {
            "filed"
        } else if filed.is_empty() {
            "none_filed"
        } else {
            "partly_filed"
        };
        events.emit("issue_result", json!({"filed":filed,"failed":failed,"kept_local":snapshot.kept_local,"outcome":outcome}))?;
        submit_end(events, i32::from(!failed.is_empty()))
    }

    fn submit_error(
        events: &mut stream::Events<impl Write>,
        code: &str,
        sentence: &str,
    ) -> io::Result<i32> {
        let definition = if code == "no_targets" {
            ISSUE_NO_TARGETS
        } else {
            ISSUE_PREVIEW_CHANGED
        };
        events.emit(
            "error",
            stream::with_cause(
                json!({"code":code,"sentence":sentence}),
                new(definition).with_started(cortexkit_causes::Started::NO),
            ),
        )?;
        submit_end(events, 2)
    }

    fn submit_end(events: &mut stream::Events<impl Write>, exit_code: i32) -> io::Result<i32> {
        events.emit("end", json!({"exit_code":exit_code}))?;
        Ok(exit_code)
    }

    fn destinations_current(
        targets: &[Target],
        github_api: Option<&OsStr>,
        interrupt: &Interrupt,
    ) -> bool {
        let Ok(Some(config)) = daemon_config::load(daemon_config::default_config_path()) else {
            return false;
        };
        let options = runner::Options::new();
        let limits = runner::Limits::default();
        destinations_match(
            targets,
            |owner| {
                let module = config
                    .modules
                    .iter()
                    .find(|module| module.module_id == owner)?;
                if module.script.is_some()
                    || module.protocol == ModuleProtocol::None
                    || !module.program.is_absolute()
                {
                    return None;
                }
                let ManifestOutcome::Valid(manifest) =
                    read_manifest(&module.program, interrupt, &options, limits)
                else {
                    return None;
                };
                github_repository(manifest.repository()).map(str::to_owned)
            },
            |repository| public_now(repository, github_api, interrupt),
        ) && interrupt.signal().is_none()
    }

    fn destinations_match(
        targets: &[Target],
        mut module_repository: impl FnMut(&str) -> Option<String>,
        mut public: impl FnMut(&str) -> bool,
    ) -> bool {
        targets.iter().all(|target| {
            target.public
                && module_repository(&target.owner).is_some_and(|repository| {
                    target.repository.strip_prefix("https://github.com/")
                        == Some(repository.as_str())
                        && public(&repository)
                })
        })
    }

    struct FilingFailure {
        sentence: &'static str,
        definition: cortexkit_causes::StaticCauseDefinition,
    }

    impl FilingFailure {
        fn cause(&self) -> cortexkit_causes::Cause {
            let cause = new(self.definition);
            if self.definition.code == ISSUE_SIGN_IN_UNAVAILABLE.code {
                cause.with_started(cortexkit_causes::Started::NO)
            } else {
                cause
            }
        }
    }

    fn file_target(
        target: &Target,
        mut run: impl FnMut(
            &'static str,
            &mut tokio::process::Command,
            Option<&[u8]>,
        ) -> Option<io::Result<Output>>,
    ) -> Result<String, FilingFailure> {
        let repository = target
            .repository
            .strip_prefix("https://github.com/")
            .expect("rechecked repository");
        let auth = run(
            "gh auth status",
            gh().args(["auth", "status", "--hostname", "github.com"]),
            None,
        );
        if !auth.is_some_and(|result| result.is_ok_and(|output| output.status.success())) {
            return Err(FilingFailure {
                sentence: "GitHub CLI sign-in is unavailable.",
                definition: ISSUE_SIGN_IN_UNAVAILABLE,
            });
        }
        run(
            "gh issue create",
            &mut create_command(repository, &target.title, Path::new("-")),
            Some(target.text.as_bytes()),
        )
        .and_then(Result::ok)
        .and_then(issue_url)
        .ok_or(FilingFailure {
            sentence: "GitHub CLI did not confirm that it filed the issue.",
            definition: ISSUE_NOT_CONFIRMED,
        })
    }

    enum ManifestOutcome {
        Valid(Manifest),
        Invalid,
        Skipped(&'static str),
    }

    pub(in super::super) fn file(
        mut checked: Vec<CheckedProgram>,
        terminal: &Terminal,
        interrupt: &Interrupt,
        logs: &dyn LogFallback,
        github_api: Option<OsString>,
    ) -> Rows {
        let manifests = manifests(&mut checked, interrupt);
        let flow = Flow {
            terminal,
            interrupt,
            logs,
            github_api,
        };
        Rows(
            manifests
                .into_iter()
                .map(|(program, manifest)| flow.handle(program, manifest))
                .collect(),
        )
    }

    fn manifests<'a>(
        checked: &'a mut Vec<CheckedProgram>,
        interrupt: &Interrupt,
    ) -> Vec<(&'a CheckedProgram, ManifestOutcome)> {
        checked.retain(|program| !program.check.findings().is_empty());
        checked.sort_unstable_by(|a, b| a.module_id.cmp(&b.module_id));
        let limits = runner::Limits::default();
        let options = runner::Options::new();
        run_program_pool(
            checked.iter().collect(),
            |program| (program, manifest(program, interrupt, &options, limits)),
            |program| (program, ManifestOutcome::Skipped("manifest_not_started")),
        )
    }

    fn manifest(
        program: &CheckedProgram,
        interrupt: &Interrupt,
        options: &runner::Options,
        limits: runner::Limits,
    ) -> ManifestOutcome {
        if !program.unchanged() {
            return ManifestOutcome::Skipped("program_changed");
        }
        read_manifest(&program.path, interrupt, options, limits)
    }

    fn read_manifest(
        path: &Path,
        interrupt: &Interrupt,
        options: &runner::Options,
        limits: runner::Limits,
    ) -> ManifestOutcome {
        let deadline =
            Instant::now() + limits.manifest + limits.term_to_kill.max(limits.exit_grace);
        let Some(_guard) = interrupt.protect("a module manifest", deadline) else {
            return ManifestOutcome::Skipped("manifest_not_started");
        };
        match runner::manifest(path, options) {
            Ok(manifest) => ManifestOutcome::Valid(manifest),
            // A rejected repository (DecodeError::Repository) is an invalid
            // manifest too. The local report contains the check, not the manifest error.
            Err(runner::RunError::InvalidOutput(_)) => ManifestOutcome::Invalid,
            Err(runner::RunError::TimedOut) => ManifestOutcome::Skipped("manifest_timed_out"),
            Err(runner::RunError::Crashed(_)) => ManifestOutcome::Skipped("manifest_crashed"),
            Err(runner::RunError::NoDoctor) => ManifestOutcome::Skipped("manifest_no_doctor"),
            Err(_) => ManifestOutcome::Skipped("manifest_spawn_failed"),
        }
    }

    fn save_local(program: &CheckedProgram, module_id: &ModuleId) -> io::Result<PathBuf> {
        let data = setup::data_directory().map_err(io::Error::other)?;
        save_local_at(&data, program, module_id)
    }

    fn save_local_at(
        data: &Path,
        program: &CheckedProgram,
        module_id: &ModuleId,
    ) -> io::Result<PathBuf> {
        let now = report_time()?;
        let ctx = report_context(data, now)?;
        let body = build_local_report(&ctx, module_id, &program.check).map_err(io::Error::other)?;
        save(data, now.as_secs(), "json", &body)
    }

    /// Names the worst finding. An `info` finding is no problem, so a report
    /// that has nothing worse doesn't name one in its title.
    fn default_title(program: &CheckedProgram) -> String {
        let findings = program.check.findings();
        let worst = [Severity::Error, Severity::Warning]
            .into_iter()
            .find_map(|severity| findings.iter().find(|row| row.severity() == severity));
        match worst {
            Some(finding) => format!("{}: {}", program.module_id, finding.id()),
            None => format!("{}: problem report", program.module_id),
        }
    }

    struct Flow<'a> {
        terminal: &'a Terminal,
        interrupt: &'a Interrupt,
        logs: &'a dyn LogFallback,
        github_api: Option<OsString>,
    }

    impl Flow<'_> {
        fn handle(&self, program: &CheckedProgram, manifest: ManifestOutcome) -> Row {
            let mut row = Row {
                module: program.module_id.clone(),
                outcome: "skipped interrupted".into(),
                path: None,
                notice: None,
                failed: false,
            };
            if self.interrupt.signal().is_some() {
                return row;
            }
            let manifest = match manifest {
                ManifestOutcome::Valid(manifest) => manifest,
                ManifestOutcome::Invalid => {
                    // Configured module IDs can contain characters such as colons
                    // that the report format does not allow. Do not substitute an ID.
                    let Ok(module_id) = program.module_id.parse() else {
                        row.save_failed();
                        row.notice = Some("The module ID is not valid for the report format.");
                        return row;
                    };
                    row.saved(save_local(program, &module_id), "skipped manifest_invalid");
                    if row.path.is_some() {
                        row.notice =
                            Some("The module's manifest was invalid. This report is local only.");
                    }
                    return row;
                }
                ManifestOutcome::Skipped(reason) => {
                    row.outcome = format!("skipped {reason}");
                    return row;
                }
            };
            let repository = github_repository(manifest.repository());
            let can_prompt = repository.is_some() && self.terminal.interactive();
            let (title, description) = if can_prompt {
                let prompt = format!("\n{}: Issue title (required): ", program.module_id);
                let title = loop {
                    let Some(title) = self.terminal.ask(&prompt) else {
                        row.outcome = "skipped title_aborted".into();
                        return row;
                    };
                    if !title.is_empty() {
                        break title;
                    }
                };
                let description = self
                    .terminal
                    .ask("Issue description (optional): ")
                    .unwrap_or_default();
                (title, description)
            } else {
                (default_title(program), String::new())
            };

            if self.interrupt.signal().is_some() {
                return row;
            }
            let title = redact_secrets(&title);
            match build_and_save(program, &manifest, self.logs, &title, &description) {
                Ok((body, path)) => {
                    if let Some(repository) = repository {
                        row.path = Some(path);
                        self.handle_saved(repository, &title, &body, &mut row);
                    } else {
                        row.saved(Ok(path), "skipped repository_invalid");
                    }
                }
                Err(error) => row.saved(Err(error), ""),
            }
            row
        }

        fn handle_saved(&self, repository: &str, title: &str, body: &str, row: &mut Row) {
            if !self.terminal.interactive() {
                row.outcome = "saved_only".into();
                #[cfg(windows)]
                {
                    row.notice =
                        Some("The answer must be typed in a console window to file the issue.");
                }
                return;
            }
            let Some(guard) = self.interrupt.protect(
                "the public repository check",
                Instant::now() + PUBLIC_CHECK_LIMIT,
            ) else {
                return;
            };
            let public = is_public(repository, self.github_api.as_deref());
            drop(guard);
            if !public {
                row.outcome = "not_public".into();
                return;
            }
            if self.interrupt.signal().is_some() {
                return;
            }
            let prompt = format!("\nTitle: {title}\n{body}\nFile this report as a public issue in github.com/{repository}? [y/N] ");
            if !self.terminal.yes(&prompt) {
                row.outcome = "declined".into();
                return;
            }
            let Some(auth) = run_gh(
                self.interrupt,
                "gh auth status",
                gh().args(["auth", "status", "--hostname", "github.com"]),
                None,
            ) else {
                return;
            };
            let path = row.path.as_ref().expect("saved report path");
            if auth.is_ok_and(|result| result.status.success()) {
                let Some(created) = run_gh(
                    self.interrupt,
                    "gh issue create",
                    &mut create_command(repository, title, path),
                    None,
                ) else {
                    return;
                };
                if let Some(url) = created.ok().and_then(issue_url) {
                    row.outcome = format!("filed {url}");
                    return;
                }
                row.failed = true;
            }
            let url = fallback_url(repository, title, body);
            let _ = self
                .terminal
                .write(&format!("\n{url}\nSaved report: {}\n", path.display()));
            row.outcome = "url_printed".into();
        }
    }

    impl Row {
        fn saved(&mut self, result: io::Result<PathBuf>, outcome: &str) {
            match result {
                Ok(path) => {
                    self.outcome = outcome.into();
                    self.path = Some(path);
                }
                Err(_) => self.save_failed(),
            }
        }

        fn save_failed(&mut self) {
            self.outcome = "skipped save_failed".into();
            self.failed = true;
        }
    }

    fn github_repository(url: &str) -> Option<&str> {
        fn part(segment: &str) -> bool {
            !matches!(segment, "" | "." | "..")
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        }
        let slug = url.strip_prefix("https://github.com/")?;
        let slug = slug.strip_suffix('/').unwrap_or(slug);
        let slug = slug.strip_suffix(".git").unwrap_or(slug);
        let (owner, repo) = slug.split_once('/')?;
        (part(owner) && part(repo)).then_some(slug)
    }

    fn public_check_agent() -> ureq::Agent {
        internet::agent(
            ureq::Agent::config_builder()
                .max_redirects(0)
                .proxy(None)
                .timeout_global(Some(PUBLIC_CHECK_LIMIT))
                .tls_config(internet::tls_config(ureq::tls::RootCerts::WebPki))
                .build(),
        )
    }

    fn is_public(repository: &str, test_api: Option<&OsStr>) -> bool {
        #[derive(serde::Deserialize)]
        struct Repository {
            private: bool,
        }

        let base = test_api
            .and_then(OsStr::to_str)
            .unwrap_or("https://api.github.com");
        let url = format!("{}/repos/{repository}", base.trim_end_matches('/'));
        let Ok(url) = url.parse() else {
            return false;
        };
        let agent = concat!("ck/", env!("CARGO_PKG_VERSION"));
        let Ok(mut response) =
            internet::get(&public_check_agent(), &url, (header::USER_AGENT, agent))
        else {
            return false;
        };
        response.status() == 200
            && response
                .body_mut()
                .read_to_vec()
                .ok()
                .and_then(|body| serde_json::from_slice::<Repository>(&body).ok())
                .is_some_and(|repo| !repo.private)
    }

    fn public_now(repository: &str, test_api: Option<&OsStr>, interrupt: &Interrupt) -> bool {
        let Some(_guard) = interrupt.protect(
            "the public repository check",
            Instant::now() + PUBLIC_CHECK_LIMIT,
        ) else {
            return false;
        };
        is_public(repository, test_api)
    }

    fn gh() -> tokio::process::Command {
        let mut command = tokio::process::Command::new("gh");
        command
            .env("GH_HOST", "github.com")
            .env("GH_PROMPT_DISABLED", "1")
            // It reads the variables only.
            .envs(proxy::variables_for_children())
            .stdin(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        command
    }

    fn preview_gh(
        mut command: tokio::process::Command,
        run: impl FnOnce(&mut tokio::process::Command) -> Option<io::Result<Output>>,
    ) -> GhState {
        let result = run(command.args([
            "auth",
            "status",
            "--hostname",
            "github.com",
            "--json",
            "hosts",
        ]));
        let output = match result {
            // gh can exit non-zero when no account is signed in. When it still
            // prints a JSON status, the parse below decides, not the exit code.
            Some(Ok(output)) if output.status.success() || !output.stdout.is_empty() => output,
            Some(Err(error)) if error.kind() == io::ErrorKind::NotFound => return GhState::Missing,
            _ => return GhState::Unknown,
        };

        #[derive(Deserialize)]
        struct Status {
            hosts: HashMap<String, Vec<Account>>,
        }
        #[derive(Deserialize)]
        struct Account {
            active: bool,
            state: String,
            login: Option<String>,
        }
        let Ok(mut status) = serde_json::from_slice::<Status>(&output.stdout) else {
            // Older versions of gh may not support JSON status.
            return GhState::Unknown;
        };
        let accounts = status.hosts.remove("github.com").unwrap_or_default();
        if accounts.is_empty() {
            return GhState::SignedOut;
        }
        // Only the active account controls which credentials gh will file with.
        let mut active = accounts.into_iter().filter(|account| account.active);
        match (active.next(), active.next()) {
            (Some(account), None) => match account.state.as_str() {
                "success" => GhState::SignedIn {
                    login: account.login.filter(|login| !login.trim().is_empty()),
                },
                "error" => GhState::SignedOut,
                _ => GhState::Unknown,
            },
            _ => GhState::Unknown,
        }
    }

    fn create_command(repository: &str, title: &str, path: &Path) -> tokio::process::Command {
        let mut command = gh();
        command
            .args([
                "issue",
                "create",
                "--repo",
                &format!("github.com/{repository}"),
                "--title",
                title,
                "--body-file",
            ])
            .arg(path);
        command
    }

    fn issue_url(output: Output) -> Option<String> {
        let url = String::from_utf8_lossy(&output.stdout);
        let url = url.trim();
        (output.status.success()
            && url.starts_with("https://github.com/")
            && !url.chars().any(char::is_whitespace))
        .then(|| url.to_owned())
    }

    fn run_gh(
        interrupt: &Interrupt,
        operation: &'static str,
        command: &mut tokio::process::Command,
        body: Option<&[u8]>,
    ) -> Option<io::Result<Output>> {
        run_gh_until(
            interrupt,
            operation,
            command,
            body,
            Instant::now() + GH_LIMIT,
        )
    }

    fn run_gh_until(
        interrupt: &Interrupt,
        operation: &'static str,
        command: &mut tokio::process::Command,
        body: Option<&[u8]>,
        deadline: Instant,
    ) -> Option<io::Result<Output>> {
        let _guard = interrupt.protect(operation, deadline)?;
        Some(tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                tokio::time::timeout_at(deadline.into(), gh_output(command, body)).await?
            })
        }))
    }

    #[cfg(unix)]
    async fn gh_output(
        command: &mut tokio::process::Command,
        body: Option<&[u8]>,
    ) -> io::Result<Output> {
        let Some(body) = body else {
            return command.output().await;
        };
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        gh_wait(child, Some(body)).await
    }

    #[cfg(windows)]
    async fn gh_output(
        command: &mut tokio::process::Command,
        body: Option<&[u8]>,
    ) -> io::Result<Output> {
        use subc_jobobject::{ContainedChild, JobObject, CREATE_SUSPENDED_FLAG};

        // A separate process group keeps console Ctrl-C from interrupting gh.
        // Assign while suspended so even children holding the output pipes are
        // killed when the timeout drops the job.
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        let job = JobObject::new()?;
        if body.is_some() {
            command.stdin(Stdio::piped());
        }
        let child = command
            .creation_flags(CREATE_SUSPENDED_FLAG | CREATE_NEW_PROCESS_GROUP)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let pid = child.id().expect("a newly spawned child has a pid");
        let ContainedChild { child, job: _job } = ContainedChild::contain(child, job, pid)?;
        gh_wait(child, body).await
    }

    async fn gh_wait(mut child: tokio::process::Child, body: Option<&[u8]>) -> io::Result<Output> {
        let Some(body) = body else {
            return child.wait_with_output().await;
        };
        let mut stdin = child.stdin.take().expect("issue body needs a pipe");
        let write = async move { stdin.write_all(body).await };
        let (_, output) = tokio::try_join!(write, child.wait_with_output())?;
        Ok(output)
    }

    fn fallback_url(repo: &str, title: &str, body: &str) -> String {
        let prefix = format!(
            "https://github.com/{repo}/issues/new?title={}&body=",
            quote(title)
        );
        let encoded = quote(body);
        let body = if prefix.len() + encoded.len() > FALLBACK_URL_CHARS {
            quote("Please paste the contents of the saved report file here.")
        } else {
            encoded
        };
        prefix + &body
    }

    fn quote(value: &str) -> String {
        use std::fmt::Write as _;

        let mut encoded = String::new();
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                encoded.push(char::from(byte));
            } else {
                write!(encoded, "%{byte:02X}").expect("formatting into a string");
            }
        }
        encoded
    }

    fn report_context(data: &Path, now: Duration) -> io::Result<ReportContext> {
        let config = subc_daemon::daemon_config::default_config_path();
        let mut key = [0; 32];
        getrandom::fill(&mut key).map_err(|error| io::Error::other(error.to_string()))?;
        #[cfg(test)]
        if let Some((_, sample_key)) = SAMPLE_REPORT.get() {
            key = sample_key;
        }
        Ok(ReportContext::new(
            key,
            now.as_millis() as i64,
            data,
            config.parent().unwrap_or(&config),
            std::env::temp_dir(),
        ))
    }

    fn report_time() -> io::Result<Duration> {
        #[cfg(test)]
        if let Some((now, _)) = SAMPLE_REPORT.get() {
            return Ok(now);
        }
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)
    }

    fn build_and_save(
        program: &CheckedProgram,
        manifest: &Manifest,
        logs: &dyn LogFallback,
        title: &str,
        description: &str,
    ) -> io::Result<(String, PathBuf)> {
        let now = report_time()?;
        let data = setup::data_directory().map_err(io::Error::other)?;
        let body = report_text(&data, now, program, manifest, logs, title, description)?;
        let path = save(&data, now.as_secs(), "md", body.as_bytes())?;
        Ok((body, path))
    }

    fn report_text(
        data: &Path,
        now: Duration,
        program: &CheckedProgram,
        manifest: &Manifest,
        logs: &dyn LogFallback,
        title: &str,
        description: &str,
    ) -> io::Result<String> {
        let ctx = report_context(data, now)?;
        let log_tail = logs.tail(&program.module_id).tail.ok().flatten();
        let lines = log_tail
            .as_ref()
            .into_iter()
            .flat_map(|tail| tail.entries.iter().map(String::as_str))
            .collect::<Vec<_>>();
        let input = ReportInput::new(
            manifest.module_id(),
            manifest,
            title,
            description,
            Ok(&program.check),
            REPORT_BYTES,
        )
        .with_log_tails(&lines);
        String::from_utf8(build_report(&ctx, &input).map_err(io::Error::other)?)
            .map_err(io::Error::other)
    }

    fn save(data: &Path, seconds: u64, extension: &str, body: &[u8]) -> io::Result<PathBuf> {
        let (reports, directory) = report_directory(data)?;
        save_at(&reports, &directory, seconds, extension, body)
    }

    #[cfg(unix)]
    type Reports = OwnedFd;
    #[cfg(windows)]
    type Reports = Vec<File>;

    fn save_at(
        reports: &Reports,
        directory: &Path,
        seconds: u64,
        extension: &str,
        body: &[u8],
    ) -> io::Result<PathBuf> {
        let utc = utc_parts_from_epoch_secs(seconds);
        let (year, month, day, hour, minute, second) = (
            utc.year,
            utc.month,
            utc.day,
            utc.hour,
            utc.minute,
            seconds % 60,
        );
        for _ in 0..16 {
            let mut suffix = [0; 8];
            getrandom::fill(&mut suffix).map_err(|error| io::Error::other(error.to_string()))?;
            let suffix = u64::from_be_bytes(suffix);
            let name = format!(
                "{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z-{suffix:016x}.{extension}"
            );
            let path = directory.join(&name);
            match write_new(reports, &path, body) {
                Ok(()) => return Ok(path),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                Err(error) => return Err(error),
            }
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }

    fn snapshot_name(digest: &str) -> io::Result<String> {
        if !invocation::valid_digest(digest) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // Use only the hex portion; a colon is not a portable filename character.
        Ok(format!("issue-preview-{}.json", &digest["sha256:".len()..]))
    }

    fn save_snapshot(data: &Path, digest: &str, bytes: &[u8]) -> io::Result<()> {
        let name = snapshot_name(digest)?;
        let (reports, directory) = report_directory(data)?;
        // Fill an exclusive owner-only file before publishing it under the digest.
        let staged = save_at(&reports, &directory, report_time()?.as_secs(), "tmp", bytes)?;
        install_snapshot(&reports, &staged, &directory.join(name))
    }

    fn load_snapshot(data: &Path, requested: &str) -> io::Result<Snapshot> {
        let name = snapshot_name(requested)?;
        let (reports, directory) = report_directory(data)?;
        let file = open_snapshot(&reports, &directory.join(name))?;
        let snapshot: Snapshot = serde_json::from_reader(io::BufReader::new(file))?;
        if snapshot.schema != PREVIEW_SCHEMA
            || snapshot.digest != requested
            || digest(&snapshot.targets)? != requested
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(snapshot)
    }

    #[cfg(unix)]
    fn install_snapshot(reports: &Reports, staged: &Path, path: &Path) -> io::Result<()> {
        let from = staged.file_name().expect("generated staging filename");
        let to = path.file_name().expect("generated snapshot filename");
        let result = renameat(reports, from, reports, to);
        if result.is_err() {
            let _ = unlinkat(reports, from, AtFlags::empty());
        }
        Ok(result?)
    }

    #[cfg(windows)]
    fn install_snapshot(_reports: &Reports, staged: &Path, path: &Path) -> io::Result<()> {
        let result = std::fs::rename(staged, path);
        if result.is_err() {
            let _ = std::fs::remove_file(staged);
        }
        result
    }

    #[cfg(unix)]
    fn open_snapshot(reports: &Reports, path: &Path) -> io::Result<File> {
        let name = path.file_name().expect("generated snapshot filename");
        let fd = openat(
            reports,
            name,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )?;
        let stat = fstat(&fd)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || stat.st_uid != geteuid().as_raw()
            || stat.st_mode & 0o077 != 0
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(File::from(fd))
    }

    #[cfg(windows)]
    fn open_snapshot(_reports: &Reports, path: &Path) -> io::Result<File> {
        let file = subc_os::open_regular_nofollow_all(path).map_err(io::Error::other)?;
        subc_os::windows_acl::verify_owner_only(&file)?;
        Ok(file)
    }

    #[cfg(unix)]
    fn report_directory(data: &Path) -> io::Result<(OwnedFd, PathBuf)> {
        let data_fd = match open(data, DIRECTORY_FLAGS | OFlags::RDONLY, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => {
                let (Some(parent), Some(name)) = (data.parent(), data.file_name()) else {
                    return Err(Errno::NOENT.into());
                };
                let parent = open(parent, DIRECTORY_FLAGS | OFlags::RDONLY, Mode::empty())?;
                private_dir(&parent, name)?
            }
            Err(error) => return Err(error.into()),
        };
        let doctor = private_dir(&data_fd, OsStr::new("doctor"))?;
        let reports = private_dir(&doctor, OsStr::new("reports"))?;
        Ok((reports, data.join("doctor/reports")))
    }

    #[cfg(unix)]
    fn write_new(reports: &OwnedFd, path: &Path, body: &[u8]) -> io::Result<()> {
        let name = path.file_name().expect("generated report filename");
        let fd = openat(
            reports,
            name,
            OFlags::WRONLY | OFlags::CLOEXEC | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW,
            FILE_MODE,
        )?;
        let result = (|| {
            if Mode::from_raw_mode(fstat(&fd)?.st_mode) != FILE_MODE {
                fchmod(&fd, FILE_MODE)?;
            }
            File::from(fd).write_all(body)
        })();
        if result.is_err() {
            let _ = unlinkat(reports, name, AtFlags::empty());
        }
        result
    }

    #[cfg(windows)]
    fn report_directory(data: &Path) -> io::Result<(Vec<File>, PathBuf)> {
        use subc_os::windows_acl::verify_private_dir;

        let parent = data.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let mut names = parent
            .ancestors()
            .take_while(|path| path.is_absolute())
            .collect::<Vec<_>>();
        names.reverse();
        let mut handles = names
            .into_iter()
            .map(open_dir)
            .collect::<io::Result<Vec<_>>>()?;
        let doctor = data.join("doctor");
        let reports = doctor.join("reports");
        for path in [data, doctor.as_path(), reports.as_path()] {
            handles.push(match open_dir(path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    match subc_os::create_private_directory_exclusive(path) {
                        Ok(()) => (),
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                        Err(error) => return Err(error),
                    }
                    open_dir(path)?
                }
                result => result?,
            });
            if path != data {
                // Refuse an existing directory with broad grants instead of
                // rewriting its ACL. The pinned handles rule out path redirects.
                verify_private_dir(path)?;
            }
        }
        Ok((handles, reports))
    }

    #[cfg(windows)]
    fn open_dir(path: &Path) -> io::Result<File> {
        subc_os::open_directory_nofollow_all(path).map_err(|error| match error {
            subc_os::OpenRegularError::Io(error) => error,
            other => io::Error::new(io::ErrorKind::InvalidInput, other),
        })
    }

    #[cfg(windows)]
    fn write_new(_reports: &[File], path: &Path, body: &[u8]) -> io::Result<()> {
        let mut file = subc_os::windows_acl::create_private_file(path)?;
        let result = file.write_all(body);
        if result.is_err() {
            drop(file);
            let _ = std::fs::remove_file(path);
        }
        result
    }

    #[cfg(unix)]
    fn private_dir(parent: &OwnedFd, name: &OsStr) -> io::Result<OwnedFd> {
        let created = match mkdirat(parent, name, DIRECTORY_MODE) {
            Ok(()) => true,
            Err(Errno::EXIST) => false,
            Err(error) => return Err(error.into()),
        };
        let fd = match openat(
            parent,
            name,
            DIRECTORY_FLAGS | OFlags::RDONLY,
            Mode::empty(),
        ) {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Err(Errno::ACCESS) => openat(
                parent,
                name,
                DIRECTORY_FLAGS | directory_search_flag(),
                Mode::empty(),
            )?,
            opened => opened?,
        };
        let stat = fstat(&fd)?;
        if stat.st_uid != geteuid().as_raw() || stat.st_mode & 0o077 != 0 {
            return Err(Errno::ACCESS.into());
        }
        if created && Mode::from_raw_mode(stat.st_mode) != DIRECTORY_MODE {
            match fchmod(&fd, DIRECTORY_MODE) {
                #[cfg(target_os = "linux")]
                Err(Errno::BADF) => chmod_search_descriptor(&fd)?,
                result => result?,
            }
        }
        Ok(fd)
    }

    #[cfg(target_os = "linux")]
    fn chmod_search_descriptor(fd: &OwnedFd) -> io::Result<()> {
        use std::os::fd::AsRawFd;

        // fchmod cannot act on O_PATH descriptors. Older Linux kernels also
        // lack chmodat(AT_EMPTY_PATH); procfs then addresses the pinned inode,
        // so neither fallback resolves the original directory name again.
        rustix::fs::chmodat(fd, "", DIRECTORY_MODE, AtFlags::EMPTY_PATH).or_else(|_| {
            rustix::fs::chmod(format!("/proc/self/fd/{}", fd.as_raw_fd()), DIRECTORY_MODE)
        })?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn directory_search_flag() -> OFlags {
        OFlags::PATH
    }

    #[cfg(target_os = "macos")]
    fn directory_search_flag() -> OFlags {
        // Darwin defines O_SEARCH as O_EXEC | O_DIRECTORY. The latter is in DIRECTORY_FLAGS.
        OFlags::from_bits_retain(0x4000_0000)
    }
}
