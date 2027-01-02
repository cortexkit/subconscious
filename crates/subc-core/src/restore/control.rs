//! The calls that `ck` makes to the service about a restore.

use std::{collections::BTreeMap, time::Duration};

use serde_json::Value;
use subc_client_rs::{CallError, SubcConsumer};
use subc_control::restore::{
    Cause, RestoreDoneRequest, RestoreDoneResult, RestoreNext, RestoreNextRequest,
    RestoreProgressRequest, RestoreTodoAddRequest, RestoreTodoRow,
    MAX_RESTORE_REFUSAL_VALUES_BYTES,
};
use subc_protocol::{session::Causes, ErrorBody};

use super::{cut::cut, Refusal};

pub(super) fn error_body(error: &CallError) -> Option<&ErrorBody> {
    match error {
        CallError::Module(body) => Some(body),
        CallError::RouteDead(body) => Some(body.as_ref()),
        _ => error.route_open_refusal(),
    }
}

pub(super) fn explain(error: CallError) -> Refusal {
    let body = error_body(&error);
    let code = body.map_or("service_unavailable", |body| body.code.as_str());
    let detail = body.and_then(|body| body.detail.as_ref());
    let mut refusal = Refusal::new(code, match code {
        "operator_declined" => "The restore wasn't approved. Nothing has changed.",
        "plan_not_confirmed" if detail.is_some_and(|detail| detail["module"] == "callosum") => "Connected Devices hasn't sent your account's list of computers yet. Try again.",
        "plan_not_confirmed" => "CortexKit couldn't confirm the backup or the computers in your account. Make a new restore plan.",
        "restore_open" => "A restore is already open. Continue it or take it back before starting another.",
        "resume_not_allowed" => "This restore can't go on from where it is. Check its status.",
        "undo_not_allowed" => "There is nothing that can be taken back from this restore now.",
        "dismiss_not_allowed" => "This restore can't be put away now. Stop it, or take it back first.",
        "review_too_long" => "This restore would delete more here than one question can show. Delete some of it yourself first.",
        "service_unavailable" => "CortexKit could not check what the service recorded. Check the restore's status before trying again.",
        _ => "The service didn't let CortexKit do the next restore step. Check the restore's status before trying again.",
    }).with_causes_from(detail);
    if let Some(said) = about_parts(code, detail) {
        refusal.message = said.into();
    }
    refusal
}

/// The refusals of a plan that name parts. `None` if this one names none.
fn about_parts(code: &str, detail: Option<&Value>) -> Option<String> {
    let parts = |member: &str| -> Option<String> {
        let ids: Vec<_> = match &detail?[member] {
            Value::String(id) => vec![id.as_str()],
            Value::Array(ids) => ids.iter().filter_map(Value::as_str).collect(),
            _ => return None,
        };
        let names: Vec<_> = ids.into_iter().map(super::cli::part).collect();
        (!names.is_empty()).then(|| names.join(", "))
    };
    Some(match code {
        "plan_not_genuine" => format!(
            "The plan doesn't fit the version of {} that is installed here. Nothing has changed. Update this computer with `ck upgrade`, then make a new plan.",
            parts("module")?
        ),
        "not_installed" => format!(
            "The backup needs parts that aren't installed here: {}. Nothing has changed. Install them with `ck setup --choose`, then make a new plan.",
            parts("modules")?
        ),
        "update_first" => format!(
            "These parts are too old for this backup: {}. Nothing has changed. Update this computer with `ck upgrade`, then make a new plan.",
            parts("modules")?
        ),
        _ => return None,
    })
}

/// Why taking back didn't begin, in words about taking back.
pub(super) fn undo_refusal(error: CallError) -> Refusal {
    let timed_out = error_body(&error)
        .and_then(|body| body.detail.as_ref()?["reason"].as_str())
        .is_some_and(|reason| matches!(reason, "timeout" | "timed_out"));
    let mut refusal = explain(error);
    let cause = refusal.causes.first().map(|cause| cause.code.as_str());
    let no_answer =
        "The confirmation didn't arrive. Nothing was taken back. Try again when you can answer.";
    let message = match (cause, refusal.code.as_str()) {
        (Some("verify_timed_out"), _) => no_answer,
        (Some("verify_declined"), _) => "Nothing was taken back.",
        (_, "operator_declined" | "operator_presence_unavailable") if timed_out => no_answer,
        (_, "operator_declined") => "Nothing was taken back.",
        (_, "operator_presence_unavailable") => "CortexKit couldn't ask for confirmation. Nothing was taken back. Check that you can answer on this computer or one of your devices.",
        _ => return refusal,
    };
    refusal.message = message.into();
    refusal
}

/// What to do now, once the service is done with what it does itself.
pub(super) async fn next(service: &SubcConsumer, run: &str) -> Result<RestoreNext, CallError> {
    cut();
    let next = loop {
        let next = service
            .restore_next(&RestoreNextRequest::new(run.into()))
            .await;
        let Ok(RestoreNext::Wait { ms, .. }) = next else {
            break next;
        };
        tokio::time::sleep(Duration::from_millis(ms)).await;
    };
    cut();
    next
}

pub(super) async fn done(
    service: &SubcConsumer,
    run: &str,
    opening: u64,
    journal_rows: u64,
    refusal: Option<&Refusal>,
) -> Result<(), CallError> {
    let result = refusal.map_or(RestoreDoneResult::Done, result);
    let mut request =
        RestoreDoneRequest::new(run.into(), opening, result).with_journal_rows(journal_rows);
    if let Some(refusal) = refusal.filter(|refusal| refusal.in_its_words) {
        request = request.with_sentence(&refusal.message);
    }
    cut();
    let done = service.restore_done(&request).await;
    cut();
    done.map(drop)
}

/// A refusal as the service takes it. Whatever a module's program wrote, the
/// opening has to close, so what isn't valid is left out.
fn result(refusal: &Refusal) -> RestoreDoneResult {
    let valid = cortexkit_restore::answer::valid_code(&refusal.code);
    let small = serde_json::to_vec(&refusal.values)
        .is_ok_and(|bytes| bytes.len() <= MAX_RESTORE_REFUSAL_VALUES_BYTES);
    let causes: Vec<Cause> = refusal
        .cause_rows()
        .iter()
        .filter(|cause| cause.check().is_ok())
        .cloned()
        .collect();
    RestoreDoneResult::Refused {
        code: if valid {
            &refusal.code
        } else {
            "module_restore_failed"
        }
        .into(),
        values: if small {
            refusal.values.clone()
        } else {
            Default::default()
        },
        causes: (!causes.is_empty())
            .then(|| Causes::new(causes).ok())
            .flatten(),
    }
}

/// Say that work goes on. Returns whether the person wants the restore to stop.
pub(super) async fn progress(
    service: &SubcConsumer,
    run: &str,
    opening: u64,
    bytes: (Option<u64>, Option<u64>),
    what: Option<&str>,
) -> Result<bool, CallError> {
    let what = what.or(bytes.0.map(|_| "bytes")).map(str::to_owned);
    let request = RestoreProgressRequest::new(run.into(), opening, bytes.0, bytes.1, what);
    // These calls depend on how long something takes, so no cut is counted here.
    service
        .restore_progress(&request)
        .await
        .map(|reply| reply.stop)
}

pub(super) async fn todo_add(
    service: &SubcConsumer,
    run: &str,
    rows: Vec<RestoreTodoRow>,
    sentences: BTreeMap<String, String>,
) -> Result<(), CallError> {
    cut();
    let added = service
        .restore_todo_add(&RestoreTodoAddRequest::new(run.into(), rows).with_sentences(sentences))
        .await;
    cut();
    added.map(drop)
}

pub(super) const LOOK_AGAIN: Duration = Duration::from_millis(500);

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn restore_keeps_service_causes_instead_of_local_fallbacks() {
        let causes = json!([
            {"module":"subc","code":"part_stopped","group":"other","values":{"module":{"id":"example"}}},
            {"module":"example","code":"local_problem","group":"disk","values":{"count":3}}
        ]);
        let error = |code: &str, detail| {
            CallError::Module(ErrorBody::new(code, "refused").with_detail(detail))
        };
        let refusal = explain(error("any", json!({"causes": causes})));
        assert_eq!(serde_json::to_value(refusal.cause_rows()).unwrap(), causes);
        let refusal = explain(error("operator_declined", json!({})));
        assert_eq!(
            serde_json::to_value(refusal.cause_rows()).unwrap(),
            json!([{"module":"ck","code":"operator_declined","group":"permission"}])
        );
        for (code, cause, text) in [
            ("operator_declined", "verify_declined", "Nothing was taken back."),
            ("operator_presence_unavailable", "verify_timed_out", "The confirmation didn't arrive. Nothing was taken back. Try again when you can answer."),
        ] {
            let causes = json!([{"module":"subc","code":cause,"group":"permission"}]);
            let refusal = undo_refusal(error(code, json!({"causes": causes})));
            assert_eq!(&*refusal.message, text);
            assert_eq!(serde_json::to_value(refusal.cause_rows()).unwrap(), causes);
        }
    }

    /// "The service didn't let CortexKit do the next restore step" left a person with
    /// nothing to do, although the service had named the part.
    #[test]
    fn restore_a_refused_plan_names_the_parts_and_the_way_on() {
        let said = |code: &str, detail| {
            let error = ErrorBody::new(code, "refused").with_detail(detail);
            explain(CallError::Module(error)).message.to_string()
        };
        assert_eq!(
            said("plan_not_genuine", json!({"module": "entorhinal"})),
            "The plan doesn't fit the version of Fonsos and Projects that is installed here. Nothing has changed. Update this computer with `ck upgrade`, then make a new plan."
        );
        for code in ["not_installed", "update_first"] {
            let said = said(code, json!({"modules": ["entorhinal", "broca"]}));
            assert!(
                said.contains(": Fonsos and Projects, Model Runner. "),
                "{said}"
            );
        }
        // An older service names none.
        assert!(said("update_first", json!({})).contains("next restore step"));
    }

    #[test]
    fn restore_a_refusal_that_a_program_made_up_still_closes_the_opening() {
        let mut refusal = Refusal::from_module("Not a code!", "Refused.", "example");
        refusal
            .values
            .insert("long".into(), "x".repeat(9000).into());
        let RestoreDoneResult::Refused { code, values, .. } = result(&refusal) else {
            panic!("a refusal stays one");
        };
        assert_eq!(code, "module_restore_failed");
        assert!(values.is_empty());
    }
}
