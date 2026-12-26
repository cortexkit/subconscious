use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use subc_config::{FieldChange, RecordedValue};
use subc_control::config::ConfigSafetyLevelEntry;

use super::{
    connect, plan, read, text, CkClient, CkError, ConfigPlanView, LeftOut, Levels, Outcome,
    Request, Response, SafetyLevel, CONTROL_RESPONSE_TIMEOUT, OPERATOR_RESPONSE_BUDGET,
};

pub(super) enum Attempt {
    Done(Outcome),
    ChangedSinceDisplay,
}

impl Attempt {
    pub(super) fn outcome(self) -> Outcome {
        match self {
            Self::Done(outcome) => outcome,
            Self::ChangedSinceDisplay => {
                unreachable!("only a displayed choice can require redisplay")
            }
        }
    }
}

pub(super) async fn run(
    client: &mut CkClient,
    shown: &Levels,
    level: SafetyLevel,
    compare: bool,
    print: &dyn Fn(&str),
) -> Attempt {
    let plans = match plan(client, level).await {
        Ok(plans) => plans,
        Err(error) => return Attempt::Done(super::read_failed(level, &error, print)),
    };
    let left_out = LeftOut::of(shown, &plans);
    let is_refused = |plan: &ConfigPlanView| !plan.refusals.is_empty();
    // A refused plan can't be applied in part. With nothing else to apply, the
    // level would stay as it is.
    let nothing_to_apply = plans.iter().all(is_refused)
        || plans
            .iter()
            .any(|plan| is_refused(plan) && !plan.plan.changeset.fields.is_empty());
    if !left_out.is_empty() && nothing_to_apply {
        discard(client, &plans).await;
        return Attempt::Done(Outcome {
            left_out,
            ..Outcome::failed(level, Some(false))
        });
    }
    let (refused, plans): (Vec<_>, Vec<_>) = plans.into_iter().partition(is_refused);
    discard(client, &refused).await;
    if compare {
        match matches_display(shown, level, &plans, &left_out) {
            Ok(true) => {}
            Ok(false) => {
                discard(client, &plans).await;
                print("The settings changed while you were choosing. Review the updated level before applying it.");
                return Attempt::ChangedSinceDisplay;
            }
            Err(()) => {
                discard(client, &plans).await;
                print(
                    "The plan contains a redacted setting and cannot be compared with the preview.",
                );
                return Attempt::Done(Outcome::failed(level, Some(false)));
            }
        }
    }
    if compare {
        // The person picked this level from a list that shows what it changes. The
        // settings' own names help only whoever reads the setup log.
        text::plans(&plans, &|line| super::setup::presentation::log(line));
    } else {
        text::plans(&plans, print);
    }
    let outcome = apply(client, &plans, level, &left_out, print).await;
    Attempt::Done(Outcome {
        left_out,
        ..outcome
    })
}

fn contained(value: &RecordedValue) -> Result<&Value, ()> {
    match value {
        RecordedValue::Value { value } => Ok(value),
        _ => Err(()),
    }
}

type Key<'a> = (&'a str, &'a str);
type Change<'a> = (&'a Value, &'a Value);

fn matches_display(
    shown: &Levels,
    level: SafetyLevel,
    plans: &[ConfigPlanView],
    left_out: &[LeftOut],
) -> Result<bool, ()> {
    let changing = shown.entries.iter().filter_map(|row| {
        let value = row.levels.get(level)?;
        (row.file_error.is_some() || !row.matched_levels.contains(&level)).then_some((row, value))
    });
    let (mut expected, mut invalid) = (BTreeMap::<Key<'_>, Change<'_>>::new(), BTreeSet::new());
    for (row, value) in changing {
        if row.file_error.is_some() {
            invalid.insert(row.module_id.as_str());
        } else {
            expected.insert(
                (row.module_id.as_str(), row.path.as_str()),
                (&row.current, &value.value),
            );
        }
    }
    invalid.retain(|module| !is_left_out(left_out, module));
    expected.retain(|(module, _), _| !invalid.contains(module) && !is_left_out(left_out, module));
    let mut repaired = BTreeSet::new();
    let mut agrees = true;
    for view in plans {
        let changes = &view.plan.changeset;
        if let Some(module) = changes.apply_plan["replaces_invalid_layer"]["module_id"].as_str() {
            repaired.insert(module);
        }
        for field in &changes.fields {
            if super::writes_unchanged_value(view, field) {
                continue;
            }
            let change = (contained(&field.old)?, contained(&field.new)?);
            let key = (field.module_id.as_str(), field.path.as_str());
            if invalid.contains(key.0) {
                continue;
            }
            agrees &= expected.get(&key) == Some(&change);
        }
    }
    let actual_keys: BTreeSet<_> = plans
        .iter()
        .flat_map(|view| {
            view.plan
                .changeset
                .fields
                .iter()
                .filter(|field| !super::writes_unchanged_value(view, field))
        })
        .map(|field| (field.module_id.as_str(), field.path.as_str()))
        .filter(|(module, _)| !invalid.contains(module))
        .collect();
    Ok(agrees && invalid == repaired && expected.into_keys().eq(actual_keys))
}

fn is_left_out(left_out: &[LeftOut], module: &str) -> bool {
    left_out.iter().any(|row| row.module_id == module)
}

fn fields(plans: &[ConfigPlanView]) -> impl Iterator<Item = &FieldChange> {
    plans.iter().flat_map(|plan| &plan.plan.changeset.fields)
}

fn changes_value(view: &ConfigPlanView) -> bool {
    let fields = &view.plan.changeset.fields;
    fields.is_empty()
        || fields
            .iter()
            .any(|field| !super::writes_unchanged_value(view, field))
}

async fn discard(client: &mut CkClient, plans: &[ConfigPlanView]) {
    for view in plans {
        let _ = client
            .rpc_value_with_timeout(
                Request::PlanDiscard {
                    digest: view.digest.clone(),
                },
                CONTROL_RESPONSE_TIMEOUT,
            )
            .await;
    }
}

async fn apply(
    client: &mut CkClient,
    plans: &[ConfigPlanView],
    level: SafetyLevel,
    left_out: &[LeftOut],
    print: &dyn Fn(&str),
) -> Outcome {
    let mut waiting = false;
    for (index, view) in plans.iter().enumerate() {
        let asking = subc_core::setup::presentation::terminal_for_question();
        let reply = client
            .rpc_value_with_timeout(
                Request::Apply {
                    digest: view.digest.clone(),
                },
                CONTROL_RESPONSE_TIMEOUT.saturating_add(OPERATOR_RESPONSE_BUDGET),
            )
            .await
            .and_then(|reply| match serde_json::from_value(reply.clone()) {
                Ok(Response::Applied { .. }) => Ok(()),
                _ if reply["waiting"] == true => {
                    waiting = true;
                    Ok(())
                }
                Err(error) => Err(error.into()),
                _ => Err(CkError::Message("unexpected config.apply response".into())),
            });
        drop(asking);
        if let Err(error) = reply {
            if !matches!(error, CkError::ApprovalTimedOut) {
                text::error(&error, print);
            }
            if matches!(error, CkError::Rejected { .. } | CkError::ApprovalTimedOut) {
                discard(client, &plans[index..]).await;
                if index > 0 {
                    if let Ok((status, _)) = read(client).await {
                        text::status(&status, print);
                    }
                }
                return Outcome::from_error(
                    level,
                    &error,
                    plans[..index].iter().any(changes_value),
                );
            }

            // A timed-out or broken stream may still belong to an in-flight
            // apply. Use a fresh owner-local connection for cleanup and one
            // observation; never send that apply (or any later apply) again.
            let observed = if let Ok(mut fresh) = connect(Some(&client.path)).await {
                discard(&mut fresh, &plans[index + 1..]).await;
                read(&mut fresh).await.ok().map(|(status, _)| status)
            } else {
                None
            };
            if let Some(status) = &observed {
                text::status(status, print);
            }
            return lost_reply(plans, index, level, left_out, observed.as_ref());
        }
    }
    if waiting {
        return Outcome::waiting(level);
    }
    Outcome::applied(level, plans.iter().any(changes_value))
}

fn lost_reply(
    plans: &[ConfigPlanView],
    index: usize,
    level: SafetyLevel,
    left_out: &[LeftOut],
    observed: Option<&Levels>,
) -> Outcome {
    let acknowledged = plans[..index].iter().any(changes_value);
    let inconclusive = || Outcome::failed(level, acknowledged.then_some(true));
    let Some(status) = observed else {
        return inconclusive();
    };
    let in_flight = &plans[index];
    if in_flight
        .plan
        .changeset
        .fields
        .iter()
        .any(|field| super::writes_unchanged_value(in_flight, field))
    {
        // The effective value was already in force. A status read cannot tell
        // whether the service also saved it before the connection closed.
        return inconclusive();
    }
    let entries: BTreeMap<Key<'_>, &ConfigSafetyLevelEntry> = status
        .entries
        .iter()
        .filter(|row| row.file_error.is_none())
        .map(|row| ((row.module_id.as_str(), row.path.as_str()), row))
        .collect();
    let matching = |field: &FieldChange| {
        entries
            .get(&(field.module_id.as_str(), field.path.as_str()))
            .map(|row| row.matched_levels.contains(&level))
    };
    let mut all_match = true;
    for field in fields(plans) {
        let Some(matches) = matching(field) else {
            return inconclusive();
        };
        all_match &= matches;
    }
    let changed = acknowledged || plans[index].plan.changeset.fields.iter().any(|field| {
        matching(field) == Some(true)
            && matches!((contained(&field.old), contained(&field.new)), (Ok(old), Ok(new)) if old != new)
    });
    // The service counts a left-out module, too, so it can name no level then.
    let in_force = status.matches == Some(level)
        || !left_out.is_empty()
            && status
                .entries
                .iter()
                .filter(|row| row.levels.get(level).is_some())
                .all(|row| {
                    row.matched_levels.contains(&level) || is_left_out(left_out, &row.module_id)
                });
    if index + 1 == plans.len() && all_match && in_force {
        Outcome::applied(level, changed)
    } else {
        Outcome::failed(level, Some(changed))
    }
}
