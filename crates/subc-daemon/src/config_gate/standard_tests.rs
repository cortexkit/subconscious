use super::*;
use std::collections::BTreeSet;

fn installation(system: System) -> Installation {
    Installation {
        system,
        data_dir: "/home/ana/cortexkit".into(),
        connections: vec![
            "/run/ana/subc.json".into(),
            "/home/ana/cortexkit/run/subc.json".into(),
        ],
    }
}

/// The entry of a module on a new computer.
pub(crate) fn example(module: &StandardModule, installation: &Installation) -> Value {
    let program = module.program_path(installation);
    let nats = installation.data_dir.join("nats");
    let connection = &installation.connections[0];
    match module.id {
        BUS => bus_entry(
            &program,
            &json!({
                "CKBUS_NATS_URL": "nats://127.0.0.1:14232",
                "CKBUS_OPERATOR_JWT": text(&nats.join("operator.jwt")),
                "CKBUS_SYSTEM_ACCOUNT": format!("A{}", &"B2C7".repeat(14)[..55]),
            }),
        ),
        BUS_SERVER => {
            let mut entry = bus_server_entry(&program, &nats.join("server.conf"), connection);
            entry["health"] = bus_server_health();
            entry
        }
        BUS_HUB => {
            let settings = installation.data_dir.join("nats-hub").join("server.conf");
            bus_server_entry(&program, &settings, connection)
        }
        _ => Value::Object(module.entry(installation.system, &installation.data_dir.join("bin"))),
    }
}

fn everywhere() -> impl Iterator<Item = (&'static StandardModule, Installation, Value)> {
    MODULES.iter().flat_map(|module| {
        System::ALL.map(|system| {
            let installation = installation(system);
            let entry = example(module, &installation);
            (module, installation, entry)
        })
    })
}

fn only(code: &'static str, member: &str) -> Vec<Difference> {
    vec![difference(code, member)]
}

#[test]
fn the_entry_of_a_new_computer_is_standard_for_every_module_and_system() {
    for (module, installation, entry) in everywhere() {
        assert_eq!(compare(module.id, &entry, &installation), [], "{entry}");
    }
    let ids: BTreeSet<_> = MODULES.iter().map(|module| module.id).collect();
    assert_eq!(ids.len(), MODULES.len());
    for module in MODULES {
        assert!(module.comes_with.iter().all(|id| ids.contains(id)));
        assert_ne!(plain_name(module.id), module.id);
    }
}

#[test]
fn one_changed_detail_of_an_entry_is_named_for_every_module_and_system() {
    for (module, installation, entry) in everywhere() {
        let differs = |change: &dyn Fn(&mut Value), code, member: &str| {
            let mut changed = entry.clone();
            change(&mut changed);
            assert_eq!(
                compare(module.id, &changed, &installation),
                only(code, member),
                "{changed}"
            );
        };
        let program = entry["program"].as_str().unwrap();
        for other in [
            format!("{program}2"),
            format!("/tmp/{}", installation.system.program(module.program)),
            module.program.to_owned(),
        ] {
            differs(
                &|entry| entry["program"] = json!(other),
                codes::OTHER_PROGRAM,
                "program",
            );
        }
        differs(
            &|entry| {
                let mut args = entry["args"].as_array().cloned().unwrap_or_default();
                args.push(json!("--more"));
                entry["args"] = json!(args);
            },
            codes::ARGUMENTS,
            "args",
        );
        for (name, value) in [("DYLD_INSERT_LIBRARIES", "/tmp/x"), ("HOME", "/tmp")] {
            differs(
                &|entry| {
                    let mut env = entry["env"].as_object().cloned().unwrap_or_default();
                    env.insert(name.into(), json!(value));
                    entry["env"] = json!(env);
                },
                codes::ENVIRONMENT,
                "env",
            );
        }
        for declaration in NARROWING_DECLARATIONS {
            differs(
                &|entry| {
                    entry.as_object_mut().unwrap().remove(declaration);
                },
                codes::DECLARATION_MISSING,
                declaration,
            );
            differs(
                &|entry| entry[declaration] = json!(false),
                codes::LAUNCH_SETTING,
                declaration,
            );
        }
        for (member, value) in [
            ("overlap", json!("allowed")),
            ("health", json!({"cadence_ms": 1})),
            ("reserved_prefixes", json!(["everything:"])),
            ("enabled", json!(false)),
            ("program_files", json!(["/tmp/x"])),
        ] {
            differs(
                &|entry| entry[member] = value.clone(),
                codes::LAUNCH_SETTING,
                member,
            );
        }
    }
    let installation = installation(System::Linux);
    assert_eq!(
        compare("my-module", &json!({"program": "/bin/x"}), &installation),
        only(codes::UNKNOWN_MODULE, "")
    );
}

#[test]
fn a_key_file_that_somebody_chose_for_the_vault_is_never_standard() {
    for system in System::ALL {
        let installation = installation(system);
        let mut entry = example(module(VAULT).unwrap(), &installation);
        entry["env"] = json!({"CK_MASTER_KEY_PATH": "/home/ana/key"});
        assert_eq!(
            compare(VAULT, &entry, &installation),
            only(codes::VAULT_KEY_PATH, "env")
        );
        entry["env"]["MORE"] = json!("1");
        assert_eq!(
            compare(VAULT, &entry, &installation),
            only(codes::ENVIRONMENT, "env")
        );
    }
}

/// What `subc-core-v0.24.99` wrote. Only the variable that saves memory may
/// be missing without a word.
#[test]
fn entries_of_the_first_public_setup_lack_only_what_was_added_since() {
    const NOT_RESERVED: [&str; 11] = [
        "aft",
        "magic-context",
        "insula",
        "synapse",
        "fusiform",
        "cingulate",
        "entorhinal",
        "astrocyte",
        "striatum",
        "broca",
        "cerebellum",
    ];
    for (module, installation, mut entry) in everywhere() {
        let old = entry.as_object_mut().unwrap();
        let expected = if NOT_RESERVED.contains(&module.id) {
            old.remove("reserved");
            only(codes::DECLARATION_MISSING, "reserved")
        } else {
            if module.id == "engram" {
                old.remove("env");
            }
            Vec::new()
        };
        assert_eq!(compare(module.id, &entry, &installation), expected);
    }
}

#[test]
fn the_message_bus_reaches_only_its_own_server_with_its_own_files() {
    let installation = installation(System::Linux);
    let entry = example(module(BUS).unwrap(), &installation);
    for (name, value) in [
        (BUS_URL, "nats://127.0.0.1:14223"),
        (BUS_URL, "nats://127.0.0.1:15222"),
        (BUS_URL, "nats://127.0.0.1:+14222"),
        (BUS_URL, "nats://10.0.0.1:14222"),
        (BUS_URL, "tls://127.0.0.1:14222"),
        (BUS_OPERATOR, "/tmp/operator.jwt"),
        (BUS_SYSTEM_ACCOUNT, "someone"),
    ] {
        let mut changed = entry.clone();
        changed["env"][name] = json!(value);
        assert_eq!(
            compare(BUS, &changed, &installation),
            only(codes::ENVIRONMENT, "env"),
            "{name}={value}"
        );
    }
    for id in [BUS_SERVER, BUS_HUB] {
        let entry = example(module(id).unwrap(), &installation);
        for (place, value, code) in [
            (1, "/tmp/server.conf", Some(codes::ARGUMENTS)),
            (3, "/tmp/subc.json", Some(codes::ARGUMENTS)),
            (3, "/home/ana/cortexkit/run/subc.json", None),
        ] {
            let mut changed = entry.clone();
            changed["args"][place] = json!(value);
            assert_eq!(
                compare(id, &changed, &installation),
                code.map_or(Vec::new(), |code| only(code, "args")),
                "{id} {value}"
            );
        }
    }
}

#[test]
fn the_service_settings_are_exactly_what_setup_writes() {
    let written = json!({"version": 1, "storage": {"backend": "sqlite"}, "modules": {"aft": {}}});
    assert_eq!(compare_service_settings(&written), []);
    for (member, value) in [
        ("version", json!(2)),
        ("storage", json!({"backend": "sqlite", "data_home": "/tmp"})),
        ("port", json!(7000)),
        ("reserved_capabilities", json!({"tool-display/v1": "aft"})),
        ("operator_apps", json!([])),
    ] {
        let mut changed = written.clone();
        changed[member] = value;
        assert_eq!(
            compare_service_settings(&changed),
            only(codes::SERVICE_SETTING, member)
        );
    }

    let mut chat = written;
    chat["modules"]["occipital"] = json!({});
    assert_eq!(
        compare_service_settings(&chat),
        only(codes::DECLARATION_MISSING, "reserved_capabilities")
    );
    chat["reserved_capabilities"] = json!({"app-server/v1": "occipital"});
    assert_eq!(
        compare_service_settings(&chat),
        only(codes::DECLARATION_MISSING, "reserved_capabilities")
    );
    chat["reserved_capabilities"]["tool-display/v1"] = json!("occipital");
    assert_eq!(compare_service_settings(&chat), []);
    chat["reserved_capabilities"]["tool-display/v1"] = json!("aft");
    assert_eq!(
        compare_service_settings(&chat),
        only(codes::SERVICE_SETTING, "reserved_capabilities")
    );
}
