use super::*;
use ck_ui::{
    draw::{status_glyph, trunc},
    glyphs,
    model::Status,
    theme::{theme_for, Fg},
};

fn status(value: &str) -> Status {
    match value {
        "failing" | "unresponsive" => Status::Failed,
        other => Status::parse(other),
    }
}

/// The status of a health row, counting a stopped module as stopped.
fn row_status(module: &Value) -> Status {
    status(&super::health_cli::status_word(module))
}

fn role(text: &str, fg: Fg) -> String {
    let theme = theme_for(
        env::var("NO_COLOR").ok().as_deref(),
        env::var("CK_THEME").ok().as_deref(),
        None,
    );
    theme.foreground_text(text, fg)
}

fn glyph(status: Status) -> String {
    let (glyph, style) = status_glyph(status);
    role(
        &glyphs::text(glyph),
        style.fg.expect("status glyphs have a foreground role"),
    )
}

fn accepting_drain_label(module: &Value, state: &str) -> Option<&'static str> {
    (state == "draining" && module.get("accepting_drain").and_then(Value::as_bool) == Some(true))
        .then_some("draining (accepting)")
}

pub(super) fn module_state_label(module: &Value) -> String {
    let state = display_field(module, "state");
    accepting_drain_label(module, &state).map_or(state, str::to_owned)
}

pub(super) fn runtime_state_label(module: &Value, state: &str) -> String {
    accepting_drain_label(module, state).map_or_else(|| humanize_identifier(state), str::to_owned)
}

pub(super) fn status_cell(module: &Value, word: &str, inline: bool) -> String {
    let word = terminal_safe_string(word);
    if inline {
        let health = serde_json::from_value(module["health"].clone())
            .unwrap_or(subc_control::SupervisorHealthStatus::Unknown);
        let status = if super::module_status::stopped_reason(module)
            .is_some_and(|reason| reason.is_refusal())
        {
            Status::Stopped
        } else {
            ck_ui::live::map::module_status(&display_field(module, "state"), health)
        };
        format!("{} {word}", glyph(status))
    } else {
        word
    }
}

pub(super) fn health(modules: &[Value], verbose: bool) {
    if modules.is_empty() {
        println!("no supervised modules");
        return;
    }
    let groups = [
        (Status::Ok, "healthy"),
        (Status::Degraded, "degraded"),
        (Status::Failed, "unhealthy"),
        (Status::Starting, "starting"),
        (Status::Stopped, "stopped"),
        (Status::Unknown, "unknown"),
    ];
    let summary = groups
        .into_iter()
        .filter_map(|(group, word)| {
            let count = modules.iter().filter(|m| row_status(m) == group).count();
            (count > 0).then(|| format!("{} {count} {word}", glyph(group)))
        })
        .collect::<Vec<_>>()
        .join("    ");
    println!("   {summary}");
    if let Some(locked) = super::vault_lock::above_health(modules) {
        println!("   {locked}");
    }

    // Healthy rows add no warning to the summary. The existing --verbose flag
    // still lists every module, so no additional flag is needed.
    let rows = modules
        .iter()
        .filter(|m| verbose || row_status(m) != Status::Ok)
        .collect::<Vec<_>>();
    let id_width = rows
        .iter()
        .map(|m| display_width(&terminal_safe_string(&display_field(m, "module_id"))) + 1)
        .max()
        .unwrap_or(0)
        .max(18);
    let columns = terminal_size::terminal_size().map_or(100, |(w, _)| usize::from(w.0));
    for module in rows {
        let id = terminal_safe_string(&display_field(module, "module_id"));
        let mut detail = health_readable_line(module);
        // The module's operator text is shown only with --verbose.
        if let Some(operator) = health_operator_detail(module).filter(|_| verbose) {
            detail = format!("{detail} · {operator}");
        }
        let detail = activity::cell(&detail);
        let id = if env::var_os("NO_COLOR").is_some() {
            id
        } else {
            format!("\x1b[1m{id}\x1b[22m")
        };
        let padding = " ".repeat(id_width.saturating_sub(display_width(&id)));
        println!(
            "   {} {id}{padding}{}",
            glyph(row_status(module)),
            trunc(&detail, columns.saturating_sub(id_width + 5))
        );
        if let Some(observed) = super::health_cli::cached_observed_detail(module) {
            println!("     observed: {observed}");
        }
    }
}

pub(super) fn print_probe_metrics(metrics: Option<&mut Value>, verbose: bool) {
    let Some(metrics) = metrics.filter(|metrics| !metrics.is_null()) else {
        println!("  metrics: none");
        return;
    };
    // Keep the text order stable even if serde_json preserves insertion order.
    metrics.sort_all_objects();
    if verbose {
        super::print_metrics_tree(metrics, 1);
    } else {
        super::print_headline_metrics(metrics, 1);
    }
}

/// The human-readable health line for a health-list entry or a probe reply:
/// the module's `summary` when it sent one, then its cause in words, otherwise
/// the fixed line for its status. Never the module's operator `detail`.
pub(super) fn health_readable_line(entry: &Value) -> String {
    // A module stopped for an update has no health to report; say why it is
    // down and when it is due back, in the words `ck module list` uses.
    if let Some(until_ms) = super::module_status::update_hold_until_ms(entry) {
        return format!(
            "stopped for update (until {})",
            super::stop_for_update::local_clock_time(until_ms)
        );
    }
    if let Some(why) = super::module_status::stopped_text(entry) {
        return why;
    }
    if let Some(summary) = entry
        .get("summary")
        .and_then(Value::as_str)
        .filter(|summary| !summary.trim().is_empty())
    {
        return terminal_safe_string(summary);
    }
    if let Some(line) = entry
        .get("causes")
        .and_then(|causes| {
            serde_json::from_value::<Vec<cortexkit_causes::Cause>>(causes.clone()).ok()
        })
        .and_then(|causes| {
            let module = entry.get("module_id").and_then(Value::as_str).unwrap_or("");
            subc_core::prompt_words::cause_line(module, &causes)
        })
    {
        return terminal_safe_string(&line);
    }
    serde_json::from_value::<subc_control::SupervisorHealthStatus>(
        entry
            .pointer("/observed/module_status")
            .or_else(|| entry.get("status"))
            .cloned()
            .unwrap_or(Value::Null),
    )
    .unwrap_or(subc_control::SupervisorHealthStatus::Unknown)
    .plain_line()
    .to_string()
}
