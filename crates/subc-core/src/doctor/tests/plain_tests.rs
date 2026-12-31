use super::{
    module, module_checks, Health, LogTailRecord, SupervisorEntry, TailSource, TailStatus,
};
use crate::doctor::{DoctorReport, Finding, Layer, ModuleCheck, ModuleOutcome, Offer, Severity};
use crate::{doctor, setup};
use serde_json::json;

#[path = "../../bin/doctor_cli/plain.rs"]
mod plain;

fn report(daemon_answered: bool, findings: Vec<Finding>, no_checks: &[&str]) -> DoctorReport {
    DoctorReport {
        schema: "ck.doctor.report/v1",
        ok: !findings
            .iter()
            .any(|finding| finding.severity == Severity::Error),
        daemon_answered,
        connection_override: None,
        findings,
        offer: None,
        report: None,
        fix: None,
        modules: Some(
            no_checks
                .iter()
                .map(|id| ModuleCheck {
                    id: (*id).into(),
                    outcome: ModuleOutcome::NoChecks,
                    findings: 0,
                    detail: None,
                    mode: None,
                })
                .collect(),
        ),
        module_names: Default::default(),
    }
}

fn resources() -> Finding {
    Finding::new(
        "daemon.resources",
        Layer::Daemon,
        Severity::Info,
        "CPU sample",
        json!({"cores": 0.17, "memory_bytes": 145_000_000}),
    )
}

pub(super) fn render(
    report: &DoctorReport,
    running_modules: Option<usize>,
    verbose: bool,
) -> Vec<u8> {
    let mut out = Vec::new();
    plain::write_summary(
        &mut out,
        report,
        plain::Options {
            running_modules: running_modules.map(|count| super::RunningModules {
                count,
                unreported: 0,
            }),
            verbose,
            columns: Some(60),
        },
        &"10:24",
    )
    .unwrap();
    plain::write_footer(&mut out).unwrap();
    out
}

fn assert_golden(output: &[u8], expected: &[u8]) {
    assert_eq!(
        output,
        expected,
        "Rendered report:\n{}",
        String::from_utf8_lossy(output)
    );
}

#[test]
fn doctor_plain_healthy_golden() {
    let inventory = Finding::new(
        "install.versions",
        Layer::Install,
        Severity::Info,
        "Versions found",
        json!({"binaries":{"ck":"1.2.3"}}),
    );
    let report = report(true, vec![inventory, resources()], &["catalog", "indexer"]);
    assert_golden(
        &render(&report, Some(6), false),
        include_bytes!("../../../tests/golden/doctor/healthy.txt"),
    );
}

/// The command is `ck`'s own. What the module writes as its command only stands
/// beside it.
#[test]
fn doctor_names_the_command_that_offers_a_step() {
    let mut finding = Finding::new(
        "sandbox.bubblewrap_unavailable",
        Layer::ModuleProgram,
        Severity::Warning,
        "Commands can't be kept within their limits",
        json!([{"kind": "ref", "name": "command", "value": "ck setup operator-prompt"}]),
    )
    .for_module("aft");
    finding.fix = Some(cortexkit_doctor::Fix::none(false));
    let count = |finding: &Finding| {
        let report = report(true, vec![finding.clone()], &[]);
        let text = String::from_utf8(render(&report, None, false)).unwrap();
        text.matches("Run: ck setup operator-prompt").count()
    };
    assert_eq!(count(&finding), 1);
    finding.setup_command = Some("ck setup operator-prompt");
    assert_eq!(count(&finding), 1);
    finding.evidence = json!([]);
    assert_eq!(count(&finding), 1);
    finding.setup_command = None;
    assert_eq!(count(&finding), 0);
}

#[test]
fn doctor_plain_warnings_golden() {
    let id = cortexkit_doctor::FindingId::new("auth.sign_in_needed").unwrap();
    let mut vault = Finding::new(
        id.as_str(),
        Layer::ModuleProgram,
        Severity::Warning,
        "The Anthropic account \"work\" needs signing in again",
        json!({"private":"not for plain output"}),
    )
    .for_module("vault");
    vault.fix = Some(
        cortexkit_doctor::Fix::safe(&id, false, vec!["Sign in again.".into()], 4_000).unwrap(),
    );
    let window_id = "20261128-232029-9f13";
    let open = Finding::new(
        "window.unhealthy_update",
        Layer::Window,
        Severity::Warning,
        "indexer was unhealthy after Updated Indexer at 10:24",
        json!({"window_id": window_id, "title": "Updated Indexer at 10:24", "module": "indexer"}),
    );
    let crash = Finding::new(
        "module_program.crashed",
        Layer::ModuleProgram,
        Severity::Warning,
        "Module check exited unsuccessfully",
        json!({"detail":"exit:1"}),
    )
    .for_module("search");
    let mut report = report(
        true,
        vec![vault, open, crash, resources()],
        &["catalog", "indexer", "ledger", "mail", "sync", "viewer"],
    );
    report.offer = Some(Offer {
        window_id: window_id.into(),
        command: "ck upgrade --undo".into(),
    });
    assert_golden(
        &render(&report, Some(23), false),
        include_bytes!("../../../tests/golden/doctor/warnings.txt"),
    );
}

#[test]
fn doctor_plain_daemon_down_golden() {
    let report = report(
        false,
        vec![
            Finding::new(
                "daemon.not_running",
                Layer::Daemon,
                Severity::Error,
                "Daemon stopped",
                json!({}),
            ),
            Finding::new(
                "module.daemon_unavailable",
                Layer::Module,
                Severity::Info,
                "Module state unavailable",
                json!({"tails":[{"entries":[{"text":"a private log line"}]}]}),
            ),
        ],
        &["indexer"],
    );
    assert_golden(
        &render(&report, None, false),
        include_bytes!("../../../tests/golden/doctor/daemon-down.txt"),
    );
}

#[test]
fn doctor_plain_health_without_summary_shows_the_fixed_line_and_keeps_detail_for_verbose() {
    let degraded = Finding::new(
        "module.degraded",
        Layer::Module,
        Severity::Warning,
        "Module degraded",
        json!({"health":"degraded", "detail":"rebuild queue {\"depth\":3}", "consecutive_failures":2}),
    )
    .for_module("search");
    let report = report(true, vec![degraded], &[]);
    let text = String::from_utf8(render(&report, Some(1), false)).unwrap();
    assert!(
        text.contains("  ! search: Working, with a problem.\n      Run: ck module status search\n"),
        "{text}"
    );
    assert!(!text.contains("rebuild queue"), "{text}");
    assert!(!text.contains("consecutive_failures"), "{text}");

    // --verbose is the operator path: the module's detail appears there.
    let verbose = String::from_utf8(render(&report, Some(1), true)).unwrap();
    assert!(
        verbose.contains("search: Working, with a problem.\n      Run: ck module status search\n      Details: rebuild queue {\"depth\":3}\n"),
        "{verbose}"
    );
}

#[test]
fn doctor_plain_health_says_the_cause_when_the_module_sends_no_line() {
    let cause = |module: &str, code: &str| {
        serde_json::from_value::<cortexkit_causes::Cause>(json!({
            "code": code, "group": "connection", "module": module, "values": {"for": 3_600_000}
        }))
        .unwrap()
    };
    let mut finding = Finding::new(
        "module.degraded",
        Layer::Module,
        Severity::Warning,
        "Module degraded",
        json!({"health":"degraded", "detail":"consumer gone"}),
    )
    .for_module("plexus");
    finding.causes = Some(
        cortexkit_causes::Causes::new(vec![
            cause("ck", "module_degraded"),
            cause("plexus", "hub_unreachable"),
        ])
        .unwrap(),
    );
    let text = String::from_utf8(render(
        &report(true, vec![finding.clone()], &[]),
        Some(1),
        false,
    ))
    .unwrap();
    assert!(
        text.contains("  ! Service Connections: Notices from GitHub haven’t been able to reach this computer for 1 hour. They come later.")
            && text.contains("\n      Run: ck module status plexus\n"),
        "{text}"
    );

    // The module's own line wins.
    finding.evidence["summary"] = json!("GitHub is quiet.");
    let text =
        String::from_utf8(render(&report(true, vec![finding], &[]), Some(1), false)).unwrap();
    assert!(
        text.contains("Service Connections: GitHub is quiet."),
        "{text}"
    );
}

#[test]
fn doctor_plain_health_fixed_lines_follow_status() {
    for (id, health, line) in [
        ("module.degraded", "degraded", "Working, with a problem"),
        ("module.unhealthy", "failing", "Not working"),
        ("module.unhealthy", "unresponsive", "Not responding"),
        ("module.unhealthy", "unknown", "No health report"),
        ("module.unhealthy", "a-future-status", "No health report"),
    ] {
        let finding = Finding::new(
            id,
            Layer::Module,
            Severity::Error,
            "unhealthy",
            json!({"health": health}),
        )
        .for_module("claustrum");
        let shown = plain::present(&report(true, vec![], &[]), &finding);
        assert_eq!(
            shown.message,
            format!("Credential Vault: {line}"),
            "{health}"
        );
        let verb = if id == "module.degraded" {
            "status"
        } else {
            "restart"
        };
        assert_eq!(
            shown.commands,
            [("Run", format!("ck module {verb} claustrum"))]
        );
    }
}

#[test]
fn doctor_plain_health_summary_replaces_detail_and_supplies_its_command() {
    let command = "ck auth login --provider anthropic";
    let summary = format!("One login needs signing in again. Run `{command}`.");
    let finding = Finding::new(
        "module.degraded",
        Layer::Module,
        Severity::Warning,
        "Module claustrum is degraded",
        json!({"health":"degraded", "detail": "oauth:anthropic:work expired; retry 3", "summary": summary}),
    )
    .for_module("claustrum");
    let shown = plain::present(&report(true, vec![], &["claustrum"]), &finding);
    assert_eq!(shown.message, format!("Credential Vault: {summary}"));
    assert_eq!(shown.commands, [("Run", command.to_owned())]);

    // A summary without a command keeps the status command.
    let finding = Finding::new(
        "module.unhealthy",
        Layer::Module,
        Severity::Error,
        "Module claustrum is unhealthy",
        json!({"health":"failing", "detail": "Run `ck auth login`", "summary": "The vault is locked"}),
    )
    .for_module("claustrum");
    let shown = plain::present(&report(true, vec![], &["claustrum"]), &finding);
    assert_eq!(shown.message, "Credential Vault: The vault is locked");
    assert_eq!(
        shown.commands,
        [("Run", "ck module status claustrum".to_owned())]
    );
}

#[test]
fn doctor_plain_health_emits_up_to_three_distinct_commands_in_order() {
    let finding = Finding::new(
        "module.degraded", Layer::Module, Severity::Warning, "degraded",
        json!({"health":"degraded", "summary":"Run `ck auth login first --replace`; `not ck`; `ck auth login first --replace`; `ck auth login second --replace`; `ck auth login third --replace`; `ck auth login fourth --replace`."}),
    ).for_module("claustrum");
    let shown = plain::present(&report(true, vec![], &[]), &finding);
    assert_eq!(
        shown.commands,
        [
            ("Run", "ck auth login first --replace".to_owned()),
            ("Run", "ck auth login second --replace".to_owned()),
            ("Run", "ck auth login third --replace".to_owned()),
        ]
    );
}

#[test]
fn doctor_plain_module_program_emits_local_command_evidence_in_numeric_order() {
    use cortexkit_doctor::{Evidence, EvidenceValue, FindingId, Fix};
    let reference =
        |name, value: &str| Evidence::new(name, EvidenceValue::Ref(value.into())).unwrap();
    let evidence = vec![
        reference("command_10", "ck auth login ten"),
        reference("command_2", "ck auth login two"),
        reference("command_1", "ck auth login one"),
        reference("command", "ck auth login main"),
        reference("command_3", "command#12345678"),
        reference("command_4", "echo unsafe"),
        reference("command_0", "ck ignored zero"),
        reference("command_extra", "ck ignored name"),
        Evidence::new("command_5", EvidenceValue::Code("not_a_command".into())).unwrap(),
    ];
    let id = FindingId::new("auth.sign_in_needed").unwrap();
    let mut finding = Finding::new(
        id.as_str(),
        Layer::ModuleProgram,
        Severity::Warning,
        "Sign in",
        evidence,
    )
    .for_module("claustrum");
    finding.fix = Some(Fix::safe(&id, false, vec!["Sign in again.".into()], 4_000).unwrap());
    let shown = plain::present(&report(true, vec![], &[]), &finding);
    let expected = [
        ("Run", "ck doctor --fix".to_owned()),
        ("Run", "ck auth login main".to_owned()),
        ("Run", "ck auth login one".to_owned()),
        ("Run", "ck auth login two".to_owned()),
        ("Run", "ck auth login ten".to_owned()),
    ];
    assert_eq!(shown.commands, expected);
    finding.fix = None;
    let shown = plain::present(&report(true, vec![], &[]), &finding);
    assert_eq!(shown.commands, expected[1..]);
}

#[test]
fn doctor_plain_prefers_the_catalog_name_over_the_built_in_one() {
    let finding = Finding::new(
        "module.failed",
        Layer::Module,
        Severity::Error,
        "Check failed",
        json!({}),
    )
    .for_module("claustrum");
    let mut report = report(true, vec![finding], &["claustrum", "sample"]);
    report.module_names = [
        ("claustrum".to_owned(), "Example Vault".to_owned()),
        ("sample".to_owned(), "Sample Reader".to_owned()),
    ]
    .into();
    let text = String::from_utf8(render(&report, None, false)).unwrap();
    assert!(
        text.contains(
            "Example Vault stopped after a failure.\n      Run: ck module stderr claustrum\n"
        ),
        "{text}"
    );
    assert!(
        text.contains("No checks yet: Example Vault, Sample Reader\n"),
        "{text}"
    );
    // Without catalog names, the built-in name and then the id stand in.
    assert_eq!(plain::module_name("claustrum"), "Credential Vault");
    assert_eq!(plain::module_name("sample"), "sample");
}

#[test]
fn doctor_plain_uses_display_names_but_commands_and_unnamed_modules_keep_ids() {
    let findings = ["claustrum", "local-checker"]
        .into_iter()
        .map(|id| {
            Finding::new(
                "module.failed",
                Layer::Module,
                Severity::Error,
                "Check failed",
                json!({}),
            )
            .for_module(id)
        })
        .collect();
    let text = String::from_utf8(render(
        &report(true, findings, &["claustrum", "local-checker"]),
        None,
        false,
    ))
    .unwrap();
    assert!(
        text.contains(
            "Credential Vault stopped after a failure.\n      Run: ck module stderr claustrum\n"
        ),
        "{text}"
    );
    assert!(
        text.contains("local-checker stopped after a failure.\n"),
        "{text}"
    );
    assert!(
        text.contains("No checks yet: Credential Vault, local-checker\n"),
        "{text}"
    );
}

#[test]
fn doctor_plain_spawn_failure_names_the_setup_repair_command() {
    let failed = |module: &str| {
        Finding::new(
            "module_program.spawn_failed",
            Layer::ModuleProgram,
            Severity::Error,
            "The module check could not launch",
            json!({"detail":"not_found"}),
        )
        .for_module(module)
    };
    let rendered = String::from_utf8(render(
        &report(
            true,
            vec![failed("thalamus-harness"), failed("not-installed-by-setup")],
            &[],
        ),
        Some(23),
        false,
    ))
    .unwrap();
    assert!(rendered.contains("ck setup thalamus"), "{rendered}");
    assert!(
        !rendered.contains("ck setup thalamus-harness"),
        "{rendered}"
    );
    assert!(rendered.contains("ck upgrade"), "{rendered}");
}

#[test]
fn doctor_plain_puts_back_local_mcp_programs_with_the_setup_command_of_their_part() {
    let damaged = |id: &str| {
        Finding::new(
            id,
            Layer::Install,
            Severity::Error,
            "The installed program is damaged",
            json!({"binary": "ck-sandbox-launch", "path": "/bin", "component": "plexus"}),
        )
    };
    let failed = Finding::new(
        "module_program.spawn_failed",
        Layer::ModuleProgram,
        Severity::Error,
        "The module check could not launch",
        json!({"detail": "not_found"}),
    )
    .for_module("mcp-stdio-adapter");
    for finding in [
        damaged("install.binary_missing"),
        damaged("install.binary_changed"),
        failed,
    ] {
        let id = finding.id.clone();
        let rendered =
            String::from_utf8(render(&report(true, vec![finding], &[]), Some(1), false)).unwrap();
        assert!(
            rendered.contains("Run: ck setup plexus"),
            "{id}: {rendered}"
        );
    }
}

#[test]
fn doctor_plain_sends_a_missing_ck_to_the_installer_and_not_to_setup() {
    let missing = Finding::new(
        "install.binary_missing",
        Layer::Install,
        Severity::Error,
        "missing ck",
        json!({"binary": "ck"}),
    );
    let output =
        String::from_utf8(render(&report(true, vec![missing], &[]), Some(1), false)).unwrap();
    let command = subc_core::setup::text::INSTALL_COMMAND;
    assert!(
        output.contains(&format!(
            "The ck command isn't installed on this computer.\n      Run: {command}"
        )),
        "{output}"
    );
    assert!(!output.contains("ck setup"), "{output}");
}

#[test]
fn doctor_plain_unrecognized_module_says_what_to_do_for_each_reader() {
    let row = |summary: &str, remedy: Option<&str>| {
        Finding::new(
            "module.not_recognized",
            Layer::Module,
            Severity::Warning,
            summary,
            json!({"remedy": remedy, "program_sha256": "ab".repeat(32)}),
        )
        .for_module("insula")
    };
    let report = report(
        true,
        vec![
            row("The JSON sentence", Some("ck setup insula")),
            row(
                "Usage Limits runs a build without a matching placement record. Write one with scripts/fleet/write-dev-origin-record.sh before the next start.",
                None,
            ),
        ],
        &[],
    );
    let output = String::from_utf8(render(&report, None, true)).unwrap();
    assert!(
        output.contains(
            "  ! Usage Limits isn't running the version that CortexKit installed. Some of its functions may be refused.\n      Run: ck setup insula\n      Module: insula\n  ! Usage Limits runs a build without a matching placement record. Write one with scripts/fleet/write-dev-origin-record.sh before the next start.\n      Module: insula\n\n"
        ),
        "{output}"
    );
    assert!(!output.contains("abab"), "{output}");
}

#[test]
fn doctor_plain_account_deletion_leads_attention_with_copyable_command() {
    let ms = 1_800_172_800_000_u64;
    let deletion = crate::doctor::account_checks::finding(ms).unwrap();
    let other = Finding::new(
        "install.binary_missing",
        Layer::Install,
        Severity::Error,
        "missing ck-subc",
        serde_json::json!({"binary": "ck-subc"}),
    );
    let mut findings = vec![other, deletion];
    Finding::sort(&mut findings);
    let report = report(true, findings, &[]);
    let text = String::from_utf8(render(&report, Some(3), false)).unwrap();

    let when = chrono::DateTime::from_timestamp_millis(ms as i64)
        .unwrap()
        .with_timezone(&chrono::Local)
        .format("%A, %-d %B, %H:%M")
        .to_string();
    let expected_first = format!(
        "2 things need attention\n  ! Your CortexKit account will be deleted, not before {when}.\n      To keep it: ck account delete --cancel\n"
    );
    assert!(
        text.contains(&expected_first),
        "expected first attention block {expected_first:?} in:\n{text}"
    );
    assert!(!text.contains("--cancel."), "period after command: {text}");
    assert!(!text.contains('`'), "backticks in plain output: {text}");
    let first_bang = text.find("  ! ").unwrap();
    let first_cancel = text.find("To keep it: ck account delete --cancel").unwrap();
    assert!(first_bang < first_cancel);
}

#[test]
fn doctor_plain_macos_too_old_says_how_to_go_on_and_names_no_command() {
    let old = crate::setup::macos_version::with("14.7", crate::setup::macos_too_old).unwrap();
    let finding = Finding::new(
        "install.macos_too_old",
        Layer::Install,
        Severity::Warning,
        old.fact(),
        old.evidence(),
    );
    let report = report(true, vec![finding], &[]);
    let text = String::from_utf8(render(&report, Some(1), false)).unwrap();
    assert!(
        text.contains("1 thing needs attention\n  ! CortexKit needs macOS 15 or newer. This Mac has macOS 14.7.\n      Update macOS in System Settings, General, Software Update.\n\nFine\n"),
        "{text}"
    );
}

#[test]
fn doctor_plain_inspected_network_shows_its_hint_and_keeps_the_reason_for_verbose() {
    let finding = |severity| {
        Finding::new(
            "network.inspected",
            Layer::Service,
            severity,
            "A program inspects encrypted connections.",
            json!({"hint": "What it means.", "reason": "invalid peer certificate: UnknownIssuer"}),
        )
    };
    for (severity, shown) in [
        (
            Severity::Warning,
            "1 thing needs attention\n  ! A program inspects encrypted connections.\n      What it means.\n\nFine\n",
        ),
        (
            Severity::Info,
            "\n  A program inspects encrypted connections.\n      What it means.\n",
        ),
    ] {
        let report = report(true, vec![finding(severity)], &[]);
        let text = String::from_utf8(render(&report, Some(1), false)).unwrap();
        assert!(text.contains(shown), "{text}");
        assert_eq!(text.contains("needs attention"), severity == Severity::Warning, "{text}");
        assert!(!text.contains("UnknownIssuer"), "{text}");

        let text = String::from_utf8(render(&report, Some(1), true)).unwrap();
        assert!(
            text.contains("      Details: invalid peer certificate: UnknownIssuer\n"),
            "{text}"
        );
    }
}

const STOP_VAULT: &str = "ck module stop claustrum";
const MOVE_STORE: &str = "mv /data/claustrum/secrets.db /data/claustrum/secrets.db.damaged";

fn with_module_text(severity: Severity, detail: &str) -> Finding {
    let mut finding = Finding::new(
        "store.damaged",
        Layer::ModuleProgram,
        severity,
        "The database is damaged",
        json!([]),
    )
    .for_module("claustrum");
    finding.detail = Some(detail.into());
    finding.commands = vec![STOP_VAULT.into(), MOVE_STORE.into()];
    finding
}

fn shown(finding: &Finding, verbose: bool) -> String {
    let report = report(true, vec![finding.clone()], &[]);
    String::from_utf8(render(&report, None, verbose)).unwrap()
}

#[test]
fn doctor_plain_error_shows_the_modules_detail_and_commands_without_verbose() {
    let finding = with_module_text(Severity::Error, "It can't be read.\nStart with a new one.");
    let expected = format!(
        "  ! The database is damaged.\n        It can't be read.\n        Start with a new one.\n      Credential Vault suggests:\n        {STOP_VAULT}\n        {MOVE_STORE}\n\nFine\n"
    );
    for verbose in [false, true] {
        let text = shown(&finding, verbose);
        assert!(text.contains(&expected), "{text}");
    }
}

#[test]
fn doctor_plain_milder_finding_shows_the_modules_detail_and_commands_only_with_verbose() {
    for severity in [Severity::Warning, Severity::Info] {
        let finding = with_module_text(severity, "It can't be read.");
        let module_text = ["It can't be read.", "suggests:", STOP_VAULT, MOVE_STORE];
        let text = shown(&finding, false);
        for part in module_text {
            assert!(!text.contains(part), "{part}: {text}");
        }
        let text = shown(&finding, true);
        for part in module_text {
            assert!(text.contains(part), "{part}: {text}");
        }
    }
}

/// `render` gives the text a width of 60 columns.
#[test]
fn doctor_plain_indents_every_piece_of_a_modules_detail() {
    let long = "word ".repeat(40);
    let unbroken = "x".repeat(130);
    let detail =
        format!("{long}\n{unbroken}\n\n  ! Everything is broken.\nRun: ck module kill\nFine");
    let text = shown(&with_module_text(Severity::Error, &detail), false);
    let (_, rest) = text.split_once("The database is damaged.\n").unwrap();
    let (block, _) = rest.split_once("      Credential Vault suggests:").unwrap();
    let lines: Vec<_> = block.lines().collect();
    assert!(lines.len() > 10, "{text}");
    for line in &lines {
        assert!(line.starts_with("        "), "{line:?} in:\n{text}");
        assert!(line.len() <= 60, "{line:?} in:\n{text}");
    }
    let letters = |text: &str| text.split_whitespace().collect::<String>();
    assert_eq!(letters(block), letters(&detail));
    // `ck`'s own next step has a smaller indent than the module's imitation.
    assert!(block.contains("\n        Run: ck module kill\n"), "{text}");
}

#[test]
fn doctor_plain_names_a_command_once_when_it_is_also_the_next_step() {
    let mut finding = with_module_text(Severity::Error, "It can't be read.");
    finding.evidence = json!([{"kind": "ref", "name": "command", "value": STOP_VAULT}]);
    let text = shown(&finding, false);
    assert_eq!(text.matches(STOP_VAULT).count(), 1, "{text}");
    assert!(
        text.contains(&format!("      Run: {STOP_VAULT}\n")),
        "{text}"
    );
    assert!(
        text.contains(&format!("suggests:\n        {MOVE_STORE}\n")),
        "{text}"
    );

    finding.commands.truncate(1);
    finding.evidence = json!([]);
    finding.setup_command = Some(STOP_VAULT);
    let text = shown(&finding, false);
    assert_eq!(text.matches(STOP_VAULT).count(), 1, "{text}");
    assert!(!text.contains("suggests:"), "{text}");
}

#[test]
fn doctor_plain_says_how_many_modules_have_not_reported_their_health() {
    let line =
        |count, unreported| plain::running_summary(super::RunningModules { count, unreported });
    assert_eq!(line(24, 0), "24 modules running");
    assert_eq!(
        line(24, 1),
        "24 modules running, 1 without a health report yet"
    );
    assert_eq!(
        line(24, 9),
        "24 modules running, 9 without a health report yet"
    );
}

#[test]
fn doctor_plain_never_sends_the_person_to_ck_doctor_itself() {
    let failing = |summary: &str| {
        let finding = Finding::new(
            "module.unhealthy",
            Layer::Module,
            Severity::Error,
            "Module plexus is unhealthy",
            json!({"health": "failing", "summary": summary}),
        )
        .for_module("plexus");
        String::from_utf8(render(&report(true, vec![finding], &[]), Some(1), false)).unwrap()
    };
    let text = failing("Its database is damaged. Run `ck doctor`.");
    assert!(
        text.contains("  ! Service Connections: Its database is damaged.\n\nFine"),
        "{text}"
    );
    let text = failing("It can't share now. If this continues, run `ck doctor`");
    assert!(
        text.contains("  ! Service Connections: It can't share now.\n\nFine"),
        "{text}"
    );
    let text = failing("Its database is damaged. Run `ck setup plexus`.");
    assert!(text.contains("      Run: ck setup plexus\n"), "{text}");
}

const NOW_MS: u64 = 1_797_955_200_000;

/// The message bus in `state`, not ready for that many minutes if it is so.
fn message_bus(state: &str, not_ready_minutes: Option<u64>) -> SupervisorEntry {
    let mut bus = module("ckbus", state);
    bus.live = state == "running";
    bus.observed = not_ready_minutes.map(|minutes| {
        serde_json::from_value(json!({
            "state": "unhealthy", "reason": "not_ready",
            // The service watches for two minutes before it says so.
            "since_ms": NOW_MS - (minutes - 2) * 60_000,
            "detail": format!("not ready for {minutes} minutes; 0 calls refused"),
            "counts": subc_control::ObservedReplyCounts::default(),
        }))
        .unwrap()
    });
    bus
}

/// What `ck doctor` says about one module, in the short and the verbose view.
fn said_about(module: &SupervisorEntry) -> (Vec<Finding>, String, String) {
    let id = module.module_id.as_str();
    let tail = LogTailRecord::empty(id, TailSource::StderrTail, TailStatus::Captured);
    let findings = module_checks::classify(module, None, None, &tail, NOW_MS);
    let report = report(true, findings.clone(), &[]);
    let [short, verbose] =
        [false, true].map(|verbose| String::from_utf8(render(&report, Some(1), verbose)).unwrap());
    (findings, short, verbose)
}

#[test]
fn doctor_plain_a_part_that_is_stuck_needs_a_restart_of_everything() {
    let mut no_process = message_bus("running", Some(15));
    no_process.live = false;
    no_process.resources = Some(
        serde_json::from_value(json!({"status": "unavailable", "reason": "not_running"})).unwrap(),
    );
    for stuck in [
        message_bus("draining", Some(15)),
        message_bus("restarting", Some(15)),
        no_process,
    ] {
        let (_, short, verbose) = said_about(&stuck);
        assert!(
            short.contains("  ! Message Bus: not ready for 15 minutes.\n      Start CortexKit again. Your Fonsos pause for about a minute.\n      Run: ck stack restart\n"),
            "{short}"
        );
        for unwanted in ["ckbus", "ck module status", "calls refused"] {
            assert!(!short.contains(unwanted), "{unwanted}: {short}");
        }
        assert!(verbose.contains("Module: ckbus\n"), "{verbose}");
    }
    // Nothing has watched it, but its old process ended long ago.
    let mut gone = message_bus("restarting", None);
    gone.last_exit_ms = Some(NOW_MS - 15 * 60_000);
    let (_, short, _) = said_about(&gone);
    assert!(
        short.contains("  ! Message Bus is off and doesn't start again by itself.\n"),
        "{short}"
    );
    assert!(short.contains("Run: ck stack restart\n"), "{short}");
}

#[test]
fn doctor_plain_a_part_that_may_still_come_back_needs_no_restart_of_everything() {
    let mut long_stop = message_bus("draining", Some(15));
    long_stop.drain_timeout_ms = Some(3_600_000);
    let mut works_on = message_bus("draining", Some(15));
    works_on.accepting_drain = Some(true);
    let mut just_ended = message_bus("restarting", None);
    just_ended.last_exit_ms = Some(NOW_MS - 5_000);
    for part in [
        message_bus("draining", None),
        long_stop,
        works_on,
        just_ended,
        message_bus("running", Some(15)),
    ] {
        let (_, short, _) = said_about(&part);
        assert!(!short.contains("ck stack restart"), "{short}");
        assert!(!short.contains("ck module status"), "{short}");
    }
}

/// Commands name the id, because they need it. Sentences don't.
#[test]
fn doctor_plain_names_a_part_as_the_person_knows_it() {
    let mut modules: Vec<_> = [
        "failed",
        "unresponsive",
        "starting",
        "restarting",
        "draining",
        "a-future-state",
    ]
    .into_iter()
    .flat_map(|state| [message_bus(state, None), message_bus(state, Some(3))])
    .collect();
    let mut not_live = message_bus("running", None);
    not_live.live = false;
    let mut stopped = message_bus("stopped", None);
    (stopped.enabled, stopped.configured_enabled) = (false, Some(true));
    let mut refused = message_bus("failed", None);
    refused.admission_refused = Some("a_reason".into());
    let mut failing = message_bus("running", None);
    (failing.health, failing.last_probe_ms) = (Health::Failing, Some(1));
    modules.extend([not_live, stopped, refused, failing]);
    for module in modules {
        let (findings, short, _) = said_about(&module);
        assert!(!findings.is_empty(), "{module:?}");
        for finding in findings {
            assert_eq!(finding.owner, "ckbus");
            assert!(
                finding.summary.contains("Message Bus"),
                "{}",
                finding.summary
            );
            assert!(!finding.summary.contains("ckbus"), "{}", finding.summary);
        }
        for line in short
            .lines()
            .filter(|line| !line.contains("Run: ck module "))
        {
            assert!(!line.contains("ckbus"), "{short}");
        }
    }
}
