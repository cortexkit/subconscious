use std::sync::Arc;

use super::*;
use crate::{
    registry::CatalogModule,
    supervise::{RestartPolicy, Supervisor},
};

#[tokio::test]
async fn catalog_probe_job_empties_before_actor_can_launch() {
    let root = cortexkit_test_support::ScratchDir::new("catalog-probe-job");
    let program = cortexkit_test_support::cargo_profile_bin("catalog-probe-fixture");
    assert!(
        program.exists(),
        "build the catalog probe fixture with scripts/test-daemon-lib.sh"
    );
    let registry = Arc::new(crate::Registry::default());
    let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::default());
    let _module = supervisor
        .supervise_configured(
            ModuleSpec {
                module_id: "probe-job".into(),
                program,
                args: vec![],
                script: None,
                env: ["XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME"]
                    .into_iter()
                    .map(|name| (name.into(), root.path().to_string_lossy().into_owned()))
                    .collect(),
                reserved: false,
                reserved_prefixes: vec![],
                protocol: ModuleProtocol::Subc,
                overlap: Default::default(),
                carry_containment: false,
            },
            false,
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !matches!(registry.catalog_module("probe-job").unwrap(),
            Some(CatalogModule::Installed(_, _, Some(declaration)))
                if declaration.manifest.display_name.as_deref() == Some("Probe Job"))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("successful probe did not publish its manifest");
    // The parent exited with the helper's unshared file handle still open.
    // Publication cannot precede the job barrier, so open must succeed now.
    std::fs::File::open(root.join("helper-lease"))
        .expect("probe helper still holds its lease at publication");
}
