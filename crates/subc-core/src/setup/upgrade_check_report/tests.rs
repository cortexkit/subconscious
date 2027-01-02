use cortexkit_test_support::ScratchDir;
use ed25519_dalek::{Signer, SigningKey};

use super::super::{
    model::{HostTarget, UpgradeTarget},
    plexus_catalog,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};

use super::*;

#[test]
fn clock_failure_in_an_update_check_reports_the_clock_instead_of_raw_output() {
    let report = UpgradeCheckReport {
        schema: UpgradeCheckSchema::V1,
        checked_at_ms: 0,
        index: UpgradeCheckIndex {
            state: UpgradeCheckIndexState::Ok,
            signed_at_ms: None,
            reason: None,
            extra: BTreeMap::new(),
        },
        plan_digest: None,
        updates: Vec::new(),
        held: Vec::new(),
        app: None,
        unmanaged: Vec::new(),
        extra: BTreeMap::new(),
    };
    let raw = "Invoke-WebRequest: The remote certificate is invalid because of errors in the certificate chain: NotTimeValid";
    let report = index_unavailable(
        report,
        UpdateCheckError::IndexUnreachable { reason: raw.into() },
        Some(IndexRefusal::Unreachable {
            url: "https://example.test/".into(),
            reason: raw.into(),
        }),
    );
    let reason = serde_json::to_value(report.index.reason.unwrap()).unwrap();
    crate::causes::tests::pin(&reason, "network_clock_wrong");
    let message = reason["message"].as_str().unwrap();
    assert!(message.starts_with("This computer's clock may be wrong. It says "));
    assert!(!message.contains(raw));
}

#[test]
fn release_notes_url_uses_the_repository_and_release_tag_verbatim() {
    assert_eq!(
        release_notes_url("cortexkit/Some_repo-v2.0", "V1.2.3-rc_1+build").as_deref(),
        Some("https://github.com/cortexkit/Some_repo-v2.0/releases/tag/V1.2.3-rc_1+build")
    );
}

#[test]
fn release_notes_url_rejects_invalid_repository_or_release() {
    for (repository, release) in [
        ("local/x", "v1"),
        ("cortexkit/x/y", "v1"),
        ("cortexkit/", "v1"),
        ("cortexkit/.", "v1"),
        ("cortexkit/..", "v1"),
        ("cortexkit/x+1", "v1"),
        ("cortexkit/x", "v1/other"),
        ("cortexkit/x", "."),
        ("cortexkit/x", ".."),
        ("cortexkit/x", ""),
        ("cortexkit/x", "v1?query"),
        ("cortexkit/x", "v1%2Fother"),
        ("cortexkit/x", "v1\n"),
    ] {
        assert_eq!(
            release_notes_url(repository, release),
            None,
            "{repository:?} {release:?}"
        );
    }
}

fn plexus_index_bytes() -> String {
    let assets = format!(
        concat!(
            r#"{{"ck-plexus":{{"url":"http://127.0.0.1:1/plexus.zip","sha256":"{}","reports":"2.0.0"}},"#,
            r#""ck-plexus-admin":{{"url":"http://127.0.0.1:1/admin.zip","sha256":"{}"}},"#,
            r#""ck-plexus-catalog":{{"url":"http://127.0.0.1:1/catalog.zip","sha256":"{}"}}}}"#,
        ),
        "aa".repeat(32),
        "bb".repeat(32),
        "cc".repeat(32),
    );
    // Pin the same signed bytes on every host; none of the archive URLs is read.
    let platforms = [
        "darwin-arm64",
        "darwin-x64",
        "linux-arm64",
        "linux-x64",
        "windows-arm64",
        "windows-x64",
    ]
    .map(|platform| format!(r#""{platform}":{assets}"#))
    .join(",");
    [
        r#"{"schema":1,"channel":"alpha","generated_at_ms":1000,"components":{"plexus":{"release":"plexus-v2.0.0","version":"2.0.0","assets":{"#,
        &platforms,
        "}}}}",
    ].concat()
}

#[tokio::test]
async fn digest_includes_a_current_catalog_refreshed_for_a_plexus_program_update() {
    let discovered = [
        ("ck-plexus", Some("plexus"), "1.0.0", "11"),
        ("ck-plexus-admin", None, "1.0.0", "bb"),
        (plexus_catalog::ASSET, None, "", "cc"),
    ]
    .map(
        |(binary, module_id, version, digest)| ManagedUpgradeTarget {
            target: UpgradeTarget {
                component: Component::Plexus,
                binary,
                module_id,
            },
            destination: PathBuf::from(binary),
            installed_version: version.into(),
            installed_archive_sha256: Some(digest.repeat(32)),
            registration_channel_missing: false,
            waiting_archive_sha256: None,
        },
    );
    let bytes = plexus_index_bytes();
    let key = SigningKey::from_bytes(&[0x42; 32]);
    let signature = key.sign(bytes.as_bytes()).to_bytes();
    let parsed = cortexkit_release_index::verify_and_parse_with_key(
        bytes.as_bytes(),
        &STANDARD.encode(signature),
        key.verifying_key().as_bytes(),
    )
    .unwrap();
    let source = IndexReleaseSource::from_index(parsed.clone());
    let scratch = ScratchDir::new("upgrade-plan-digest");
    let cache = UpdateCache::new(scratch.path().join("update-metadata.json"));
    let roster = discovered.each_ref().map(|item| item.target);
    let metadata = check_report_metadata(&cache, &source, &roster, 1_000)
        .await
        .unwrap();
    let observed = super::super::observed_upgrade_targets(
        &metadata,
        &discovered,
        Ok(BTreeSet::new()),
        Some(&parsed),
    );
    assert_eq!(
        observed.target_state(discovered[2].target),
        UpgradeState::Current
    );
    let plan = super::super::plan_upgrade(&observed);
    assert_eq!(blocking_outcome(&plan), None);
    assert!(plan
        .operations
        .contains(&UpgradeOperation::RefreshPlexusCatalog {
            target: discovered[2].target,
        }));
    let index = SignedIndex {
        bytes: bytes.into_bytes(),
        signature: STANDARD.encode(signature),
        next_signature: None,
        index: parsed,
    };
    let (rows, targets) =
        planned_updates(&plan, &observed, &discovered, &metadata, &index).unwrap();
    let preimage = digest_preimage(&rows, targets.clone());
    assert_eq!(preimage, concat!(
        r#"{"rows":["#,
        r#"{"finish":"module_restart","from":"1.0.0","id":"plexus","targets":["#,
        r#"{"label":"ck-plexus","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},"#,
        r#"{"label":"ck-plexus-admin","sha256":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"},"#,
        r#"{"label":"ck-plexus-catalog","sha256":"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"}],"#,
        r#""to":"2.0.0"}],"schema":"ck.upgrade.plan/v2"}"#,
    ).as_bytes());
    assert_eq!(
        format!("{:x}", Sha256::digest(&preimage)),
        "14c6f39e3d1c664a83da6bf4fba5ce0c0f8312d3600eb18936417721d1ba273d"
    );
    // Another part's release renews the list and its signature.
    let renewed = SignedIndex {
        signature: STANDARD.encode([0x41; 64]),
        ..index
    };
    let digest = |index: &SignedIndex| {
        describe_plan(&plan, &observed, &discovered, &metadata, Some(index))
            .map(|planned| planned.digest)
            .unwrap()
    };
    assert_eq!(digest(&renewed), format!("{:x}", Sha256::digest(&preimage)));
    let mut renamed = rows.clone();
    renamed[0].name = "Another display name".into();
    renamed[0].set_changelog(Some(
        &serde_json::from_value(serde_json::json!({
            "entries":[{
                "version":"2.0.0", "published_at":"2026-12-30T12:15:00Z", "notes":"- Fix a problem."
            }], "earlier_missing":true
        }))
        .unwrap(),
    ));
    renamed[0].set_changelog_in(Some("core"));
    assert_eq!(digest_preimage(&renamed, targets.clone()), preimage);
    renamed[0].to = "2.0.1".into();
    assert_ne!(digest_preimage(&renamed, targets.clone()), preimage);
    let mut changed_asset = targets;
    changed_asset[0][2].sha256 = "ee".repeat(32);
    assert_ne!(digest_preimage(&rows, changed_asset), preimage);
}

#[test]
fn upgrade_check_and_stream_and_terminal_rows_follow_the_run() {
    let roster = super::super::components::upgrade_roster([
        Component::Core,
        Component::Plexus,
        Component::Broca,
        Component::Thalamus,
        Component::Motor,
        Component::AlfonsoDesktop,
    ]);
    let mut observed = UpgradeObserved::for_roster(roster.clone());
    for target in &roster {
        observed.targets.insert(
            target.label().into(),
            UpgradeState::UpdateAvailable {
                from: "1.0.0".into(),
                to: "1.1.0".into(),
                reason: None,
            },
        );
    }
    let metadata = UpdateMetadata {
        format_version: 3,
        checked_at_unix_secs: 1,
        targets: roster
            .iter()
            .map(|target| {
                (
                    target.label().into(),
                    super::super::update_cache::CachedRelease {
                        version: "1.1.0".into(),
                        sha256: Some("aa".repeat(32)),
                        reports_release_version: true,
                    },
                )
            })
            .collect(),
    };
    let discovered: Vec<_> = roster
        .iter()
        .map(|&target| ManagedUpgradeTarget {
            target,
            destination: PathBuf::from(target.label()),
            installed_version: "1.0.0".into(),
            installed_archive_sha256: None,
            registration_channel_missing: false,
            waiting_archive_sha256: None,
        })
        .collect();
    let bytes = plexus_index_bytes();
    let key = SigningKey::from_bytes(&[0x42; 32]);
    let signature = STANDARD.encode(key.sign(bytes.as_bytes()).to_bytes());
    let parsed = cortexkit_release_index::verify_and_parse_with_key(
        bytes.as_bytes(),
        &signature,
        key.verifying_key().as_bytes(),
    )
    .unwrap();
    let index = SignedIndex {
        bytes: bytes.into_bytes(),
        signature,
        next_signature: None,
        index: parsed,
    };

    let plan = super::super::plan_upgrade(&observed);
    let expected = [
        "core",
        "plexus",
        local_mcp::MODULE,
        "motor",
        "broca",
        "thalamus",
        "alfonso-desktop",
    ];
    let (updates, digest_targets) =
        planned_updates(&plan, &observed, &discovered, &metadata, &index).unwrap();
    assert_eq!(
        updates
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        expected
    );
    let preview = super::super::upgrade_preview::UpgradePreview::new(
        &plan,
        &observed,
        &discovered,
        &metadata,
        &index,
    )
    .unwrap();
    assert_eq!(
        preview
            .rows()
            .iter()
            .map(|row| row["component"].as_str().unwrap())
            .collect::<Vec<_>>(),
        expected
    );

    let terminal = super::super::wizard::plan_rows(&discovered, &observed, &plan);
    let replaces: Vec<_> = terminal
        .iter()
        .filter(|row| row.replaces)
        .map(|row| row.component.clone())
        .collect();
    let run: Vec<_> = plan
        .operations
        .iter()
        .flat_map(|op| match op {
            UpgradeOperation::DownloadAndVerify { target } if target.is_daemon() => {
                vec![format!("CortexKit ({target})")]
            }
            UpgradeOperation::DownloadAndVerify { target }
            | UpgradeOperation::RefreshPlexusCatalog { target }
            | UpgradeOperation::KeepApp { target } => vec![target.to_string()],
            UpgradeOperation::InstallLocalMcp { .. } => roster
                .iter()
                .filter(|target| target.is_local_mcp())
                .map(ToString::to_string)
                .collect(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(replaces, run);

    let digest: serde_json::Value =
        serde_json::from_slice(&digest_preimage(&updates, digest_targets)).unwrap();
    let ids: Vec<_> = digest["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            local_mcp::MODULE,
            "alfonso-desktop",
            "broca",
            "core",
            "motor",
            "plexus",
            "thalamus"
        ]
    );
}

#[test]
fn blocking_outcomes_use_class_precedence_then_plan_order() {
    let mut plan = UpgradePlan {
        operations: Vec::new(),
        outcomes: vec![
            PlanOutcome::Refusal {
                reason: "a refusal".into(),
            },
            PlanOutcome::ReleaseIncomplete {
                component: Component::Aft,
                release_tag: "v2.0.0".into(),
                missing_asset: "first missing asset".into(),
            },
            PlanOutcome::ReleaseIncomplete {
                component: Component::Plexus,
                release_tag: "v3.0.0".into(),
                missing_asset: "second missing asset".into(),
            },
            PlanOutcome::UnsupportedPlatform {
                target: HostTarget {
                    os: "other".into(),
                    arch: "x86".into(),
                },
            },
        ],
    };
    let (code, message) = blocking_outcome(&plan).unwrap();
    assert_eq!(code, "unsupported_platform");
    assert!(message.contains("other-x86"));
    plan.outcomes.pop();
    let (code, message) = blocking_outcome(&plan).unwrap();
    assert_eq!(code, "release_incomplete");
    assert!(message.contains("first missing asset"));
    plan.outcomes.truncate(1);
    assert_eq!(
        blocking_outcome(&plan),
        Some(("check_refused", plan.outcomes[0].to_string()))
    );
}
