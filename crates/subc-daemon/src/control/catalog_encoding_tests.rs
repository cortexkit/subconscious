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
        .build_catalog_body(0, generation, CatalogFilter::Module("small"), 4_096, || {})
        .unwrap();
    let reply: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(reply["modules"].as_array().unwrap().len(), 1);
    assert_eq!(reply["modules"][0]["module_id"], "small");
    let error = handler
        .build_catalog_body(0, generation, CatalogFilter::All, 4_096, || {})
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
            .cached_catalog_body_observed(1, CatalogFilter::Module("stable"), |step| {
                if step != CatalogRead::Built {
                    return;
                }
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
        .cached_catalog_body_observed(1, CatalogFilter::All, |step| {
            if step != CatalogRead::Built {
                return;
            }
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

/// A module leaves and comes back while the entries of a full reply are read.
/// The list then lacks it although it was complete before and after.
#[test]
fn catalog_complete_is_false_in_a_reply_that_a_membership_change_raced() {
    use crate::registry::CatalogLifecycle;
    use crate::supervise::ModuleState;
    use subc_control::ModuleProtocol;

    let registry = Arc::new(Registry::default());
    let handler = ControlHandler::new(registry.clone());
    let lifecycle = |state| CatalogLifecycle {
        state,
        enabled: true,
        draining_to_replace: false,
    };
    let install = |id: &str| {
        registry
            .catalog_install(id, ModuleProtocol::Subc, lifecycle(ModuleState::Starting))
            .unwrap()
    };
    registry
        .catalog_configured(["bus", "notes"].map(|id| (id.to_owned(), ModuleProtocol::Subc, true)));
    install("bus");
    install("notes");
    let read = |observe: &mut dyn FnMut(CatalogRead)| -> serde_json::Value {
        serde_json::from_slice(
            &handler
                .cached_catalog_body_observed(1, CatalogFilter::All, observe)
                .unwrap(),
        )
        .unwrap()
    };

    let raced = read(&mut |step| match step {
        CatalogRead::Listed => registry.catalog_remove("bus"),
        CatalogRead::Built => {
            install("bus");
        }
    });
    assert_eq!(raced["modules"].as_array().unwrap().len(), 1, "{raced}");
    assert_eq!(raced["catalog_complete"], false);
    assert!(handler.catalog_cache.lock().unwrap().full.is_none());

    // The module is back before its row is read, so the row is there. Its ids
    // still come from another moment than the rows.
    let raced = read(&mut |step| {
        if step == CatalogRead::Listed {
            registry.catalog_remove("bus");
            install("bus");
        }
    });
    assert_eq!(raced["modules"].as_array().unwrap().len(), 2, "{raced}");
    assert_eq!(raced["catalog_complete"], false);
    assert!(raced["generation"].as_u64().unwrap() < registry.catalog_generation().unwrap());

    // Children that aren't listed don't count. A `false` here would stay in the
    // cache, because their coming and going leaves the generation alone.
    let plain = read(&mut |step| {
        if step == CatalogRead::Listed {
            registry
                .catalog_install(
                    "plain",
                    ModuleProtocol::None,
                    lifecycle(ModuleState::Starting),
                )
                .unwrap();
            registry.catalog_remove("plain");
        }
    });
    assert_eq!(plain["catalog_complete"], true);
    assert!(handler.catalog_cache.lock().unwrap().full.is_some());

    // A module that only changes its state is listed all along.
    let token = install("notes");
    let mut stopped = false;
    let raced = read(&mut |step| {
        if step == CatalogRead::Listed {
            stopped = !stopped;
            let state = if stopped {
                ModuleState::Stopped
            } else {
                ModuleState::Starting
            };
            registry.catalog_lifecycle_changed("notes", token, lifecycle(state));
        }
    });
    assert_eq!(raced["catalog_complete"], true);
    assert!(handler.catalog_cache.lock().unwrap().full.is_none());
}

/// Programs look for the module behind a capability all the time. They get its
/// row, not every module's.
#[test]
fn catalog_list_narrows_to_the_modules_that_provide_a_capability() {
    use subc_protocol::manifest::{CapabilityDeclarations, ModuleManifest};
    let registry = Arc::new(Registry::default());
    let handler = ControlHandler::new(registry.clone());
    let register = |id: &str, capability: &str, connection| {
        let declared = CapabilityDeclarations {
            provides: vec![capability.to_owned()],
            requires: vec![],
            must_never_reach: vec![],
        };
        let manifest = ModuleManifest::builder(id, "0.1.0")
            .capabilities(Some(declared))
            .build();
        registry
            .register_with_control_ops(
                manifest,
                PROTOCOL_VERSION,
                ConnectionId::new(connection),
                vec![],
            )
            .unwrap();
    };
    let ask = |request: serde_json::Value| -> serde_json::Value {
        let module_id = request["module_id"].as_str().map(str::to_owned);
        let frame = Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            2,
            serde_json::to_vec(&request).unwrap(),
        )
        .unwrap();
        let reply = handler.handle_catalog_list(frame, module_id).unwrap();
        serde_json::from_slice(&reply[0].body).unwrap()
    };
    let named = |reply: &serde_json::Value| -> Vec<String> {
        let rows = reply["modules"].as_array().unwrap().iter();
        rows.map(|row| row["module_id"].as_str().unwrap().to_owned())
            .collect()
    };
    let spending = serde_json::json!({"op": "catalog.list", "provides": "spending/v1"});
    register("one", "spending/v1", 1);
    register("two", "other/v1", 2);
    for _ in 0..2 {
        assert_eq!(named(&ask(spending.clone())), ["one"]);
    }
    let builds = handler.catalog_cache.lock().unwrap().builds;
    let all = ask(serde_json::json!({"op": "catalog.list"}));
    assert_eq!(named(&all), ["one", "two"], "nothing else is narrowed");
    let narrowed = ask(spending.clone());
    assert_eq!(narrowed["modules"][0], all["modules"][0], "the same row");
    assert_eq!(narrowed["catalog_complete"], all["catalog_complete"]);
    assert_eq!(handler.catalog_cache.lock().unwrap().builds, builds);

    // A module that comes later is in the next answer.
    register("three", "spending/v1", 3);
    assert_eq!(named(&ask(spending)), ["one", "three"]);
    let unknown = serde_json::json!({"op": "catalog.list", "provides": "nobody/v1"});
    assert!(named(&ask(unknown)).is_empty());
    let both =
        serde_json::json!({"op": "catalog.list", "module_id": "two", "provides": "spending/v1"});
    assert_eq!(named(&ask(both)), ["two"], "a module's name goes first");
}
