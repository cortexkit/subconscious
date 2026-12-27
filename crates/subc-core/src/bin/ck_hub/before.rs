//! What this computer has of its own, read before a join changes anything. The
//! registry answers from this computer alone, also without a hub.

use super::{json, Duration, Instant, ModuleCalls, Value};

const MEMORY: &str = "magic-context";
const APPROVALS: &str = "cingulate";
/// How many names one item lists.
const NAMES: usize = 20;
/// How long a module may take that isn't needed for the join.
const EXTRA_WAIT: Duration = Duration::from_secs(5);

pub(super) struct Before {
    /// Whether the registry has nothing at all, so that it joins without a review.
    pub(super) empty: bool,
    pub(super) items: Vec<Value>,
}

/// `None` if the registry's answer is missing or can't be understood.
pub(super) async fn read(calls: &mut impl ModuleCalls) -> Option<Before> {
    read_with_causes(calls).await.ok()
}

pub(super) async fn read_with_causes(calls: &mut impl ModuleCalls) -> Result<Before, Vec<Value>> {
    let snapshot = super::join::registry_call(calls, "agent.snapshot", json!({}))
        .await
        .map_err(|error| error.causes(super::REGISTRY))?;
    let listing = super::join::registry_call(calls, "enumerate", json!({}))
        .await
        .map_err(|error| error.causes(super::REGISTRY))?;
    let fonsos = snapshot["agents"].as_array().ok_or_else(Vec::new)?;
    // The listing also has references to projects of other computers.
    let projects: Vec<_> = listing["projects"]
        .as_array()
        .ok_or_else(Vec::new)?
        .iter()
        .filter(|project| project["refKind"] != "remote")
        .collect();
    let workspaces = listing["workspaces"].as_array().ok_or_else(Vec::new)?;

    // Retired Fonsos come along as history. People don't count them, but they
    // are something that this computer has.
    let living = fonsos.iter().filter(|fonso| fonso["status"] == "live");
    let mut items = vec![
        item("fonsos", living),
        item("projects", projects.iter().copied()),
        item("workspaces", workspaces.iter()),
    ];
    items.extend(workspace_memories(calls, workspaces).await);
    items.extend(permissions(calls).await);
    Ok(Before {
        empty: fonsos.is_empty() && projects.is_empty() && workspaces.is_empty(),
        items,
    })
}

fn item<'a>(kind: &str, rows: impl Iterator<Item = &'a Value> + Clone) -> Value {
    let names: Vec<_> = rows
        .clone()
        .filter_map(|row| row["name"].as_str())
        .take(NAMES)
        .collect();
    json!({"kind": kind, "count": rows.count(), "names": names})
}

/// Memories of the workspaces go out of sight with the old workspaces.
async fn workspace_memories(calls: &mut impl ModuleCalls, workspaces: &[Value]) -> Option<Value> {
    let deadline = Instant::now() + EXTRA_WAIT;
    let mut count = 0;
    let mut with_memories = Vec::new();
    for workspace in workspaces {
        let params = json!({"level": "workspace", "owner": workspace["workspaceId"].as_str()?});
        let left = deadline.saturating_duration_since(Instant::now());
        let stats = calls
            .read_within(left, MEMORY, "memories.stats", params)
            .await?;
        let total = body(&stats)["total"].as_u64()?;
        if total > 0 {
            count += total;
            with_memories.push(workspace);
        }
    }
    let names = item("workspace_memories", with_memories.into_iter());
    (count > 0).then(
        || json!({"kind": "workspace_memories", "count": count, "names": names["names"].clone()}),
    )
}

/// Lasting permissions that were given on this computer are asked again later.
async fn permissions(calls: &mut impl ModuleCalls) -> Option<Value> {
    let reply = calls
        .read_within(EXTRA_WAIT, APPROVALS, "permissions.list_all", json!({}))
        .await?;
    let modules = body(&reply)["modules"].as_array()?;
    let count = modules
        .iter()
        .filter_map(|module| module["grants"].as_array())
        .flatten()
        .filter(|grant| !grant["fleet"].is_null() && grant["effect"] != "deny")
        .count();
    // A module that keeps no list at all has no lasting permissions.
    let known = |module: &Value| matches!(module["status"].as_str(), Some("ok" | "unsupported"));
    if !modules.iter().all(known) {
        // One module didn't say what it has, so the number isn't known.
        return Some(json!({"kind": "permissions", "count": null}));
    }
    (count > 0).then(|| json!({"kind": "permissions", "count": count}))
}

fn body(reply: &Value) -> &Value {
    reply.get("result").unwrap_or(reply)
}
