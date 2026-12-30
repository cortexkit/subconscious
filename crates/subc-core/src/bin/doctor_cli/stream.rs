use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Write},
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use serde_json::json;
use subc_core::doctor::{
    self, CheckProgress, DoctorReport, Finding, Layer, ModuleCheck, ModuleOutcome, RunningModules,
    Severity,
};

use super::{from::FromFailure, invocation::Mode, plain, LocalLogs};

const STACK: [(&str, &str); 6] = [
    ("install", "Installation"),
    ("service", "Background service"),
    ("daemon", "CortexKit service"),
    ("disk", "Disk"),
    ("update", "Updates"),
    ("modules", "Modules"),
];

pub(super) struct Events<W> {
    out: W,
    seq: u64,
    mirror: Option<super::nested::Worker>,
    output: OutputState,
}

#[derive(PartialEq, Eq)]
enum OutputState {
    Required,
    Detachable,
    Detached,
}

impl<W: Write> Events<W> {
    pub(super) fn new(out: W) -> Self {
        Self {
            out,
            seq: 0,
            mirror: None,
            output: OutputState::Required,
        }
    }

    pub(super) fn mirror_to(&mut self, worker: Option<super::nested::Worker>) {
        self.mirror = worker;
    }

    pub(super) fn allow_detach(&mut self) {
        if self.output == OutputState::Required {
            self.output = OutputState::Detachable;
        }
    }

    pub(super) fn is_detached(&self) -> bool {
        self.output == OutputState::Detached
    }

    pub(super) fn emit(&mut self, kind: &str, fields: impl Serialize) -> io::Result<()> {
        if self.is_detached() {
            return Ok(());
        }
        #[derive(Serialize)]
        struct Line<'a> {
            schema: &'static str,
            seq: u64,
            #[serde(rename = "type")]
            kind: &'a str,
            #[serde(flatten)]
            fields: serde_json::Value,
        }
        self.seq += 1;
        let line = Line {
            schema: "ck.doctor.event/v1",
            seq: self.seq,
            kind,
            fields: sorted_keys(serde_json::to_value(fields)?),
        };
        let written = match serde_json::to_writer(&mut self.out, &line) {
            Ok(()) => self.out.write_all(b"\n").and_then(|()| self.out.flush()),
            Err(err) if err.is_io() => Err(err.into()),
            Err(err) => return Err(err.into()),
        };
        if let Err(err) = written {
            if self.output == OutputState::Detachable {
                self.output = OutputState::Detached;
                return Ok(());
            }
            return Err(err);
        }
        if let Some(worker) = &mut self.mirror {
            worker.mirror(kind, &line)?;
        }
        Ok(())
    }

    pub(super) fn refuse(
        &mut self,
        mode: Option<Mode>,
        code: &str,
        message: &str,
    ) -> io::Result<()> {
        if mode == Some(Mode::Full) {
            self.emit(
                "start",
                json!({"mode":mode,"module":null,"title":null,"limit_ms":null}),
            )?;
        } else {
            self.emit("start", json!({"mode":mode,"from":null}))?;
        }
        use subc_core::causes::doctor::*;
        let definition = match code {
            "from_refused" => DOCTOR_CONTEXT_REFUSED,
            "nested_fix" => DOCTOR_NESTED_FIX_REFUSED,
            _ => DOCTOR_USAGE,
        };
        let cause = subc_core::causes::new(definition);
        let cause = if matches!(mode, Some(Mode::Fix | Mode::Full | Mode::Issue)) {
            cause.with_started(cortexkit_causes::Started::NO)
        } else {
            cause
        };
        self.emit(
            "error",
            with_cause(json!({"code":code,"sentence":sentence(message)}), cause),
        )?;
        self.emit("end", json!({"exit_code":2}))
    }
}

pub(super) fn with_cause(
    mut fields: serde_json::Value,
    cause: cortexkit_causes::Cause,
) -> serde_json::Value {
    fields["causes"] = json!([cause]);
    fields
}

/// Rebuilds every object with its keys in sorted order. serde_json keeps
/// insertion order when any crate in the build enables its `preserve_order`
/// feature (a workspace test run does), and sorts otherwise; sorting here
/// gives the stream the same bytes either way, which its published,
/// byte-checked samples depend on.
fn sorted_keys(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let sorted: BTreeMap<String, serde_json::Value> = map
                .into_iter()
                .map(|(key, value)| (key, sorted_keys(value)))
                .collect();
            serde_json::Value::Object(sorted.into_iter().collect())
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(sorted_keys).collect())
        }
        other => other,
    }
}

#[derive(Serialize)]
struct Group<'a> {
    id: String,
    title: &'a str,
}

fn groups<'a>(ids: &'a [String], first: Option<&str>) -> Vec<Group<'a>> {
    let mut groups: Vec<_> = STACK
        .iter()
        .map(|(id, title)| Group {
            id: (*id).into(),
            title,
        })
        .collect();
    groups.extend(ids.iter().map(|id| Group {
        id: module_group(id),
        title: plain::module_name(id),
    }));
    if let Some(first) = first {
        if let Some(index) = ids.iter().position(|id| id == first) {
            groups[3..=STACK.len() + index].rotate_right(1);
        }
    }
    groups
}

fn module_group(id: &str) -> String {
    format!("module:{id}")
}

fn matches_from_module(group: &str, owner: &str, module: &str) -> bool {
    // Stack and fleet findings use "ck" as an owner label, not a module ID.
    group.strip_prefix("module:") == Some(module) || (owner != "ck" && owner == module)
}

pub(super) fn sentence(message: &str) -> String {
    let line = plain::sentence(message);
    let line: String = line
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let mut chars = line.char_indices();
    if let Some((end, _)) = chars.nth(499).filter(|_| chars.next().is_some()) {
        format!("{}…", &line[..end])
    } else {
        line
    }
}

pub(super) fn check(
    events: &mut Events<impl Write>,
    path: Option<PathBuf>,
    from: Option<&FromFailure>,
    evidence: bool,
) -> io::Result<i32> {
    check_phase(
        events,
        path,
        from.map(|from| from.module.as_str()),
        evidence,
        false,
    )
}

pub(super) fn check_after(events: &mut Events<impl Write>, evidence: bool) -> io::Result<bool> {
    check_phase(events, None, None, evidence, true).map(|code| code == 0)
}

fn check_phase(
    events: &mut Events<impl Write>,
    path: Option<PathBuf>,
    from: Option<&str>,
    evidence: bool,
    after: bool,
) -> io::Result<i32> {
    let mut check = Check::new(events, from, evidence, after);
    doctor::check_with_progress(path, from, Arc::new(LocalLogs), |event| {
        check.progress(event)
    })?;
    check.finish()
}

#[derive(Default, Serialize)]
struct Counts {
    attention: usize,
    fine: usize,
    no_checks: usize,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Checked,
    NoChecks,
    TimedOut,
    Failed,
    Skipped,
    Cancelled,
}

pub(super) struct Check<'a, W> {
    pub(super) events: &'a mut Events<W>,
    from: Option<&'a str>,
    evidence: bool,
    after: bool,
    modules: BTreeSet<String>,
    pending: BTreeMap<String, Vec<Finding>>,
    keys: BTreeMap<(String, String), usize>,
    counts: Counts,
    notes: usize,
    pub(super) errors: bool,
    explained: bool,
    fleet_outcome: Outcome,
    // The check sample generator supplies the otherwise host-dependent start fields.
    #[cfg(test)]
    sample_start: Option<(&'static str, u64, &'static str)>,
}

impl<'a, W: Write> Check<'a, W> {
    pub(super) fn new(
        events: &'a mut Events<W>,
        from: Option<&'a str>,
        evidence: bool,
        after: bool,
    ) -> Self {
        Self {
            events,
            from,
            evidence,
            after,
            modules: BTreeSet::new(),
            pending: BTreeMap::new(),
            keys: BTreeMap::new(),
            counts: Counts::default(),
            notes: 0,
            errors: false,
            explained: false,
            fleet_outcome: Outcome::Checked,
            #[cfg(test)]
            sample_start: None,
        }
    }

    fn progress(&mut self, event: CheckProgress<'_>) -> io::Result<()> {
        match event {
            CheckProgress::Configured(ids) => self.begin(ids),
            CheckProgress::ModuleStarted(id) => self.start_group(&module_group(id)),
            CheckProgress::Stack(report, running) => self.stack(report, running),
            CheckProgress::ModuleFinished(row, findings) => self.module(row, findings),
        }
    }

    fn begin(&mut self, ids: &[String]) -> io::Result<()> {
        self.modules.extend(ids.iter().cloned());
        if !self.after {
            self.start(ids)?;
        }
        for (id, _) in STACK {
            self.start_group(id)?;
        }
        Ok(())
    }

    fn start(&mut self, ids: &[String]) -> io::Result<()> {
        #[cfg(test)]
        if let Some((id, ms, computer)) = self.sample_start {
            return self.start_with(ids, id, ms, Some(computer));
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let mut nonce = [0u8; 16];
        let run_id = if getrandom::fill(&mut nonce).is_ok() {
            nonce
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        } else {
            format!("{}-{}", std::process::id(), now.as_nanos())
        };
        // A desktop app may launch ck without the shell's HOSTNAME variable.
        #[cfg(unix)]
        let computer = nix::unistd::gethostname()
            .ok()
            .map(|name| name.to_string_lossy().into_owned());
        #[cfg(windows)]
        let computer = std::env::var("COMPUTERNAME").ok();
        #[cfg(not(any(unix, windows)))]
        let computer: Option<String> = None;
        let computer = computer.filter(|name| !name.trim().is_empty());
        self.start_with(ids, &run_id, now.as_millis() as u64, computer.as_deref())
    }

    fn start_with(
        &mut self,
        ids: &[String],
        run_id: &str,
        started_ms: u64,
        computer: Option<&str>,
    ) -> io::Result<()> {
        self.events.emit("start", json!({
            "mode":Mode::Check, "run_id":run_id, "started_ms":started_ms,
            "computer":computer, "groups":groups(ids,self.from), "from":self.from.map(|module| json!({"module":module}))
        }))
    }

    fn grouped(&mut self, kind: &str, mut fields: serde_json::Value) -> io::Result<()> {
        if self.after {
            fields["phase"] = json!("after");
        }
        self.events.emit(kind, fields)
    }

    fn start_group(&mut self, group: &str) -> io::Result<()> {
        self.grouped("group_start", json!({"group":group}))
    }

    pub(super) fn start_module(&mut self, id: &str) -> io::Result<()> {
        self.start_group(&module_group(id))
    }

    pub(super) fn cancel_module(&mut self, id: &str) -> io::Result<()> {
        self.end_group(
            &module_group(id),
            Outcome::Cancelled,
            Some("The check was cancelled"),
        )
    }

    pub(super) fn skip_module(&mut self, id: &str) -> io::Result<()> {
        self.end_group(
            &module_group(id),
            Outcome::Skipped,
            Some("The check did not continue"),
        )
    }

    pub(super) fn fail_module(&mut self, id: &str, message: &str) -> io::Result<()> {
        self.end_group(&module_group(id), Outcome::Failed, Some(message))
    }

    fn summary(&mut self, group: &str, summary: &str) -> io::Result<()> {
        self.grouped("summary", json!({"group":group,"sentence":summary}))
    }

    fn end_group(
        &mut self,
        group: &str,
        outcome: Outcome,
        message: Option<&str>,
    ) -> io::Result<()> {
        let mut fields = json!({"group":group,"outcome":outcome});
        if let Some(message) = message {
            fields["sentence"] = json!(sentence(message));
        }
        use subc_core::causes::doctor::*;
        let definition = match outcome {
            Outcome::Checked => None,
            Outcome::TimedOut => Some(CHECK_TIMED_OUT),
            Outcome::Failed => Some(CHECK_FAILED),
            Outcome::NoChecks => Some(NO_MODULE_CHECKS),
            Outcome::Skipped | Outcome::Cancelled => Some(CHECK_SKIPPED),
        };
        if let Some(definition) = definition {
            let mut cause = subc_core::causes::new(definition);
            if let Some(module) = group.strip_prefix("module:") {
                cause = cause.with_value("module", cortexkit_causes::Value::thing(module));
            }
            fields = with_cause(fields, cause);
        }
        self.grouped("group_end", fields)
    }

    fn stack(&mut self, report: &DoctorReport, running: Option<RunningModules>) -> io::Result<()> {
        let mut stack = BTreeMap::<_, Vec<_>>::new();
        for finding in &report.findings {
            let group = finding_group(finding, &self.modules);
            if group.starts_with("module:") {
                self.pending
                    .entry(finding.owner.clone())
                    .or_default()
                    .push(finding.clone());
            } else {
                stack.entry(group).or_default().push(finding);
            }
        }
        for (group, _) in STACK {
            let rows = stack.remove(group).unwrap_or_default();
            self.findings(group, report, &rows)?;
            let outcome = stack_outcome(&rows);
            match group {
                "daemon" => {
                    if let Some(line) = plain::daemon_summary(report) {
                        self.summary(group, &line)?;
                    }
                }
                "modules" => {
                    if let Some(running) = running {
                        self.summary(group, &plain::running_summary(running))?;
                    }
                    // Unattributed info notes may still arrive from the helpers.
                    self.fleet_outcome = outcome;
                    continue;
                }
                _ => (),
            }
            self.end_group(group, outcome, stack_reason(outcome))?;
        }
        Ok(())
    }

    fn module(&mut self, row: ModuleCheck, findings: Vec<Finding>) -> io::Result<()> {
        self.module_with_title(row, findings, None)
    }

    pub(super) fn module_with_title(
        &mut self,
        row: ModuleCheck,
        mut findings: Vec<Finding>,
        title: Option<&str>,
    ) -> io::Result<()> {
        let mut rows = self.pending.remove(&row.id).unwrap_or_default();
        rows.append(&mut findings);
        Finding::sort(&mut rows);
        let group = module_group(&row.id);
        let (outcome, reason) = module_outcome(row.outcome);
        let report = DoctorReport {
            schema: "ck.doctor.report/v1",
            ok: false,
            daemon_answered: false,
            connection_override: None,
            findings: rows,
            offer: None,
            report: None,
            fix: None,
            modules: None,
            module_names: title.map_or_else(BTreeMap::new, |title| {
                BTreeMap::from([(row.id.clone(), title.to_owned())])
            }),
        };
        let rows: Vec<_> = report.findings.iter().collect();
        self.findings(&group, &report, &rows)?;
        let notes = rows.iter().filter(|row| plain::module_note(row)).count();
        if notes != 0 {
            self.summary(
                &group,
                &plain::module_summary(title.unwrap_or_else(|| plain::module_name(&row.id)), notes),
            )?;
        }
        if matches!(outcome, Outcome::NoChecks) {
            self.counts.no_checks += 1;
        }
        let reason = reason.map(|reason| {
            format!(
                "{}: {reason}",
                title.unwrap_or_else(|| plain::module_name(&row.id))
            )
        });
        self.end_group(&group, outcome, reason.as_deref())
    }

    fn findings(
        &mut self,
        group: &str,
        report: &DoctorReport,
        rows: &[&Finding],
    ) -> io::Result<()> {
        let mut totals = BTreeMap::new();
        for row in rows {
            *totals.entry((&row.owner, &row.id)).or_insert(0) += 1;
        }
        for row in rows {
            let repeated = totals[&(&row.owner, &row.id)] > 1;
            self.finding(group, report, row, repeated)?;
        }
        Ok(())
    }

    fn finding(
        &mut self,
        group: &str,
        report: &DoctorReport,
        row: &Finding,
        repeated: bool,
    ) -> io::Result<()> {
        let number = self
            .keys
            .entry((row.owner.clone(), row.id.clone()))
            .or_insert(0);
        *number += 1;
        let mut key = format!("{}/{}", row.owner, row.id);
        if *number > 1 {
            key.push_str(&format!("~{number}"));
        }
        let section = plain::section(row);
        if section == "fine" {
            self.counts.fine += 1;
            self.notes += usize::from(!plain::module_note(row));
        } else {
            self.counts.attention += 1;
        }
        self.errors |= row.severity == Severity::Error;
        let explains_from = self.from.is_some_and(|id| {
            matches_from_module(group, &row.owner, id)
                || (!report.daemon_answered
                    && row.owner == "ck"
                    && row.severity == Severity::Error
                    && matches!(
                        (row.layer, row.id.as_str()),
                        (Layer::Daemon, "daemon.unreachable")
                            | (Layer::Module, "module.daemon_unavailable")
                    ))
        });
        self.explained |= explains_from;
        let plain::Presentation {
            mut message,
            hint,
            commands,
        } = plain::present(report, row);
        // `next` holds only commands that an app can offer to run.
        if let Some(hint) = hint {
            message = format!("{} {hint}", plain::sentence(&message));
        }
        let next: Vec<_> = commands
            .into_iter()
            .map(|(label, command)| json!({"label":label,"command":command}))
            .collect();
        let fix = (!repeated && *number == 1).then(|| row.stream_fix()).flatten().and_then(|fix| {
            let plan = fix.plan()?;
            Some(json!({"class":fix.class(),"needs_stop":fix.needs_stop(),"steps":plan.steps().iter().map(ToString::to_string).collect::<Vec<_>>(),"digest":plan.digest().to_string()}))
        });
        let mut finding = json!({
            "key":key, "id":row.id, "owner":row.owner, "section":section, "severity":row.severity,
            "sentence":sentence(&message), "next":next, "fix":fix, "explains_from":explains_from
        });
        if self.evidence {
            finding["evidence"] = row.evidence.clone();
        }
        if let Some(causes) = &row.causes {
            finding["causes"] = json!(causes);
        }
        if let Some(detail) = &row.detail {
            finding["detail"] = json!(detail);
        }
        // Never in `next`: an app offers to run what stands there.
        if !row.commands.is_empty() {
            finding["commands"] = json!(row.commands);
        }
        self.grouped("finding", json!({"group":group,"finding":finding}))
    }

    fn finish(&mut self) -> io::Result<i32> {
        self.summary("modules", &plain::notes_summary(self.notes))?;
        self.end_group(
            "modules",
            self.fleet_outcome,
            stack_reason(self.fleet_outcome),
        )?;
        let exit_code = i32::from(self.errors);
        if self.after {
            return Ok(exit_code);
        }
        self.events.emit(
            "end",
            json!({
                "counts":self.counts,"ok":!self.errors,"exit_code":exit_code,
                "from":self.from.map(|module| json!({"module":module,"explained":self.explained}))
            }),
        )?;
        Ok(exit_code)
    }
}

// The check and fix sample generators feed fixture progress to the live stream presenter.
#[cfg(all(test, feature = "test-support"))]
pub(super) mod vectors {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/doctor_stream_vectors/check.rs"
    ));
}

fn finding_group(finding: &Finding, modules: &BTreeSet<String>) -> String {
    match finding.layer {
        Layer::Install => "install".into(),
        Layer::Service => "service".into(),
        Layer::Daemon => "daemon".into(),
        Layer::Disk => "disk".into(),
        Layer::Window => "update".into(),
        Layer::Module | Layer::ModuleProgram
            if finding.owner != "ck" && modules.contains(&finding.owner) =>
        {
            module_group(&finding.owner)
        }
        Layer::Module | Layer::ModuleProgram => "modules".into(),
    }
}

fn stack_outcome(rows: &[&Finding]) -> Outcome {
    if rows.iter().any(|row| row.id.ends_with(".timed_out")) {
        Outcome::TimedOut
    } else if rows.iter().any(|row| row.id.ends_with(".check_failed")) {
        Outcome::Failed
    } else {
        Outcome::Checked
    }
}

fn stack_reason(outcome: Outcome) -> Option<&'static str> {
    match outcome {
        Outcome::TimedOut => Some("A check exceeded its deadline"),
        Outcome::Failed => Some("A check could not be completed"),
        _ => None,
    }
}

fn module_outcome(outcome: ModuleOutcome) -> (Outcome, Option<&'static str>) {
    use ModuleOutcome as M;
    match outcome {
        M::Clean | M::Findings => (Outcome::Checked, None),
        M::NoChecks => (Outcome::NoChecks, Some("No checks yet")),
        M::NotAsked => (Outcome::NoChecks, Some("No program check is configured")),
        M::TimedOut => (Outcome::TimedOut, Some("The check exceeded its deadline")),
        M::Crashed => (Outcome::Failed, Some("The check exited without a report")),
        M::InvalidOutput => (Outcome::Failed, Some("The check output could not be used")),
        M::SpawnFailed => (Outcome::Failed, Some("The check could not start")),
        M::NotStarted => (Outcome::Skipped, Some("The check was not started")),
        M::Interrupted => (Outcome::Skipped, Some("The check was interrupted")),
        M::UnsupportedPlatform => (
            Outcome::Skipped,
            Some("No check is available on this platform"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn doctor_stream_check_uses_os_hostname_without_host_environment() {
        const CHILD: &str = "CK_DOCTOR_TEST_WITHOUT_HOSTNAME";
        if std::env::var_os(CHILD).is_none() {
            // Remove HOSTNAME only in the child so parallel tests keep their environment.
            // The test's name depends on which binary includes this module (`ck` or
            // `ck-under-test`), so build it from the module path minus the crate name.
            let module = module_path!().split_once("::").map_or("", |(_, rest)| rest);
            let name =
                format!("{module}::doctor_stream_check_uses_os_hostname_without_host_environment");
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name.as_str()])
                .env(CHILD, "1")
                .env_remove("HOSTNAME")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{}\n{}",
                stdout,
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        let mut bytes = Vec::new();
        let mut events = Events::new(&mut bytes);
        Check::new(&mut events, None, false, false)
            .start(&[])
            .unwrap();
        let frame: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(frame["computer"]
            .as_str()
            .is_some_and(|name| !name.trim().is_empty()));
    }

    #[test]
    fn doctor_stream_module_headings_use_plain_names_without_changing_ids() {
        let expected = [
            ("aft", "Agent Foundational Toolkit"),
            ("astrocyte", "Spending Tracker"),
            ("callosum", "Connected Devices"),
            ("ckbus", "Message Bus"),
            ("claustrum", "Credential Vault"),
            ("example", "example"),
            ("inspect", "Process Inspector"),
            ("nats-hub", "Message Bus Hub"),
            ("nats-server", "Message Bus Server"),
            ("subc-mcp", "MCP Gateway"),
        ];
        let ids = expected.map(|(id, _)| id.to_owned());
        let mut bytes = Vec::new();
        let mut events = Events::new(&mut bytes);
        Check::new(&mut events, None, false, false)
            .start_with(&ids, "run", 0, None)
            .unwrap();
        let frame: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let groups = frame["groups"].as_array().unwrap();
        assert_eq!(groups.len(), STACK.len() + expected.len());
        for ((id, title), group) in expected.into_iter().zip(&groups[STACK.len()..]) {
            assert_eq!(group["id"], format!("module:{id}"));
            assert_eq!(group["title"], title, "{id}");
        }
    }

    #[test]
    fn doctor_stream_offers_undo_only_for_the_matching_update() {
        let report = DoctorReport {
            schema: "ck.doctor.report/v1",
            ok: true,
            daemon_answered: true,
            connection_override: None,
            findings: ["newest", "older"]
                .into_iter()
                .map(|id| {
                    Finding::sample_observation(
                        "window.unhealthy_update",
                        Layer::Window,
                        Severity::Warning,
                        "ck",
                        &format!("Indexer was unhealthy after {id}"),
                        json!({"window_id": id}),
                    )
                })
                .collect(),
            offer: Some(doctor::Offer {
                window_id: "newest".into(),
                command: "ck upgrade --undo".into(),
            }),
            report: None,
            fix: None,
            modules: None,
            module_names: Default::default(),
        };
        let mut bytes = Vec::new();
        let mut events = Events::new(&mut bytes);
        Check::new(&mut events, None, false, false)
            .stack(&report, None)
            .unwrap();
        let findings: Vec<_> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|frame| frame["type"] == "finding")
            .collect();
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0]["group"], "update");
        assert_eq!(
            findings[0]["finding"]["next"],
            json!([{"label": "Undo it", "command": "ck upgrade --undo"}])
        );
        assert_eq!(findings[1]["finding"]["next"], json!([]));
        assert!(findings
            .iter()
            .all(|frame| frame["finding"]["fix"].is_null()));
    }

    #[test]
    fn doctor_stream_fix_check_after_uses_the_existing_stream() {
        let mut bytes = Vec::new();
        let mut events = Events::new(&mut bytes);
        events.emit("start", json!({"mode":Mode::Fix})).unwrap();
        let mut check = Check::new(&mut events, None, false, true);
        check.begin(&[]).unwrap();
        assert_eq!(check.finish().unwrap(), 0);
        let frames: Vec<serde_json::Value> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(frames.len(), 1 + STACK.len() + 2);
        for (i, frame) in frames.iter().enumerate().skip(1) {
            assert_eq!(frame["seq"], i + 1);
            assert_eq!(frame["phase"], "after");
            assert!(matches!(
                frame["type"].as_str(),
                Some("group_start" | "summary" | "group_end")
            ));
        }
    }

    #[test]
    fn doctor_stream_from_ck_does_not_match_the_stack_owner() {
        assert!(matches_from_module("module:ck", "ck", "ck"));
        assert!(matches_from_module("module:vault", "ck", "vault"));
        assert!(matches_from_module("disk", "vault", "vault"));
        assert!(!matches_from_module("module:other", "other", "vault"));
        assert!(!matches_from_module("disk", "ck", "ck"));
    }

    #[test]
    fn doctor_stream_module_outcomes_match_the_wire_table() {
        use ModuleOutcome as M;
        for (input, expected) in [
            (M::Clean, "checked"),
            (M::Findings, "checked"),
            (M::NoChecks, "no_checks"),
            (M::NotAsked, "no_checks"),
            (M::TimedOut, "timed_out"),
            (M::Crashed, "failed"),
            (M::InvalidOutput, "failed"),
            (M::SpawnFailed, "failed"),
            (M::NotStarted, "skipped"),
            (M::Interrupted, "skipped"),
            (M::UnsupportedPlatform, "skipped"),
        ] {
            let (outcome, reason) = module_outcome(input);
            assert_eq!(json!(outcome), expected, "{input:?}");
            assert_eq!(reason.is_none(), expected == "checked", "{input:?}");
        }
    }

    #[test]
    fn doctor_stream_includes_account_deletion_finding_as_attention_with_next_command() {
        let when = "Friday 14:00";
        let report = DoctorReport {
            schema: "ck.doctor.report/v1",
            ok: true,
            daemon_answered: true,
            connection_override: None,
            findings: vec![Finding::sample_observation(
                "account.deletion_pending",
                Layer::Service,
                Severity::Warning,
                "ck",
                &format!("Your CortexKit account will be deleted, not before {when}. To keep it: `ck account delete --cancel`"),
                json!({"execute_after_ms": 1_800_172_800_000_u64, "when": when, "command": "ck account delete --cancel"}),
            )],
            offer: None,
            report: None,
            fix: None,
            modules: None,
            module_names: Default::default(),
        };
        let mut bytes = Vec::new();
        let mut events = Events::new(&mut bytes);
        let mut check = Check::new(&mut events, None, false, false);
        check.stack(&report, None).unwrap();
        assert_eq!(check.counts.attention, 1);
        assert_eq!(check.counts.fine, 0);
        assert!(!check.errors);
        let frames: Vec<serde_json::Value> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let findings: Vec<_> = frames
            .iter()
            .filter(|frame| frame["type"] == "finding")
            .collect();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0]["group"], "service");
        assert_eq!(findings[0]["finding"]["id"], "account.deletion_pending");
        assert_eq!(findings[0]["finding"]["section"], "attention");
        assert_eq!(findings[0]["finding"]["severity"], "warning");
        assert_eq!(
            findings[0]["finding"]["sentence"],
            format!("Your CortexKit account will be deleted, not before {when}.")
        );
        assert_eq!(
            findings[0]["finding"]["next"],
            json!([{"label":"To keep it","command":"ck account delete --cancel"}])
        );
    }

    #[test]
    fn doctor_stream_shows_a_locked_vault_first_and_offers_no_fix() {
        let row = |id: &str, layer, severity, owner: &str, evidence| {
            Finding::sample_observation(id, layer, severity, owner, id, evidence)
        };
        let report = DoctorReport {
            schema: "ck.doctor.report/v1",
            ok: false,
            daemon_answered: true,
            connection_override: None,
            findings: vec![
                row(
                    "vault.locked",
                    Layer::Service,
                    Severity::Error,
                    "ck",
                    json!({"command": "ck auth unlock"}),
                ),
                row(
                    "module.degraded",
                    Layer::Module,
                    Severity::Warning,
                    "broca",
                    json!({"health": "degraded"}),
                ),
            ],
            offer: None,
            report: None,
            fix: None,
            modules: None,
            module_names: Default::default(),
        };
        let mut bytes = Vec::new();
        let mut events = Events::new(&mut bytes);
        Check::new(&mut events, None, false, false)
            .stack(&report, None)
            .unwrap();
        let findings: Vec<_> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|frame| frame["type"] == "finding")
            .collect();
        // The stream keeps the finding of the module that waits for the vault.
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0]["group"], "service");
        let first = &findings[0]["finding"];
        assert_eq!(
            first["sentence"],
            "Your vault is locked since this computer started."
        );
        assert_eq!(
            first["next"],
            json!([{"label": "Enter its password", "command": "ck auth unlock"}])
        );
        assert!(first["fix"].is_null());
    }

    #[test]
    fn doctor_stream_never_offers_to_run_what_a_module_suggests() {
        let row = |id: &str, severity| {
            let layer = Layer::ModuleProgram;
            Finding::sample_observation(id, layer, severity, "vault", "The store", json!([]))
        };
        let detail = "The store can't be read.\nMove it aside to start again.";
        let commands = ["ck module stop vault", "ck module start vault"];
        let mut rows = vec![row("store.plain", Severity::Warning)];
        for (id, severity) in [
            ("store.damaged", Severity::Error),
            ("store.old", Severity::Warning),
            ("store.seen", Severity::Info),
        ] {
            let mut row = row(id, severity);
            row.detail = Some(detail.into());
            row.commands = commands.map(String::from).to_vec();
            rows.push(row);
        }
        let module = ModuleCheck {
            id: "vault".into(),
            outcome: ModuleOutcome::Findings,
            findings: rows.len(),
            detail: None,
            mode: None,
        };
        let mut bytes = Vec::new();
        let mut events = Events::new(&mut bytes);
        Check::new(&mut events, None, false, false)
            .module(module, rows)
            .unwrap();
        let findings: Vec<_> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|frame| frame["type"] == "finding")
            .map(|mut frame| frame["finding"].take())
            .collect();
        assert_eq!(findings.len(), 4);
        for finding in findings {
            assert_eq!(finding["next"], json!([]), "{finding}");
            if finding["id"] == "store.plain" {
                assert!(finding.get("detail").is_none(), "{finding}");
                assert!(finding.get("commands").is_none(), "{finding}");
            } else {
                assert_eq!(finding["detail"], detail);
                assert_eq!(finding["commands"], json!(commands));
            }
        }
    }

    #[test]
    fn doctor_stream_sentence_is_one_line_and_capped_by_characters() {
        assert_eq!(
            sentence("First\r\nSecond\u{2028}Third"),
            "First Second Third."
        );
        let at_limit = format!("{}.", "é".repeat(499));
        assert_eq!(sentence(&at_limit), at_limit);
        assert_eq!(sentence(&"é".repeat(500)), format!("{}…", "é".repeat(499)));
    }
}
