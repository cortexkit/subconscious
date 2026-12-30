use super::*;
use cortexkit_test_support::ScratchDir;
use serde_json::json;

const NOTES: &[u8] = br#"{"schema":1,"component":"z-quick","versions":[{"version":"2.0.0","published_at":"2026-12-30T12:15:00Z","notes":"- A repair."}]}"#;

fn asset(bytes: &[u8]) -> Asset {
    Asset {
        url: "https://example.test/notes".into(),
        sha256: format!("{:x}", Sha256::digest(bytes)),
        bytes: bytes.len(),
    }
}

#[test]
fn upgrade_check_notes_reject_wrong_digest_component_or_oversize_and_use_verified_cache() {
    let cache = ScratchDir::new("upgrade-notes-cache");
    let valid = asset(NOTES);
    let deadline = Instant::now() + NOTES_WINDOW;
    let tampered = std::str::from_utf8(NOTES)
        .unwrap()
        .replace("repair", "change");
    assert_eq!(tampered.len(), NOTES.len());
    let read = |asset: &Asset, bytes: &[u8]| {
        read_one(asset, "z-quick", Some(&cache), deadline, &|_, _| {
            Some(bytes.to_vec())
        })
    };
    assert!(read(&valid, tampered.as_bytes()).is_none());
    assert!(read(
        &Asset {
            bytes: valid.bytes + 1,
            ..valid.clone()
        },
        NOTES
    )
    .is_none());
    let over = [NOTES, &vec![b' '; MAX_BYTES]].concat();
    assert!(read(&asset(&over), &over).is_none());
    assert!(
        read_one(&valid, "a-slow", Some(&cache), deadline, &|_, _| Some(
            NOTES.to_vec()
        ))
        .is_none()
    );
    assert!(!cache.join(&valid.sha256).exists());

    let check = read_one(&valid, "z-quick", Some(&cache), deadline, &|url, _| {
        assert_eq!(url, valid.url);
        Some(NOTES.to_vec())
    });
    assert!(check.is_some());
    assert_eq!(fs::read(cache.join(&valid.sha256)).unwrap(), NOTES);
    assert!(
        read_one(&valid, "z-quick", Some(&cache), deadline, &|_, _| panic!(
            "a verified cache hit needs no download"
        ))
        .is_some()
    );
    let stale = cache.join("0".repeat(64));
    fs::write(&stale, b"old").unwrap();
    prune(&cache, &BTreeSet::from([valid.sha256.clone()]), deadline);
    assert!(!stale.exists());
    assert!(cache.join(valid.sha256).exists());
}

#[tokio::test]
async fn upgrade_check_notes_share_one_deadline_and_keep_the_files_that_arrived() {
    assert_eq!(NOTES_WINDOW, Duration::from_secs(10));
    let quick = asset(NOTES);
    let mut slow = asset(NOTES);
    slow.url = "https://slow.test/notes".into();
    let (release, parked) = std::sync::mpsc::channel::<()>();
    let parked = std::sync::Mutex::new(parked);
    let (started, both) = std::sync::mpsc::channel();
    let result = time::timeout(
        Duration::from_secs(1),
        load(
            BTreeMap::from([("a-slow".into(), slow), ("z-quick".into(), quick)]),
            None,
            BTreeSet::new(),
            Duration::from_millis(150),
            move |url, _| {
                if url == "https://slow.test/notes" {
                    started.send(()).unwrap();
                    let _ = parked.lock().unwrap().recv();
                    None
                } else {
                    // A sequential downloader would never get here before the deadline.
                    Some(NOTES.to_vec())
                }
            },
        ),
    )
    .await;
    drop(release);
    both.try_recv().expect("the slow request started");
    let files = result.expect("optional notes must not hold up the check");
    assert_eq!(files.into_keys().collect::<Vec<_>>(), ["z-quick"]);
}

fn row(id: &str, count: usize, line: &str) -> UpgradeCheckRow {
    let entries: Vec<_> = (1..=count)
        .rev()
        .map(|n| json!({"version":format!("1.0.{n}"), "published_at":"2026-12-30T12:15:00Z", "notes":line}))
        .collect();
    serde_json::from_value(json!({
        "id":id, "name":id, "from":"1.0.0", "to":"2.0.0", "finish":"module_restart",
        "notes_url":null, "changelog":{"entries":entries}
    }))
    .unwrap()
}

#[test]
fn upgrade_check_report_keeps_at_most_ten_sections_and_marks_the_cut() {
    let mut rows = [row("example", 13, "A repair.")];
    fit_report(&mut rows, REPORT_NOTES_BYTES);
    let notes = rows[0].changelog.as_ref().unwrap();
    assert_eq!(notes.entries.len(), 10);
    assert_eq!(notes.entries.first().unwrap().version, "1.0.13");
    assert_eq!(notes.entries.last().unwrap().version, "1.0.4");
    assert!(notes.earlier_missing);
}

#[test]
fn upgrade_check_report_trims_largest_notes_first_before_dropping_a_changelog() {
    let mut rows = [row("small", 2, "A"), row("large", 2, &"\\\"".repeat(80))];
    let original_small = rows[0].changelog.clone();
    let original_newest = rows[1].changelog.as_ref().unwrap().entries[0].clone();
    fit_report(&mut rows, 650);
    assert_eq!(rows[0].changelog, original_small);
    let large = rows[1].changelog.as_ref().unwrap();
    assert_eq!(large.entries, [original_newest]);
    assert!(large.earlier_missing);
    fit_report(&mut rows, 240);
    assert_eq!(rows[0].changelog.as_ref().unwrap().entries.len(), 1);
    assert_eq!(rows[1].id, "large");
    assert!(rows[1].changelog.is_none());
}

#[test]
fn upgrade_check_report_notes_fit_the_aggregate_json_limit() {
    let escaped = "\\\"".repeat(8192);
    let mut rows: Vec<_> = (0..8).map(|id| row(&id.to_string(), 7, &escaped)).collect();
    fit_report(&mut rows, REPORT_NOTES_BYTES);
    let encoded = rows
        .iter()
        .filter_map(|row| row.changelog.as_ref())
        .map(|notes| {
            serde_json::to_string(&json!({"changelog":notes}))
                .unwrap()
                .len()
                - 1
        })
        .sum::<usize>();
    let limit = 1024 * 1024;
    assert!(encoded <= limit);
    assert!(
        encoded > limit - 33 * 1024,
        "trimming must use the full budget"
    );
    assert_eq!(rows.len(), 8);
    assert!(rows.iter().all(|row| row
        .changelog
        .as_ref()
        .is_some_and(|notes| notes.earlier_missing)));
}
