use cortexkit_causes::{Phrase, Value};
use subc_control::SupervisorDrain;

use super::display::module_name;
use crate::prompt_words::ck_phrase;

fn phrase(code: &str) -> Phrase {
    Phrase::new(code).with_module("ck")
}

fn clock(ms: u64, round_up: bool) -> String {
    let (unit, divisor) = if ms < 60_000 {
        ("second", 1_000)
    } else {
        ("minute", 60_000)
    };
    let count = if round_up {
        ms.div_ceil(divisor)
    } else {
        ms / divisor
    };
    ck_phrase(
        phrase("drain_time")
            .with_value("count", Value::count(count))
            .with_value("unit", Value::choice(unit)),
        || format!("{count} {unit}{}", if count == 1 { "" } else { "s" }),
    )
}

fn work_kind(kind: &str) -> (&'static str, &'static str, &'static str) {
    match kind {
        "chat" => ("chat", "turn", "turns"),
        "worker" => ("worker", "worker", "workers"),
        "consultation" => ("consultation", "consultation", "consultations"),
        "side_question" => ("side_question", "side question", "side questions"),
        "automation" => ("automation", "automation", "automations"),
        "summary" => ("summary", "summary", "summaries"),
        _ => ("other", "item of other work", "items of other work"),
    }
}

pub(super) fn waiting_line(module: &str, drain: &SupervisorDrain) -> String {
    let name = module_name(module);
    let left = clock(drain.ends_in_ms, true);
    let remaining = if (1..=1_000).contains(&drain.ends_in_ms) || drain.ends_in_ms == 60_000 {
        "is"
    } else {
        "are"
    };
    let named_module = || Value::thing_named(module, name);
    let Some(rows) = drain.waiting.as_ref().filter(|rows| !rows.is_empty()) else {
        return ck_phrase(
            phrase("drain_wait_general")
                .with_value("module", named_module())
                .with_value("left", Value::name(&left)),
            || {
                format!("{name} finishes the work it's doing before it restarts. {left} {remaining} left at most.")
            },
        );
    };
    let mut groups = Vec::new();
    for row in rows {
        let kind = work_kind(&row.kind);
        if let Some((_, count)) = groups.iter_mut().find(|(group, _)| *group == kind) {
            *count += 1;
        } else {
            groups.push((kind, 1_u64));
        }
    }
    let mut labels: Vec<_> = groups
        .into_iter()
        .map(|((kind, singular, plural), count)| {
            ck_phrase(
                phrase("drain_work_count")
                    .with_value("kind", Value::choice(kind))
                    .with_value("count", Value::count(count)),
                || format!("{count} {}", if count == 1 { singular } else { plural }),
            )
        })
        .collect();
    if let Some(more) = drain.more.filter(|more| *more > 0) {
        labels.push(ck_phrase(
            phrase("drain_work_more").with_value("count", Value::count(more)),
            || format!("{more} more"),
        ));
    }
    let labels = labels.join(", ");
    let oldest = &rows[0];
    let age = clock(oldest.since_ms, false);
    let (phase, subject) = match oldest.phase.as_deref() {
        Some("answer") => ("answer", "The oldest answer"),
        Some("tool") => ("tool", "The oldest tool call"),
        _ => ("other", if rows.len() == 1 { "It" } else { "The oldest" }),
    };
    ck_phrase(
        phrase("drain_wait_named")
            .with_value("module", named_module())
            .with_value("work", Value::name(&labels))
            .with_value("phase", Value::choice(phase))
            .with_value("age", Value::name(&age))
            .with_value("left", Value::name(&left)),
        || {
            format!("{name} waits for the current step of {labels} before it restarts. {subject} has been running for {age}; {left} {remaining} left at most.")
        },
    )
}

pub(super) fn legacy_line(name: &str, limit_ms: u64) -> String {
    let limit = clock(limit_ms, true);
    ck_phrase(
        phrase("drain_wait_legacy")
            .with_value("module", Value::name(name))
            .with_value("limit", Value::name(&limit)),
        || {
            format!("{name} finishes the work it's doing before it restarts. This can take up to {limit}.")
        },
    )
}

pub(in crate::setup) fn press_r() -> String {
    ck_phrase(phrase("drain_press_r"), || {
        "Press R to restart it now.".into()
    })
}

pub(in crate::setup) fn restarting_line(module: &str) -> String {
    let name = module_name(module);
    ck_phrase(
        phrase("drain_restarting_now").with_value("module", Value::thing_named(module, name)),
        || format!("Restarting {name} now. Only what it is writing is written again."),
    )
}
