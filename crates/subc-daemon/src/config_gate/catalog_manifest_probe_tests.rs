#[tokio::test]
async fn catalog_probe_refuses_changed_stamped_program_without_mutating_admission() {
    use crate::registry::CatalogModule;
    let rig = rig();
    let program = rig.path.join("program");
    std::fs::write(rig.path.join("subc.jsonc"), json!({
        "version":1, "modules":{"a":{
            "program":program, "enabled":false, "registration_channel":true,
            "env":{"XDG_DATA_HOME":rig.path,"XDG_RUNTIME_DIR":rig.path,"XDG_CONFIG_HOME":rig.path}
        }}
    }).to_string()).unwrap();
    let owner = Arc::new(rig.owner("catalog-probe-program"));
    rig.declare(&owner, 10);
    rig.stamp(&owner);
    let spec = spec(&rig);
    assert!(owner
        .prepare_manifest_probe(&spec)
        .unwrap()
        .launch
        .is_some());
    let advertised = json!({"module_id":"a", "module_version":"0.1.0", "protocol_ver":subc_protocol::PROTOCOL_VERSION, "provides":[]});
    std::fs::write(program, format!("#!/bin/sh\ntouch \"$XDG_DATA_HOME/replaced-program-ran\"\nprintf '%s' '{advertised}'\n")).unwrap();
    assert_eq!(
        owner.prepare_manifest_probe(&spec).err().unwrap().code,
        "program_refused"
    );

    let registry = Arc::new(crate::Registry::default());
    let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::default())
        .with_config_runtime(owner.clone());
    let module = supervisor.supervise_configured(spec, false).unwrap();
    // The disabled actor checks for a probe before serving queued commands.
    module.set_enabled(false).await.unwrap();
    assert!(matches!(registry.catalog_module("a").unwrap(),
        Some(CatalogModule::Installed(id, subc_control::CatalogState::Disabled, None)) if id == "a"));
    assert!(owner
        .lock()
        .unwrap()
        .store
        .body()
        .unwrap()
        .program_refusals
        .is_empty());
    assert!(!rig.path.join("replaced-program-ran").exists());
}

#[tokio::test]
async fn catalog_probe_retries_when_module_gate_was_busy() {
    use crate::registry::CatalogModule;
    let rig = rig();
    let program = rig.path.join("program");
    let manifest = json!({
        "module_id":"a", "module_version":"0.1.0",
        "protocol_ver":subc_protocol::PROTOCOL_VERSION, "provides":[]
    });
    std::fs::write(&program, format!("#!/bin/sh\nprintf '%s' '{manifest}'\n")).unwrap();
    std::fs::write(rig.path.join("subc.jsonc"), json!({
        "version":1, "modules":{"a":{
            "program":program, "enabled":false, "registration_channel":true,
            "env":{"XDG_DATA_HOME":rig.path,"XDG_RUNTIME_DIR":rig.path,"XDG_CONFIG_HOME":rig.path}
        }}
    }).to_string()).unwrap();
    let owner = Arc::new(rig.owner("catalog-probe-retry"));
    let held = owner.module_gate("a").unwrap().lock_owned().await;
    let spec = spec(&rig);
    let registry = Arc::new(crate::Registry::default());
    let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::default())
        .with_config_runtime(owner);
    let module = supervisor.supervise_configured(spec, false).unwrap();
    module.set_enabled(false).await.unwrap();
    assert!(matches!(
        registry.catalog_module("a").unwrap(),
        Some(CatalogModule::Installed(
            _,
            subc_control::CatalogState::Disabled,
            None
        ))
    ));
    drop(held);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if matches!(registry.catalog_module("a").unwrap(),
                Some(CatalogModule::Installed(_, subc_control::CatalogState::Disabled, Some(record)))
                if record.manifest.module_version == "0.1.0") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await.expect("probe was not retried after releasing the module gate");
}
