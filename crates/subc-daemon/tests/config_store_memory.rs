use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

use serde_json::json;
use subc_config::{raw_digest, ApprovalChannel, Changeset, Generation, InputVector, RecordedValue};
use subc_daemon::config_store::{
    testing::TestSupport, CommitKind, ConfigStore, DeliverySnapshot, HistoryEntry, Snapshot,
    StoreBody, StoreState, Tuple, STORE_FILE,
};
use subc_os::config_keychain::{testing::FileKeyStore, StoreKey};
use subc_protocol::config::{ConfigDeclareRequest, ConfigStatus, ConfigView};

#[allow(unsafe_code)]
mod counter {
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        sync::atomic::{AtomicUsize, Ordering::Relaxed},
    };

    // This binary runs only one test. Count requested bytes, not resident memory.
    static LIVE: AtomicUsize = AtomicUsize::new(0);
    static PEAK: AtomicUsize = AtomicUsize::new(0);

    struct CountingAllocator;

    #[global_allocator]
    static ALLOCATOR: CountingAllocator = CountingAllocator;

    fn add(bytes: usize) {
        PEAK.fetch_max(LIVE.fetch_add(bytes, Relaxed) + bytes, Relaxed);
    }

    // SAFETY: Allocation operations are forwarded unchanged to System.
    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() {
                add(layout.size());
            }
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            LIVE.fetch_sub(layout.size(), Relaxed);
            unsafe { System.dealloc(ptr, layout) };
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            let ptr = unsafe { System.realloc(ptr, layout, size) };
            if !ptr.is_null() {
                if size >= layout.size() {
                    add(size - layout.size());
                } else {
                    LIVE.fetch_sub(layout.size() - size, Relaxed);
                }
            }
            ptr
        }
    }

    pub fn live() -> usize {
        LIVE.load(Relaxed)
    }

    pub fn reset_peak() {
        PEAK.store(live(), Relaxed);
    }

    pub fn peak() -> usize {
        PEAK.load(Relaxed)
    }
}

const MODULES: usize = 25;
const GENERATIONS: u64 = 23;

fn open(root: &Path, key: &Path) -> ConfigStore {
    TestSupport::new(root.to_owned(), Some(key.to_owned()))
        .unwrap()
        .open()
        .unwrap()
}

fn populate(root: &Path, tuples: &[Tuple]) -> (PathBuf, bool) {
    let key = root.join("test-key");
    FileKeyStore::open(&key)
        .unwrap()
        .create(StoreKey::new([42; 32]))
        .unwrap();
    let mut store = open(root, &key);
    for id in 1..=GENERATIONS {
        // One intervening approval has different inputs; the later approvals return to the original ones.
        let value = if id == 12 { "b" } else { "a" };
        let configuration: Snapshot = tuples
            .iter()
            .map(|tuple| {
                (
                    tuple.module.clone(),
                    RecordedValue::new(json!(value.repeat(13_250))),
                )
            })
            .collect();
        let mut delivery = DeliverySnapshot::default();
        for tuple in tuples {
            delivery.declarations.insert(
                tuple.module.clone(),
                ConfigDeclareRequest::new(
                    json!({"type": "object", "description": value.repeat(11_850)}),
                    "settings.jsonc",
                    Vec::new(),
                ),
            );
            delivery.modules.insert(
                tuple.module.clone(),
                ConfigView::new(
                    0,
                    json!(value.repeat(1_200)),
                    BTreeMap::new(),
                    Vec::new(),
                    ConfigStatus::Active,
                ),
            );
        }
        let mut changeset = Changeset::new();
        if id == 1 {
            changeset.apply_plan = json!("c".repeat(742_000));
        }
        let entry = HistoryEntry {
            generation: Generation::new(
                id,
                ApprovalChannel::OsPrompt,
                raw_digest(b"fixture-plan"),
                InputVector::default(),
                changeset,
            ),
            kind: if id == 1 {
                CommitKind::Stamp
            } else {
                CommitKind::Approved
            },
            approval_id: format!("fixture-{id}"),
            outcome: "pending".to_owned(),
            tuples: tuples.iter().cloned().collect(),
            project_outcomes: Default::default(),
            configuration: configuration.clone().into(),
            delivery: Some(delivery),
        };
        assert_eq!(
            store
                .commit_generation(entry, configuration.clone(), configuration, id)
                .unwrap(),
            id
        );
        if id <= 2 {
            // Keep active and recovery pointers while the other generations fill recent history.
            store.record_delivery(&tuples[0], id, true).unwrap();
        }
    }
    let body = store.body().unwrap();
    assert_eq!(body.generations.len() as u64, GENERATIONS);
    (key, shares_equal_payloads(body))
}

fn shares_equal_payloads(body: &StoreBody) -> bool {
    let first = &body.generations[&1];
    let middle = &body.generations[&12];
    let last = &body.generations[&GENERATIONS];
    let declarations = |id| {
        &body.generations[&id]
            .delivery
            .as_ref()
            .unwrap()
            .declarations
    };
    std::ptr::eq(&*first.configuration, &*last.configuration)
        && !std::ptr::eq(&*middle.configuration, &*last.configuration)
        && std::ptr::eq(&*body.approved, &*last.configuration)
        && std::ptr::eq(&**body.observed.as_ref().unwrap(), &*last.configuration)
        && std::ptr::eq(declarations(1), declarations(GENERATIONS))
        && !std::ptr::eq(declarations(12), declarations(GENERATIONS))
}

fn body_copy_shares_history(body: &StoreBody) -> bool {
    let mut copy = body.clone();
    let same_changeset = std::ptr::eq(
        &body.generations[&1].generation.changeset,
        &copy.generations[&1].generation.changeset,
    );
    let last = copy.generations.get_mut(&GENERATIONS).unwrap();
    last.outcome = "copied".to_owned();
    let original = &body.generations[&GENERATIONS];
    same_changeset
        && original.outcome != last.outcome
        && std::ptr::eq(
            &original.delivery.as_ref().unwrap().declarations,
            &last.delivery.as_ref().unwrap().declarations,
        )
}

fn admit_releases(store: &mut ConfigStore, tuples: &[Tuple]) {
    for (index, tuple) in tuples.iter().enumerate() {
        let body = store.body().unwrap();
        let last = &body.generations[&body.last_generation];
        let mut snapshot = (*body.approved).clone();
        let program_path = format!("/example/{}/run", tuple.module);
        let program_key = json!({"Program": {"module": tuple.module, "path": program_path}});
        let raw = raw_digest(tuple.module.as_bytes());
        let programs = Snapshot::from([(
            program_key.to_string(),
            RecordedValue::new(json!({
                "state": {"state": "present", "digest": raw},
                "value": {"kind": "value", "value": {"path": program_path, "raw": raw}},
            })),
        )]);
        snapshot.extend(programs.clone());
        let mut changeset = Changeset::new();
        changeset
            .launch_manifests
            .insert(tuple.module.clone(), json!({}));
        let entry = HistoryEntry {
            generation: Generation::new(
                0,
                ApprovalChannel::Release,
                raw,
                InputVector::default(),
                changeset,
            ),
            kind: CommitKind::Approved,
            approval_id: "release-fixture".to_owned(),
            outcome: "approved".to_owned(),
            tuples: Default::default(),
            project_outcomes: Default::default(),
            configuration: snapshot.clone().into(),
            delivery: last.delivery.clone(),
        };
        assert_eq!(
            store
                .commit_test_release(entry, snapshot, &tuple.module, programs)
                .unwrap(),
            GENERATIONS + 1 + index as u64
        );
    }
}

#[test]
fn sealed_history_memory_and_bytes() {
    let rig = cortexkit_test_support::ScratchDir::new("config-store-memory");
    let executable = env::current_exe().unwrap();
    // The isolated key store accepts only `ckdev-` executables.
    // Cargo gives test executables names with underscores.
    if !executable
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("ckdev-")
    {
        let isolated = rig.join(format!("ckdev-store-memory{}", env::consts::EXE_SUFFIX));
        fs::copy(executable, &isolated).unwrap();
        assert!(Command::new(isolated)
            .args(["--exact", "sealed_history_memory_and_bytes", "--nocapture"])
            .status()
            .unwrap()
            .success());
        return;
    }
    let tuples: Vec<_> = (0..MODULES)
        .map(|module| Tuple {
            module: format!("module-{module:02}"),
            project: None,
        })
        .collect();
    let (key, shared_after_commit) = populate(rig.path(), &tuples);
    let path = rig.join(STORE_FILE);
    let file_size = fs::metadata(&path).unwrap().len() as usize;
    let before_digest = raw_digest(&fs::read(&path).unwrap());

    let baseline = counter::live();
    counter::reset_peak();
    let mut store = open(rig.path(), &key);
    let load_live = counter::live() - baseline;
    let load_peak = counter::peak() - baseline;
    assert_eq!(store.status().state, StoreState::Stamped);
    assert!(!store.status().anchor_pending);
    let shared_after_load = shares_equal_payloads(store.body().unwrap());

    counter::reset_peak();
    let start = Instant::now();
    for tuple in &tuples {
        store.record_delivery(tuple, GENERATIONS, true).unwrap();
    }
    let elapsed = start.elapsed();
    let commit_live = counter::live() - baseline;
    let commit_peak = counter::peak() - baseline;
    let body = store.body().unwrap();
    assert!(body.versions.iter().all(|(_, versions)| {
        versions.active == Some(GENERATIONS) && versions.pending.is_none()
    }));
    let shared_after_ack = shares_equal_payloads(body);
    let shared_across_body_copies = body_copy_shares_history(body);
    let after_digest = raw_digest(&fs::read(&path).unwrap());
    println!("file={file_size} load_live={load_live} load_peak={load_peak} commit_live={commit_live} commit_peak={commit_peak} mean_commit={:?}", elapsed / MODULES as u32);
    println!("before={before_digest:?} after={after_digest:?}");

    counter::reset_peak();
    let start = Instant::now();
    admit_releases(&mut store, &tuples);
    let elapsed = start.elapsed();
    let release_live = counter::live() - baseline;
    let release_peak = counter::peak() - baseline;
    assert_eq!(
        store.body().unwrap().last_generation,
        GENERATIONS + MODULES as u64
    );
    println!(
        "release_file={} release_live={release_live} release_peak={release_peak} mean_release={:?}",
        fs::metadata(path).unwrap().len(),
        elapsed / MODULES as u32
    );

    // Both fingerprints were produced by subc-daemon 0.80.1 with the same test key.
    // The final envelope also binds all the earlier ones through previous_digest.
    assert_eq!(
        before_digest.as_str(),
        "sha256:90f5bc155e63fd7146169b52cb7c58378d73b8a927ab425bdcb200c6f378a774"
    );
    assert_eq!(
        after_digest.as_str(),
        "sha256:0e605eb6b378cc0dfc8f949a78cca8941a8d5c4397645e145b056c5725f9a213"
    );
    let failed_sharing: Vec<_> = [
        ("generation commit", shared_after_commit),
        ("load", shared_after_load),
        ("ACK commit", shared_after_ack),
        ("body copy", shared_across_body_copies),
    ]
    .into_iter()
    .filter_map(|(when, shared)| (!shared).then_some(when))
    .collect();
    assert!(
        failed_sharing.is_empty(),
        "payloads were not shared after: {failed_sharing:?}"
    );
    assert!(load_live <= 5 * 1024 * 1024 && commit_live <= 5 * 1024 * 1024);
    assert!(
        commit_peak <= 2 * file_size,
        "ACK peak {commit_peak} exceeds twice the {file_size}-byte store"
    );
}
