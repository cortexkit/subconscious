//! The Backup and Restore provider's routed calls. Only the service can
//! extend the person's confirmation of the plan to a particular step.

use std::collections::{BTreeMap, BTreeSet};

use cortexkit_restore::{answer::CountRow, plan::PlanBackup};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};

use super::Refusal;

pub(super) trait Route {
    async fn call(&self, module: &str, body: Value) -> Result<Value, Refusal>;
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Source {
    pub name: String,
    pub device: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    #[serde(default)]
    pub this_computer: bool,
    pub newest: BackupHeader,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct BackupHeader {
    pub account_id: String,
    pub manifest_id: String,
    pub commit_hash: String,
    pub made_at_ms: u64,
    pub download_bytes: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub(super) struct Entry {
    pub id: String,
    pub module: String,
    pub version: Option<String>,
    pub formats: Option<BTreeMap<String, u64>>,
    pub download_bytes: Option<u64>,
    pub disk_bytes: Option<u64>,
    #[serde(default)]
    pub comes_back: Vec<CountRow>,
}

#[derive(Debug, Deserialize)]
pub(super) struct Inventory {
    pub backup: PlanBackup,
    pub entries: Vec<Entry>,
    pub download_bytes: Option<u64>,
    pub disk_bytes: Option<u64>,
    #[serde(flatten)]
    page: Page,
}

#[derive(Debug, Deserialize)]
struct Sources {
    computers: Vec<Source>,
    #[serde(flatten)]
    page: Page,
}

#[derive(Debug, Deserialize)]
struct Page {
    more: bool,
    next_cursor: Option<String>,
}

impl Page {
    fn next(&self, seen: &mut BTreeSet<String>) -> Result<Option<String>, Refusal> {
        if !self.more {
            return Ok(None);
        }
        self.next_cursor
            .clone()
            .filter(|cursor| !cursor.is_empty() && seen.insert(cursor.clone()))
            .map(Some)
            .ok_or_else(bad_reply)
    }
}

pub(super) fn bad_reply() -> Refusal {
    Refusal::new(
        "backup_unreadable",
        "CortexKit could not read the backup list or details. Try again.",
    )
}

pub(super) fn stale() -> Refusal {
    Refusal::new(
        "backup_changed",
        "That backup is no longer available. Choose a backup again.",
    )
}

pub(super) fn backup_refusal(code: &str) -> Refusal {
    match code {
        "unknown_operation" | "unknown_op" => Refusal::new(
            "update_first",
            "Backup and Restore on this computer is too old for this. Update CortexKit first.",
        ),
        "stale_selection" => stale(),
        "pin_lost" | "backup_pin_lost" => Refusal::from_module(code, "Backup and Restore lost access to this backup. Continue with the same backup when it's available again.", "engram"),
        _ => bad_reply(),
    }
}

pub(super) async fn request<T: DeserializeOwned>(
    route: &impl Route,
    op: &str,
    params: Value,
) -> Result<T, Refusal> {
    let reply = route
        .call("engram", json!({"method": op, "params": params}))
        .await?;
    if let Some(error) = reply.get("error") {
        return Err(backup_refusal(
            error
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
        .with_causes_from(Some(error))
        .with_causes_from(error.get("detail")));
    }
    serde_json::from_value(reply.get("result").cloned().unwrap_or(reply)).map_err(|_| bad_reply())
}

pub(super) async fn sources(route: &impl Route) -> Result<Vec<Source>, Refusal> {
    let mut result = Vec::new();
    let mut devices = BTreeSet::new();
    let mut cursors = BTreeSet::new();
    let mut params = json!({});
    loop {
        let reply: Sources = request(route, "engram.restore_sources", params).await?;
        for computer in reply.computers {
            if !devices.insert(computer.device.clone()) {
                return Err(bad_reply());
            }
            result.push(computer);
        }
        match reply.page.next(&mut cursors)? {
            Some(cursor) => params = json!({"cursor": cursor}),
            None => return Ok(result),
        }
    }
}

pub(super) async fn inventory(route: &impl Route, source: &Source) -> Result<Inventory, Refusal> {
    let mut params = json!({
        "device": source.device,
        "manifest_id": source.newest.manifest_id,
        "commit_hash": source.newest.commit_hash,
    });
    let mut result: Inventory = request(route, "engram.restore_inventory", params.clone()).await?;
    let header = &result.backup;
    if header.account_id != source.newest.account_id
        || header.device != source.device
        || header.manifest_id != source.newest.manifest_id
        || header.commit_hash != source.newest.commit_hash
        || header.made_at_ms != source.newest.made_at_ms
    {
        return Err(stale());
    }
    let mut cursors = BTreeSet::new();
    let mut next = result.page.next(&mut cursors)?;
    while let Some(cursor) = next {
        params["cursor"] = cursor.into();
        let page: Inventory = request(route, "engram.restore_inventory", params.clone()).await?;
        if page.backup != result.backup {
            return Err(stale());
        }
        merge_total(&mut result.download_bytes, page.download_bytes)?;
        merge_total(&mut result.disk_bytes, page.disk_bytes)?;
        result.entries.extend(page.entries);
        next = page.page.next(&mut cursors)?;
    }
    let mut entries = BTreeSet::new();
    if result
        .entries
        .iter()
        .any(|entry| !entries.insert(&entry.id))
    {
        return Err(bad_reply());
    }
    Ok(result)
}

fn merge_total(total: &mut Option<u64>, page: Option<u64>) -> Result<(), Refusal> {
    if let Some(page) = page {
        if total.is_some_and(|total| total != page) {
            return Err(bad_reply());
        }
        *total = Some(page);
    }
    Ok(())
}
