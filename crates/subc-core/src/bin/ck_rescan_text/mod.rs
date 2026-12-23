use serde_json::Value;

use super::{pending_field_lines, print_table, terminal_safe_string};

pub(super) fn preview_rescan_changed_label() -> &'static str {
    "would change (pending reload)"
}

pub(super) fn rescan_pending_lines(result: &Value) -> Vec<String> {
    result
        .get("changed_pending")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|module| {
            format!(
                "{} ({})",
                terminal_safe_string(
                    module
                        .get("module_id")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                ),
                pending_field_lines(module.get("fields").and_then(Value::as_array), false)
                    .join("; ")
            )
        })
        .collect()
}

fn rescan_live_lines(result: &Value) -> Vec<String> {
    result
        .get("changed_live")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|module| {
            let id = module.get("module_id")?.as_str()?;
            let fields = module
                .get("fields")?
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            Some(terminal_safe_string(&format!("{id} ({fields})")))
        })
        .collect()
}

pub(super) fn print_rescan_table(result: &Value) {
    let preview = result
        .get("preview")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !preview {
        print_applied_rescan_table(result);
        return;
    }

    let module_ids = |field: &str| {
        result
            .get(field)
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .map(terminal_safe_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|ids| !ids.is_empty())
    };
    let added = module_ids("added");
    let removed = module_ids("removed");
    let changed = module_ids("changed_pending_reload");
    let pending = rescan_pending_lines(result);
    let live = rescan_live_lines(result);
    let enabled = module_ids("enabled_changes");
    let restart_required = module_ids("restart_required");
    let warnings = result
        .get("capability_warnings")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(terminal_safe_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    if added.is_none()
        && removed.is_none()
        && changed.is_none()
        && pending.is_empty()
        && live.is_empty()
        && enabled.is_none()
        && restart_required.is_none()
        && warnings.is_empty()
    {
        let unchanged = result.get("unchanged").and_then(Value::as_u64).unwrap_or(0);
        println!("no changes: {unchanged} modules match subc.jsonc");
        return;
    }

    if let Some(ids) = added {
        println!("{}: {ids}", if preview { "would add" } else { "added" });
    }
    if let Some(ids) = removed {
        println!(
            "{}: {ids}",
            if preview { "would remove" } else { "removed" }
        );
    }
    if let Some(ids) = changed {
        println!("{}: {ids}", preview_rescan_changed_label());
    }
    for line in pending {
        println!("would change, pending: {line}");
    }
    for line in live {
        println!("would change now: {line}");
    }
    if let Some(ids) = enabled {
        println!(
            "{}: {ids}",
            if preview {
                "would change enabled state"
            } else {
                "changed enabled state"
            }
        );
    }
    if let Some(sections) = restart_required {
        println!("needs service restart: {sections}");
        println!("ignored sections: {sections}");
    }
    for warning in warnings {
        println!("warning: {warning}");
    }
}

fn print_applied_rescan_table(result: &Value) {
    let module_ids = |field: &str| {
        result
            .get(field)
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .map(terminal_safe_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|ids| !ids.is_empty())
            .unwrap_or_else(|| "-".to_string())
    };
    let mut rows = vec![
        vec!["added".to_string(), module_ids("added")],
        vec!["removed".to_string(), module_ids("removed")],
        vec![
            "changed-pending-reload".to_string(),
            module_ids("changed_pending_reload"),
        ],
        vec!["enabled-changed".to_string(), module_ids("enabled_changes")],
        vec![
            "unchanged".to_string(),
            result
                .get("unchanged")
                .and_then(Value::as_u64)
                .map(|count| count.to_string())
                .unwrap_or_else(|| "-".to_string()),
        ],
    ];
    let pending = rescan_pending_lines(result);
    if !pending.is_empty() {
        rows.insert(
            rows.len() - 1,
            vec!["changed, pending".to_string(), pending.join(", ")],
        );
    }
    let live = rescan_live_lines(result);
    if !live.is_empty() {
        rows.insert(
            rows.len() - 1,
            vec!["changed now".to_string(), live.join(", ")],
        );
    }
    print_table(&["change", "modules / count"], rows);
    if let Some(changed) = result
        .get("changed_pending_reload")
        .and_then(Value::as_array)
    {
        if !changed.is_empty() {
            println!(
                "restart deferred; apply with `ck module restart <id>` for each changed module"
            );
        }
    }
    if let Some(warnings) = result.get("capability_warnings").and_then(Value::as_array) {
        for warning in warnings.iter().filter_map(Value::as_str) {
            println!("warning: {}", terminal_safe_string(warning));
        }
    }
    let restart_required = module_ids("restart_required");
    if restart_required != "-" {
        println!("needs service restart: {restart_required}");
    }
}
