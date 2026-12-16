use std::{path::Path, time::Duration};

use serde_json::Value;
use subc_control::{ObservedHealthState, SupervisorHealthReport};

use super::{
    display_field, format_duration, health_operator_detail, health_record_age_secs,
    human_health_status, humanize_identifier, inline_views, next_step, print_help_footer,
    terminal_safe_string,
};

pub(super) fn observed_detail(entry: &Value) -> Option<String> {
    let observed = entry.get("observed")?;
    if observed["state"].as_str() != Some("unhealthy") {
        return None;
    }
    observed["detail"]
        .as_str()
        .filter(|detail| !detail.is_empty())
        .map(terminal_safe_string)
}

pub(super) fn cached_observed_detail(entry: &Value) -> Option<String> {
    entry.get("observed")?;
    let report: SupervisorHealthReport = serde_json::from_value(entry.clone()).ok()?;
    let observed = report.observed()?;
    if observed.state != ObservedHealthState::Unhealthy {
        return None;
    }
    observed
        .detail
        .as_deref()
        .filter(|detail| !detail.is_empty())
        .map(terminal_safe_string)
}

pub(super) fn list_health(module: &Value) -> String {
    let label = terminal_safe_string(&human_health_status(&display_field(module, "health")));
    match observed_detail(module) {
        Some(detail) => format!("{label}: {detail}"),
        None => label,
    }
}

pub(super) fn print_health_table(modules: &[Value], verbose: bool, subc: Option<&Path>) {
    if modules.is_empty() {
        println!("no supervised modules");
        let footer = [next_step(
            "ck module rescan",
            "to reconcile configured modules",
            subc,
        )];
        print_help_footer(&footer);
        return;
    }

    let id_width = modules
        .iter()
        .map(|module| display_field(module, "module_id").chars().count())
        .max()
        .unwrap_or(0);
    let status_width = modules
        .iter()
        .map(|module| {
            human_health_status(&display_field(module, "status"))
                .chars()
                .count()
        })
        .max()
        .unwrap_or(0);

    for module in modules {
        let id = display_field(module, "module_id");
        let status = human_health_status(&display_field(module, "status"));
        let mut details = vec![inline_views::health_readable_line(module)];
        // The module's operator text and the supervisor's counters are shown
        // only on request.
        if verbose {
            details.extend(health_operator_detail(module));
            let failures = module
                .get("consecutive_failures")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            details.push(format!("{failures} consecutive failures"));
            if let Some(action) = module
                .get("last_action")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                details.push(format!("last action {}", humanize_identifier(action)));
            }
            if let Some(age_s) = health_record_age_secs(module) {
                details.push(format!(
                    "record {} old",
                    format_duration(Duration::from_secs(age_s))
                ));
            }
        }
        let detail = details.join(" · ");
        println!("{id:<id_width$}  {status:<status_width$}  {detail}");
        if let Some(observed) = cached_observed_detail(module) {
            println!("  observed: {observed}");
        }
    }
}
