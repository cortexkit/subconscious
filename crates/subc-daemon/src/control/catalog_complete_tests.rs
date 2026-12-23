use crate::daemon_config::ConfiguredModule;

const COMPLETE_BUS: &str = "ckbus";
const COMPLETE_NOTES: &str = "sample-notes";
const COMPLETE_TASKS: &str = "sample-tasks";

/// Modules as the daemon reads them from its settings file.
fn complete_config(root: &Path, modules: &[(&str, Value)]) -> Vec<ConfiguredModule> {
    let modules: serde_json::Map<String, Value> = modules
        .iter()
        .map(|(id, extra)| {
            let mut entry = json!({
                "program": "/bin/sleep", "args": ["60"], "env": {
                    "XDG_DATA_HOME": root, "XDG_RUNTIME_DIR": root, "XDG_CONFIG_HOME": root,
                },
            });
            for (key, value) in extra.as_object().unwrap() {
                entry[key] = value.clone();
            }
            ((*id).to_owned(), entry)
        })
        .collect();
    let doc = json!({"version": 1, "modules": modules}).to_string();
    crate::daemon_config::parse_with_activity(&doc, root.join("subc.jsonc"))
        .unwrap()
        .0
        .modules
}

fn declare_complete_config(registry: &Registry, modules: &[ConfiguredModule]) {
    registry.catalog_configured(
        modules
            .iter()
            .map(|module| (module.module_id.clone(), module.protocol, module.enabled)),
    );
}

/// The step that lists a configured module, without starting its process.
fn enter_module(
    supervisor: &crate::supervise::Supervisor,
    module: &ConfiguredModule,
) -> Result<crate::supervise::RegisteredConfiguredModule, crate::supervise::SuperviseError> {
    supervisor.register_configured_with_health(
        module.module_spec(),
        module.enabled,
        module.health.clone(),
        module.drain_timeout_ms,
        module.restart,
        module.register_timeout,
    )
}

/// Read the full list, one listed module and one that doesn't exist. All three
/// must agree, and a cached reply must equal a fresh one.
fn read_completeness(handler: &ControlHandler) -> (Vec<String>, bool, u64) {
    let read = |module: Option<&str>| {
        for _ in 0..2 {
            let expected =
                serde_json::to_vec(&handler.uncached_catalog_list(2, module).unwrap()).unwrap();
            assert_eq!(catalog(handler, module).0.body, expected, "{module:?}");
        }
        serde_json::from_slice::<Value>(&catalog(handler, module).0.body).unwrap()
    };
    let full = read(None);
    let ids: Vec<_> = full["modules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["module_id"].as_str().unwrap().to_owned())
        .collect();
    for id in ids.first().map(String::as_str).into_iter().chain(["missing"]) {
        let filtered = read(Some(id));
        assert_eq!(filtered["catalog_complete"], full["catalog_complete"], "{id}");
        assert_eq!(filtered["generation"], full["generation"], "{id}");
    }
    (
        ids,
        full["catalog_complete"].as_bool().unwrap(),
        full["generation"].as_u64().unwrap(),
    )
}

#[tokio::test]
async fn catalog_complete_reader_during_startup_sees_false_then_a_push_with_true() {
    let root = ScratchDir::new("catalog-complete-start");
    let registry = Arc::new(Registry::default());
    let (handler, supervisor) = installed_daemon(&registry);
    // The daemon has not said yet which modules it is configured with.
    assert!(!read_completeness(&handler).1);

    let modules = complete_config(
        root.path(),
        &[
            (COMPLETE_BUS, json!({})),
            (COMPLETE_NOTES, json!({"enabled": false})),
            ("plain-child", json!({"protocol": "none"})),
        ],
    );
    declare_complete_config(&registry, &modules);
    let entered: Vec<_> = modules
        .iter()
        .filter(|module| module.module_id != COMPLETE_NOTES)
        .map(|module| enter_module(&supervisor, module).unwrap())
        .collect();
    assert_eq!(entered.len(), 2);
    let (ids, complete, before) = read_completeness(&handler);
    assert_eq!((ids, complete), (vec![COMPLETE_BUS.to_owned()], false));

    let (ctx, mut rx) = route_ctx(ConnectionId::new(90));
    watch(&handler, &ctx).await;
    assert_eq!(generation(&mut rx).await, before);
    let last = modules
        .iter()
        .find(|module| module.module_id == COMPLETE_NOTES)
        .unwrap();
    let _last = enter_module(&supervisor, last).unwrap();
    let pushed = generation(&mut rx).await;
    assert!(pushed > before);
    assert_eq!(
        read_completeness(&handler),
        (
            vec![COMPLETE_BUS.to_owned(), COMPLETE_NOTES.to_owned()],
            true,
            pushed
        )
    );
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

/// The value alone can change, with every row unchanged. That is still a new
/// catalog for the cache and for watchers.
#[tokio::test]
async fn catalog_complete_change_alone_advances_the_generation_and_the_cache() {
    let root = ScratchDir::new("catalog-complete-value");
    let registry = Arc::new(Registry::default());
    let (handler, supervisor) = installed_daemon(&registry);
    let modules = complete_config(
        root.path(),
        &[(COMPLETE_BUS, json!({})), (COMPLETE_NOTES, json!({}))],
    );
    let _notes = enter_module(&supervisor, &modules[1]).unwrap();
    let (ids, complete, mut previous) = read_completeness(&handler);
    assert_eq!((ids, complete), (vec![COMPLETE_NOTES.to_owned()], false));

    let (ctx, mut rx) = route_ctx(ConnectionId::new(90));
    watch(&handler, &ctx).await;
    assert_eq!(generation(&mut rx).await, previous);
    for (configured, expected) in [(&modules[1..], true), (&modules[..], false), (&modules[1..], true)]
    {
        declare_complete_config(&registry, configured);
        let pushed = generation(&mut rx).await;
        assert!(pushed > previous);
        assert_eq!(
            read_completeness(&handler),
            (vec![COMPLETE_NOTES.to_owned()], expected, pushed)
        );
        previous = pushed;
    }
    // Naming the same configuration again changes nothing.
    declare_complete_config(&registry, &modules[1..]);
    assert_eq!(read_completeness(&handler).2, previous);
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

/// Read at every point where the rescan waits, so between any two of its
/// removals and additions that a client could observe.
#[tokio::test]
async fn catalog_complete_stays_false_from_the_first_removal_to_the_last_addition() {
    let root = ScratchDir::new("catalog-complete-rescan");
    let registry = Arc::new(Registry::default());
    let (handler, supervisor) = installed_daemon(&registry);
    let old = complete_config(
        root.path(),
        &[
            ("old-first", json!({})),
            ("old-second", json!({})),
            (COMPLETE_BUS, json!({"enabled": false})),
        ],
    );
    let new = complete_config(
        root.path(),
        &[
            ("new-first", json!({})),
            ("new-second", json!({})),
            (COMPLETE_BUS, json!({"enabled": false})),
        ],
    );
    let ids = |modules: &[ConfiguredModule]| {
        let mut ids: Vec<_> = modules.iter().map(|m| m.module_id.clone()).collect();
        ids.sort();
        ids
    };
    declare_complete_config(&registry, &old);
    for module in &old {
        supervisor
            .supervise_configured(module.module_spec(), module.enabled)
            .unwrap();
    }
    assert!(read_completeness(&handler).1);

    let mut seen = Vec::new();
    {
        let rescan = handler.reconcile_supervised_modules(
            &supervisor,
            new.clone(),
            false,
            Principal::Direct,
        );
        tokio::pin!(rescan);
        loop {
            let done = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(rescan.as_mut(), cx).is_ready())
            })
            .await;
            let (listed, complete, _) = read_completeness(&handler);
            if done {
                assert_eq!((listed, complete), (ids(&new), true));
                break;
            }
            // The last addition is listed before its process has started.
            assert_eq!(complete, listed == ids(&new), "{listed:?}");
            if seen.last() != Some(&listed) {
                seen.push(listed);
            }
            tokio::task::yield_now().await;
        }
    }
    assert!(
        seen.iter().any(|listed| !listed.contains(&"old-first".to_owned())
            && !listed.contains(&"new-second".to_owned())),
        "the test must read while a module is gone and its successor isn't there: {seen:?}"
    );
    for module in handler.supervisor.list() {
        module.stop().await.unwrap();
    }
}

/// A rescan that only removes: every configured module is listed all the time, but
/// so is the removed one until it has ended.
#[tokio::test]
async fn catalog_complete_is_false_while_a_removed_module_is_still_listed() {
    let root = ScratchDir::new("catalog-complete-removal");
    let registry = Arc::new(Registry::default());
    let (handler, supervisor) = installed_daemon(&registry);
    let both = complete_config(
        root.path(),
        &[
            (COMPLETE_BUS, json!({"enabled": false})),
            (COMPLETE_NOTES, json!({})),
        ],
    );
    let kept = complete_config(root.path(), &[(COMPLETE_BUS, json!({"enabled": false}))]);
    declare_complete_config(&registry, &both);
    for module in &both {
        supervisor
            .supervise_configured(module.module_spec(), module.enabled)
            .unwrap();
    }
    assert!(read_completeness(&handler).1);

    // The settings no longer name it, and nothing has ended yet.
    declare_complete_config(&registry, &kept);
    let (listed, complete, _) = read_completeness(&handler);
    assert_eq!(listed, [COMPLETE_BUS, COMPLETE_NOTES]);
    assert!(!complete);

    handler
        .reconcile_supervised_modules(&supervisor, kept, false, Principal::Direct)
        .await
        .unwrap();
    let (listed, complete, _) = read_completeness(&handler);
    assert_eq!(listed, [COMPLETE_BUS]);
    assert!(complete);
    for module in handler.supervisor.list() {
        module.stop().await.unwrap();
    }
}

/// The settings reader refuses such an entry, so only a daemon that is given
/// its modules directly gets here. The module is configured all the same.
#[tokio::test]
async fn catalog_complete_lists_a_refused_module_as_failed_and_survives_a_failed_rescan() {
    let root = ScratchDir::new("catalog-complete-refused");
    let registry = Arc::new(Registry::default());
    let (handler, supervisor) = installed_daemon(&registry);
    let mut modules = complete_config(
        root.path(),
        &[
            (COMPLETE_BUS, json!({"enabled": false})),
            (COMPLETE_NOTES, json!({"enabled": false})),
        ],
    );
    let accepted = modules.clone();
    modules[0].carry_containment = true;
    modules[0].overlap = crate::supervise::ModuleOverlap::Safe;

    let failed = handler
        .reconcile_supervised_modules(&supervisor, modules.clone(), false, Principal::Direct)
        .await
        .unwrap_err();
    assert!(failed.contains(COMPLETE_BUS), "{failed}");
    // The rescan ended before it reached the second module.
    let (ids, complete, before) = read_completeness(&handler);
    assert_eq!((ids, complete), (vec![COMPLETE_BUS.to_owned()], false));
    let refused = only_entry(&handler, COMPLETE_BUS);
    assert_eq!(refused["state"], "failed");
    assert_eq!(refused["ready"], false);

    let _notes = enter_module(&supervisor, &modules[1]).unwrap();
    let (ids, complete, after) = read_completeness(&handler);
    assert_eq!(ids, [COMPLETE_BUS, COMPLETE_NOTES]);
    assert!(complete && after > before);

    // Once the daemon accepts the entry, a real row takes the place.
    declare_complete_config(&registry, &accepted);
    let _bus = enter_module(&supervisor, &accepted[0]).unwrap();
    assert_eq!(only_entry(&handler, COMPLETE_BUS)["state"], "disabled");

    // A refused module that the settings no longer name leaves the list.
    let registry = Arc::new(Registry::default());
    let (handler, supervisor) = installed_daemon(&registry);
    declare_complete_config(&registry, &modules);
    for module in &modules {
        let _ = enter_module(&supervisor, module);
    }
    assert!(read_completeness(&handler).1);
    declare_complete_config(&registry, &modules[1..]);
    let (ids, complete, _) = read_completeness(&handler);
    assert_eq!((ids, complete), (vec![COMPLETE_NOTES.to_owned()], true));
}

fn check_catalog_complete_vectors(samples: &[(&str, &[u8])]) {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/catalog-complete-v1");
    let update = std::env::var_os("UPDATE_CATALOG_COMPLETE_VECTORS").is_some();
    let check = |name: &str, bytes: &[u8]| {
        let path = root.join(name);
        if update {
            std::fs::write(&path, bytes).unwrap();
        } else {
            assert_eq!(std::fs::read(&path).unwrap(), bytes, "{}", path.display());
        }
    };
    let mut sums = String::new();
    for (name, body) in samples {
        let bytes = if name.ends_with(".reply.json") {
            catalog_complete_vector_bytes(body)
        } else {
            [*body, b"\n"].concat()
        };
        writeln!(sums, "{:x}  {name}", Sha256::digest(&bytes)).unwrap();
        check(name, &bytes);
    }
    check("SHA256SUMS", sums.as_bytes());
}

#[tokio::test]
async fn catalog_complete_v1_vectors() {
    let root = ScratchDir::new("catalog-complete-vectors");
    let full = catalog_state_request(1, br#"{"op":"catalog.list"}"#);
    let bus = catalog_state_request(1, br#"{"op":"catalog.list","module_id":"ckbus"}"#);
    let (client, _client_rx) = route_ctx(ConnectionId::new(90));
    let daemon = |modules: &[ConfiguredModule]| {
        let registry = Arc::new(Registry::default());
        let (handler, supervisor) = installed_daemon(&registry);
        let handler = handler.with_capability_config(
            modules
                .iter()
                .map(|module| (module.module_id.clone(), module.enabled)),
            BTreeMap::new(),
        );
        declare_complete_config(&registry, modules);
        (registry, handler, supervisor)
    };
    let hello = |id: &str, name: &str| {
        let mut body = catalog_state_json(&hello_frame(id, PROTOCOL_VERSION, 1));
        body["manifest"]["display_name"] = json!(name);
        body["manifest"]["module_version"] = json!("0.1.0");
        catalog_state_hello_frame(&body)
    };
    let check = |reply: &Frame, ids: &[&str], complete: bool| {
        let body = catalog_state_json(reply);
        let listed: Vec<_> = body["modules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["module_id"].as_str().unwrap())
            .collect();
        assert_eq!(listed, ids);
        assert_eq!(body["catalog_complete"], complete);
        body["generation"].as_u64().unwrap()
    };

    let old = complete_config(
        root.path(),
        &[(COMPLETE_BUS, json!({})), (COMPLETE_NOTES, json!({}))],
    );
    let new = complete_config(
        root.path(),
        &[
            (COMPLETE_BUS, json!({})),
            (COMPLETE_TASKS, json!({"enabled": false})),
        ],
    );
    let (registry, handler, supervisor) = daemon(&old);
    let handler = Arc::new(handler);
    let read = |request: &Frame| {
        let (handler, client, request) = (handler.clone(), client.clone(), request.clone());
        async move { catalog_state_reply(&handler, &client, request, FrameType::Response).await }
    };

    // `sample-notes` was entered first. The process of neither module is ever
    // started; the test speaks for them over in-memory connections.
    let notes = enter_module(&supervisor, &old[1]).unwrap();
    let starting = read(&full).await;
    let starting_bus = read(&bus).await;
    let during_start = check(&starting, &[COMPLETE_NOTES], false);
    check(&starting_bus, &[], false);

    let _bus = enter_module(&supervisor, &old[0]).unwrap();
    for (connection, id, name) in [
        (101, COMPLETE_BUS, "Message Bus"),
        (102, COMPLETE_NOTES, "Sample Notes"),
    ] {
        let (ctx, mut rx) = route_ctx(ConnectionId::new(connection));
        hello_via_sink(&handler, &ctx, &mut rx, hello(id, name)).await;
    }
    let complete = read(&full).await;
    let baseline = check(&complete, &[COMPLETE_BUS, COMPLETE_NOTES], true);
    assert!(baseline > during_start);

    // The rescan asks the old module to end and waits, because nobody reads
    // that module's commands until it is started below.
    let mut changes = registry.subscribe_catalog_changes().unwrap();
    changes.borrow_and_update();
    let rescan = tokio::spawn({
        let (handler, supervisor, new) = (handler.clone(), supervisor.clone(), new.clone());
        async move {
            handler
                .reconcile_supervised_modules(&supervisor, new, false, Principal::Direct)
                .await
                .map(|_| ())
        }
    });
    tokio::time::timeout(Duration::from_secs(10), changes.changed())
        .await
        .unwrap()
        .unwrap();
    let replacing = read(&full).await;
    assert!(check(&replacing, &[COMPLETE_BUS, COMPLETE_NOTES], false) > baseline);
    assert!(!rescan.is_finished());

    // Let the old module end: close its connection, then start its commands.
    handler.cleanup_connection(ConnectionId::new(102)).unwrap();
    supervisor
        .start_registered_configured_async(notes, None, true)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), rescan)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    check(&read(&full).await, &[COMPLETE_BUS, COMPLETE_TASKS], true);

    let alone = complete_config(root.path(), &[(COMPLETE_NOTES, json!({}))]);
    let (_registry, handler, supervisor) = daemon(&alone);
    let _notes = enter_module(&supervisor, &alone[0]).unwrap();
    let (ctx, mut rx) = route_ctx(ConnectionId::new(103));
    hello_via_sink(&handler, &ctx, &mut rx, hello(COMPLETE_NOTES, "Sample Notes")).await;
    let no_bus = catalog_state_reply(&handler, &client, full.clone(), FrameType::Response).await;
    let no_bus_bus = catalog_state_reply(&handler, &client, bus.clone(), FrameType::Response).await;
    check(&no_bus, &[COMPLETE_NOTES], true);
    check(&no_bus_bus, &[], true);

    check_catalog_complete_vectors(&[
        ("catalog-list.request.json", &full.body),
        ("catalog-list.starting.reply.json", &starting.body),
        ("catalog-list.complete.reply.json", &complete.body),
        ("catalog-list.replacing.reply.json", &replacing.body),
        ("catalog-list.no-message-bus.reply.json", &no_bus.body),
        ("catalog-list.message-bus.request.json", &bus.body),
        ("catalog-list.message-bus.starting.reply.json", &starting_bus.body),
        ("catalog-list.message-bus.absent.reply.json", &no_bus_bus.body),
    ]);
}
