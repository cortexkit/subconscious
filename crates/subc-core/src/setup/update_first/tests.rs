use std::path::PathBuf;

use serde_json::json;

use super::*;
use crate::setup::model::{AlphaTarget, PlatformObservation, ReleaseAvailability, UnownedBinary};

/// CortexKit as setup left it: the service, the vault and the account program,
/// all as new as the release list.
fn installed() -> SetupObserved {
    let mut observed = SetupObserved::unconfigured_current_host();
    observed.platform = PlatformObservation::Supported(AlphaTarget::LinuxX64);
    for component in [Component::Core, Component::Claustrum, Component::Account] {
        observed
            .components
            .insert(component, ComponentState::Correct);
    }
    observed.core_binary_present = true;
    observed.installed_core_version = Some("0.25.33".into());
    observed.available_core_version = Some("0.25.33".into());
    observed.claustrum_binaries_owned = true;
    observed.claustrum_release = Some(("claustrum-v0.6.0".into(), "0.6.0".parse().ok()));
    observed.owned_auth_version = Some("0.6.0".parse());
    observed
}

fn bare() -> SetupRequest {
    SetupRequest::install(Vec::new())
}

fn sentence(observed: &SetupObserved, request: &SetupRequest) -> Option<String> {
    UpdateFirst::needed(observed, request).map(|update| update.sentence(false))
}

#[test]
fn an_old_vault_is_updated_first() {
    let mut observed = installed();
    observed.owned_auth_version = Some("0.4.2".parse());
    assert_eq!(
        sentence(&observed, &bare()).unwrap(),
        "The Credential Vault on this computer has version 0.4.2. Setup updates it to 0.6.0 first, then goes on."
    );
    observed.installed_core_version = Some("0.24.99".into());
    let update = UpdateFirst::needed(&observed, &bare()).unwrap();
    assert_eq!(
        update.sentence(false),
        "This computer has CortexKit 0.24.99. Setup updates it to 0.25.33 first, then goes on."
    );
    assert_eq!(
        update.sentence(true),
        "This computer has CortexKit 0.24.99. Setup would update it to 0.25.33 first, then go on."
    );
    assert!(plan_setup(update.after(), &bare()).is_authorized());
    assert!(update.is_done_by(&[
        json!({"component": "core"}),
        json!({"component": "claustrum"})
    ]));
    assert!(!update.is_done_by(&[json!({"component": "core"})]));

    observed.owned_auth_version = Some(Err(()));
    observed.installed_core_version = Some("0.25.33".into());
    assert_eq!(
        sentence(&observed, &bare()).unwrap(),
        "A part of CortexKit on this computer is older than setup needs. Setup updates CortexKit first, then goes on."
    );
}

#[test]
fn an_old_service_is_updated_first_when_a_part_needs_a_newer_one() {
    let mut observed = installed();
    observed.installed_core_version = Some("0.24.99".into());
    // A newer version alone is in nobody's way.
    assert_eq!(sentence(&observed, &bare()), None);

    observed
        .requires_core
        .insert(Component::Occipital, "0.25.0".into());
    let named = SetupRequest::install(vec![Component::Occipital]);
    for request in [&bare(), &named] {
        assert_eq!(
            sentence(&observed, request).unwrap(),
            "This computer has CortexKit 0.24.99. Setup updates it to 0.25.33 first, then goes on."
        );
    }
    assert_eq!(
        sentence(&observed, &SetupRequest::install(vec![Component::Engram])),
        None,
        "nobody asked for the part that needs it"
    );

    // Setup keeps an installed part, whatever a newer one of it needs.
    observed
        .components
        .insert(Component::Occipital, ComponentState::Correct);
    assert_eq!(sentence(&observed, &bare()), None);
}

#[test]
fn an_update_that_would_not_let_setup_go_on_is_not_offered() {
    // The release list has nothing new enough either.
    let mut observed = installed();
    observed
        .requires_core
        .insert(Component::Occipital, "0.26.0".into());
    assert_eq!(
        sentence(
            &observed,
            &SetupRequest::install(vec![Component::Occipital])
        ),
        None
    );
    // Without a named part, setup can still install the others. An older service
    // than the newest one doesn't change that the update helps nobody.
    let mut observed = installed();
    observed.installed_core_version = Some("0.24.99".into());
    observed
        .requires_core
        .insert(Component::Occipital, "0.26.0".into());
    assert_eq!(sentence(&observed, &bare()), None);

    let mut observed = installed();
    observed.owned_auth_version = Some("0.4.2".parse());
    observed.claustrum_release = Some(("claustrum-v0.4.9".into(), "0.4.9".parse().ok()));
    assert_eq!(sentence(&observed, &bare()), None);

    // The part can't be installed for another reason.
    let mut observed = installed();
    observed.installed_core_version = Some("0.24.99".into());
    observed
        .requires_core
        .insert(Component::Occipital, "0.25.0".into());
    observed.releases.insert(
        Component::Occipital,
        ReleaseAvailability::Incomplete {
            missing_asset: "ck-occipital".into(),
        },
    );
    assert_eq!(sentence(&observed, &bare()), None);
}

#[test]
fn programs_that_setup_did_not_install_are_never_updated() {
    // Observation reads the version of a vault only when setup owns it.
    let mut observed = installed();
    observed.owned_auth_version = None;
    assert_eq!(sentence(&observed, &bare()), None);

    let mut observed = installed();
    observed.installed_core_version = Some("0.24.99".into());
    observed
        .requires_core
        .insert(Component::Occipital, "0.25.0".into());
    observed
        .components
        .insert(Component::Core, ComponentState::Missing);
    observed.unowned_binaries.insert(
        Component::Core,
        vec![UnownedBinary {
            path: PathBuf::from("/home/me/bin/ck-subc"),
            version: Some("0.24.99".into()),
            release_version: Some("0.25.33".into()),
        }],
    );
    assert_eq!(sentence(&observed, &bare()), None);
}

#[test]
fn a_checklist_that_adds_nothing_and_a_removal_need_no_update() {
    let mut observed = installed();
    observed.owned_auth_version = Some("0.4.2".parse());
    let mut request = bare();
    request.choose = true;
    assert_eq!(sentence(&observed, &request), None);
    let mut request = bare();
    request.uninstall = true;
    assert_eq!(sentence(&observed, &request), None);
}

#[test]
fn the_plan_has_every_part_that_the_update_changes() {
    let part = |component, action| SetupPart {
        component,
        name: part_name(component),
        planned: "already current".into(),
        download_bytes: 0,
        limit: None,
        action,
        version: Some("1.0.0".into()),
        from_version: Some("1.0.0".into()),
    };
    let mut plan = SetupEvent::Started {
        parts: vec![
            part(Component::Core, "keep"),
            part(Component::Mc, "install"),
        ],
        total_download_bytes: 5,
        dry_run: false,
        removing: false,
    };
    UpdateFirst::add_to_plan(
        &mut plan,
        &[
            json!({"component": "core", "from_version": "0.24.99", "version": "0.25.33", "download_bytes": 7}),
            json!({"component": "aft", "from_version": "1.0.0", "version": "1.1.0", "download_bytes": 11}),
            json!({"component": "plexus", "from_version": "2.0.0", "version": "2.1.0", "download_bytes": 13}),
            json!({"component": local_mcp::MODULE, "from_version": null, "version": "0.25.33", "download_bytes": 17}),
            json!({"component": "a part of the future", "version": "1.0.0", "download_bytes": 100}),
        ],
    );
    let SetupEvent::Started {
        parts,
        total_download_bytes,
        ..
    } = plan
    else {
        unreachable!()
    };
    assert_eq!(total_download_bytes, 5 + 7 + 11 + 13 + 17);
    let rows: Vec<_> = parts
        .iter()
        .map(|part| {
            (
                part.component,
                part.action,
                part.planned.as_str(),
                part.download_bytes,
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            (
                Component::Core,
                "update",
                "would update 0.24.99 → 0.25.33",
                7
            ),
            (Component::Aft, "update", "would update 1.0.0 → 1.1.0", 11),
            (Component::Mc, "install", "already current", 0),
            (
                Component::Plexus,
                "update",
                "would update 2.0.0 → 2.1.0",
                13 + 17
            ),
        ]
    );
}
