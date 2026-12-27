use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;
use subc_control::restore::{
    manifest::{How, RestoreMember},
    plan::{LostHere, Plan, PlanModule},
};

use subc_protocol::operator_review::{OperatorReviewEntry, OperatorReviewSection};

use super::{Refusal, Result};

const MAX_NAMED_IDS: usize = 200;
const MAX_PLAN_MODULES: usize = 256;
const MAX_DISPLAY_NAME: usize = 64;

pub(crate) const PLAN_FORM: Refusal =
    Refusal::new("invalid_plan", "The restore plan is not valid.");

pub(crate) enum InstalledRelease {
    Current {
        version: String,
        rules: Option<RestoreMember>,
    },
    Older,
    OtherMaker,
    Unverified,
}

pub(crate) fn validate_plan(
    plan: &Plan,
    installed: &BTreeMap<String, InstalledRelease>,
) -> Result<()> {
    let order = plan
        .modules
        .iter()
        .enumerate()
        .map(|(i, row)| (row.module.as_str(), i))
        .collect::<BTreeMap<_, _>>();
    if plan.modules.len() > MAX_PLAN_MODULES
        || plan.modules.len() != order.len()
        || plan.here.machine_id.is_empty()
        || plan.backup.manifest_id.is_empty()
        || plan.backup.account_id.is_empty()
        || plan.backup.device.is_empty()
        || plan
            .secrets
            .keys()
            .any(|id| !order.contains_key(id.as_str()))
        || plan
            .settings
            .as_ref()
            .is_some_and(|settings| !sha256(&settings.plan_sha256))
    {
        return Err(PLAN_FORM);
    }
    let mut missing = Vec::new();
    let mut old = Vec::new();
    for (i, row) in plan.modules.iter().enumerate() {
        if !valid_id(&row.module)
            || row.version.is_empty()
            || (row.how == How::Nothing && !row.entries.is_empty())
            // Without an entry nothing is prepared, so nothing could delete it.
            || (row.entries.is_empty() && !row.lost_here.is_empty())
            || row
                .after
                .iter()
                .any(|id| !valid_id(id) || order.get(id.as_str()).is_some_and(|j| *j >= i))
            || row
                .entries
                .iter()
                .any(|id| id.is_empty() || id.chars().any(char::is_control))
            || row.entries.iter().collect::<BTreeSet<_>>().len() != row.entries.len()
            || !row.lost_here.iter().all(valid_loss)
        {
            return Err(PLAN_FORM);
        }
        let Some(release) = installed.get(&row.module) else {
            missing.push(row.module.clone());
            continue;
        };
        let secrets = plan
            .secrets
            .get(&row.module)
            .map(Vec::as_slice)
            .unwrap_or_default();
        match release {
            InstalledRelease::Current { version, rules }
                if row.version == *version
                    && matches_release(row, secrets, plan, rules.as_ref()) => {}
            InstalledRelease::OtherMaker
                if matches!(row.how, How::Copy | How::Nothing)
                    && row.after.is_empty()
                    && aside(row).is_some_and(|paths| paths.is_empty())
                    && secrets.is_empty() => {}
            InstalledRelease::Older => old.push(row.module.clone()),
            _ => {
                return Err(Refusal::new(
                    "plan_not_genuine",
                    "The restore plan disagrees with the signed release.",
                )
                .with_detail(json!({"module": row.module})))
            }
        }
    }
    if !missing.is_empty() {
        return Err(Refusal::new(
            "not_installed",
            "The restore plan names modules that aren't installed.",
        )
        .with_detail(json!({"modules": missing})));
    }
    if !old.is_empty() {
        return Err(Refusal::new(
            "update_first",
            "Update these modules before bringing the backup back.",
        )
        .with_detail(json!({"modules": old})));
    }
    Ok(())
}

fn matches_release(
    row: &PlanModule,
    secrets: &[String],
    plan: &Plan,
    rules: Option<&RestoreMember>,
) -> bool {
    let Some(rules) = rules else {
        return row.how == How::Nothing
            && row.after.is_empty()
            && row.replaces == Default::default()
            && aside(row).is_some_and(|paths| paths.is_empty())
            && secrets.is_empty();
    };
    let how = if plan.joined {
        rules.how_joined.unwrap_or(rules.how)
    } else {
        rules.how
    };
    row.how == how
        && row.after == rules.after
        && row.replaces == rules.replaces
        && aside(row).as_ref() == Some(&rules.aside)
        && secrets == rules.secrets
        && (plan.this_computer || row.entries.iter().all(|id| !rules.entries.contains_key(id)))
}

fn aside(row: &PlanModule) -> Option<Vec<String>> {
    match row.extra.get("aside") {
        Some(value) => serde_json::from_value(value.clone()).ok(),
        None => Some(Vec::new()),
    }
}

pub(super) fn sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

fn valid_loss(row: &LostHere) -> bool {
    if row.what.as_str() == "unreadable" {
        return row.ids.is_empty()
            && row.names.is_none()
            && row.count.is_none()
            && row.ids_sha256.is_none();
    }
    if row.ids.is_empty()
        || row.ids.len() > MAX_NAMED_IDS
        || row.ids.iter().collect::<BTreeSet<_>>().len() != row.ids.len()
        || row
            .ids
            .iter()
            .any(|id| id.is_empty() || id.chars().any(char::is_control))
        || row
            .names
            .as_ref()
            .is_some_and(|names| names.len() != row.ids.len())
    {
        return false;
    }
    let listed = row.ids.len() as u64;
    let count = row.count.unwrap_or(listed);
    match row.ids_sha256.as_deref() {
        None => count == listed,
        Some(digest) => listed == MAX_NAMED_IDS as u64 && count > listed && sha256(digest),
    }
}

pub(super) fn display_name(name: &str) -> String {
    let safe = name
        .chars()
        .filter(|ch| subc_protocol::manifest::is_display_safe_char(*ch));
    let name: String = safe.take(MAX_DISPLAY_NAME).collect();
    name.trim().to_owned()
}

/// The day and time on this computer's clock, as a person would write them.
pub(super) fn local_time(ms: u64) -> String {
    use chrono::{DateTime, Local, Utc};
    i64::try_from(ms)
        .ok()
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .map_or_else(
            || "an unknown day".into(),
            |at| {
                at.with_timezone(&Local)
                    .format("%-d %B %Y, %H:%M")
                    .to_string()
            },
        )
}

/// How a number of things is worded to a person.
pub fn counted(what: &str, count: u64) -> String {
    let plural = match what {
        "fonsos" => "Fonsos",
        "quick_sessions" => "quick sessions",
        "sign_ins" => "sign-ins",
        "memories" if count == 1 => return "1 memory".into(),
        "chats" | "automations" | "profiles" | "projects" | "workspaces" | "packages"
        | "connections" | "permissions" | "answers" | "removals" | "devices" | "credentials"
        | "memories" | "notes" | "records" | "settings" | "files" => what,
        _ => return format!("{count} other data"),
    };
    let word = plural.strip_suffix('s').filter(|_| count == 1);
    format!("{count} {}", word.unwrap_or(plural))
}

fn lost_name(plan: &Plan) -> Option<String> {
    plan.lost
        .as_ref()
        .map(|lost| display_name(&lost.name))
        .filter(|name| !name.is_empty())
}

pub(crate) fn question(plan: &Plan) -> String {
    let when = local_time(plan.backup.made_at_ms);
    let lost = lost_name(plan);
    let what = match &lost {
        _ if plan.this_computer => "this computer".into(),
        Some(name) => format!("“{name}” onto this computer"),
        None => "the backed-up computer onto this computer".into(),
    };
    let back = plan
        .modules
        .iter()
        .filter(|row| !row.entries.is_empty())
        .count();
    let mut question = format!("Bring back {what} from its backup of {when}? ");
    question += &match back {
        1 => "1 module comes back.".into(),
        _ => format!("{back} modules come back."),
    };
    if plan.removes_lost_computer() {
        let name = lost.unwrap_or_else(|| "The old computer".into());
        question += &format!(" {name} leaves your account and can't read new backups.");
    }
    if plan
        .settings
        .as_ref()
        .is_some_and(|settings| settings.changes != 0)
    {
        question += " The backup's settings replace yours.";
    }
    let mut kinds = BTreeMap::<&str, u64>::new();
    for row in plan.modules.iter().flat_map(|row| &row.lost_here) {
        *kinds.entry(row.what.as_str()).or_default() += row.count.unwrap_or(row.ids.len() as u64);
    }
    let unreadable = kinds.remove("unreadable").is_some();
    if !kinds.is_empty() {
        let kinds: Vec<_> = kinds.iter().map(|(what, n)| counted(what, *n)).collect();
        question += &format!(" This is deleted here: {}.", kinds.join(", "));
    }
    if unreadable {
        question +=
            " What's here can't be read. It's kept for 30 days, and the backup takes its place.";
    }
    question
}

/// Everything behind the question, for the devices that show a review: which
/// backup it is, and each thing by itself that is deleted here.
pub(crate) fn review_sections(plan: &Plan) -> Vec<OperatorReviewSection> {
    let entry = |label: String, detail: String| OperatorReviewEntry {
        label,
        detail: Some(detail),
    };
    let short = |id: &str| display_name(&id.chars().take(8).collect::<String>());
    let mut backup = vec![entry("Backup".into(), short(&plan.backup.manifest_id))];
    if let Some(name) = lost_name(plan) {
        backup.push(entry("Computer".into(), name));
    }
    let leaves = plan
        .lost
        .as_ref()
        .and_then(|lost| lost.account_device.as_deref());
    if let Some(entry_id) = leaves {
        backup.push(entry("Leaves your account".into(), short(entry_id)));
    }
    let mut deleted = Vec::new();
    for row in &plan.modules {
        let module = crate::cortexkit_modules::display_name(&row.module).unwrap_or(&row.module);
        for lost in &row.lost_here {
            if lost.what.as_str() == "unreadable" {
                deleted.push(entry(
                    module.into(),
                    "What's here can't be read. It's kept for 30 days.".into(),
                ));
                continue;
            }
            let kind = counted(lost.what.as_str(), 1);
            let kind = kind.trim_start_matches("1 ");
            for (index, id) in lost.ids.iter().enumerate() {
                let name = lost.names.as_ref().map_or("", |names| &names[index]);
                let label = [name, id]
                    .map(display_name)
                    .into_iter()
                    .find(|label| !label.is_empty())
                    .unwrap_or_else(|| "Without a name".into());
                deleted.push(entry(label, format!("{kind}, {module}")));
            }
            let more = lost
                .count
                .unwrap_or_default()
                .saturating_sub(lost.ids.len() as u64);
            if more > 0 {
                let label = format!("{} more", counted(lost.what.as_str(), more));
                deleted.push(entry(label, module.into()));
            }
        }
    }
    let mut sections = vec![OperatorReviewSection {
        heading: "The backup".into(),
        entries: backup,
    }];
    // A section of a review has at most 1000 entries.
    sections.extend(deleted.chunks(1000).map(|entries| OperatorReviewSection {
        heading: "Deleted on this computer".into(),
        entries: entries.to_vec(),
    }));
    sections
}
