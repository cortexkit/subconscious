use subc_daemon::{daemon_config, operator_apps::*};

// Integration tests link the library without cfg(test), so these assertions
// also cover the actual production constants rather than a unit-test override.
#[test]
fn operator_app_production_recognises_released_apps_from_the_first_public_version() {
    assert_eq!(
        [
            MACOS_OPERATOR_APP_ENABLED,
            WINDOWS_OPERATOR_APP_ENABLED,
            LINUX_OPERATOR_APP_ENABLED,
            PHONE_OPERATOR_ENABLED,
        ],
        [true, true, true, false],
        "released apps are recognised on all three systems; phones are not"
    );
    // Without the cards, nobody hears of a changed settings file.
    assert_eq!([SETTINGS_CARDS_ENABLED], [true]);
    let app = COMPILED_APP;
    assert_eq!(app.id, Some("alfonso-desktop"));
    assert_eq!(app.macos_bundle_id, "io.cortexkit.alfonso.desktop");
    assert_eq!(
        (app.macos_executable, app.macos_bundle),
        ("Alfonso", "Alfonso.app")
    );
    assert_eq!(app.windows_executable, "Alfonso.exe");
    assert_eq!(app.linux_executable, "alfonso-desktop");
    // The install folders depend on the person, so none is compiled in.
    assert_eq!(app.windows_path, None);
    assert_eq!(app.linux_path, None);
    assert_eq!(app.linux_release_index_identity, Some("alfonso-desktop"));
    assert!(MACOS_REQUIREMENT.contains("5R5846NBPW"));
    assert!(MACOS_REQUIREMENT.contains("io.cortexkit.alfonso.desktop"));
    // Everything signed with the release certificate before 0.2.1 stays out.
    assert_eq!(RELEASE_FLOOR.to_string(), "0.2.1");
    #[cfg(target_os = "linux")]
    assert_eq!(
        cortexkit_release_index::linux::LINUX_RELEASE_FLOOR,
        RELEASE_FLOOR
    );
    for (version, accepted) in [
        (None, false),
        (Some("newest"), false),
        (Some("0.1.9"), false),
        (Some("0.2.0"), false),
        (Some("0.2.1-rc.1"), false),
        (Some("0.2.1"), true),
        (Some("0.2.2"), true),
        (Some("1.0.0"), true),
    ] {
        assert_eq!(
            meets_release_floor(version, &RELEASE_FLOOR),
            accepted,
            "{version:?}"
        );
    }
    let shipped = release_recognition();
    assert_eq!(shipped.oldest_version, Some(RELEASE_FLOOR));
    assert!(shipped.macos && shipped.windows && shipped.linux);
}

#[test]
fn configuration_cannot_change_operator_app_policy() {
    let plain =
        daemon_config::parse_with_activity(r#"{"version":1,"modules":{}}"#, "subc.jsonc").unwrap();
    let attempted = daemon_config::parse_with_activity(
        r#"{
        "version":1, "modules":{},
        "macos_operator_app_enabled":true, "windows_operator_app_enabled":true,
        "linux_operator_app_enabled":true, "phone_operator_enabled":true,
        "operator_apps":{"macos":true,"windows":true,"linux":true,"phone":true},
        "release_floor":"0.0.0", "macos_requirement":"always"
    }"#,
        "subc.jsonc",
    )
    .unwrap();
    assert_eq!(plain, attempted);
}

/// Only a build without the tests' features says what a released service does.
#[cfg(not(feature = "test-support"))]
#[test]
fn a_released_service_offers_no_restores_and_no_way_back_to_a_replaced_computer() {
    assert_eq!(
        [
            subc_daemon::RESTORES_OFFERED,
            subc_daemon::USE_AGAIN_OFFERED
        ],
        [false; 2]
    );
}
