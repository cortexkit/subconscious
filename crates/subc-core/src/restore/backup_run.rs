use cortexkit_restore::plan::PlanModule;
use serde::Deserialize;
use serde_json::json;

use super::{
    backup::{bad_reply, request, Route},
    Refusal,
};

#[derive(Deserialize)]
struct Ready {
    ready: bool,
}

pub(super) async fn ready(route: &impl Route, run: &str) -> Result<(), Refusal> {
    let reply: Ready = request(route, "engram.restore_ready", json!({"restore_run":run})).await?;
    if !reply.ready {
        return Err(not_ready());
    }
    Ok(())
}

pub(super) fn not_ready() -> Refusal {
    Refusal::new("backup_not_ready", "Backup and Restore couldn't make this backup ready. Check your connection before continuing.")
}

#[derive(Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub(super) enum Preparation {
    Preparing {
        bytes_done: Option<u64>,
        bytes_total: Option<u64>,
    },
    /// Backup and Restore gives the folder's digest to the service, not to `ck`.
    Prepared {},
}

pub(super) fn missing_bytes(planned: u64, prepared: u64) -> u64 {
    planned.saturating_sub(prepared)
}

/// What is still missing of the backup for all modules but `own`. Backup and Restore
/// counts one module per call. A module without entries doesn't come from the backup.
/// One that it can't answer for counts whole: its own step says what is wrong with it.
pub(super) async fn missing_of_others(
    route: &impl Route,
    run: &str,
    modules: &[PlanModule],
    own: &str,
) -> u64 {
    let mut missing = 0_u64;
    for row in modules {
        if row.module == own || row.entries.is_empty() {
            continue;
        }
        let prepared = prepared_bytes(route, run, &row.module).await.unwrap_or(0);
        missing = missing.saturating_add(missing_bytes(row.bytes.unwrap_or(0), prepared));
    }
    missing
}

#[cfg(test)]
#[test]
fn restore_prepare_space_counts_only_missing_complete_bytes() {
    assert_eq!(missing_bytes(10, 8), 2);
    assert_eq!(missing_bytes(10, 0), 10);
    assert_eq!(missing_bytes(10, 11), 0);
}

pub(super) async fn prepare(
    route: &impl Route,
    run: &str,
    module: &str,
) -> Result<Preparation, Refusal> {
    request(
        route,
        "engram.restore_prepare",
        json!({"restore_run":run, "module":module}),
    )
    .await
}

/// The phase says `prepared` if the folder from an earlier attempt can be used again.
#[derive(Deserialize)]
struct PrepareCheck {
    prepared_bytes: u64,
}

pub(super) async fn prepared_bytes(
    route: &impl Route,
    run: &str,
    module: &str,
) -> Result<u64, Refusal> {
    let PrepareCheck { prepared_bytes } = request(
        route,
        "engram.restore_prepare",
        json!({
            "restore_run":run, "module":module, "check_only":true,
        }),
    )
    .await?;
    Ok(prepared_bytes)
}

#[derive(Deserialize)]
struct Finished {
    released: bool,
}

pub(super) async fn finish(route: &impl Route, run: &str) -> Result<(), Refusal> {
    let reply: Finished =
        request(route, "engram.restore_finish", json!({"restore_run":run})).await?;
    if !reply.released {
        return Err(bad_reply());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
