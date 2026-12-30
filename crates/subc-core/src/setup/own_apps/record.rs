//! Lets only the participating legacy plugins step aside, for a time bounded
//! even when the connecting process or the machine stops without cleanup.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use super::{entries, entries::App, journal, protocol::Refusal};

const SCHEMA: &str = "ck.own-app/v1";
const MAX_BYTES: usize = 16 * 1024;
const RENEW_EVERY: Duration = Duration::from_secs(30);
const LEASE_MS: u64 = 120_000;

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Claim {
    pub(super) app: App,
    pub(super) config_dir: PathBuf,
    pub(super) parts: entries::Parts,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Marker {
    Moving,
    NewPlugin,
}

#[derive(Deserialize, Serialize)]
struct Record {
    schema: String,
    app: App,
    state: Marker,
    parts: Vec<String>,
    config_dirs: Vec<PathBuf>,
    since_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    until_ms: Option<u64>,
    move_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    old_entries: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data: Option<String>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn read(path: &Path) -> Result<Option<(Vec<u8>, Record)>, Refusal> {
    let bytes = entries::read(path).map_err(|_| error())?;
    bytes
        .map(|bytes| {
            if bytes.len() > MAX_BYTES {
                return Err(error());
            }
            let record: Record = serde_json::from_slice(&bytes).map_err(|_| error())?;
            if record.schema != SCHEMA {
                return Err(error());
            }
            Ok((bytes, record))
        })
        .transpose()
}

fn path(root: &Path, app: App) -> PathBuf {
    journal::directory(root).join(format!("{}.json", app.wire()))
}

fn error() -> Refusal {
    Refusal::new(
        "app_record_unavailable",
        "CortexKit couldn't write or read its record for the old plugins.",
    )
}

pub(super) fn marker(root: &Path, app: App) -> Result<Option<Marker>, Refusal> {
    read(&path(root, app)).map(|current| current.map(|(_, record)| record.state))
}

pub(super) fn publish(
    root: &Path,
    id: &str,
    claims: &[Claim],
    state: Marker,
) -> Result<(), Refusal> {
    write_records(root, id, claims, state, None)
}

pub(super) fn publish_switch(
    root: &Path,
    id: &str,
    claims: &[Claim],
    moved_data: bool,
) -> Result<(), Refusal> {
    write_records(
        root,
        id,
        claims,
        Marker::NewPlugin,
        Some(if moved_data { "moved" } else { "none" }),
    )
}

fn write_records(
    root: &Path,
    id: &str,
    claims: &[Claim],
    state: Marker,
    data: Option<&str>,
) -> Result<(), Refusal> {
    let now = now_ms();
    for claim in claims {
        let path = path(root, claim.app);
        let current = read(&path)?;
        if current
            .as_ref()
            .is_some_and(|(_, record)| record.move_id != id || record.app != claim.app)
        {
            return Err(error());
        }
        let old = current.as_ref().map(|(_, record)| record);
        // Even a retry of an incomplete command cannot turn a final marker
        // back into a legacy-plugin lease.
        if old.is_some_and(|record| record.state == Marker::NewPlugin) && state == Marker::Moving {
            return Err(error());
        }
        let record = Record {
            schema: SCHEMA.into(),
            app: claim.app,
            state,
            parts: [
                (claim.parts.aft, "aft"),
                (claim.parts.magic_context, "magic-context"),
            ]
            .into_iter()
            .filter(|(used, _)| *used)
            .map(|(_, part)| part.into())
            .collect(),
            config_dirs: vec![claim.config_dir.clone()],
            since_ms: old
                .filter(|record| record.state == state)
                .map_or(now, |record| record.since_ms),
            until_ms: (state == Marker::Moving).then(|| now.saturating_add(LEASE_MS)),
            move_id: id.into(),
            old_entries: (state == Marker::NewPlugin
                && !claim.parts.aft
                && !claim.parts.magic_context)
                .then(|| "none_known".into()),
            data: data.map(str::to_owned),
        };
        let text = serde_json::to_string(&record).map_err(|_| error())?;
        if text.len() > MAX_BYTES {
            return Err(error());
        }
        entries::apply(
            &path,
            current.as_ref().map(|(bytes, _)| bytes.as_slice()),
            &text,
        )
        .map_err(|_| error())?;
    }
    Ok(())
}

pub(super) fn erase_moving(root: &Path, id: &str, claims: &[Claim]) -> Result<(), Refusal> {
    for claim in claims {
        let path = path(root, claim.app);
        let Some((bytes, record)) = read(&path)? else {
            continue;
        };
        if record.move_id == id && record.state == Marker::Moving {
            entries::apply_delete(&path, &bytes).map_err(|_| error())?;
        }
    }
    Ok(())
}

pub(super) fn erase_switched(root: &Path, app: App, id: Option<&str>) -> Result<(), Refusal> {
    let path = path(root, app);
    if let Some((bytes, record)) = read(&path)? {
        if Some(record.move_id.as_str()) != id || record.state != Marker::NewPlugin {
            return Err(error());
        }
        entries::apply_delete(&path, &bytes).map_err(|_| error())?;
    }
    Ok(())
}

pub(super) struct Lease {
    task: tokio::task::JoinHandle<()>,
    state: Arc<Mutex<LeaseState>>,
}

#[derive(Default)]
struct LeaseState {
    stopped: bool,
    failed: bool,
}

impl Lease {
    pub(super) fn begin(root: PathBuf, id: String, claims: Vec<Claim>) -> Result<Self, Refusal> {
        publish(&root, &id, &claims, Marker::Moving)?;
        let state = Arc::new(Mutex::new(LeaseState::default()));
        let shared = Arc::clone(&state);
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(RENEW_EVERY).await;
                let mut state = shared.lock().unwrap_or_else(|poison| poison.into_inner());
                if state.stopped {
                    break;
                }
                if publish(&root, &id, &claims, Marker::Moving).is_err() {
                    state.failed = true;
                    break;
                }
            }
        });
        Ok(Self { task, state })
    }

    pub(super) fn check(&self) -> Result<(), Refusal> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.failed {
            Err(error())
        } else {
            Ok(())
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .stopped = true;
        self.task.abort();
    }
}
