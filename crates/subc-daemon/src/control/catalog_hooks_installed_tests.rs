/// A stopped module shows its last declaration, also after the service itself
/// has started again, and a module that never ran shows what its program says
/// with `--manifest`.
#[tokio::test]
async fn catalog_hooks_of_a_module_that_is_not_running_are_kept() {
    use std::os::unix::fs::PermissionsExt;

    let root = cortexkit_test_support::ScratchDir::new("catalog-hooks-stopped");
    let store = root.join("catalog-manifests.json");
    let marker = json!({ "malformed": BROKEN_HOOKS_REASON });
    let cases = [
        (
            "ran-declared",
            Some(declared_hooks()),
            Some(declared_hooks()),
        ),
        ("ran-broken", Some(broken_hooks()), Some(marker.clone())),
        ("ran-silent", None, None),
        (
            "probed-declared",
            Some(declared_hooks()),
            Some(declared_hooks()),
        ),
        ("probed-broken", Some(broken_hooks()), Some(marker)),
        ("probed-silent", None, None),
    ];
    let mut specs = Vec::new();
    for (id, hooks, _) in &cases {
        let mut declared = serde_json::to_value(manifest(id, PROTOCOL_VERSION)).unwrap();
        if let Some(hooks) = hooks {
            declared["hooks"] = hooks.clone();
        }
        let program = root.join(id);
        // Only the modules that never ran answer the probe.
        let script = if id.starts_with("probed-") {
            format!("#!/bin/sh\n[ \"$1\" = --manifest ] || exit 3\nprintf '%s' '{declared}'\n")
        } else {
            "#!/bin/sh\nexit 1\n".to_owned()
        };
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        specs.push(installed_spec(
            root.path(),
            id,
            program,
            subc_control::ModuleProtocol::Subc,
        ));
    }
    for boot in 0..2 {
        let registry = Arc::new(Registry::default());
        catalog_store(&registry, &store, &specs).await;
        let (handler, supervisor) = installed_daemon(&registry);
        let modules: Vec<_> = specs
            .iter()
            .map(|spec| {
                supervisor
                    .supervise_configured(spec.clone(), false)
                    .unwrap()
            })
            .collect();
        if boot == 0 {
            for (connection, (id, hooks, _)) in (1..).zip(&cases) {
                if id.starts_with("probed-") {
                    continue;
                }
                let mut ran = serde_json::to_value(manifest(id, PROTOCOL_VERSION)).unwrap();
                if let Some(hooks) = hooks {
                    ran["hooks"] = hooks.clone();
                }
                let connection = ConnectionId::new(connection);
                registry
                    .register_with_control_ops(
                        serde_json::from_value(ran).unwrap(),
                        PROTOCOL_VERSION,
                        connection,
                        vec![],
                    )
                    .unwrap();
                registry.deregister_connection(connection).unwrap();
            }
            manifest_records(&store, |modules| {
                cases.iter().all(|(id, ..)| {
                    let source = if id.starts_with("probed-") {
                        "probe"
                    } else {
                        "registration"
                    };
                    modules[id]["source"] == source && modules[id]["declaration"].is_object()
                })
            })
            .await;
        }
        for (id, _, served) in &cases {
            tokio::time::timeout(Duration::from_secs(5), async {
                while only_entry(&handler, id).get("module_version").is_none() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the kept manifest is served");
            let entry = only_entry(&handler, id);
            assert_eq!(entry["state"], "disabled");
            assert_eq!(entry.get("hooks"), served.as_ref(), "{id}, boot {boot}");
        }
        drop(modules);
    }
}
