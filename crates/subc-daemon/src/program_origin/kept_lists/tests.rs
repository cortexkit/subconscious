use super::*;

use std::{path::PathBuf, sync::atomic::Ordering};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use ed25519_dalek::Signer;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::super::unstamped::tests::{
    component, release_test_sandbox, signing_key, watch_evidence_reads,
};

/// Keep a signed list with this date. Lists of the same date and content have
/// the same bytes.
fn keep(root: &Path, date: u64, components: &Value) -> PathBuf {
    let list = serde_json::to_vec(&json!({
        "schema": 1, "channel": "alpha", "generated_at_ms": date, "components": components,
    }))
    .unwrap();
    let signature = STANDARD.encode(signing_key().sign(&list).to_bytes());
    kept::stage_generation(root, &list, &signature).unwrap()
}

#[test]
fn module_starts_read_every_list_and_check_each_signature_once() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::module_starts_read_every_list_and_check_each_signature_once"
    )) else {
        return;
    };
    let path = sandbox.join(if cfg!(windows) {
        "ck-widget.exe"
    } else {
        "ck-widget"
    });
    std::fs::write(&path, b"release").unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let identity = subc_os::retained_file_identity(&file).unwrap();
    let program = CapturedProgram::read(&path, &path, &file, identity).unwrap();
    let digest = format!("{:x}", Sha256::digest(b"release"));
    let widget = |version: &str, digest: &str| json!({"widget": component(json!(version), "ck-widget", digest)});

    let root = sandbox.join("index");
    let first = keep(&root, 1, &widget("1.0.0", &digest));
    let second = keep(&root, 2, &widget("2.0.0", &"0".repeat(64)));
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = reads.clone();
    watch_evidence_reads(move |_| {
        seen.fetch_add(1, Ordering::Relaxed);
    });
    let starts = |seen_ms| look_up(ReleaseRule::Lists { seen_ms }, &root, &program);
    let work = || {
        (
            reads.swap(0, Ordering::Relaxed),
            SIGNATURE_CHECKS.swap(0, Ordering::Relaxed),
        )
    };

    for _ in 0..5 {
        let ReleaseLookup::Match(evidence) = starts(0) else {
            panic!("an older list names the program, and nothing withdrew it");
        };
        assert_eq!(evidence.current_generation, second);
    }
    assert_eq!(work(), (10, 2));

    // What the lists say is still decided at each start.
    assert!(matches!(starts(3), ReleaseLookup::NoMatch));
    assert_eq!(work(), (2, 0));

    // A new list counts at the next start, here one that withdraws the version.
    let mut withdrawn = widget("3.0.0", &"0".repeat(64));
    withdrawn["widget"]["min_version"] = json!("2.0.0");
    let third = keep(&root, 3, &withdrawn);
    assert!(matches!(starts(0), ReleaseLookup::NoMatch));
    assert_eq!(work(), (3, 1));

    // So does one that is gone or no longer has the bytes we signed.
    std::fs::remove_dir_all(root.join(third)).unwrap();
    assert!(matches!(starts(0), ReleaseLookup::Match(_)));
    let changed = root.join(first).join("index.json");
    let mut bytes = std::fs::read(&changed).unwrap();
    bytes.push(b' ');
    std::fs::write(&changed, bytes).unwrap();
    assert!(matches!(starts(0), ReleaseLookup::NoMatch));
    assert_eq!(work(), (4, 1));

    // The memory is free again a minute after the last start.
    forget_unused(Instant::now() + KEEP_CHECKED);
    assert!(CHECKED.lock().unwrap().is_empty());
}
