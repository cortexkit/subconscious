use super::*;

fn release() -> ReleaseIndex {
    let asset =
        || serde_json::json!({"url": "https://example.com/archive.zip", "sha256": "fixture"});
    let components = Component::ALL
        .into_iter()
        .map(|part| {
            let mut assets: serde_json::Map<_, _> = components::required_setup_assets(part, INTEL)
                .map(|name| (name.to_owned(), asset()))
                .collect();
            if part == Component::Core {
                for name in ["ck", "ck-mcp-stdio-adapter", "ck-sandbox-launch"] {
                    assets.insert(name.into(), asset());
                }
            }
            (
                part.label().to_owned(),
                serde_json::json!({
                    "release": "v1.2.3", "assets": {"darwin-x64": assets}
                }),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    serde_json::from_value(serde_json::json!({
        "schema": 1, "channel": "stable", "generated_at_ms": 0, "components": components
    }))
    .unwrap()
}

#[test]
fn intel_gate_requires_every_selected_part_before_creating_install_files() {
    let scratch = cortexkit_test_support::ScratchDir::new("intel-readiness");
    let root = scratch.join("not-installed");
    let config = scratch.join("subc.jsonc");
    let request = SetupRequest {
        first_install: true,
        ..SetupRequest::install(Vec::new())
    };
    let mut list = release();
    check_at(&list, &request, &root, &config, true).unwrap();
    let vault = list.components.get_mut("claustrum").unwrap();
    let arm_only = vault.assets.remove("darwin-x64").unwrap();
    vault.assets.insert("darwin-arm64".into(), arm_only);
    list.components
        .get_mut("core")
        .unwrap()
        .assets
        .get_mut("darwin-x64")
        .unwrap()
        .remove("ck-sandbox-launch");
    list.components.remove("alfonso-desktop");

    let error = check_at(&list, &request, &root, &config, true).unwrap_err();
    assert_eq!(error.code(), "intel_packages_pending");
    assert!(error.cause().check().is_ok());
    assert_eq!(error.sentence(), "CortexKit for Intel Macs is coming, but these parts don't have downloads yet: Alfonso, Credential Vault, Local MCP Servers.");
    assert!(
        !root.exists(),
        "checking for Intel downloads created the install folder"
    );
}

#[test]
fn intel_gate_ignores_an_unselected_part_and_one_already_installed() {
    let mut list = release();
    list.components.remove("alfonso-desktop");
    list.components.remove("account");
    let request = SetupRequest::install(vec![Component::Claustrum]);
    check_packages(
        &list,
        &request,
        false,
        |part| part != Component::Account,
        false,
    )
    .unwrap();
    let error = check_packages(&list, &request, false, |_| true, false).unwrap_err();
    assert_eq!(error.detail(), "CortexKit account");
}

#[test]
fn intel_setup_leaves_out_an_unpublished_engine_unless_it_was_requested() {
    let mut list = release();
    list.components.remove("synapse");
    check_packages(
        &list,
        &SetupRequest::install(Vec::new()),
        true,
        |_| true,
        true,
    )
    .unwrap();
    let request = SetupRequest::install(vec![Component::Synapse]);
    let error = check_packages(&list, &request, false, |_| true, false).unwrap_err();
    assert_eq!(error.code(), "intel_local_ai_unavailable");
    assert_eq!(error.sentence(), ENGINE_NOT_AVAILABLE);

    let mut observed = SetupObserved::unconfigured_current_host();
    observed.platform = PlatformObservation::Supported(INTEL);
    observed.claustrum_release = Some(("claustrum-v1.2.3".into(), "1.2.3".parse().ok()));
    observed.releases.insert(
        Component::Synapse,
        ReleaseAvailability::NotYetPublished {
            release_tag: "v1.2.3".into(),
            missing_asset: "ck-synapse-darwin-x64.zip".into(),
        },
    );
    let bare_plan = super::super::plan_setup(&observed, &SetupRequest::install(Vec::new()));
    assert!(bare_plan.is_authorized(), "{}", bare_plan.render());
    assert!(!bare_plan
        .operations
        .iter()
        .any(|op| op.component() == Some(Component::Synapse)));
    let explicit_plan = super::super::plan_setup(&observed, &request);
    assert_eq!(
        explicit_plan.blocking_outcome(),
        Some(&PlanOutcome::Refusal {
            reason: ENGINE_NOT_AVAILABLE.into()
        })
    );
    assert_eq!(explicit_plan.mutation_count(), 0);
}
