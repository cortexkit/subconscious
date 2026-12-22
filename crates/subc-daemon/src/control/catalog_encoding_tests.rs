#[test]
fn catalog_cache_builds_only_requested_entry_and_bounds_full_body() {
    let registry = Arc::new(Registry::default());
    let mut large = subc_protocol::manifest::ModuleManifest::builder("large", "0.1.0").build();
    large
        .operation_titles
        .insert("sample.op".to_owned(), "w".repeat(16_384));
    let small = subc_protocol::manifest::ModuleManifest::builder("small", "0.1.0").build();
    for (connection, manifest) in [(1, large), (2, small)] {
        registry
            .register_with_control_ops(
                manifest,
                PROTOCOL_VERSION,
                ConnectionId::new(connection),
                vec![],
            )
            .unwrap();
    }
    let generation = registry.catalog_generation().unwrap();
    let handler = ControlHandler::new(registry);

    let (bytes, _) = handler
        .build_catalog_body(0, generation, Some("small"), 4_096)
        .unwrap();
    let reply: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(reply["modules"].as_array().unwrap().len(), 1);
    assert_eq!(reply["modules"][0]["module_id"], "small");
    let error = handler
        .build_catalog_body(0, generation, None, 4_096)
        .unwrap_err();
    assert!(error.to_string().contains("control frame size bound"));

    handler.cached_catalog_body(0, Some("small")).unwrap();
    let cache = handler.catalog_cache.lock().unwrap();
    assert!(cache.full.is_none());
    assert_eq!(cache.filtered.as_ref().unwrap().0, "small");
}

#[test]
fn catalog_cache_returns_the_filtered_snapshot_during_unrelated_churn() {
    use subc_protocol::manifest::ModuleManifest;
    let registry = Arc::new(Registry::default());
    let handler = ControlHandler::new(registry.clone());
    let register = |id: &str, connection| {
        registry
            .register_with_control_ops(
                ModuleManifest::builder(id, "0.1.0").build(),
                PROTOCOL_VERSION,
                ConnectionId::new(connection),
                vec![],
            )
            .unwrap()
    };
    register("stable", 1);
    for _ in 2..6 {
        let generation = registry.catalog_generation().unwrap();
        let bytes = handler
            .cached_catalog_body_observed(1, Some("stable"), || {
                let n = registry.catalog_generation().unwrap() + 100;
                register(&format!("unrelated-{n}"), n);
            })
            .unwrap();
        let response: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(response["generation"], generation);
        let modules = response["modules"].as_array().unwrap();
        assert_eq!(modules.len(), 1);
        assert_eq!(modules[0]["module_id"], "stable");
        assert_eq!(modules[0]["state"], "running");
        assert!(handler.catalog_cache.lock().unwrap().filtered.is_none());
    }
}

/// Modules that start at the same time change the catalog faster than a full
/// reply is built. The reader still gets one, named after the generation it
/// can't be older than, and the cache doesn't keep it.
#[test]
fn catalog_cache_answers_a_full_read_while_modules_keep_changing() {
    use subc_protocol::manifest::ModuleManifest;
    let registry = Arc::new(Registry::default());
    let handler = ControlHandler::new(registry.clone());
    let register = |id: &str, connection| {
        registry
            .register_with_control_ops(
                ModuleManifest::builder(id, "0.1.0").build(),
                PROTOCOL_VERSION,
                ConnectionId::new(connection),
                vec![],
            )
            .unwrap()
    };
    register("first", 1);
    let mut builds = 0;
    let bytes = handler
        .cached_catalog_body_observed(1, None, || {
            builds += 1;
            register(&format!("starting-{builds}"), 100 + builds);
        })
        .unwrap();
    let reply: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    // The last build saw everything that registered before it, and its
    // generation is older than the current one.
    let ids: Vec<_> = reply["modules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["module_id"].as_str().unwrap())
        .collect();
    assert_eq!(builds, 3);
    assert_eq!(ids, ["first", "starting-1", "starting-2"]);
    assert!(reply["generation"].as_u64().unwrap() < registry.catalog_generation().unwrap());
    assert!(handler.catalog_cache.lock().unwrap().full.is_none());

    let bytes = handler.cached_catalog_body(1, None).unwrap();
    let reply: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(reply["modules"].as_array().unwrap().len(), 4);
}
