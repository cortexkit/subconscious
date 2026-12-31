use cortexkit_doctor::{FindingId, Fix};
use cortexkit_test_support::ScratchDir;

use super::super::{from, tests::diagnostic, vector_support::Suite};
use super::*;

const START: (&str, u64, &str) = (
    "0123456789abcdef0123456789abcdef",
    1_784_000_000_000,
    "Example computer",
);

pub(in super::super) fn observation(id: &str, severity: Severity, message: &str) -> Finding {
    Finding::sample_observation(
        id,
        Layer::ModuleProgram,
        severity,
        "vault",
        message,
        json!([{"name":"attempts","kind":"count","value":3}]),
    )
}

fn plan(id: &str, risky: bool, severity: Severity, message: &str) -> Finding {
    let mut finding = observation(id, severity, message);
    let id = FindingId::new(id).unwrap();
    let class = if risky { Fix::risky } else { Fix::safe };
    finding.fix = Some(class(&id, risky, vec!["Reset the fixture state.".into()], 4_000).unwrap());
    finding
}

struct Module<'a>(&'a str, ModuleOutcome, Vec<Finding>);

fn fixture_progress<W: Write>(
    check: &mut Check<'_, W>,
    report: &DoctorReport,
    modules: Vec<Module<'_>>,
) -> io::Result<i32> {
    let mut ids: Vec<_> = modules.iter().map(|module| module.0.to_owned()).collect();
    ids.sort_unstable();
    check.progress(CheckProgress::Configured(&ids))?;
    // The fixture completes its helpers in their admission order. The stack
    // report is available before results are passed to the presenter.
    for Module(id, _, _) in &modules {
        check.progress(CheckProgress::ModuleStarted(id))?;
    }
    check.progress(CheckProgress::Stack(
        report,
        report.daemon_answered.then_some(RunningModules {
            count: modules.len(),
            unreported: 0,
        }),
    ))?;
    for Module(id, outcome, findings) in modules {
        let row = ModuleCheck {
            id: id.into(),
            outcome,
            findings: findings.len(),
            detail: None,
            mode: None,
        };
        check.progress(CheckProgress::ModuleFinished(row, findings))?;
    }
    check.finish()
}

pub(in super::super) fn after(
    events: &mut Events<impl Write>,
    findings: Vec<Finding>,
) -> io::Result<bool> {
    let mut report = diagnostic(0).document;
    report.daemon_answered = true;
    let outcome = if findings.is_empty() {
        ModuleOutcome::Clean
    } else {
        ModuleOutcome::Findings
    };
    fixture_progress(
        &mut Check::new(events, None, false, true),
        &report,
        vec![Module("vault", outcome, findings)],
    )
    .map(|code| code == 0)
}

fn sample(
    suite: &mut Suite,
    name: &str,
    explains: Option<&str>,
    expects: i32,
    stack: Vec<Finding>,
    modules: Vec<Module<'_>>,
) {
    let mut report = diagnostic(expects as u8).document;
    report.daemon_answered = !stack.iter().any(|f| f.id == "daemon.unreachable");
    report.findings = stack;
    let mut bytes = Vec::new();
    let mut events = Events::new(&mut bytes);
    let mut check = Check::new(&mut events, explains, name == "findings", false);
    check.sample_start = Some(START);
    let code = fixture_progress(&mut check, &report, modules).unwrap();
    assert_eq!(code, expects, "{name}");
    suite.stream(name, bytes, vec![], code);
}

#[test]
fn doctor_stream_vectors_check() {
    use ModuleOutcome as M;
    use Severity as S;

    let mut suite = Suite::new("check");
    sample(
        &mut suite,
        "healthy",
        None,
        0,
        vec![],
        vec![Module("vault", M::Clean, vec![])],
    );
    sample(
        &mut suite,
        "findings",
        None,
        1,
        vec![
            Finding::sample_observation(
                "disk.low_space",
                Layer::Disk,
                S::Warning,
                "ck",
                "Disk space is low",
                json!({"free_bytes":1000,"total_bytes":1000000}),
            ),
            Finding::sample_observation(
                "install.versions",
                Layer::Install,
                S::Info,
                "ck",
                "CortexKit binaries are installed",
                json!({"binaries":{"ck":"1.0.0"}}),
            ),
            Finding::sample_observation(
                "account.password_missing",
                Layer::Service,
                S::Info,
                "ck",
                "This computer can't ask \"Verify it's you\" yet, so it can't approve changes.",
                json!({"state":"password_missing", "reason":null, "command":"sudo passwd ada"}),
            ),
            Finding::sample_observation(
                "service.operator_prompt",
                Layer::Service,
                S::Info,
                "ck",
                "This computer can't ask \"Verify it's you\" yet, so it can't approve changes.",
                json!({"state":"setup_required", "reason":"rule_missing", "command":"ck setup operator-prompt"}),
            ),
        ],
        vec![
            Module("crashed", M::Crashed, vec![]),
            Module("interrupted", M::Interrupted, vec![]),
            Module("timeout", M::TimedOut, vec![]),
            Module(
                "vault",
                M::Findings,
                vec![
                    plan(
                        "index.stale",
                        false,
                        S::Warning,
                        "The index needs a refresh",
                    ),
                    plan("cache.bad", true, S::Error, "The cache could not be read"),
                    plan("backup.ready", false, S::Info, "The last backup is ready"),
                ],
            ),
        ],
    );
    sample(
        &mut suite,
        "no-checks",
        None,
        0,
        vec![],
        vec![Module("example", M::NoChecks, vec![])],
    );
    sample(
        &mut suite,
        "daemon-down",
        None,
        1,
        vec![Finding::sample_observation(
            "daemon.unreachable",
            Layer::Daemon,
            S::Error,
            "ck",
            "The daemon did not answer",
            json!({}),
        )],
        vec![Module(
            "vault",
            M::Findings,
            vec![observation(
                "backup.ready",
                S::Info,
                "The local backup is ready",
            )],
        )],
    );

    let scratch = ScratchDir::new("doctor-check-samples");
    let from_file = scratch.path().join("from.json");
    std::fs::write(&from_file, br#"{"schema":"ck.doctor.from/v1","module":"vault","code":"cache.read","at_ms":1784000000000,"message":"A failed application request"}"#).unwrap();
    let failure = from::read(&from_file).unwrap();
    sample(
        &mut suite,
        "explains-from",
        Some(&failure.module),
        1,
        vec![],
        vec![
            Module(
                "vault",
                M::Findings,
                vec![observation(
                    "cache.bad",
                    S::Error,
                    "The cache could not be read",
                )],
            ),
            Module("example", M::Clean, vec![]),
        ],
    );
    sample(
        &mut suite,
        "repeated-key",
        None,
        0,
        vec![],
        vec![Module(
            "vault",
            M::Findings,
            vec![
                plan(
                    "cache.bad",
                    false,
                    S::Warning,
                    "The first cache could not be read",
                ),
                plan(
                    "cache.bad",
                    false,
                    S::Warning,
                    "The second cache could not be read",
                ),
            ],
        )],
    );

    let mut damaged = observation("store.damaged", S::Error, "The store is damaged");
    damaged.detail = Some(
        "The store can't be read, so nothing in it can be used.\nIf you have no backup, move it aside. The vault then starts with an empty one."
            .into(),
    );
    damaged.commands = [
        "ck module stop vault",
        "mv ~/.local/share/cortexkit/vault/store.db ~/.local/share/cortexkit/vault/store.db.damaged",
        "ck module start vault",
    ]
    .map(String::from)
    .to_vec();
    sample(
        &mut suite,
        "module-advice",
        None,
        1,
        vec![],
        vec![Module("vault", M::Findings, vec![damaged])],
    );

    std::fs::write(&from_file, b"{}").unwrap();
    let Err(message) = from::read(&from_file) else {
        panic!("invalid fixture was accepted")
    };
    let mut refusal = Vec::new();
    Events::new(&mut refusal)
        .refuse(Some(Mode::Check), "from_refused", message)
        .unwrap();
    suite.stream("refusal", refusal, vec![], 2);
    suite.finish(&["reader.exit", "reader.stdout.jsonl"]);
}
