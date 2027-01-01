//! The Backup and Restore provider's routed calls. Only the service can
//! extend the person's confirmation of the plan to a particular step.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use cortexkit_restore::{answer::CountRow, plan::PlanBackup};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use subc_control::restore::{RestoreSourceReply, RestoreSourceRequest};
use tokio::time::{sleep, timeout_at, Instant};

use super::{control, host::Local, recovery_key, Refusal};

type Recovery<'a> = Option<(&'a recovery_key::Prompt, &'a Local)>;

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
    /// The computer was taken out of the backup, or was set up anew under another entry.
    /// Its backups can still be restored; this tells two rows with the same name apart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removed: bool,
    pub newest: BackupHeader,
}

pub(super) fn display_name(name: &str) -> String {
    let safe: String = name
        .chars()
        .filter(|ch| subc_protocol::manifest::is_display_safe_char(*ch))
        .take(64)
        .collect();
    safe.trim().to_owned()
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

const MAX_PAGES: usize = 200;
const MAX_ROWS: usize = 10_000;

impl Page {
    fn next(&self, seen: &mut BTreeSet<String>, rows: usize) -> Result<Option<String>, Refusal> {
        if rows > MAX_ROWS {
            return Err(bad_reply());
        }
        if !self.more {
            return Ok(None);
        }
        if seen.len() + 1 >= MAX_PAGES {
            return Err(bad_reply());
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
        code if recovery_key::needed(code) => recovery_key::needed_refusal(code),
        "no_backup" => Refusal::new(code, "Your account has no cloud backup."),
        "unknown_operation" | "unknown_op" => Refusal::new(
            "update_first",
            "Backup and Restore on this computer is too old for this. Update CortexKit first.",
        ),
        "stale_selection" => stale(),
        "wrong_account" => Refusal::new(code, "The backup is from a different account. Choose a backup from this account."),
        "restore_backup_unavailable" => Refusal::from_module(code, "This backup is no longer available. Choose another one and make a new plan.", "engram"),
        "restore_keys_missing" => Refusal::from_module(code, "Backup and Restore can't open this backup yet, because its keys aren't in Credential Vault. Check that Credential Vault runs and is unlocked, then continue.", "engram"),
        "folder_unreadable" => Refusal::from_module(code, "Backup and Restore couldn't read the data it had fetched. Continue to fetch it again.", "engram"),
        "run_unknown" => Refusal::from_module(code, "Backup and Restore couldn't confirm that this restore is still going on. Run ck restore --status to check.", "engram"),
        "restore_pin_lost" => Refusal::from_module(code, "Backup and Restore lost access to this backup. Continue with the same backup when it's available again.", "engram"),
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
    decode_reply(reply)
}

fn decode_reply<T: DeserializeOwned>(reply: Value) -> Result<T, Refusal> {
    if let Some(error) = reply.get("error") {
        return Err(request_refusal(error));
    }
    serde_json::from_value(reply.get("result").cloned().unwrap_or(reply)).map_err(|_| bad_reply())
}

fn request_refusal(error: &Value) -> Refusal {
    let code = error["code"].as_str().unwrap_or_default();
    backup_refusal(code)
        .with_causes_from(Some(error))
        .with_causes_from(error.get("detail"))
}

fn backup_intro(op: &str, error: &Value) -> Option<String> {
    if op != "engram.restore_sources" || error["code"].as_str() != Some("needs_recovery_key") {
        return None;
    }
    let backup = error["detail"]["backup"].as_object()?;
    let started_by = backup
        .get("startedBy")
        .and_then(Value::as_str)
        .map(display_name)
        .filter(|name| !name.is_empty());
    let since = backup
        .get("sinceMs")
        .and_then(Value::as_u64)
        .and_then(super::cli::backup_day);
    let first = "Your account has a cloud backup.";
    Some(match (started_by, since) {
        (Some(name), Some(day)) => format!("{first} {name} started it on {day}."),
        (None, Some(day)) => format!("{first} It was started on {day}."),
        (Some(name), None) => format!("{first} {name} started it."),
        (None, None) => first.into(),
    })
}

#[test]
fn restore_repairs_ask_about_a_cloud_backup_only_when_confirmed() {
    let cases: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/restore-before-key.json")).unwrap();
    let intro = |error: &Value| backup_intro("engram.restore_sources", error);
    let question = |key| recovery_key::account_question(intro(&cases[key]).as_deref()).join("\n");
    let day = super::cli::backup_day(1798286400000).unwrap();
    let new_question = "To see its backups, type the 24 words of your recovery key. They aren't shown while you type.";
    assert_eq!(
        question("both"),
        format!(
            "Your account has a cloud backup. Study Computer started it on {day}.\n{new_question}"
        )
    );
    assert_eq!(
        question("since_only"),
        format!("Your account has a cloud backup. It was started on {day}.\n{new_question}")
    );
    assert_eq!(
        question("empty"),
        format!("Your account has a cloud backup.\n{new_question}")
    );
    assert_eq!(
        question("without_detail"),
        "Type the 24 words of your recovery key. They aren't shown while you type."
    );
    let dirty = format!("Study\u{001b} Computer{}", "x".repeat(80));
    let only_name =
        intro(&json!({"code":"needs_recovery_key","detail":{"backup":{"startedBy":dirty}}}));
    assert_eq!(
        only_name.unwrap(),
        format!(
            "Your account has a cloud backup. Study Computer{} started it.",
            "x".repeat(50)
        )
    );
    let none = request_refusal(&cases["no_backup"]);
    assert_eq!(none.to_string(), "Your account has no cloud backup.");
    assert!(!recovery_key::needed(&none.code));
}

async fn request_with_key<T: DeserializeOwned>(
    route: &impl Route,
    op: &str,
    params: Value,
    recovery: Recovery<'_>,
) -> Result<T, Refusal> {
    let reply = route
        .call("engram", json!({"method": op, "params": &params}))
        .await;
    let intro = reply
        .as_ref()
        .ok()
        .and_then(|reply| backup_intro(op, &reply["error"]));
    let first = reply.and_then(decode_reply);
    match (first, recovery) {
        (Err(reason), Some((prompt, host)))
            if reason.code != "no_backup"
                && (recovery_key::needed(&reason.code)
                    || reason
                        .causes
                        .iter()
                        .any(|cause| recovery_key::needed(&cause.code))) =>
        {
            prompt.supply(host, reason, intro.as_deref()).await?;
            // Retry this page, not the pages that have already been read.
            request(route, op, params).await
        }
        (first, _) => first,
    }
}

pub(super) async fn sources(
    route: &impl Route,
    recovery: Recovery<'_>,
) -> Result<Vec<Source>, Refusal> {
    let mut result = Vec::new();
    let mut devices = BTreeSet::new();
    let mut cursors = BTreeSet::new();
    let mut params = json!({});
    loop {
        let reply: Sources =
            request_with_key(route, "engram.restore_sources", params, recovery).await?;
        for computer in reply.computers {
            if !devices.insert(computer.device.clone()) {
                return Err(bad_reply());
            }
            result.push(computer);
        }
        match reply.page.next(&mut cursors, result.len())? {
            Some(cursor) => params = json!({"cursor": cursor}),
            None => return Ok(result),
        }
    }
}

pub(super) async fn inventory(
    route: &impl Route,
    source: &Source,
    recovery: Recovery<'_>,
) -> Result<Inventory, Refusal> {
    let mut params = json!({
        "device": source.device,
        "manifest_id": source.newest.manifest_id,
        "commit_hash": source.newest.commit_hash,
    });
    let mut result: Inventory =
        request_with_key(route, "engram.restore_inventory", params.clone(), recovery).await?;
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
    let mut next = result.page.next(&mut cursors, result.entries.len())?;
    while let Some(cursor) = next {
        params["cursor"] = cursor.into();
        let page: Inventory =
            request_with_key(route, "engram.restore_inventory", params.clone(), recovery).await?;
        if page.backup != result.backup {
            return Err(stale());
        }
        merge_total(&mut result.download_bytes, page.download_bytes)?;
        merge_total(&mut result.disk_bytes, page.disk_bytes)?;
        result.entries.extend(page.entries);
        next = page.page.next(&mut cursors, result.entries.len())?;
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

/// Backup and Restore reports the exact backup before replying. Ask again on
/// each retry so a restarted service also gets the report.
pub(super) async fn confirmed_inventory(
    host: &Local,
    source: &Source,
    recovery: Recovery<'_>,
) -> Result<(Inventory, RestoreSourceReply), Refusal> {
    let read = || async {
        let inventory = inventory(host, source, recovery).await?;
        let mut facts = host
            .client
            .restore_source(&RestoreSourceRequest::new(inventory.backup.clone()))
            .await
            .map_err(control::explain)?;
        if let Some(lost) = facts
            .lost
            .as_mut()
            .filter(|lost| lost.account_device.is_none())
        {
            // This labels the confirmed backup; the account list alone tells us what may leave.
            lost.name = display_name(&source.name);
        }
        Ok::<_, Refusal>((inventory, facts))
    };
    let first = match read().await {
        Err(error) if error.code == "plan_not_confirmed" => error,
        result => return result,
    };
    let started = Instant::now();
    let deadline = started + Duration::from_secs(30);
    let retry = async {
        let mut last = first;
        loop {
            let attempt = timeout_at(deadline, async {
                sleep(Duration::from_millis(250)).await;
                read().await
            })
            .await;
            match attempt {
                Ok(Err(error)) if error.code == "plan_not_confirmed" => last = error,
                Ok(result) => return result,
                Err(_) => return Err(last),
            }
        }
    };
    tokio::pin!(retry);
    tokio::select! {
        biased;
        result = &mut retry => result,
        () = tokio::time::sleep_until(started + Duration::from_secs(3)) => {
            eprintln!("Waiting for CortexKit to confirm the backup and the computers in your account.");
            retry.await
        }
    }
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

#[cfg(test)]
#[test]
fn restore_lists_refuse_another_page_or_more_than_ten_thousand_rows() {
    let mut seen = BTreeSet::new();
    for page in 1..200 {
        let next = Page {
            more: true,
            next_cursor: Some(page.to_string()),
        };
        assert!(next.next(&mut seen, page).unwrap().is_some());
    }
    let extra = Page {
        more: true,
        next_cursor: Some("unique".into()),
    };
    assert!(extra.next(&mut seen, 200).is_err());
    let last = Page {
        more: false,
        next_cursor: None,
    };
    assert_eq!(last.next(&mut seen, 10_000).unwrap(), None);
    assert!(last.next(&mut seen, 10_001).is_err());
}
