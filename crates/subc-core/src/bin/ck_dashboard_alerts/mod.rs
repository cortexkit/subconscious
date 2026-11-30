use ck_ui::metrics::format_bytes;
use serde_json::Value;

// Requiring drops in every minute keeps occasional drops from raising an alert.
const FRAME_DROP_ALERT_REQUIRED_NONZERO_MINUTES: u64 = 10;

/// Alerts that do not already appear in the inline module summary stay on a
/// separate line. Omitting an empty line keeps a healthy dashboard scannable.
pub(super) fn dashboard_alerts_line(describe: &Value) -> Option<String> {
    let alerts = [
        dashboard_disk_alert(describe),
        dashboard_frame_drop_alert(describe),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    (!alerts.is_empty()).then(|| format!("alerts: {}", alerts.join(" · ")))
}

fn dashboard_disk_alert(describe: &Value) -> Option<String> {
    let disk = describe.get("disk")?;
    if !disk.get("low")?.as_bool()? {
        return None;
    }
    let free = format_bytes(disk.get("available_bytes")?.as_u64()?);
    Some(format!(
        "Low disk space ({free} free); CortexKit modules may fail to save"
    ))
}

fn dashboard_frame_drop_alert(describe: &Value) -> Option<String> {
    let counters = describe.get("counters")?.as_object()?;
    let nonzero_minutes = counters
        .get("module_frames_dropped_no_route_nonzero_minutes_last_10m")?
        .as_u64()?;
    if nonzero_minutes != FRAME_DROP_ALERT_REQUIRED_NONZERO_MINUTES {
        return None;
    }
    let drops = counters
        .get("module_frames_dropped_no_route_last_10m")?
        .as_u64()?;
    if drops == 0 {
        return None;
    }
    let top_module = counters
        .get("module_frames_dropped_no_route_by_module")
        .and_then(Value::as_object)
        .and_then(|modules| {
            modules
                .iter()
                .filter_map(|(module_id, count)| count.as_u64().map(|count| (module_id, count)))
                .max_by(|(left_id, left_count), (right_id, right_count)| {
                    left_count
                        .cmp(right_count)
                        .then_with(|| right_id.cmp(left_id))
                })
                .map(|(module_id, _)| module_id)
        })
        .map(String::as_str)
        .unwrap_or("unknown");
    Some(format!("frame drops ({drops} in 10m, top: {top_module})"))
}
