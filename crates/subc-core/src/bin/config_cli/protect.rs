//! `ck config protect on|off`: the whole way in one command. `stamp` and
//! `unstamp` only prepare a plan, for scripts and for a review.

use subc_control::operator_prompt;
use subc_core::setup::settings_protection::{first_two, waits_for_approval, WHERE};

use super::*;

const NOTHING: &str = "Nothing changed.";
/// A file can change between the plan and its approval, so one more try is
/// worth it.
const PLANS: usize = 2;

pub(super) async fn run(
    client: &mut CkClient,
    on: bool,
    json_output: JsonOutput,
) -> Result<(), CkError> {
    let status = client
        .rpc_value_with_timeout(Request::Status {}, CONTROL_RESPONSE_TIMEOUT)
        .await?;
    let changed = match status["status"]["state"].as_str() {
        Some("stamped") if on => false,
        Some("unstamped") if !on => false,
        _ => {
            switch(client, on).await?;
            true
        }
    };
    if json_output.enabled {
        return print_json(&json!({
            "settings_protection": {"state": if on { "on" } else { "off" }},
            "changed": changed,
        }));
    }
    println!("{}", sentence(on, changed));
    Ok(())
}

fn sentence(on: bool, changed: bool) -> String {
    let already = if changed { "" } else { " already" };
    if on {
        format!("Settings protection is{already} on: when a program or a Fonso changes CortexKit's settings, the change waits for your approval. Turn it off with ck config protect off.")
    } else {
        format!("Settings protection is{already} off: any program you run can change CortexKit's settings without asking you. Turn it on again with ck config protect on.")
    }
}

async fn switch(client: &mut CkClient, on: bool) -> Result<(), CkError> {
    for _ in 0..PLANS {
        let request = if on {
            Request::Stamp {}
        } else {
            Request::Unstamp {}
        };
        let reply = client
            .rpc_value_with_timeout(request, PLAN_RESPONSE_TIMEOUT)
            .await
            .map_err(|error| refusal(error, on, &Value::Null))?;
        let view = &reply["view"];
        let digest = serde_json::from_value(view["digest"].clone())
            .map_err(|error| CkError::Message(format!("invalid plan: {error}")))?;
        let timeout = CONTROL_RESPONSE_TIMEOUT.saturating_add(OPERATOR_RESPONSE_BUDGET);
        match client
            .rpc_value_with_timeout(Request::Apply { digest }, timeout)
            .await
        {
            Ok(reply) if waits_for_approval(None, &reply) => {
                return Err(CkError::rejected(only_a_person(on)))
            }
            Ok(_) => return Ok(()),
            Err(CkError::Rejected {
                code: Some(code), ..
            }) if matches!(code.as_str(), "plan_stale" | "config_changed_since_review") => {}
            Err(CkError::ResponseTimeout { timeout }) => {
                return Err(CkError::OutcomeUnknown {
                    operation: "turning settings protection on or off".into(),
                    verify_command: "ck config status".into(),
                    timeout,
                })
            }
            Err(error) => return Err(refusal(error, on, view)),
        }
    }
    Err(CkError::rejected(format!(
        "The settings files kept changing while they were read. {NOTHING} Try again."
    )))
}

fn only_a_person(on: bool) -> String {
    let word = if on { "on" } else { "off" };
    format!("Only a person can turn settings protection {word}: in Alfonso, or with ck config protect {word} in a terminal. {NOTHING}")
}

/// Why it stays as it is, and what helps.
fn refusal(error: CkError, on: bool, view: &Value) -> CkError {
    let CkError::Rejected {
        code: Some(code),
        message,
    } = &error
    else {
        return error;
    };
    let text = match code.as_str() {
        "approval_declined" | "operator_declined" => {
            format!("{NOTHING} {}.", capital(operator_prompt::NOT_CONFIRMED))
        }
        // The message says already what helps on this computer.
        "operator_presence_unavailable" => format!("{message} {NOTHING}"),
        "person_only" | "waiting_for_approval" => only_a_person(on),
        "approval_surface_unavailable" | "stamp_needs_review" if on => {
            let mut text = String::from("Something here needs your look before settings protection can be turned on.");
            let reasons: Vec<_> = view["not_standard"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|row| row["message"].as_str())
                .map(terminal_safe_string)
                .collect();
            if !reasons.is_empty() {
                text = format!("{text} {}", first_two(&reasons));
            }
            format!("{text} {WHERE}")
        }
        "approval_surface_unavailable" => format!(
            "This needs a look at more than one change. Turn settings protection off in Alfonso: Settings, Settings protection. {NOTHING}"
        ),
        _ => return error,
    };
    CkError::rejected(text)
}

fn capital(text: &str) -> String {
    let mut letters = text.chars();
    letters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(letters).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rejected(code: &str) -> CkError {
        CkError::Rejected {
            message: "the service's words".into(),
            code: Some(code.into()),
        }
    }

    #[test]
    fn protect_tells_the_state_and_the_way_back() {
        assert!(sentence(true, true).ends_with("Turn it off with ck config protect off."));
        assert!(sentence(false, true).ends_with("Turn it on again with ck config protect on."));
        assert!(sentence(false, false).starts_with("Settings protection is already off"));
    }

    #[test]
    fn protect_says_why_it_changed_nothing() {
        let text = |code, on, view: Value| refusal(rejected(code), on, &view).to_string();
        let declined = text("approval_declined", false, Value::Null);
        assert!(
            declined.starts_with("Nothing changed. It wasn't confirmed"),
            "{declined}"
        );
        let review = text(
            "approval_surface_unavailable",
            true,
            json!({"not_standard": [{"message": "First."}, {"message": "Second."}, {"message": "Third."}]}),
        );
        assert!(
            review.contains("First. Second. There is 1 more. Turn it on in Alfonso"),
            "{review}"
        );
        assert!(text("person_only", false, Value::Null).starts_with("Only a person"));
        assert_eq!(
            text("something_new", false, Value::Null),
            "the service's words"
        );
        for code in [
            "approval_declined",
            "approval_surface_unavailable",
            "person_only",
        ] {
            let text = text(code, false, Value::Null);
            assert!(!text.contains("stamp") && !text.contains(code), "{text}");
        }
    }
}
