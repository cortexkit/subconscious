//! A line that can't be read is counted each time it is read. The tests put
//! such lines into the files to see which files the writer reads.

use super::*;
use cortexkit_test_support::ScratchDir;
use subc_control::{RunningImageAgreement, RunningImageEvidence};
use subc_protocol::Principal;

fn entry(seq: u64) -> ActivityEntry {
    ActivityEntry {
        seq,
        at_ms: 1_000 + seq * 10,
        daemon_incarnation: "before".into(),
        module: if seq.is_multiple_of(3) { "mail" } else { "git" }.into(),
        kind: if seq.is_multiple_of(2) {
            "git.pushed"
        } else {
            "git.fetched"
        }
        .into(),
        summary: format!("Entry {seq}"),
        subject: None,
        details: serde_json::Map::new(),
        actor: ActivityActor {
            principal: Principal::Direct,
            scope_owner: None,
            agent_id: seq.is_multiple_of(5).then(|| "agent".into()),
            run_id: None,
            flow_id: None,
            project_root: seq.is_multiple_of(4).then(|| PathBuf::from("/project")),
            workdir: None,
            project_id: None,
        },
    }
}

/// `None` writes a line that can't be read.
fn write_file(path: &Path, generation: u8, seqs: impl IntoIterator<Item = Option<u64>>) {
    let mut text = String::new();
    for seq in seqs {
        text += &seq.map_or("{\"seq\":".into(), |seq| {
            serde_json::to_string(&entry(seq)).unwrap()
        });
        text.push('\n');
    }
    std::fs::write(generation_path(path, generation), text).unwrap();
}

fn query(limit: u32) -> ActivityQueryRequest {
    serde_json::from_value(serde_json::json!({"op": "activity.query", "limit": limit})).unwrap()
}

async fn record(ledger: &ActivityLedger, padding: usize) -> ActivityEntry {
    let request = serde_json::from_value(serde_json::json!({
        "op": "activity.record", "kind": "git.pushed", "summary": "Pushed",
        "details": {"padding": "x".repeat(padding)},
    }))
    .unwrap();
    ledger
        .record("git".into(), request, entry(1).actor, 1)
        .await
        .unwrap()
}

fn started(ledger: &ActivityLedger, module: &str, build: &str) {
    ledger.module_started(
        module,
        RunningImageAgreement::Match {
            evidence: RunningImageEvidence::LinuxProcSha256 {
                digest: build.into(),
            },
        },
        None,
    );
}

/// Newest first.
async fn starts(ledger: &ActivityLedger) -> Vec<ActivityEntry> {
    let mut request = query(1_000);
    request.kind = Some("subc.module_started".into());
    ledger.query(request).await.unwrap().entries
}

/// The clock moves on with each append, so that no append is refused.
fn unlimited() -> WriterHooks {
    let clock = AtomicU64::new(0);
    WriterHooks {
        clock: Some(Arc::new(move || clock.fetch_add(100, Ordering::Relaxed))),
        ..Default::default()
    }
}

/// Append until the sink has started a new file, and return how many appends
/// that took.
async fn fill_until_next_file(ledger: &ActivityLedger, path: &Path) -> usize {
    let mut len = std::fs::metadata(path).unwrap().len();
    for appended in 1..1_000 {
        record(ledger, 4_000).await;
        let now = std::fs::metadata(path).unwrap().len();
        if now < len {
            return appended;
        }
        len = now;
    }
    panic!("the sink never started a new file");
}

#[tokio::test]
async fn activity_starts_of_modules_do_not_read_the_history_again() {
    let scratch = ScratchDir::new("activity-start-reads");
    let path = scratch.path().join("activity.jsonl");
    write_file(&path, 2, [Some(1), None, Some(2)]);
    write_file(&path, 1, [Some(3), None, Some(4)]);
    write_file(&path, 0, [Some(5), None, Some(6)]);
    let ledger = ActivityLedger::open(path.clone(), "reads".into());
    record(&ledger, 0).await;
    assert_eq!(ledger.read_errors(), 3, "opening reads each file once");

    for round in ["a", "a", "b"] {
        for module in 0..10 {
            started(&ledger, &format!("module-{module}"), round);
        }
        record(&ledger, 0).await;
    }
    assert_eq!(ledger.read_errors(), 3, "a start reads none of them again");
    assert_eq!(ledger.lifecycle_failures(), 0);
    let starts = starts(&ledger).await;
    assert_eq!(starts.len(), 20, "the second round changed nothing");
    let last = starts[0].details.clone();
    assert_eq!(last["old_evidence"]["digest"], "a");
    assert_eq!(last["new_evidence"]["digest"], "b");
}

#[tokio::test]
async fn activity_start_removed_by_retention_counts_as_none() {
    let scratch = ScratchDir::new("activity-start-retention");
    let path = scratch.path().join("activity.jsonl");
    write_file(&path, 0, [Some(1), None]);
    let two_files = ActivityConfig {
        max_total_mb: 2,
        ..Default::default()
    };
    let ledger = ActivityLedger::start_config(
        path.clone(),
        "retention".into(),
        QUEUE_CAPACITY,
        unlimited(),
        two_files,
    );
    started(&ledger, "worker", "a");
    fill_until_next_file(&ledger, &path).await;
    started(&ledger, "worker", "a");
    record(&ledger, 0).await;
    assert_eq!(
        ledger.read_errors(),
        1,
        "the older file isn't read again after it was renamed"
    );
    assert_eq!(
        starts(&ledger).await.len(),
        1,
        "its start entry still counts"
    );

    // The next new file pushes the one with the start entry out.
    fill_until_next_file(&ledger, &path).await;
    assert!(starts(&ledger).await.is_empty());
    started(&ledger, "worker", "a");
    record(&ledger, 0).await;
    let after_size = starts(&ledger).await;
    assert_eq!(after_size.len(), 1);
    assert!(after_size[0].details["old_evidence"].is_null());

    // Tighter bounds remove every older file at once.
    fill_until_next_file(&ledger, &path).await;
    ledger
        .configure(ActivityConfig {
            max_total_mb: 1,
            ..two_files
        })
        .await
        .unwrap();
    started(&ledger, "worker", "a");
    record(&ledger, 0).await;
    let after_settings = starts(&ledger).await;
    assert_eq!(after_settings.len(), 1);
    assert!(after_settings[0].seq > after_size[0].seq);
    assert!(after_settings[0].details["old_evidence"].is_null());
    assert_eq!(ledger.lifecycle_failures(), 0);
}
