use subc_presence::Outcome;

use super::super::super::{
    stream::vectors as check,
    tests::diagnostic,
    vector_support::{confirmation, Suite},
};
use super::*;

#[test]
fn doctor_stream_vectors_fix() {
    let program = fixture();
    let mut run = ProgramRun {
        run: diagnostic(0),
        checked: vec![program],
    };
    for finding in run.checked[0].check.findings() {
        let mut row = check::observation(
            finding.id().as_str(),
            doctor::Severity::Warning,
            "The fixture state needs repair.",
        );
        row.fix = Some(finding.fix().clone());
        run.run.document.findings.push(row);
    }
    let digest = |id: &str| {
        run.stream_fix("vault", id)
            .unwrap()
            .finding
            .fix()
            .plan()
            .unwrap()
            .digest()
            .to_string()
    };
    let first = digest("first");
    let second = digest("second");
    let changed = format!("sha256:{}", "0".repeat(64));
    let mut suite = Suite::new("fix");
    for (name, selections, prompt, expected, applied_count, remaining) in [
        (
            "approved",
            vec![("vault/first", &first), ("vault/second", &second)],
            Some(Outcome::Approved),
            1,
            2,
            Some("second"),
        ),
        (
            "declined",
            vec![("vault/first", &first)],
            Some(Outcome::Declined),
            2,
            0,
            None,
        ),
        ("cancelled", vec![("vault/first", &first)], None, 2, 0, None),
        (
            "part-progress",
            vec![("vault/first", &first)],
            Some(Outcome::Approved),
            0,
            1,
            None,
        ),
        (
            "changed-plan",
            vec![("vault/first", &changed), ("vault/second", &second)],
            Some(Outcome::Approved),
            0,
            1,
            Some("first"),
        ),
        (
            "all-skipped",
            vec![("vault/missing", &first), ("vault/first", &changed)],
            None,
            2,
            0,
            None,
        ),
    ] {
        let mut bytes = Vec::new();
        let mut events = Events::new(&mut bytes);
        start(&mut events).unwrap();
        let mut applied = 0;
        let code = batch(
            &mut events,
            selections
                .into_iter()
                .map(|(key, digest)| (key, select(&run, key, digest, false))),
            |_| {
                assert_ne!(name, "all-skipped", "all skipped must not prompt");
                confirmation(prompt)
            },
            |fix, updates| {
                applied += 1;
                let outcome = if name == "approved" && applied == 2 {
                    ModuleFixOutcome::Refused
                } else {
                    ModuleFixOutcome::Fixed
                };
                if name == "part-progress" {
                    for (sentence, counts) in [
                        ("Reading the chat index.", None),
                        ("Checking the chats.", Some((3, 5))),
                    ] {
                        updates
                            .try_send(Progress {
                                sentence: sentence.into(),
                                counts,
                            })
                            .unwrap();
                    }
                }
                Some(ModuleFix {
                    module: fix.program.module_id.clone(),
                    finding: fix.finding.id().to_string(),
                    class: fix.finding.fix().class(),
                    decision: ModuleFixDecision::Applied,
                    skip_reason: None,
                    not_asked: None,
                    service_causes: None,
                    stopped_for_fix: false,
                    result: Some(ModuleFixResult {
                        outcome,
                        code: None,
                        evidence: None,
                        part_sentence: (name == "part-progress").then(|| {
                            "Repaired. Two chats are missing an earlier part here.".into()
                        }),
                    }),
                    restart: None,
                })
            },
            |events| {
                let findings = remaining
                    .map(|id| {
                        run.run
                            .document
                            .findings
                            .iter()
                            .find(|row| row.owner == "vault" && row.id == id)
                            .unwrap()
                            .clone()
                    })
                    .into_iter()
                    .collect();
                check::after(events, findings)
            },
        )
        .unwrap();
        assert_eq!((code, applied), (expected, applied_count), "{name}");
        suite.stream(name, bytes, vec![], code);
    }
    suite.finish(&[]);
}
