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

fn render(report: &DoctorReport, running_modules: Option<usize>, verbose: bool) -> Vec<u8> {
    let mut out = Vec::new();
    plain::write_summary(
        &mut out,
        report,
        plain::Options {
            running_modules,
            verbose,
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
fn doctor_plain_degraded_health_names_module_and_detail() {
    let degraded = Finding::new(
        "module.degraded",
        Layer::Module,
        Severity::Warning,
        "Module degraded",
        json!({"detail":"The search index is rebuilding", "consecutive_failures":2}),
    )
    .for_module("search");
    let text =
        String::from_utf8(render(&report(true, vec![degraded], &[]), Some(1), true)).unwrap();
    assert!(
        text.contains("search isn't working normally: The search index is rebuilding.\n"),
        "{text}"
    );
    assert!(!text.contains("consecutive_failures"), "{text}");
}

#[test]
fn doctor_plain_health_detail_uses_first_backtick_quoted_ck_command() {
    let command = "ck auth login --provider anthropic --id oauth:anthropic:work --replace";
    let detail = format!(
        "1 login needs signing in again: `oauth:anthropic:work`. Run `{command}`. Then try `ck health claustrum`."
    );
    let finding = Finding::new(
        "module.degraded",
        Layer::Module,
        Severity::Warning,
        "Module claustrum is degraded",
        json!({"detail": detail}),
    )
    .for_module("claustrum");
    let shown = plain::present(&report(true, vec![], &["claustrum"]), &finding);
    assert_eq!(shown.message, detail);
    assert_eq!(shown.commands, [("Run", command.to_owned())]);
}

#[test]
fn doctor_plain_health_detail_without_quoted_ck_command_keeps_module_status() {
    for detail in [
        "The sign-in needs attention",
        "Check the `work` login",
        "Run `ck-auth login`",
        "Run `ck auth login",
    ] {
        let finding = Finding::new(
            "module.unhealthy",
            Layer::Module,
            Severity::Error,
            "Module claustrum is unhealthy",
            json!({"detail": detail}),
        )
        .for_module("claustrum");
        let shown = plain::present(&report(true, vec![], &["claustrum"]), &finding);
        assert_eq!(
            shown.message,
            format!("Vault reported a health problem: {detail}")
        );
        assert_eq!(
            shown.commands,
            [("Run", "ck module status claustrum".to_owned())]
        );
    }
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
        text.contains("Vault stopped after a failure.\n      Run: ck module stderr claustrum\n"),
        "{text}"
    );
    assert!(
        text.contains("local-checker stopped after a failure.\n"),
        "{text}"
    );
    assert!(
        text.contains("No checks yet: Vault, local-checker\n"),
        "{text}"
    );
}
