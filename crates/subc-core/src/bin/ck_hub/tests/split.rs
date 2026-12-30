use super::super::split::{self, permissions, report::Report, terminal, Preview};
use super::*;

const INCIDENT: &str = "fafafafafafafafafafafafafafafafa";
const REMOVAL: &str = "00000000000000000000000000000005";

fn report() -> Value {
    serde_json::from_str::<Value>(include_str!("split-wire/report.json")).unwrap()[0]["reply"]
        .clone()
}

fn begin_review() -> Calls {
    let mut calls = Calls::default();
    calls.roster(peer_hub(), "established");
    calls.expect(
        REGISTRY,
        split::STATUS,
        json!({}),
        Ok(json!({"result":{"state":"pending_review", "incident_id":INCIDENT}})),
    );
    calls.expect(REGISTRY, split::REPORT, json!({}), Ok(report()));
    calls
}

#[tokio::test]
async fn join_split_ckni_json_and_pipes_only_read_the_report() {
    for (enabled, ckni) in [(true, false), (true, true), (false, true), (false, false)] {
        let mut calls = begin_review();
        let command = super::super::Command::Hub(Action::Join {
            computer: "Studio".into(),
            after_pairing: false,
        });
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let output = JsonOutput::for_command(&command, enabled, ckni).unwrap();
        let super::super::Command::Hub(action) = command else {
            unreachable!()
        };
        let result = run_with(&mut calls, action, output, false, &mut stdout, &mut stderr).await;
        let error = result.unwrap_err();
        assert_eq!(error.exit_code(), 1);
        assert!(error.to_string().contains("needs a terminal"));
        assert!(calls.0.is_empty());
        if enabled || ckni {
            let value: Value = serde_json::from_slice(&stdout).unwrap();
            assert_eq!(value["split"]["removals"][0]["item"], REMOVAL);
            if enabled && ckni {
                assert_eq!(value["schema"], "ck.hub.join/v1");
            }
        } else {
            let preview = String::from_utf8(stdout).unwrap();
            assert!(preview.contains("Removals made here"), "{preview}");
            assert!(preview.contains("Your files and folders on this computer stay untouched."));
        }
    }
}

#[test]
fn join_split_terminal_removal_has_no_empty_default_and_eof_does_not_confirm() {
    let mut value = report();
    value["result"]["items"][1]["op"] = json!("agent.dispose");
    value["result"]["items"][1]["subject"] =
        json!({"kind":"fonso", "id":"old", "name":"Old Helper"});
    let report: Report = serde_json::from_value(value["result"].clone()).unwrap();
    let mut out = Vec::new();
    let answers = terminal::ask_split(
        &mut &b"\n\nno\ny\n"[..],
        &mut out,
        &report,
        Default::default(),
        &[],
    )
    .ok()
    .unwrap();
    let out = String::from_utf8(out).unwrap();
    let question = "Retire Fonso \"Old Helper\" on all your computers? Its chats are deleted for good. [yes/no]";
    assert_eq!(out.matches(question).count(), 2);
    assert_eq!(answers[REMOVAL], "leave");
    assert!(matches!(
        terminal::ask_split(
            &mut &b"\n\n"[..],
            &mut Vec::new(),
            &report,
            Default::default(),
            &[]
        ),
        Err(super::super::join::Stop::NotNow)
    ));
}

#[test]
fn join_split_terminal_escapes_names_and_surplus_rows() {
    let mut value = report();
    let items = value["result"]["items"].as_array_mut().unwrap();
    items[0]["subject"]["name"] = json!("Bill\u{001b}[2J\nInjected");
    items[1]["subject"]["name"] = Value::Null;
    let sample = items[0].clone();
    for n in 0..30 {
        let mut row = sample.clone();
        row["entry_id"] = json!(format!("extra-{n}"));
        row["subject"]["name"] = json!(format!("extra-{n}"));
        items.push(row);
    }
    let report: Report = serde_json::from_value(value["result"].clone()).unwrap();
    let mut out = Vec::new();
    terminal::preview(
        &mut out,
        Preview {
            report: &report,
            previous: None,
            blockers: &[],
            offline: &[],
        },
    )
    .unwrap();
    let preview = String::from_utf8(out).unwrap();
    assert!(
        !preview.contains('\u{001b}') && !preview.contains("\nInjected"),
        "{preview}"
    );
    assert!(preview.contains("Project without a name"));
    assert!(preview.contains("and 12 more"));
    assert!(!preview.contains("extra-29"));
}

fn callosum_status(name: &str) -> Value {
    let data: Value =
        serde_json::from_str(include_str!("split-wire/permission-status.json")).unwrap();
    let case = data["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == name)
        .unwrap();
    case["reply"].clone()
}

fn recovery_calls(state: &str, phase: &str) -> Calls {
    let mut calls = Calls::default();
    calls.expect(
        REGISTRY,
        split::STATUS,
        json!({}),
        Ok(json!({"result":{"state":state, "incident_id":INCIDENT}})),
    );
    calls.expect(
        "callosum",
        permissions::STATUS,
        json!({"incident_id":INCIDENT}),
        Ok(callosum_status(phase)),
    );
    calls
}

#[tokio::test]
async fn join_split_override_only_calls_release_while_permissions_wait() {
    for phase in [
        "completed_non_witness",
        "overridden",
        "non_witness_with_blockers",
    ] {
        let mut calls = recovery_calls("waiting_permissions", phase);
        let mut stdout = Vec::new();
        if phase == "non_witness_with_blockers" {
            for digest in ["preview-one", "preview-two"] {
                // Hand-made preview and override replies; the status is recorded.
                let id = "22222222222222222222222222222222";
                calls.expect("callosum", permissions::PREVIEW, json!({"incident_id":INCIDENT}), Ok(json!({
                    "result":{"incident_id":INCIDENT,"recovery_id":"recovery","missing":[{"machine_id":id,"state":"offline"}],"preview_digest":digest}
                })));
                calls.expect(
                    "callosum",
                    "callosum.computers_read",
                    json!({}),
                    Err(CallFailure::NoReply),
                );
                calls.expect(
                    "callosum",
                    permissions::OVERRIDE,
                    json!({"incident_id":INCIDENT,"preview_digest":digest}),
                    if digest == "preview-one" {
                        Err(refusal("recovery_preview_changed", None))
                    } else {
                        Ok(json!({"result":{}}))
                    },
                );
                if digest == "preview-one" {
                    calls.expect(
                        "callosum",
                        permissions::STATUS,
                        json!({"incident_id":INCIDENT}),
                        Ok(callosum_status(phase)),
                    );
                }
            }
        }
        permissions::resume(
            &mut calls,
            Output {
                json_output: false.into(),
                out: &mut stdout,
                err: &mut Vec::new(),
            },
            true,
        )
        .await
        .unwrap();
        assert!(calls.0.is_empty());
        let text = String::from_utf8(stdout).unwrap();
        if phase == "non_witness_with_blockers" {
            assert!(text.contains("22222222 (offline)"));
            assert!(text.contains("Nothing was released"));
            assert!(text.contains("Permissions resumed on this computer."));
        } else {
            assert!(text.contains("No permissions are waiting to resume"));
        }
    }
    let mut calls = recovery_calls("pending_review", "non_witness_with_blockers");
    assert!(permissions::resume(
        &mut calls,
        Output {
            json_output: false.into(),
            out: &mut Vec::new(),
            err: &mut Vec::new()
        },
        true
    )
    .await
    .is_err());
    assert!(calls.0.is_empty());
}
