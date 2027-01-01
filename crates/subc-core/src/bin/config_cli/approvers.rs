use std::fmt::Write as _;

use subc_control::approver::{
    ApproverList, ApproverOp, ApproverRequest, ApproverRow, StartAnewReply, StartAnewRequest,
    StartAnewResult,
};

use super::*;

pub(super) async fn run(
    client: &mut CkClient,
    decision: Option<(bool, String)>,
    json_output: JsonOutput,
) -> Result<(), CkError> {
    let reply = client
        .rpc_value_with_timeout(ApproverRequest::List {}, CONTROL_RESPONSE_TIMEOUT)
        .await?;
    let list = decode(&reply, ApproverOp::List)?;
    let (reply, list) = if let Some((allow, selector)) = decision {
        let selected = select(&list, &selector)?;
        let id = selected.id.clone();
        let was_removed = selected.state == "removed";
        let timeout = if allow {
            // On Linux an unanswered question from the service can be followed by
            // one in this terminal. Leave time for both.
            let questions = if cfg!(target_os = "linux") { 2 } else { 1 };
            CONTROL_RESPONSE_TIMEOUT.saturating_add(OPERATOR_RESPONSE_BUDGET * questions)
        } else {
            CONTROL_RESPONSE_TIMEOUT
        };
        let request = ApproverRequest::Decide {
            id: id.clone(),
            allow,
            revision: list.revision,
        };
        let reply = if allow {
            response_budget::person(client, request, timeout).await
        } else {
            client.rpc_value_with_timeout(request, timeout).await
        };
        let reply = match reply {
            Err(CkError::ResponseTimeout { timeout }) => {
                return Err(CkError::OutcomeUnknown {
                    operation: "approval list change".into(),
                    verify_command: "ck config approvers".into(),
                    timeout,
                })
            }
            result => result?,
        };
        let list = decode(&reply, ApproverOp::Decide)?;
        if allow {
            if let Err(error) = check_allowed(&list, &id, was_removed) {
                if json_output.enabled {
                    print_json(&reply)?;
                }
                return Err(error);
            }
        }
        (reply, list)
    } else {
        (reply, list)
    };
    if json_output.enabled {
        print_json(&reply)
    } else {
        print!("{}", text(&list));
        Ok(())
    }
}

fn check_allowed(list: &ApproverList, id: &str, was_removed: bool) -> Result<(), CkError> {
    let message = match list.keys.iter().find(|row| row.id == id) {
        Some(row) if row.state == "taken" => return Ok(()),
        Some(row) if row.state == "waiting" => {
            "Nobody could be asked or nobody answered. The device still waits for your permission."
        }
        Some(row) if row.state == "removed" && was_removed => {
            "No approval was recorded. The device stays off the list."
        }
        Some(row) if row.state == "removed" => "Approval was declined. The device may not approve.",
        _ => "The device wasn't allowed. See the approval list with ck config approvers.",
    };
    Err(CkError::Message(message.into()))
}

const START_ANEW: &str = "If Connected Devices gave this computer a new identity, this empties the list of devices that may approve here. CortexKit asks whether it's you first.";

pub(super) async fn start_anew(
    client: &mut CkClient,
    json_output: JsonOutput,
) -> Result<(), CkError> {
    if !json_output.enabled {
        println!("{START_ANEW}");
    }
    let timeout = CONTROL_RESPONSE_TIMEOUT.saturating_add(OPERATOR_RESPONSE_BUDGET);
    let reply = match response_budget::person(client, StartAnewRequest::new(), timeout).await {
        Err(CkError::ResponseTimeout { timeout }) => {
            return Err(CkError::OutcomeUnknown {
                operation: "starting the approval list anew".into(),
                verify_command: "ck config approvers".into(),
                timeout,
            })
        }
        result => result?,
    };
    let result = started(&reply)?;
    if json_output.enabled {
        print_json(&reply)
    } else {
        println!("{result}");
        Ok(())
    }
}

fn started(reply: &Value) -> Result<&'static str, CkError> {
    let reply: Option<StartAnewReply> = serde_json::from_value(reply.clone()).ok();
    match reply.map(|reply| reply.result) {
        Some(StartAnewResult::StartedAnew) => Ok("The list is empty now, and Connected Devices starts again. Your devices can't approve here until you allow them again: when they connect, see them with ck config approvers."),
        Some(StartAnewResult::NothingToDo) => Ok("Nothing to do: Connected Devices has no new identity that the list would have to follow. The list stays as it is."),
        _ => Err(CkError::Message(
            "The service didn't say whether the approval list was started anew. See it with ck config approvers.".into(),
        )),
    }
}

fn decode(reply: &Value, op: ApproverOp) -> Result<ApproverList, CkError> {
    serde_json::from_value::<ApproverList>(reply.clone())
        .ok()
        .filter(|list| list.op == op)
        .ok_or_else(|| CkError::Message("The service didn't send an approval list.".into()))
}

fn select<'a>(list: &'a ApproverList, selector: &str) -> Result<&'a ApproverRow, CkError> {
    if let Some(row) = list.keys.iter().find(|row| row.id == selector) {
        return Ok(row);
    }
    let matches: Vec<_> = list
        .keys
        .iter()
        .filter(|row| row.device.name.as_deref() == Some(selector))
        .collect();
    match matches.as_slice() {
        [row] => Ok(row),
        [] => Err(CkError::Usage(format!(
            "No device matches “{}”. See the list with ck config approvers.",
            terminal_safe_string(selector)
        ))),
        rows => {
            let mut message = String::from("More than one device has that name. Use its ID:\n");
            for row in rows {
                let _ = writeln!(
                    message,
                    "  {} ({})",
                    name(row),
                    terminal_safe_string(&row.id)
                );
            }
            Err(CkError::Usage(message))
        }
    }
}

fn name(row: &ApproverRow) -> String {
    if row.this_computer {
        "This computer".into()
    } else {
        row.device
            .name
            .as_deref()
            .map(terminal_safe_string)
            .unwrap_or_else(|| "Unnamed device".into())
    }
}

fn text(list: &ApproverList) -> String {
    if list.keys.is_empty() {
        return "No devices are on the approval list.\n".into();
    }
    let mut text = String::new();
    for row in &list.keys {
        text.push_str(&name(row));
        if let Some(kind) = &row.device.kind {
            let _ = write!(text, " · {}", terminal_safe_string(kind));
        }
        match row.state.as_str() {
            "taken" => {
                text.push_str(" · may approve");
                if let Some(at) = row
                    .since_ms
                    .and_then(|ms| i64::try_from(ms).ok())
                    .and_then(chrono::DateTime::from_timestamp_millis)
                {
                    let _ = write!(
                        text,
                        " since {}",
                        at.with_timezone(&chrono::Local).format("%-d %B")
                    );
                }
            }
            "waiting" => text.push_str(" · waits for your permission"),
            "removed" => text.push_str(" · may not approve"),
            _ => text.push_str(" · approval status unknown"),
        }
        let _ = writeln!(text, "\n  ID: {}", terminal_safe_string(&row.id));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> ApproverList {
        decode(&json!({"op":"approver.list", "revision":"example", "keys":[
            {"id":"one", "device":{"id":"a", "name":"Juniper\u{1b}[2J", "kind":"phone"}, "state":"taken", "since_ms":1798459200000_u64},
            {"id":"two", "device":{"id":"b", "name":"Studio", "kind":"computer"}, "state":"waiting"},
            {"id":"three", "device":{"id":"c", "name":"Studio", "kind":"computer"}, "state":"future_state"},
            {"id":"four", "device":{"id":"d"}, "state":"taken", "this_computer":true},
            {"id":"five", "device":{"id":"e"}, "state":"waiting"},
            {"id":"six", "device":{"id":"f", "name":"Willow", "kind":"phone"}, "state":"removed"}
        ]}), ApproverOp::List).unwrap()
    }

    #[test]
    fn config_cli_approvers_text_is_plain_and_terminal_safe() {
        let text = text(&example());
        assert!(text.contains("Juniper"));
        assert!(text.contains(" · phone · may approve since "));
        assert!(text.contains("Studio · computer · waits for your permission\n"));
        assert!(text.contains("Studio · computer · approval status unknown\n"));
        assert!(text.contains("This computer · may approve\n"));
        assert!(text.contains("Unnamed device · waits for your permission\n"));
        assert!(text.contains("Willow · phone · may not approve\n"));
        assert!(!text.contains('\u{1b}'));
    }

    #[test]
    fn config_cli_approvers_start_anew_says_what_happened() {
        let words = |result: &str| started(&json!({"op":"approver.start_anew", "result":result}));
        assert!(words("started_anew")
            .unwrap()
            .starts_with("The list is empty now"));
        assert!(words("nothing_to_do").unwrap().starts_with("Nothing to do"));
        assert!(words("later_result").is_err());
        assert!(started(&json!({"op":"approver.list", "result":"nothing_to_do"})).is_err());
    }

    #[test]
    fn config_cli_approvers_start_anew_can_ask_in_the_terminal() {
        let words = ["approvers", "start-anew"].map(Into::into);
        assert!(matches!(
            parse(&words),
            Ok(Command::Config(Action::StartApproversAnew))
        ));
    }

    #[test]
    fn config_cli_approvers_matches_id_or_unambiguous_name() {
        let list = example();
        assert_eq!(select(&list, "two").unwrap().id, "two");
        assert_eq!(select(&list, "Juniper\u{1b}[2J").unwrap().id, "one");
        let Err(CkError::Usage(message)) = select(&list, "Studio") else {
            panic!("the name is ambiguous");
        };
        assert!(message.contains("Studio (two)"));
        assert!(message.contains("Studio (three)"));
        let Err(CkError::Usage(message)) = select(&list, "Absent\u{1b}[2J") else {
            panic!("the device is absent");
        };
        assert!(!message.contains('\u{1b}'));
    }
}
