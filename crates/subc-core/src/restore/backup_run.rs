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

#[derive(Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
enum PrepareCheck {
    Preparing { prepared_bytes: u64 },
}

pub(super) async fn prepared_bytes(
    route: &impl Route,
    run: &str,
    module: &str,
) -> Result<u64, Refusal> {
    let PrepareCheck::Preparing { prepared_bytes } = request(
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
