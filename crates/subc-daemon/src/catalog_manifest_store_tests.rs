use super::*;

fn read(path: &Path) -> io::Result<Records> {
    read_file(path).map(|(records, _)| records)
}

fn store(path: &Path, records: Records) -> io::Result<Records> {
    write_if_changed(path, records, None)
}

fn record(id: &str) -> Arc<Record> {
    Arc::new(Record::Registration {
        sequence: 0,
        declaration: Box::new(Declaration {
            manifest: ModuleManifest::builder(id, "0.1.0").build(),
            control_ops: vec![],
        }),
    })
}

#[test]
fn catalog_manifest_store_rejects_wrong_module_and_oversize_file() {
    let root = cortexkit_test_support::ScratchDir::new("catalog-store-read");
    let path = root.join("manifests.json");
    store(
        &path,
        BTreeMap::from([
            ("accepted".into(), record("accepted")),
            ("wrong-id".into(), record("accepted")),
        ]),
    )
    .unwrap();
    assert_eq!(
        read(&path).unwrap().keys().cloned().collect::<Vec<_>>(),
        ["accepted"]
    );
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(MAX_STORE_BYTES as u64 + 1)
        .unwrap();
    assert!(read(&path).unwrap_err().to_string().contains("size bound"));
}

/// Four of these fit into the file.
fn large(id: &str, n: u64, probe: bool) -> (String, Arc<Record>) {
    let mut manifest = ModuleManifest::builder(id, "0.1.0").build();
    manifest
        .provides
        .push(subc_protocol::manifest::ProviderRole::ManagementSurface {
            operations: vec![],
            config_schema: serde_json::json!({
                "type": "object", "description": "x".repeat(3_500_000),
            }),
            observability: vec![],
            identity_scope: vec![],
            concurrency: Default::default(),
        });
    let declaration = Box::new(Declaration {
        manifest,
        control_ops: vec![],
    });
    let record = if probe {
        Record::Probe {
            sequence: n,
            identity: format!("sha256:{n:064x}"),
            declaration: Some(declaration),
        }
    } else {
        Record::Registration {
            sequence: n,
            declaration,
        }
    };
    (id.to_owned(), Arc::new(record))
}

#[test]
fn catalog_manifest_store_evicts_old_probes_then_old_registrations() {
    let root = cortexkit_test_support::ScratchDir::new("catalog-store-pressure");
    let path = root.join("manifests.json");
    let mut records: Records = [
        large("old-registration", 1, false),
        large("medium-registration", 2, false),
        large("newer-registration", 3, false),
        large("old-probe", 4, true),
        large("recent-probe", 5, true),
    ]
    .into_iter()
    .collect();
    let mut latest = record("latest");
    let Record::Registration {
        sequence,
        declaration,
    } = Arc::make_mut(&mut latest)
    else {
        unreachable!()
    };
    *sequence = 6;
    declaration.manifest.module_version = "0.2.0".into();
    records.insert("latest".into(), latest);
    store(&path, records.clone()).unwrap();
    let loaded = read(&path).unwrap();
    assert!(!loaded.contains_key("old-probe"));
    assert!(loaded.contains_key("recent-probe"));
    assert!(loaded.contains_key("old-registration"));
    assert!(
        matches!(loaded["latest"].as_ref(), Record::Registration { declaration, .. } if declaration.manifest.module_version == "0.2.0")
    );

    records.extend([
        large("another-registration", 7, false),
        large("newest-probe", 8, true),
    ]);
    store(&path, records).unwrap();
    let loaded = read(&path).unwrap();
    assert_eq!(
        loaded.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "another-registration",
            "latest",
            "medium-registration",
            "newer-registration",
            "newest-probe",
        ]
    );
    assert!(std::fs::metadata(path).unwrap().len() <= MAX_STORE_BYTES as u64);
}

#[cfg(unix)]
#[test]
fn catalog_manifest_store_refuses_group_or_other_access() {
    use std::os::unix::fs::PermissionsExt;
    let root = cortexkit_test_support::ScratchDir::new("catalog-store-mode");
    let path = root.join("manifests.json");
    store(
        &path,
        BTreeMap::from([("example".into(), record("example"))]),
    )
    .unwrap();
    assert_eq!(read(&path).unwrap().len(), 1);
    for mode in [0o640, 0o604] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(
            read(&path).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}

/// A module that registers again without a change isn't written, but it still
/// counts as newer than the others when the file gets too large.
#[tokio::test]
async fn catalog_manifest_store_keeps_an_unchanged_module_that_registered_again() {
    let root = cortexkit_test_support::ScratchDir::new("catalog-store-again");
    let path = root.join("manifests.json");
    let (_, writer) = open_with_delay(path.clone(), Duration::MAX).await;
    let mut records: Records = [
        large("first", 1, false),
        large("second", 2, false),
        large("third", 3, false),
        large("fourth", 4, false),
    ]
    .into_iter()
    .collect();
    writer.publish(&records);
    writer.clone().flush().await;
    let ids = || read(&path).unwrap().into_keys().collect::<Vec<_>>();
    assert_eq!(ids(), ["first", "fourth", "second", "third"]);

    std::fs::remove_file(&path).unwrap();
    records.extend([large("first", 5, false)]);
    writer.publish(&records);
    writer.clone().flush().await;
    assert!(!path.exists(), "a new number alone must not be written");

    records.extend([large("fifth", 6, false)]);
    writer.publish(&records);
    writer.clone().flush().await;
    assert_eq!(ids(), ["fifth", "first", "fourth", "third"]);

    // The dropped module isn't in the file, so its next registration is a
    // change, although it says the same as before.
    records.extend([large("second", 7, false)]);
    writer.publish(&records);
    writer.flush().await;
    assert_eq!(ids(), ["fifth", "first", "fourth", "second"]);
}
