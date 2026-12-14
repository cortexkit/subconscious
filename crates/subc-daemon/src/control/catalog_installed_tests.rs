use std::path::{Path, PathBuf};

const INSTALL_ID: &str = "installed-notes";

#[test]
fn catalog_installed_live_drain_and_unresponsive_change_readiness_not_state() {
    use crate::{registry::CatalogLifecycle, supervise::ModuleState};
    let registry = Arc::new(Registry::default());
    let handler = ControlHandler::new(registry.clone());
    let lifecycle = |state| CatalogLifecycle {
        state,
        enabled: true,
        draining_to_replace: false,
    };
    let token = registry
        .catalog_install(
            INSTALL_ID,
            subc_control::ModuleProtocol::Subc,
            lifecycle(ModuleState::Running),
        )
        .unwrap();
    publish_notes(&registry, 1);
    assert_eq!(only_entry(&handler, INSTALL_ID)["ready"], true);
    let mut generation = registry.catalog_generation().unwrap();
    for (state, ready) in [
        (ModuleState::Draining, false),
        (ModuleState::Running, true),
        (ModuleState::Unresponsive, false),
        (ModuleState::Running, true),
    ] {
        registry.catalog_lifecycle_changed(INSTALL_ID, token, lifecycle(state));
        let current = registry.catalog_generation().unwrap();
        assert!(
            current > generation,
            "{state:?} readiness did not invalidate the catalog"
        );
        generation = current;
        let entry = only_entry(&handler, INSTALL_ID);
        assert_eq!(entry["state"], "running");
        assert_eq!(entry["ready"], ready);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn catalog_installed_successful_probe_finishes_its_process_group() {
    assert_catalog_probe_tree_cleanup(|supervisor| supervisor, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn catalog_installed_cgroup_probe_empties_before_actor_can_launch() {
    let Some(cgroup) = crate::supervise::cgroup_reap_tests::KernelCgroup::new("catalog-probe")
    else {
        return;
    };
    assert_catalog_probe_tree_cleanup(
        |supervisor| supervisor.with_cgroup_placement(Some(cgroup.placement.clone())),
        true,
    )
    .await;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn assert_catalog_probe_tree_cleanup(
    configure: impl FnOnce(crate::supervise::Supervisor) -> crate::supervise::Supervisor,
    tree_barrier: bool,
) {
    use std::{io::Read, os::unix::fs::OpenOptionsExt, os::unix::fs::PermissionsExt};

    let root = cortexkit_test_support::ScratchDir::new("catalog-probe-group");
    let lease = root.join("helper-lease");
    let mut mkfifo = std::process::Command::new("/usr/bin/mkfifo");
    for key in ["XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME"] {
        mkfifo.env(key, root.path());
    }
    assert!(mkfifo.arg(&lease).status().unwrap().success());
    let mut lease = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(lease)
        .unwrap();
    let program = root.join("manifest-program");
    let manifest = json!({
        "module_id":"probe-group", "display_name":"Probe Group", "module_version":"0.1.0",
        "protocol_ver":PROTOCOL_VERSION, "provides":[]
    });
    // The test owns the only FIFO read end. The helper opens the write end,
    // proves it is holding it, and outlives the leader without holding stdout.
    // Even against a broken daemon the helper exits on its own; no test-side
    // PID lookup or signal is necessary.
    let script = format!(
        "#!/bin/sh\n( exec 3>\"$XDG_DATA_HOME/helper-lease\"; printf x >&3; : >\"$XDG_DATA_HOME/armed\"; exec /bin/sleep 8 ) </dev/null >/dev/null 2>&1 &\nfor sec in 1 2 3; do [ -f \"$XDG_DATA_HOME/armed\" ] && break; /bin/sleep 1; done\n[ -f \"$XDG_DATA_HOME/armed\" ] || exit 1\nprintf '%s' '{manifest}'\n"
    );
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let registry = Arc::new(Registry::default());
    let (handler, supervisor) = installed_daemon(&registry);
    let supervisor = configure(supervisor);
    let _module = supervisor
        .supervise_configured(
            installed_spec(
                root.path(),
                "probe-group",
                program,
                subc_control::ModuleProtocol::Subc,
            ),
            false,
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while only_entry(&handler, "probe-group")["display_name"] != "Probe Group" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("successful probe did not publish its manifest");
    let mut byte = [0];
    assert_eq!(lease.read(&mut byte).unwrap(), 1);
    assert_eq!(byte, *b"x");
    if tree_barrier {
        // The manifest is published at the last step before the actor can
        // launch again. The helper's write end must already be closed.
        assert_eq!(
            lease
                .read(&mut byte)
                .expect("probe helper still owns its FIFO at publication"),
            0
        );
        return;
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match lease.read(&mut byte) {
                Ok(0) => break,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                result => panic!("unexpected helper lease read: {result:?}"),
            }
        }
    })
    .await
    .expect("probe left its helper running");
}

#[test]
fn catalog_installed_v1_vectors() {
    use crate::catalog_manifest_store::Declaration;
    use crate::registry::CatalogLifecycle;
    use crate::supervise::{ModuleState, RestartPolicy, Supervisor, SupervisorHandle};
    use sha2::{Digest, Sha256};
    use subc_control::{CatalogState, ModuleProtocol};

    let registry = Arc::new(Registry::default());
    let handle = SupervisorHandle::new();
    let _supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::default())
        .with_handle(handle.clone())
        .with_daemon_incarnation("catalog-installed-fixture".into());
    let handler = ControlHandler::new(registry.clone())
        .with_supervisor(handle)
        .with_capability_config(
            [
                ("sample-dormant".to_owned(), false),
                ("sample-live".to_owned(), true),
                ("sample-stopped".to_owned(), true),
            ],
            BTreeMap::new(),
        );
    let lifecycle = |state, enabled| CatalogLifecycle {
        state,
        enabled,
        draining_to_replace: false,
    };
    let manifest = |id, version, name: &str| {
        ModuleManifest::builder(id, version)
            .protocol_ver(PROTOCOL_VERSION)
            .display_name(Some(name.into()))
            .unwrap()
    };
    let install = |id, state, enabled| {
        registry
            .catalog_install(id, ModuleProtocol::Subc, lifecycle(state, enabled))
            .unwrap()
    };
    let publish = |manifest, conn| {
        registry
            .register_with_control_ops(
                manifest,
                PROTOCOL_VERSION,
                ConnectionId::new(conn),
                vec!["route.bind".into(), "route.status".into()],
            )
            .unwrap();
    };

    let token = install("sample-dormant", ModuleState::Disabled, false);
    registry.catalog_record_probe(
        "sample-dormant",
        token,
        "sample-program".into(),
        Some(Declaration {
            manifest: manifest("sample-dormant", "0.1.0", "Sample Dormant").build(),
            control_ops: vec![],
        }),
    );
    install("sample-live", ModuleState::Running, true);
    publish(manifest("sample-live", "0.1.0", "Sample Live").build(), 1);
    install("sample-stopped", ModuleState::Stopped, true);
    let mut stopped = manifest("sample-stopped", "0.2.0", "Sample Stopped")
        .icon("file-text")
        .unwrap()
        .build();
    stopped
        .operation_titles
        .insert("notes.list".into(), "List notes".into());
    publish(stopped, 2);
    registry
        .deregister_connection(ConnectionId::new(2))
        .unwrap();

    let (frame, modules) = catalog(&handler, None);
    assert_eq!(modules.len(), 3);
    assert_eq!(modules[0].state, Some(CatalogState::Disabled));
    assert_eq!(modules[0].configured_enabled, Some(false));
    assert!(!modules[0].ready && !modules[0].control_ops.iter().any(|op| op == "route.bind"));
    assert_eq!(modules[1].state, Some(CatalogState::Running));
    assert_eq!(modules[1].configured_enabled, Some(true));
    assert!(modules[1].ready && modules[1].incarnation.is_some());
    assert_eq!(modules[2].state, Some(CatalogState::Stopped));
    assert_eq!(modules[2].configured_enabled, Some(true));
    assert!(!modules[2].ready && modules[2].incarnation.is_none());
    assert_eq!(modules[2].operation_titles["notes.list"], "List notes");

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/catalog-installed-v1");
    let update = std::env::var_os("UPDATE_CATALOG_INSTALLED_VECTORS").is_some();
    let mut bytes = frame.body.to_vec();
    bytes.push(b'\n');
    let sums = format!("{:x}  catalog-list.reply.json\n", Sha256::digest(&bytes));
    for (name, bytes) in [
        ("catalog-list.reply.json", bytes.as_slice()),
        ("SHA256SUMS", sums.as_bytes()),
    ] {
        let path = root.join(name);
        if update {
            std::fs::write(&path, bytes).unwrap();
        } else {
            assert_eq!(std::fs::read(&path).unwrap(), bytes, "{}", path.display());
        }
    }
}

fn installed_spec(
    root: &Path,
    id: &str,
    program: PathBuf,
    protocol: subc_control::ModuleProtocol,
) -> crate::supervise::ModuleSpec {
    crate::supervise::ModuleSpec {
        script: None,
        module_id: id.into(),
        program,
        args: vec!["60".into()],
        env: ["XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME"]
            .into_iter()
            .map(|name| (name.into(), root.to_string_lossy().into_owned()))
            .collect(),
        reserved: false,
        reserved_prefixes: vec![],
        protocol,
        overlap: Default::default(),
        carry_containment: false,
    }
}

fn installed_daemon(registry: &Arc<Registry>) -> (ControlHandler, crate::supervise::Supervisor) {
    use crate::supervise::{RestartPolicy, Supervisor, SupervisorHandle};
    let handle = SupervisorHandle::new();
    let supervisor =
        Supervisor::new_for_test(registry.clone(), RestartPolicy::new(1, Duration::ZERO))
            .with_handle(handle.clone())
            .with_drain_timeout(Duration::ZERO)
            .with_daemon_incarnation("installed-fixture".into());
    (
        ControlHandler::new(registry.clone()).with_supervisor(handle),
        supervisor,
    )
}

fn publish_notes(registry: &Registry, connection: u64) {
    let role = ProviderRole::ManagementSurface {
        operations: vec![
            ManagementOperation {
                name: "notes.list".into(),
                kind: ManagementOperationKind::Query,
                description: None,
            },
            ManagementOperation {
                name: "notes.remove".into(),
                kind: ManagementOperationKind::Mutate,
                description: None,
            },
        ],
        config_schema: json!({}),
        observability: vec![],
        identity_scope: vec![],
        concurrency: Concurrency::default(),
    };
    let manifest = serde_json::from_value(json!({
        "module_id":INSTALL_ID, "display_name":"Installed Notes", "module_name":"notes",
        "icon":"file-text", "module_version":"0.2.0", "protocol_ver":PROTOCOL_VERSION,
        "provides":[role], "events":[], "capabilities":{"provides":["notes/v1"]},
        "operation_titles":{"notes.list":"List notes"},
        "operation_groups":{"notes": subc_protocol::manifest::OperationGroup::new("Manage notes", None, vec!["notes.list".into()])},
        "confirm_operations":["notes.remove"], "routine_operations":["notes.list"]
    })).unwrap();
    registry
        .register_with_control_ops(
            manifest,
            PROTOCOL_VERSION,
            ConnectionId::new(connection),
            vec!["route.bind".into()],
        )
        .unwrap();
}

async fn catalog_store(
    registry: &Registry,
    path: &Path,
    configured: &[crate::supervise::ModuleSpec],
) {
    let (records, writer) = crate::catalog_manifest_store::open(path.to_path_buf()).await;
    registry
        .set_catalog_store(
            records,
            writer,
            configured
                .iter()
                .map(|spec| (spec.module_id.clone(), spec.protocol)),
        )
        .unwrap();
}

async fn manifest_records(path: &Path, ready: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(bytes) = tokio::fs::read(path).await {
                let index: Value = serde_json::from_slice(&bytes).unwrap();
                if ready(&index["modules"]) {
                    assert_eq!(index["version"], 1);
                    return index["modules"].clone();
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("expected catalog manifest records to be persisted")
}

#[tokio::test]
async fn catalog_installed_retains_manifest_after_daemon_reopen_and_deletes_it_on_retire() {
    use std::os::unix::fs::PermissionsExt;
    use subc_control::ModuleProtocol;
    let root = cortexkit_test_support::ScratchDir::new("catalog-installed-store");
    let store = root.join("catalog-manifests.json");
    let spec = installed_spec(
        root.path(),
        INSTALL_ID,
        "/bin/sleep".into(),
        ModuleProtocol::Subc,
    );
    {
        let registry = Arc::new(Registry::default());
        catalog_store(&registry, &store, std::slice::from_ref(&spec)).await;
        let (handler, supervisor) = installed_daemon(&registry);
        let module = supervisor.supervise_configured(spec.clone(), true).unwrap();
        publish_notes(&registry, 1);
        registry
            .deregister_connection(ConnectionId::new(1))
            .unwrap();
        module.set_enabled(false).await.unwrap();
        assert_offline_notes(&only_entry(&handler, INSTALL_ID), "disabled");
        manifest_records(&store, |modules| {
            modules[INSTALL_ID]["source"] == "registration"
        })
        .await;
        assert_eq!(
            std::fs::metadata(&store).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    let registry = Arc::new(Registry::default());
    catalog_store(&registry, &store, std::slice::from_ref(&spec)).await;
    let (handler, supervisor) = installed_daemon(&registry);
    let module = supervisor.supervise_configured(spec, true).unwrap();
    // No registration takes place during the second daemon lifetime.
    module.stop().await.unwrap();
    assert_offline_notes(&only_entry(&handler, INSTALL_ID), "stopped");
    let plain = installed_spec(
        root.path(),
        "plain-child",
        "/bin/sleep".into(),
        ModuleProtocol::None,
    );
    let _plain = supervisor.supervise_configured(plain, false).unwrap();
    assert!(catalog(&handler, Some("plain-child")).1.is_empty());

    assert!(handler.supervisor.retire(INSTALL_ID).is_some());
    assert!(catalog(&handler, Some(INSTALL_ID)).1.is_empty());
    manifest_records(&store, |modules| modules.get(INSTALL_ID).is_none()).await;
}

#[tokio::test]
async fn catalog_installed_probes_once_and_lists_failed_probe_without_declarations() {
    use std::os::unix::fs::PermissionsExt;
    use subc_control::ModuleProtocol;
    let root = cortexkit_test_support::ScratchDir::new("catalog-installed-probe");
    let store = root.join("catalog-manifests.json");
    let program = root.join("manifest-program");
    let failing = root.join("failing-program");
    let manifest = json!({
        "module_id":"probe-notes", "display_name":"Probe Notes", "icon":"file-text",
        "module_version":"0.1.0", "protocol_ver":PROTOCOL_VERSION, "provides":[]
    });
    std::fs::write(&program, format!(
        "#!/bin/sh\n[ \"$1\" = --manifest ] || exit 3\necho probed >> \"$XDG_DATA_HOME/probes\"\nprintf '%s' '{manifest}'\n"
    )).unwrap();
    std::fs::write(&failing, "#!/bin/sh\nexit 1\n").unwrap();
    for path in [&program, &failing] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let specs = [
        installed_spec(root.path(), "probe-notes", program, ModuleProtocol::Subc),
        installed_spec(root.path(), "probe-failed", failing, ModuleProtocol::Subc),
    ];
    for boot in 0..2 {
        let registry = Arc::new(Registry::default());
        catalog_store(&registry, &store, &specs).await;
        let (handler, supervisor) = installed_daemon(&registry);
        let mut modules = Vec::new();
        for spec in &specs {
            modules.push(
                supervisor
                    .supervise_configured(spec.clone(), false)
                    .unwrap(),
            );
        }
        if boot == 0 {
            let records =
                manifest_records(&store, |modules| modules.as_object().unwrap().len() == 2).await;
            assert_eq!(records["probe-failed"]["source"], "probe");
            assert_eq!(records["probe-failed"]["declaration"], Value::Null);
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if only_entry(&handler, "probe-notes")["display_name"] == "Probe Notes" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("probes")).unwrap(),
            "probed\n"
        );
        assert_eq!(only_entry(&handler, "probe-notes")["state"], "disabled");
        assert_eq!(
            only_entry(&handler, "probe-failed"),
            json!({
                "module_id":"probe-failed", "state":"disabled", "ready":false, "roles":[], "control_ops":[]
            })
        );
    }
}

fn only_entry(handler: &ControlHandler, id: &str) -> Value {
    let (frame, modules) = catalog(handler, Some(id));
    assert_eq!(modules.len(), 1);
    let body: Value = serde_json::from_slice(&frame.body).unwrap();
    let entry = &body["modules"][0];
    assert_eq!(entry["module_id"], id);
    entry.clone()
}

fn assert_offline_notes(entry: &Value, state: &str) {
    assert_eq!(entry["state"], state);
    assert_eq!(entry["ready"], false);
    assert_eq!(entry["display_name"], "Installed Notes");
    assert_eq!(entry["module_name"], "notes");
    assert_eq!(entry["icon"], "file-text");
    assert_eq!(entry["module_version"], "0.2.0");
    assert_eq!(entry["control_ops"], json!(["route.bind"]));
    assert_eq!(entry["capabilities"]["provides"], json!(["notes/v1"]));
    assert_eq!(entry["events"], json!([]));
    assert_eq!(entry["operation_titles"]["notes.list"], "List notes");
    assert_eq!(entry["operation_groups"]["notes"]["title"], "Manage notes");
    assert_eq!(entry["roles"][0]["operations"][0]["name"], "notes.list");
    assert_eq!(entry["confirm_operations"], json!(["notes.remove"]));
    assert_eq!(entry["routine_operations"], json!(["notes.list"]));
    for process_field in [
        "not_ready",
        "incarnation",
        "spawn",
        "nonce_verified",
        "first_party",
        "origin",
        "effective_declarations_digest",
        "effective_declarations",
    ] {
        assert!(
            entry.get(process_field).is_none(),
            "{process_field} leaked into {entry}"
        );
    }
}

#[tokio::test]
async fn catalog_installed_restart_watch_keeps_the_entry_and_route_open_preserves_stop_refusal() {
    let root = cortexkit_test_support::ScratchDir::new("catalog-installed-restart");
    let registry = Arc::new(Registry::default());
    let (handler, supervisor) = installed_daemon(&registry);
    let spec = installed_spec(
        root.path(),
        INSTALL_ID,
        "/bin/sleep".into(),
        subc_control::ModuleProtocol::Subc,
    );
    let module = supervisor.supervise_configured(spec, true).unwrap();
    publish_notes(&registry, 1);
    let (ctx, mut rx) = route_ctx(ConnectionId::new(90));
    watch(&handler, &ctx).await;
    let initial = generation(&mut rx).await;
    assert_eq!(only_entry(&handler, INSTALL_ID)["state"], "running");

    module.restart(Some(0)).await.unwrap();
    let restart = generation(&mut rx).await;
    assert!(restart > initial);
    assert_offline_notes(&only_entry(&handler, INSTALL_ID), "restarting");
    // The registry-only fixture has no socket to close. Drive both ends of
    // the registration gap explicitly so the watch cannot coalesce it away.
    registry
        .deregister_connection(ConnectionId::new(1))
        .unwrap();
    assert!(registry.get_module(INSTALL_ID).unwrap().is_none());
    assert_offline_notes(&only_entry(&handler, INSTALL_ID), "restarting");
    publish_notes(&registry, 2);
    while generation(&mut rx).await < registry.catalog_generation().unwrap() {}
    assert_eq!(only_entry(&handler, INSTALL_ID)["state"], "running");

    registry
        .deregister_connection(ConnectionId::new(2))
        .unwrap();
    module.stop().await.unwrap();
    assert_offline_notes(&only_entry(&handler, INSTALL_ID), "stopped");
    let response = handler
        .handle_control_frame(
            &ctx,
            super::super::route_open_frame(
                91,
                INSTALL_ID,
                super::super::unique_project_root("catalog-stopped"),
            ),
        )
        .await
        .unwrap();
    let error = parse_error(&response[0]);
    assert_eq!(error["code"], "target_unavailable");
    assert_eq!(error["detail"]["state"], "stopped");
    // The existing recovery hint uses the configured restart budget, even
    // for a stopped module. Catalog membership must not change that verdict.
    assert_eq!(error["detail"]["expected_back"], true);
}
