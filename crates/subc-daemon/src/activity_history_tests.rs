//! A line that can't be read is counted each time it is read. The tests put
//! such lines into the files to see which files the writer or a query reads.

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

/// Every filter, alone and together with others.
fn filters() -> Vec<ActivityQueryRequest> {
    let all = query(0);
    vec![
        all.clone(),
        ActivityQueryRequest {
            agent: Some("agent".into()),
            ..all.clone()
        },
        ActivityQueryRequest {
            project: Some("/project".into()),
            ..all.clone()
        },
        ActivityQueryRequest {
            module: Some("mail".into()),
            ..all.clone()
        },
        ActivityQueryRequest {
            kind: Some("git.pushed".into()),
            ..all.clone()
        },
        ActivityQueryRequest {
            since_ms: Some(1_120),
            ..all.clone()
        },
        ActivityQueryRequest {
            until_ms: Some(1_200),
            ..all.clone()
        },
        ActivityQueryRequest {
            module: Some("mail".into()),
            kind: Some("git.pushed".into()),
            since_ms: Some(1_050),
            until_ms: Some(1_290),
            ..all.clone()
        },
        ActivityQueryRequest {
            kind: Some("no.match".into()),
            ..all
        },
    ]
}

/// What a query has to answer: every entry of every file, filtered, sorted by
/// `seq` and cut to the limit, but not between two entries with one number.
fn expected(path: &Path, request: &ActivityQueryRequest) -> Vec<ActivityEntry> {
    let mut entries: Vec<ActivityEntry> = (0..=ActivityConfig::default().retention().keep)
        .filter_map(|generation| std::fs::read_to_string(generation_path(path, generation)).ok())
        .flat_map(|text| {
            text.lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect::<Vec<ActivityEntry>>()
        })
        .filter(|entry| {
            let wants = |filter: Option<bool>| filter.unwrap_or(true);
            wants(
                request
                    .agent
                    .as_ref()
                    .map(|v| entry.actor.agent_id.as_ref() == Some(v)),
            ) && wants(
                request
                    .project
                    .as_ref()
                    .map(|v| entry.actor.project_root.as_ref() == Some(v)),
            ) && wants(request.module.as_ref().map(|v| entry.module == *v))
                && wants(request.kind.as_ref().map(|v| entry.kind == *v))
                && wants(request.since_ms.map(|v| entry.at_ms >= v))
                && wants(request.until_ms.map(|v| entry.at_ms <= v))
                && wants(request.cursor.map(|v| entry.seq < v))
        })
        .collect();
    entries.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.seq));
    if let Some(last) = (request.limit as usize)
        .checked_sub(1)
        .and_then(|last| entries.get(last))
        .map(|entry| entry.seq)
    {
        entries.retain(|entry| entry.seq >= last);
    } else if request.limit == 0 {
        entries.clear();
    }
    entries
}

fn bytes(entries: &[ActivityEntry]) -> Vec<u8> {
    serde_json::to_vec(entries).unwrap()
}

/// Compares each filter with each limit and cursor against `expected`.
async fn assert_replies(ledger: &ActivityLedger, path: &Path, highest: u64) {
    for filter in filters() {
        for limit in [0, 1, 2, 7, 1_000, u32::MAX] {
            for cursor in std::iter::once(None).chain((0..=highest + 1).map(Some)) {
                let request = ActivityQueryRequest {
                    limit,
                    cursor,
                    ..filter.clone()
                };
                let expected = expected(path, &request);
                let reply = ledger.query(request.clone()).await.unwrap();
                assert_eq!(bytes(&reply.entries), bytes(&expected), "{request:?}");
                assert_eq!(reply.cursor, expected.last().map(|entry| entry.seq));
            }
        }
    }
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

#[tokio::test]
async fn activity_page_reads_only_the_files_it_needs() {
    let scratch = ScratchDir::new("activity-page-reads");
    let path = scratch.path().join("activity.jsonl");
    for generation in 0..5_u8 {
        let first = 41 - 10 * u64::from(generation);
        write_file(
            &path,
            generation,
            std::iter::once(None).chain((first..first + 10).map(Some)),
        );
    }
    let ledger = ActivityLedger::open(path, "page".into());
    let seqs = |reply: &ActivityQueryResponse| -> Vec<u64> {
        reply.entries.iter().map(|entry| entry.seq).collect()
    };
    let page = |cursor, limit| {
        let ledger = ledger.clone();
        async move {
            let before = ledger.read_errors();
            let reply = ledger
                .query(ActivityQueryRequest {
                    cursor,
                    ..query(limit)
                })
                .await
                .unwrap();
            (seqs(&reply), ledger.read_errors() - before)
        }
    };
    ledger.query(query(0)).await.unwrap();
    assert_eq!(ledger.read_errors(), 5, "opening reads each file once");
    assert_eq!(page(None, 3).await, (vec![50, 49, 48], 1));
    assert_eq!(page(None, 10).await, ((41..=50).rev().collect(), 1));
    assert_eq!(page(None, 11).await, ((40..=50).rev().collect(), 2));
    // The files above the cursor are left out, also the one that begins at it.
    assert_eq!(page(Some(21), 3).await, (vec![20, 19, 18], 1));
    assert_eq!(page(Some(3), 100).await, (vec![2, 1], 1));
    assert_eq!(page(Some(1), 100).await, (vec![], 0));
}

/// The writer can't append while a query opens its files, so it opens only those
/// that can have a part in the reply.
#[tokio::test]
async fn activity_query_opens_only_the_files_it_needs() {
    let scratch = ScratchDir::new("activity-opened-files");
    let path = scratch.path().join("activity.jsonl");
    for generation in 0..5_u8 {
        let first = 41 - 10 * u64::from(generation);
        write_file(&path, generation, (first..first + 10).map(Some));
    }
    let ledger = ActivityLedger::open(path.clone(), "opened".into());
    let opened = |request: &ActivityQueryRequest| -> Vec<u8> {
        let guard = ledger.shared.lock().unwrap();
        let read = guard.as_ref().unwrap().capture_read(request).unwrap();
        read.files.iter().map(|file| file.kept.generation).collect()
    };
    let page = |cursor, limit| ActivityQueryRequest {
        cursor,
        ..query(limit)
    };
    assert_eq!(opened(&page(None, 0)), [0_u8; 0]);
    assert_eq!(opened(&page(None, 1)), [0]);
    assert_eq!(opened(&page(None, 10)), [0]);
    assert_eq!(opened(&page(None, 11)), [0, 1]);
    // How many entries of the file with the cursor lie below it isn't known.
    assert_eq!(opened(&page(Some(35), 3)), [1, 2]);
    assert_eq!(opened(&page(Some(21), 3)), [3]);
    // A filter may match nothing in the newer files.
    let filtered = ActivityQueryRequest {
        module: Some("mail".into()),
        ..page(Some(21), 3)
    };
    assert_eq!(opened(&filtered), [3, 4]);

    // A file that changed behind the writer may hold any number.
    write_file(&path, 4, [Some(99)]);
    assert_eq!(opened(&page(None, 1)), [0, 1, 2, 3, 4]);
}

/// The next page starts below the last number of this one. A page that ended
/// between two entries with one number would leave the second one out for good.
#[tokio::test]
async fn activity_page_never_ends_between_two_entries_with_one_number() {
    let scratch = ScratchDir::new("activity-tied-page");
    let path = scratch.path().join("activity.jsonl");
    // An older service couldn't read number 10 and gave it out again.
    let mut again = entry(10);
    again.daemon_incarnation = "older version".into();
    write_file(&path, 0, (9..=265).map(Some));
    let mut text = std::fs::read_to_string(&path).unwrap();
    text += &(serde_json::to_string(&again).unwrap() + "\n");
    std::fs::write(&path, text).unwrap();

    let ledger = ActivityLedger::open(path, "tied".into());
    let first = ledger.query(query(256)).await.unwrap();
    let tied: std::collections::BTreeSet<_> = first
        .entries
        .iter()
        .filter(|entry| entry.seq == 10)
        .map(|entry| entry.daemon_incarnation.as_str())
        .collect();
    assert_eq!(
        tied,
        std::collections::BTreeSet::from(["before", "older version"])
    );
    assert_eq!((first.entries.len(), first.cursor), (257, Some(10)));
    let second = ledger
        .query(ActivityQueryRequest {
            cursor: first.cursor,
            ..query(256)
        })
        .await
        .unwrap();
    assert_eq!(second.entries, [entry(9)]);
}

#[tokio::test]
async fn activity_pages_through_several_files_equal_one_large_page() {
    let scratch = ScratchDir::new("activity-pages");
    let path = scratch.path().join("activity.jsonl");
    write_file(&path, 3, (1..=9).map(Some));
    write_file(&path, 2, [None, None]);
    write_file(&path, 1, (10..=17).map(Some).chain([None]));
    write_file(&path, 0, [Some(18), None, Some(20), Some(21)]);
    // One more restart, and entries of the running service.
    drop(ActivityLedger::open(path.clone(), "earlier".into()));
    let ledger = ActivityLedger::open(path.clone(), "pages".into());
    for _ in 0..5 {
        record(&ledger, 0).await;
    }
    assert_replies(&ledger, &path, 26).await;
    for filter in filters() {
        let whole = ledger
            .query(ActivityQueryRequest {
                limit: 1_000,
                ..filter.clone()
            })
            .await
            .unwrap()
            .entries;
        for limit in [1, 2, 3, 8] {
            let mut paged = Vec::new();
            let mut cursor = None;
            loop {
                let reply = ledger
                    .query(ActivityQueryRequest {
                        limit,
                        cursor,
                        ..filter.clone()
                    })
                    .await
                    .unwrap();
                if reply.entries.is_empty() {
                    break;
                }
                cursor = reply.cursor;
                paged.extend(reply.entries);
            }
            assert_eq!(bytes(&paged), bytes(&whole), "limit {limit}, {filter:?}");
        }
    }
}

#[tokio::test]
async fn activity_query_is_exact_when_sequence_numbers_are_out_of_order() {
    for files in [
        // Numbers given out twice, inside one file and across two.
        vec![vec![4, 5, 6, 7, 5, 6, 8], vec![1, 2, 3]],
        vec![vec![5, 6, 7, 8], vec![1, 2, 3, 4, 5, 6]],
        // Falling numbers, and an older file with higher ones.
        vec![vec![9, 8, 7], vec![4, 5, 6]],
        vec![vec![1, 2, 3], vec![4, 5, 6], vec![7, 8]],
        vec![(1..=40).chain(20..=30).collect(), (15..=25).collect()],
    ] {
        let scratch = ScratchDir::new("activity-disorder");
        let path = scratch.path().join("activity.jsonl");
        let highest = *files.iter().flatten().max().unwrap();
        for (generation, seqs) in (0_u8..).zip(files) {
            write_file(&path, generation, seqs.into_iter().map(Some));
        }
        let ledger = ActivityLedger::open(path.clone(), "disorder".into());
        assert_replies(&ledger, &path, highest).await;
        record(&ledger, 0).await;
        assert_replies(&ledger, &path, highest + 1).await;
    }
}

#[tokio::test]
async fn activity_query_reads_a_file_that_changed_behind_the_writer() {
    let scratch = ScratchDir::new("activity-changed-file");
    let path = scratch.path().join("activity.jsonl");
    write_file(&path, 1, (1..=3).map(Some));
    write_file(&path, 0, (4..=6).map(Some));
    let ledger = ActivityLedger::open(path.clone(), "changed".into());
    ledger.query(query(1)).await.unwrap();
    write_file(&path, 1, [Some(1), Some(9)]);
    assert_replies(&ledger, &path, 9).await;
}
