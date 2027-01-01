//! `ck config protect on|off`: the whole way in one command. `stamp` and
//! `unstamp` only prepare a plan, for scripts and for a review.

use subc_control::operator_prompt;
use subc_core::setup::{
    presentation::alfonso_is_installed,
    settings_protection::{first_two, waits_for_approval, WHERE},
};

use super::*;

const NOTHING: &str = "Nothing changed.";
/// Alfonso shows everything at once and asks. A terminal can't, but once the named
/// things are as CortexKit sets them up, this command needs no question about them.
const CHANGE_IT: &str = "Change that, then run ck config protect on again.";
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
            let nobody = nobody_to_ask(client, &status["status"]).await?;
            // Nobody could approve a change afterwards, or turn it off again.
            if let Some(why) = nobody.as_ref().filter(|_| on) {
                return Err(CkError::rejected(format!("{why} {NOTHING}")));
            }
            switch(client, on, nobody.as_deref()).await?;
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

/// Why no change could be approved here: the service can't ask whether it's the
/// person, and no paired phone can answer either. Alfonso needs the same question.
async fn nobody_to_ask(client: &mut CkClient, status: &Value) -> Result<Option<String>, CkError> {
    let described = client
        .rpc_value(ClientControlRequest::ServerDescribe {})
        .await?;
    Ok(cannot_ask(status, &described["operator_prompt"]))
}

fn cannot_ask(status: &Value, prompt: &Value) -> Option<String> {
    let phone_missing = status["missing_approval_surfaces"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|surface| surface == "phone");
    // An older service doesn't say whether it can ask.
    let can_ask = prompt["state"]
        .as_str()
        .is_none_or(|state| state == "ready");
    if can_ask || !phone_missing {
        return None;
    }
    prompt["message"].as_str().map(terminal_safe_string)
}

async fn switch(client: &mut CkClient, on: bool, nobody: Option<&str>) -> Result<(), CkError> {
    for _ in 0..PLANS {
        let request = if on {
            Request::Stamp {}
        } else {
            Request::Unstamp {}
        };
        let reply = client
            .rpc_value_with_timeout(request, PLAN_RESPONSE_TIMEOUT)
            .await
            .map_err(|error| refusal(error, on, &Value::Null, nobody))?;
        let view = &reply["view"];
        let digest = serde_json::from_value(view["digest"].clone())
            .map_err(|error| CkError::Message(format!("invalid plan: {error}")))?;
        let timeout = CONTROL_RESPONSE_TIMEOUT.saturating_add(OPERATOR_RESPONSE_BUDGET);
        match response_budget::person(client, Request::Apply { digest }, timeout).await {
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
            Err(error) => return Err(refusal(error, on, view, nobody)),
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
fn refusal(error: CkError, on: bool, view: &Value, nobody: Option<&str>) -> CkError {
    refusal_where(error, on, view, nobody, alfonso_is_installed())
}

fn refusal_where(
    error: CkError,
    on: bool,
    view: &Value,
    nobody: Option<&str>,
    alfonso: bool,
) -> CkError {
    let CkError::Rejected {
        code: Some(code),
        message,
    } = &error
    else {
        return error;
    };
    let text = match code.as_str() {
        // It says for how long nobody is asked.
        "approval_declined" | "operator_declined" if message.contains("too many recent") => {
            format!("{message}. {NOTHING}")
        }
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
                .map(super::super::safety_cli::plain_text)
                .collect();
            if !reasons.is_empty() {
                text = format!("{text} {}", first_two(&reasons));
            }
            let next = if alfonso { WHERE } else { CHANGE_IT };
            format!("{text} {next}")
        }
        "approval_surface_unavailable" if nobody.is_some() => {
            format!("{} {NOTHING}", nobody.unwrap_or_default())
        }
        // Turning it off always fits one question, so only the asking can have failed.
        "approval_surface_unavailable" => format!(
            "CortexKit couldn't ask you just now, for example because another question took its place. {NOTHING} Answer or close other questions from CortexKit, then try again."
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
        let text = |code, on, view: Value| refusal(rejected(code), on, &view, None).to_string();
        let declined = text("approval_declined", false, Value::Null);
        assert!(
            declined.starts_with("Nothing changed. It wasn't confirmed"),
            "{declined}"
        );
        let timeout = CkError::rejected_frame(
            br#"{"code":"approval_declined","message":"Nobody answered before the question ended.","detail":{"reason":"timeout"}}"#,
        );
        assert_eq!(
            refusal(timeout, false, &Value::Null, None).to_string(),
            "Nobody answered before the question ended."
        );
        let too_many = CkError::Rejected {
            message: "too many recent declines · try again in 600 s".into(),
            code: Some("approval_declined".into()),
        };
        assert_eq!(
            refusal(too_many, true, &Value::Null, None).to_string(),
            format!("too many recent declines · try again in 600 s. {NOTHING}")
        );
        let reasons = json!({"not_standard": [{"message": "First."}, {"message": "Second."}, {"message": "Third."}]});
        let review = |alfonso| {
            let error = rejected("approval_surface_unavailable");
            refusal_where(error, true, &reasons, None, alfonso).to_string()
        };
        assert!(
            review(true).contains("First. Second. There is 1 more. Turn it on in Alfonso"),
            "{}",
            review(true)
        );
        assert_eq!(
            review(false),
            "Something here needs your look before settings protection can be turned on. First. Second. There is 1 more. Change that, then run ck config protect on again."
        );
        let not_asked = text("approval_surface_unavailable", false, Value::Null);
        assert!(
            not_asked.contains("couldn't ask you just now"),
            "{not_asked}"
        );
        assert!(not_asked.ends_with("then try again."), "{not_asked}");
        let no_password = CkError::rejected_frame(
            br#"{"code":"approval_surface_unavailable","message":"m","detail":{"reason":"account_without_password"}}"#,
        );
        let no_password = refusal(no_password, false, &Value::Null, None).to_string();
        assert!(
            no_password.starts_with("Nobody could be asked: this account has no password")
                && no_password.ends_with(NOTHING),
            "{no_password}"
        );
        let file = "CortexKit doesn't accept `key` in ~/aft.jsonc, because it doesn't fill in {env:…} or {file:…}.";
        let refused = text(
            "stamp_needs_review",
            true,
            json!({"not_standard": [{"message": file}]}),
        );
        assert!(refused.contains(file), "{refused}");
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

    #[test]
    fn protect_says_what_is_missing_where_nobody_can_be_asked() {
        let nobody =
            json!({"missing_approval_surfaces": ["desktop (required for stamp)", "phone"]});
        let phone = json!({"missing_approval_surfaces": ["desktop (required for stamp)"]});
        let missing =
            serde_json::to_value(operator_prompt::OperatorPrompt::rule_missing()).unwrap();
        let ready = serde_json::to_value(operator_prompt::OperatorPrompt::ready()).unwrap();
        let why = cannot_ask(&nobody, &missing).expect("nobody can be asked");
        assert!(why.contains(operator_prompt::SETUP_COMMAND), "{why}");
        assert_eq!(cannot_ask(&phone, &missing), None, "a phone can answer");
        assert_eq!(cannot_ask(&nobody, &ready), None);
        assert_eq!(cannot_ask(&nobody, &Value::Null), None, "an older service");

        let off = refusal(
            rejected("approval_surface_unavailable"),
            false,
            &Value::Null,
            Some(&why),
        )
        .to_string();
        assert!(
            off.contains(operator_prompt::SETUP_COMMAND) && !off.contains("Alfonso"),
            "{off}"
        );
    }
}
