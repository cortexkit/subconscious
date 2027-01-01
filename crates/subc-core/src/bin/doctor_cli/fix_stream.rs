use std::{
    borrow::Cow,
    io::{self, Write},
    path::PathBuf,
    sync::{mpsc, Arc},
    thread,
};

use cortexkit_causes::{Causes, Started};
use cortexkit_doctor::{runner::FixProgress, FixClass, Mode as CheckMode};
use serde_json::json;
use subc_core::causes::{doctor::*, new};
use subc_core::doctor::{
    self, DoctorOptions, Interrupt, ModuleFix, ModuleFixOutcome, ModuleFixSkip, ModuleRestart,
    ProgramRun, Programs, Prompter, StreamFix,
};

use super::{
    interrupt,
    invocation::Mode,
    presence::{self, Confirmation},
    response_budget,
    stream::{self, Events},
    LocalLogs, Terminal,
};

pub(super) fn run(
    events: &mut Events<impl Write>,
    only: &[(String, String)],
    force: bool,
    evidence: bool,
    owner: Option<u64>,
    withdraw: Option<PathBuf>,
) -> io::Result<i32> {
    start(events)?;

    let terminal = Arc::new(Terminal::default());
    let interrupt = Arc::new(Interrupt::default());
    interrupt::listen(interrupt.clone(), terminal.clone(), false);
    let programs = || Programs {
        prompter: terminal.as_ref(),
        interrupt: &interrupt,
        operator_budget: response_budget::operator(),
        mode: CheckMode::Quick,
        full_feedback: false,
    };
    let run = doctor::run_with_programs(DoctorOptions::default(), programs(), Arc::new(LocalLogs));
    batch(
        events,
        only.iter()
            .map(|(key, digest)| (key.as_str(), select(&run, key, digest, force))),
        |text| presence::confirm_fix(text, owner, withdraw.as_deref()),
        |fix, updates| {
            doctor::apply_stream_fix(
                &Programs {
                    prompter: &StreamProgress(updates),
                    ..programs()
                },
                Arc::new(LocalLogs),
                fix,
            )
        },
        |events| stream::check_after(events, evidence),
    )
}

fn start(events: &mut Events<impl Write>) -> io::Result<()> {
    events.emit("start", json!({"mode":Mode::Fix}))
}

type Selection<'a> = Result<StreamFix<'a>, (&'static str, &'static str)>;

#[derive(Debug)]
struct Progress {
    sentence: String,
    counts: Option<(u64, u64)>,
}

struct StreamProgress(mpsc::SyncSender<Progress>);

impl Prompter for StreamProgress {
    fn interactive(&self) -> bool {
        false
    }

    fn confirm(&self, _: &str, _: &cortexkit_doctor::Finding) -> bool {
        false
    }

    fn fix_progress(&self) -> Option<Box<dyn FnMut(FixProgress) + Send>> {
        let updates = self.0.clone();
        Some(Box::new(move |step| {
            let _ = updates.try_send(Progress {
                sentence: step.sentence().to_owned(),
                counts: step.counts(),
            });
        }))
    }
}

fn batch<'a, W: Write>(
    events: &mut Events<W>,
    selections: impl IntoIterator<Item = (&'a str, Selection<'a>)>,
    confirm: impl FnOnce(&str) -> Confirmation,
    mut apply: impl FnMut(&StreamFix<'_>, mpsc::SyncSender<Progress>) -> Option<ModuleFix> + Send,
    after: impl FnOnce(&mut Events<W>) -> io::Result<bool>,
) -> io::Result<i32> {
    let mut selected = Vec::new();
    for (key, selection) in selections {
        match selection {
            Ok(fix) => selected.push((key, fix)),
            Err((reason, message)) => {
                events.emit(
                    "fix_skipped",
                    stream::with_cause(
                        json!({"key":key,"reason":reason,"sentence":stream::sentence(message)}),
                        new(match reason {
                            "gone" => FIX_FINDING_GONE,
                            "changed" => FIX_PLAN_CHANGED,
                            "risky_needs_force" => FIX_RISKY_NOT_ALLOWED,
                            _ => FIX_NOT_AVAILABLE,
                        })
                        .with_started(Started::NO),
                    ),
                )?;
            }
        }
    }
    if selected.is_empty() {
        return end(events, 2);
    }

    let fixes: Vec<_> = selected.iter().map(|(key, target)| {
        let fix = target.finding.fix();
        let plan = fix.plan().expect("a selected fix has a plan");
        let steps: Vec<_> = plan.steps().iter().map(ToString::to_string).collect();
        json!({"key":key,"owner":target.program.module_id,"class":fix.class(),"steps":steps,"needs_stop":fix.needs_stop()})
    }).collect();
    events.emit("plan", json!({"fixes":fixes}))?;
    let omitted_risky = selected
        .iter()
        .skip(presence::PROMPT_TARGET_LIMIT)
        .any(|(_, target)| target.finding.fix().class() == FixClass::Risky);
    let prefix = if omitted_risky {
        "Apply CortexKit doctor fixes (including risky fixes): "
    } else {
        "Apply CortexKit doctor fixes: "
    };
    let prompt = presence::batch_prompt(prefix, selected.len(), |index, budget| {
        let (key, target) = &selected[index];
        let risk = if target.finding.fix().class() == FixClass::Risky {
            "risky "
        } else {
            ""
        };
        format!("{risk}{}", presence::prompt_label(key, budget - risk.len()))
    });
    events.emit("confirm_wait", json!({"prompt":prompt}))?;
    let confirmation = confirm(&prompt);
    events.emit("confirm_result", confirmation.fields())?;
    if confirmation != Confirmation::Approved {
        return end(events, 2);
    }

    // Approval covers the whole batch. Finish it even if the app closes stdout.
    events.allow_detach();

    let mut all_fixed = true;
    for (key, fix) in selected {
        events.emit("fix_started", json!({"key":key}))?;
        // A slow reader can hold up the stream, but never the repair or restart.
        // Drain this fix's bounded queue before emitting its result.
        let result = thread::scope(|scope| {
            let (send, receive) = mpsc::sync_channel(8);
            let apply = &mut apply;
            let repair = scope.spawn(move || apply(&fix, send));
            for step in receive {
                let mut fields = json!({"key":key,"sentence":step.sentence});
                if let Some((done, of)) = step.counts {
                    fields["done"] = json!(done);
                    fields["of"] = json!(of);
                }
                let _ = events.emit("fix_progress", fields);
            }
            repair.join().expect("doctor fix worker panicked")
        });
        let (outcome, message) = result_message(result.as_ref());
        all_fixed &= outcome == "fixed";
        let mut fields = json!({"key":key,"outcome":outcome,"sentence":stream::sentence(&message),
            "causes":result_causes(result.as_ref())});
        if let Some(sentence) = result
            .as_ref()
            .and_then(|row| row.result.as_ref())
            .and_then(|result| result.part_sentence.as_deref())
        {
            fields["part_sentence"] = json!(sentence);
        }
        events.emit("fix_result", fields)?;
    }
    let after_ok = events.is_detached() || after(events)?;
    end(events, i32::from(!(all_fixed && after_ok)))
}

fn select<'a>(run: &'a ProgramRun, key: &str, digest: &str, force: bool) -> Selection<'a> {
    let (owner, id) = key.split_once('/').expect("validated finding key");
    let (id, ordinal) = id.split_once('~').map_or((id, 1), |(id, number)| {
        (id, number.parse::<u64>().expect("validated ordinal"))
    });
    let count = run
        .run
        .document
        .findings
        .iter()
        .filter(|row| row.owner == owner && row.id == id)
        .count();
    if ordinal > count as u64 {
        return Err(("gone", "The finding is no longer present"));
    }
    let target = run
        .stream_fix(owner, id)
        .filter(|_| ordinal == 1)
        .ok_or(("no_fix", "The finding has no selectable fix"))?;
    let fix = target.finding.fix();
    let plan = fix
        .plan()
        .ok_or(("no_fix", "The finding has no selectable fix"))?;
    if plan.digest() != digest {
        return Err(("changed", "The fix plan has changed since it was shown"));
    }
    if fix.class() == FixClass::Risky && !force {
        return Err(("risky_needs_force", "This risky fix requires --force"));
    }
    Ok(target)
}

fn result_message(result: Option<&ModuleFix>) -> (&'static str, Cow<'static, str>) {
    if let Some(why) = result.and_then(|result| result.not_asked) {
        return (
            "failed",
            format!("The module was not stopped: {why}.").into(),
        );
    }
    let (outcome, message) = fixed_result_message(result);
    (outcome, message.into())
}

fn result_causes(row: Option<&ModuleFix>) -> Causes {
    let Some(row) = row else {
        return Causes::pass_on(
            new(FIX_PLAN_CHANGED).with_started(Started::NO),
            None,
            "subc",
        );
    };
    let mut cause = new(if row.not_asked.is_some() {
        FIX_NOT_VERIFIED
    } else if row.restart == Some(ModuleRestart::Failed) {
        FIX_RESTART_FAILED
    } else if let Some(skip) = row.skip_reason {
        match skip {
            ModuleFixSkip::ProgramChanged => FIX_PROGRAM_CHANGED,
            ModuleFixSkip::StopFailed => FIX_STOP_FAILED,
            ModuleFixSkip::OperatorPresenceUnavailable => FIX_NOT_VERIFIED,
            ModuleFixSkip::Interrupted | ModuleFixSkip::SignalSetupFailed => FIX_NOT_SAFE_TO_RUN,
            _ => FIX_NO_RESULT,
        }
    } else {
        match row.result.as_ref().map(|result| result.outcome) {
            Some(ModuleFixOutcome::Fixed) => FIX_APPLIED,
            Some(ModuleFixOutcome::Refused) => FIX_REFUSED,
            Some(ModuleFixOutcome::Failed) => FIX_FAILED,
            Some(ModuleFixOutcome::NoResult) | None => FIX_NO_RESULT,
        }
    });
    if row.stopped_for_fix
        || row
            .result
            .as_ref()
            .is_some_and(|result| result.outcome == ModuleFixOutcome::Fixed)
    {
        cause = cause.with_started(Started::YES);
    } else if row.restart.is_none()
        && (matches!(
            row.skip_reason,
            Some(
                ModuleFixSkip::ProgramChanged
                    | ModuleFixSkip::OperatorPresenceUnavailable
                    | ModuleFixSkip::SignalSetupFailed
            )
        ) || row
            .service_causes
            .as_ref()
            .and_then(|causes| causes.first().started.as_ref())
            .is_some_and(|started| started.as_str() == Started::NO))
    {
        cause = cause.with_started(Started::NO);
    }
    Causes::pass_on(cause, row.service_causes.as_ref(), "subc")
}

fn fixed_result_message(result: Option<&ModuleFix>) -> (&'static str, &'static str) {
    let Some(result) = result else {
        return (
            "changed",
            "The approved fix is no longer current and was not applied",
        );
    };
    if result.restart == Some(ModuleRestart::Failed) {
        return ("failed", "Could not restore the module's enabled state");
    }
    if let Some(skip) = result.skip_reason {
        return match skip {
            ModuleFixSkip::ProgramChanged => (
                "changed",
                "The module program changed and the fix was not applied",
            ),
            ModuleFixSkip::StopFailed => ("failed", "The module could not be stopped for the fix"),
            ModuleFixSkip::OperatorPresenceUnavailable => (
                "failed",
                "The module was not stopped. Verifying it's you didn't complete.",
            ),
            ModuleFixSkip::Interrupted | ModuleFixSkip::SignalSetupFailed => {
                ("failed", "The module fix could not run safely")
            }
            _ => ("no_result", "The module fix did not return a result"),
        };
    }
    match result.result.as_ref().map(|result| result.outcome) {
        Some(ModuleFixOutcome::Fixed) => ("fixed", "The module reported the fix was applied"),
        Some(ModuleFixOutcome::Refused) => ("refused", "The module refused the fix"),
        Some(ModuleFixOutcome::Failed) => ("failed", "The module could not apply the fix"),
        Some(ModuleFixOutcome::NoResult) | None => {
            ("no_result", "The module fix did not return a result")
        }
    }
}

fn end(events: &mut Events<impl Write>, exit_code: i32) -> io::Result<i32> {
    events.emit("end", json!({"exit_code":exit_code}))?;
    Ok(exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_doctor::{CheckOutput, Finding, FindingId, Fix, Severity};
    use serde_json::Value;
    use subc_core::doctor::{CheckedProgram, ModuleFixDecision, ModuleFixResult};

    // The fix sample generator shares the validated two-plan module fixture.
    #[cfg(feature = "test-support")]
    mod vectors {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/doctor_stream_vectors/fix.rs"
        ));
    }

    fn fixture() -> CheckedProgram {
        let path = std::env::current_exe().unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let findings = ["first", "second"].map(|name| {
            let id = FindingId::new(name).unwrap();
            let fix =
                Fix::safe(&id, false, vec!["Reset the fixture state.".into()], 4_000).unwrap();
            Finding::new(
                id,
                Severity::Warning,
                "The fixture state needs repair.",
                vec![],
                fix,
            )
            .unwrap()
        });
        CheckedProgram {
            module_id: "vault".into(),
            path,
            identity: subc_os::retained_file_identity(&file).unwrap(),
            check: CheckOutput::new(findings.into()).unwrap(),
            mode: CheckMode::Quick,
        }
    }

    fn frames(bytes: &[u8]) -> Vec<Value> {
        std::str::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    struct ClosingWriter {
        lines_left: usize,
        bytes: Vec<u8>,
        failed_writes: usize,
    }

    impl ClosingWriter {
        fn new(lines_left: usize) -> Self {
            Self {
                lines_left,
                bytes: Vec::new(),
                failed_writes: 0,
            }
        }
    }

    impl Write for ClosingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.lines_left == 0 {
                self.failed_writes += 1;
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "reader closed"));
            }
            let len = if let Some(newline) = bytes.iter().position(|&b| b == b'\n') {
                self.lines_left -= 1;
                newline + 1
            } else {
                bytes.len()
            };
            self.bytes.write(&bytes[..len])
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn two_selections(program: &CheckedProgram) -> [(&str, Selection<'_>); 2] {
        ["vault/second", "vault/first"].map(|key| {
            let id = key.split_once('/').unwrap().1;
            let finding = program
                .check
                .findings()
                .iter()
                .find(|f| f.id().as_str() == id)
                .unwrap();
            (key, Ok(StreamFix { program, finding }))
        })
    }

    #[test]
    fn a_stop_that_nobody_could_confirm_names_what_is_missing() {
        let program = fixture();
        let (_, selection) = two_selections(&program).into_iter().next().unwrap();
        let mut fix = applied_result(&selection.unwrap(), ModuleFixOutcome::NoResult);
        fix.result = None;
        fix.skip_reason = Some(ModuleFixSkip::OperatorPresenceUnavailable);
        fix.not_asked = Some(subc_control::operator_prompt::SETUP_REQUIRED_REFUSAL);
        let (outcome, message) = result_message(Some(&fix));
        assert_eq!(outcome, "failed");
        assert!(
            message.starts_with("The module was not stopped: "),
            "{message}"
        );
        assert!(message.contains("ck setup operator-prompt"), "{message}");
    }

    #[test]
    fn doctor_causes_distinguish_refused_stop_from_lost_fix_result() {
        let program = fixture();
        let (_, selection) = two_selections(&program).into_iter().next().unwrap();
        let mut fix = applied_result(&selection.unwrap(), ModuleFixOutcome::NoResult);
        assert_eq!(
            json!(result_causes(Some(&fix)))[0],
            json!({
                "code":"fix_no_result", "group":"defect", "module":"ck"
            })
        );
        fix.stopped_for_fix = true;
        assert_eq!(json!(result_causes(Some(&fix)))[0]["started"], "yes");
        fix.stopped_for_fix = false;
        fix.skip_reason = Some(ModuleFixSkip::OperatorPresenceUnavailable);
        fix.result = None;
        fix.service_causes = Causes::new(vec![cortexkit_causes::Cause::new(
            "verify_needs_setup",
            "settings",
        )
        .with_started(Started::NO)])
        .ok();
        assert_eq!(
            json!(result_causes(Some(&fix))),
            json!([
                {"code":"fix_not_verified", "group":"permission", "module":"ck", "started":"no"},
                {"code":"verify_needs_setup", "group":"settings", "module":"subc", "started":"no"}
            ])
        );
    }

    fn applied_result(fix: &StreamFix<'_>, outcome: ModuleFixOutcome) -> ModuleFix {
        ModuleFix {
            module: fix.program.module_id.clone(),
            finding: fix.finding.id().to_string(),
            class: FixClass::Safe,
            decision: ModuleFixDecision::Applied,
            skip_reason: None,
            not_asked: None,
            service_causes: None,
            stopped_for_fix: false,
            result: Some(ModuleFixResult {
                outcome,
                code: None,
                evidence: None,
                part_sentence: None,
            }),
            restart: None,
        }
    }

    #[test]
    fn doctor_stream_fix_finishes_approved_batch_when_reader_closes() {
        let program = fixture();
        for (second_outcome, expected_code) in
            [(ModuleFixOutcome::Fixed, 0), (ModuleFixOutcome::Failed, 1)]
        {
            let mut out = ClosingWriter::new(4);
            let mut applied = Vec::new();
            let code = batch(
                &mut Events::new(&mut out),
                two_selections(&program),
                |_| Confirmation::Approved,
                |fix, updates| {
                    let id = fix.finding.id().as_str();
                    updates
                        .try_send(Progress {
                            sentence: "Checking the repair.".into(),
                            counts: None,
                        })
                        .unwrap();
                    applied.push(id.to_owned());
                    let outcome = if id == "first" {
                        second_outcome
                    } else {
                        ModuleFixOutcome::Fixed
                    };
                    Some(applied_result(fix, outcome))
                },
                |_| panic!("detached fixes do not need a check after"),
            );
            let lines = frames(&out.bytes);
            assert_eq!(lines[2]["outcome"], "approved");
            assert_eq!(lines[3]["type"], "fix_started");
            assert_eq!(lines[3]["key"], "vault/second");
            assert_eq!(out.failed_writes, 1);
            assert_eq!(
                applied,
                ["second", "first"],
                "approved fixes must finish after a stream write fails: {code:?}"
            );
            assert_eq!(code.unwrap(), expected_code);
        }
    }

    #[test]
    fn doctor_stream_fix_stops_when_reader_closes_before_approval_is_written() {
        let program = fixture();
        for lines_left in [1, 2] {
            let mut out = ClosingWriter::new(lines_left);
            let mut prompted = false;
            let err = batch(
                &mut Events::new(&mut out),
                two_selections(&program),
                |_| {
                    prompted = true;
                    Confirmation::Approved
                },
                |_, _| panic!("fixes must not run without a written approval"),
                |_| panic!("aborted fixes do not need a check after"),
            )
            .unwrap_err();
            assert_eq!(prompted, lines_left == 2);
            assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
            let lines = frames(&out.bytes);
            assert_eq!(lines.len(), lines_left);
            assert_eq!(lines[0]["type"], "plan");
            if prompted {
                assert_eq!(lines[1]["type"], "confirm_wait");
            }
        }
    }

    #[test]
    fn doctor_stream_fix_keeps_each_parts_sentence_and_orders_its_steps() {
        let program = fixture();
        let sentence = format!("{}.", "é".repeat(599));
        let mut bytes = Vec::new();
        let code = batch(
            &mut Events::new(&mut bytes),
            two_selections(&program),
            |_| Confirmation::Approved,
            |fix, updates| {
                let id = fix.finding.id().as_str();
                for (sentence, counts) in [("Reading.", None), ("Checking.", Some((3, 5)))] {
                    updates
                        .try_send(Progress {
                            sentence: sentence.into(),
                            counts,
                        })
                        .unwrap();
                }
                let outcome = if id == "first" {
                    ModuleFixOutcome::Failed
                } else {
                    ModuleFixOutcome::Fixed
                };
                let mut row = applied_result(fix, outcome);
                row.result.as_mut().unwrap().part_sentence = Some(sentence.clone());
                Some(row)
            },
            |_| Ok(true),
        )
        .unwrap();
        assert_eq!(code, 1);
        let lines = frames(&bytes);
        assert_eq!(lines.len(), 12);
        for (i, key, outcome) in [(3, "vault/second", "fixed"), (7, "vault/first", "failed")] {
            for frame in &lines[i..i + 4] {
                assert_eq!(frame["key"], key);
            }
            assert_eq!(lines[i]["type"], "fix_started");
            let step = &lines[i + 1];
            assert_eq!(step["type"], "fix_progress");
            assert_eq!(step["sentence"], "Reading.");
            assert!(step.get("done").is_none() && step.get("of").is_none());
            let step = &lines[i + 2];
            assert_eq!(step["type"], "fix_progress");
            assert_eq!(step["sentence"], "Checking.");
            assert_eq!(
                (step["done"].as_u64(), step["of"].as_u64()),
                (Some(3), Some(5))
            );
            let result = &lines[i + 3];
            assert_eq!(result["type"], "fix_result");
            assert_eq!(result["outcome"], outcome);
            assert_eq!(result["part_sentence"], sentence);
            assert_ne!(result["sentence"], sentence);
        }
    }

    #[test]
    fn doctor_stream_fix_finishes_while_a_progress_write_is_blocked() {
        use std::time::Duration;

        struct WaitingWriter {
            frame: Vec<u8>,
            writing: mpsc::Sender<()>,
            repaired: mpsc::Receiver<()>,
        }

        impl Write for WaitingWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.frame.write(bytes)
            }

            fn flush(&mut self) -> io::Result<()> {
                let frame: serde_json::Value = serde_json::from_slice(&self.frame).unwrap();
                self.frame.clear();
                if frame["type"] == "fix_progress" {
                    self.writing.send(()).unwrap();
                    self.repaired
                        .recv_timeout(Duration::from_secs(5))
                        .expect("repair waited for the progress write");
                }
                Ok(())
            }
        }

        let program = fixture();
        let (writing, writer_started) = mpsc::channel();
        let (repair_finished, repaired) = mpsc::channel();
        let mut events = Events::new(WaitingWriter {
            frame: Vec::new(),
            writing,
            repaired,
        });
        let code = batch(
            &mut events,
            two_selections(&program).into_iter().take(1),
            |_| Confirmation::Approved,
            move |fix, updates| {
                updates
                    .try_send(Progress {
                        sentence: "Checking the repair.".into(),
                        counts: None,
                    })
                    .unwrap();
                writer_started.recv_timeout(Duration::from_secs(5)).unwrap();
                repair_finished.send(()).unwrap();
                Some(applied_result(fix, ModuleFixOutcome::Fixed))
            },
            |_| Ok(true),
        )
        .unwrap();
        assert_eq!(code, 0);
    }

    #[test]
    fn doctor_stream_fix_all_skipped_has_no_plan_or_prompt() {
        let mut bytes = Vec::new();
        let mut events = Events::new(&mut bytes);
        let code = batch(
            &mut events,
            [("vault/missing", Err(("gone", "Not present")))],
            |_| panic!("no prompt for an empty selection"),
            |_, _| panic!("no work for an empty selection"),
            |_| panic!("no check after an empty selection"),
        )
        .unwrap();
        let lines = frames(&bytes);
        assert_eq!(code, 2);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["type"], "fix_skipped");
        assert_eq!(lines[0]["reason"], "gone");
        assert_eq!(lines[1]["exit_code"], code);
    }

    #[test]
    fn doctor_stream_fix_confirmation_names_three_targets_and_flags_risk() {
        let program = fixture();
        let id = FindingId::new("risky-reset").unwrap();
        let fix = Fix::risky(&id, false, vec!["Reset the fixture state.".into()], 4_000).unwrap();
        let risky = Finding::new(
            id,
            Severity::Warning,
            "Fixture requires a reset.",
            vec![],
            fix,
        )
        .unwrap();
        let findings = program.check.findings();
        let mut bytes = Vec::new();
        let code = batch(
            &mut Events::new(&mut bytes),
            [("vault/first", &findings[0]), ("vault/risky-reset", &risky), ("vault/second", &findings[1]), ("vault/first", &findings[0])]
                .map(|(key, finding)| (key, Ok(StreamFix { program: &program, finding }))),
            |prompt| {
                assert_eq!(prompt, "Apply CortexKit doctor fixes: vault/first, risky vault/risky-reset, vault/second and 1 more?");
                Confirmation::Declined
            },
            |_, _| panic!("declined fixes must not run"),
            |_| panic!("declined fixes do not need a check after"),
        ).unwrap();
        assert_eq!(code, 2);
        assert_eq!(frames(&bytes)[1]["prompt"], "Apply CortexKit doctor fixes: vault/first, risky vault/risky-reset, vault/second and 1 more?");
    }

    #[test]
    fn doctor_stream_fix_uses_one_confirmation_and_preserves_order_and_exit() {
        let program = fixture();
        for (confirmation, remain, after_ok, expected) in [
            (Confirmation::Declined, true, true, 2),
            (Confirmation::Unavailable, true, true, 2),
            (Confirmation::Cancelled, true, true, 2),
            (Confirmation::Approved, false, true, 1),
            (Confirmation::Approved, true, false, 1),
            (Confirmation::Approved, true, true, 0),
        ] {
            let mut bytes = Vec::new();
            let mut applied = Vec::new();
            let mut prompted = 0;
            let mut checked_after = false;
            let code = batch(
                &mut Events::new(&mut bytes),
                two_selections(&program),
                |prompt| {
                    assert_eq!(
                        prompt,
                        "Apply CortexKit doctor fixes: vault/second, vault/first?"
                    );
                    prompted += 1;
                    confirmation
                },
                |fix, _| {
                    let id = fix.finding.id().to_string();
                    if id == "first" && !remain {
                        return None;
                    }
                    applied.push(id);
                    Some(applied_result(fix, ModuleFixOutcome::Fixed))
                },
                |_| {
                    checked_after = true;
                    Ok(after_ok)
                },
            )
            .unwrap();
            assert_eq!(prompted, 1);
            assert_eq!(code, expected);
            let lines = frames(&bytes);
            assert_eq!(lines[0]["type"], "plan");
            assert_eq!(lines[0]["fixes"][0]["key"], "vault/second");
            assert_eq!(lines[0]["fixes"][1]["key"], "vault/first");
            assert_eq!(lines[1]["type"], "confirm_wait");
            assert_eq!(lines[2]["outcome"], json!(confirmation));
            if confirmation == Confirmation::Approved {
                assert!(checked_after);
                assert_eq!(
                    applied,
                    if remain {
                        vec!["second", "first"]
                    } else {
                        vec!["second"]
                    }
                );
                assert_eq!(lines[3]["type"], "fix_started");
                assert_eq!(lines[4]["outcome"], "fixed");
                assert_eq!(
                    lines[6]["outcome"],
                    if remain { "fixed" } else { "changed" }
                );
            } else {
                assert!(!checked_after);
                assert!(applied.is_empty());
                assert_eq!(lines.len(), 4);
            }
            assert_eq!(lines.last().unwrap()["exit_code"], code);
        }
    }
}
