use super::*;

#[test]
fn windows_roaming_detection_requires_only_a_roaming_store_and_no_override() {
    for (has_local, has_roaming, overridden, expected) in [
        (false, false, false, false),
        (false, true, false, true),
        (true, false, false, false),
        (true, true, false, false),
        (false, true, true, false),
    ] {
        let profile = tempfile::tempdir().unwrap();
        let local = profile.path().join("Local").join("ckbus");
        let roaming = profile.path().join("Roaming").join("ckbus");
        // Both folders may exist before ck-bus has written any store records.
        fs::create_dir_all(&local).unwrap();
        fs::create_dir_all(&roaming).unwrap();
        if has_local {
            fs::write(local.join(ACCOUNT_FILE), "not valid JSON").unwrap();
        }
        if has_roaming {
            fs::write(roaming.join(ACCOUNT_FILE), "not valid JSON").unwrap();
        }
        assert_eq!(
            detect(&local, &roaming, overridden).is_some(),
            expected,
            "local store: {has_local}, roaming store: {has_roaming}, override: {overridden}",
        );
    }
}

#[tokio::test]
async fn windows_roaming_refusal_reports_health_and_does_not_create_local_state() {
    let profile = tempfile::tempdir().unwrap();
    let local = profile.path().join("Local").join("ckbus");
    let roaming = profile.path().join("Roaming").join("ckbus");
    fs::create_dir_all(&roaming).unwrap();
    fs::write(roaming.join(HUB_RECORD_FILE), "{}").unwrap();

    let refusal = detect(&local, &roaming, false).unwrap();
    let health = refusal.health().await;
    assert_eq!(health.status, HealthStatus::Failing);
    let summary = health.summary.unwrap();
    assert!(summary.chars().count() <= 200);
    assert!(
        summary.ends_with("`ck hub help windows-roaming`"),
        "{summary}"
    );
    assert_eq!(
        refusal.refuse(),
        HandlerOutcome::ErrorWithDetail {
            code: "bus_in_roaming_folder".into(),
            message: summary,
            detail: json!({"class": "permanent"}),
        },
    );
    assert!(!local.parent().unwrap().exists());
}
