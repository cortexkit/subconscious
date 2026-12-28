use super::super::standard_judge::tests::{
    answers_health, begin, computer, finish, finish_with, person, plan, plan_with, Computer, Ready,
};
use super::*;
use crate::config_gate::approval::PhoneSurface;
use crate::config_gate::{ApprovalFacts, PresenceDecision};
use crate::program_origin::unstamped::tests::release_test_sandbox;
use serde_json::json;
use std::sync::Arc;
use subc_config::ApprovalChannel;

/// The attested Alfonso on this computer, which has shown the whole plan.
fn alfonso() -> ApprovalFacts {
    let mut facts = person(true);
    facts.desktop_app = true;
    facts.attested_operator_app = true;
    facts
}

fn phone() -> PhoneSurface {
    PhoneSurface {
        module_id: "callosum".into(),
        connection: 9,
        spawn_generation: 1,
        enabled_by_policy: true,
        opted_in: true,
        approved_declaration: true,
        reserved: true,
        channel_registered: true,
        program_admitted: true,
        active_registration: true,
        keeps_cards: false,
    }
}

/// Turn protection on with a review, whatever is on the computer.
fn turn_on(owner: &Arc<RuntimeOwner>) {
    let view = plan(owner, PlanKind::Stamp);
    let facts = alfonso();
    owner
        .desktop_view_delivered(ConnectionId::new(facts.connection), &view)
        .unwrap();
    let challenge = begin(owner, &view, &facts).unwrap();
    finish(owner, &challenge, &facts, || {}).unwrap();
    owner.lock().unwrap().authority_exit = None;
}

fn without(computer: &Computer, modules: &[&str]) -> Value {
    let whole = computer.service();
    computer.edit(|service| {
        for module in modules {
            service["modules"].as_object_mut().unwrap().remove(*module);
            for capability in standard::reserved_capabilities(module) {
                let reserved = service["reserved_capabilities"].as_object_mut().unwrap();
                reserved.remove(*capability);
                if reserved.is_empty() {
                    service
                        .as_object_mut()
                        .unwrap()
                        .remove("reserved_capabilities");
                }
            }
        }
    });
    whole
}

/// The words of the question that approves this plan.
fn asks(owner: &RuntimeOwner, view: &ConfigPlanView) -> String {
    match begin(owner, view, &person(true)).unwrap() {
        ApplyChallenge::Interactive(ApprovalChallenge::OsPrompt { prompt, .. }) => {
            prompt.split(" — requested by").next().unwrap().to_owned()
        }
        _ => panic!("expected \"Verify it's you\""),
    }
}

fn needs_review(owner: &Arc<RuntimeOwner>, view: &ConfigPlanView) {
    assert_eq!(view.module_set, None);
    let error = begin(owner, view, &person(true)).err().unwrap();
    assert_eq!(error.code, "approval_surface_unavailable");
}

#[test]
fn adding_standard_modules_takes_one_question_that_names_them() {
    let computer = computer!(adding_standard_modules_takes_one_question_that_names_them);
    // Chat Views brings what it reserves, Browser its settings file, and the
    // rules of Connected Devices don't make this one harder.
    let whole = without(&computer, &["occipital", "cerebellum", "callosum"]);
    let owner = computer.owner();
    turn_on(&owner);
    computer.write_service(&whole);
    let view = plan(&owner, PlanKind::Change);
    let set = view.module_set.clone().unwrap();
    assert_eq!(set.added, ["callosum", "cerebellum", "occipital"]);
    assert_eq!(
        asks(&owner, &view),
        "Add Connected Devices, Browser and Computer Use and Chat Views to CortexKit"
    );
    let facts = person(true);
    let challenge = begin(&owner, &view, &facts).unwrap();
    let generation = finish(&owner, &challenge, &facts, || {}).unwrap();
    let (history, _) = owner.history().unwrap();
    let approved = history.iter().find(|entry| entry.id == generation).unwrap();
    assert_eq!(approved.approval_channel, ApprovalChannel::OsPrompt);
}

#[test]
fn without_a_way_to_ask_nothing_is_added() {
    let computer = computer!(without_a_way_to_ask_nothing_is_added);
    let whole = without(&computer, &["insula"]);
    let owner = computer.owner();
    turn_on(&owner);
    computer.write_service(&whole);
    let view = plan(&owner, PlanKind::Change);
    let mut facts = person(false);
    // A phone can't stand in for the question.
    facts.phone = Some(phone());
    assert_eq!(
        begin(&owner, &view, &facts).err().unwrap().code,
        "approval_surface_unavailable"
    );
}

#[test]
fn anything_else_in_the_same_change_keeps_the_review() {
    let computer = computer!(anything_else_in_the_same_change_keeps_the_review);
    let whole = without(&computer, &["insula"]);
    let owner = computer.owner();
    turn_on(&owner);
    let program = standard::module("insula")
        .unwrap()
        .program_path(&computer.installation);
    let genuine = std::fs::read(&program).unwrap();
    type Case<'a> = (&'a str, Box<dyn Fn() + 'a>, Box<dyn Fn() + 'a>);
    let edit = |edit: fn(&mut Value)| {
        let computer = &computer;
        Box::new(move || computer.edit(edit)) as Box<dyn Fn()>
    };
    let nothing = || Box::new(|| {}) as Box<dyn Fn()>;
    let cases: Vec<Case<'_>> = vec![
        (
            "another option",
            edit(|service| service["modules"]["insula"]["args"] = json!(["--more"])),
            nothing(),
        ),
        (
            "not reserved",
            edit(|service| {
                let entry = service["modules"]["insula"].as_object_mut().unwrap();
                entry.remove("reserved");
            }),
            nothing(),
        ),
        (
            "a module of somebody else",
            edit(|service| {
                service["modules"]["mine"] = service["modules"]["insula"].clone();
            }),
            nothing(),
        ),
        (
            "a changed entry of another module",
            edit(|service| service["modules"]["broca"]["args"] = json!(["--more"])),
            nothing(),
        ),
        (
            "a setting of the service",
            edit(|service| service["port"] = json!(7000)),
            nothing(),
        ),
        (
            "a removed module",
            edit(|service| {
                service["modules"].as_object_mut().unwrap().remove("broca");
            }),
            nothing(),
        ),
        (
            "a setting of another module",
            Box::new(|| computer.write_settings("aft", r#"{"lines": 41}"#)),
            Box::new(|| computer.write_settings("aft", r#"{"asks": "sometimes"}"#)),
        ),
        (
            "a program that is no release",
            Box::new(|| std::fs::write(&program, "\u{7f}ELF mine").unwrap()),
            Box::new(|| std::fs::write(&program, &genuine).unwrap()),
        ),
    ];
    for (name, change, back) in cases {
        println!("{name}");
        computer.write_service(&whole);
        change();
        needs_review(&owner, &plan(&owner, PlanKind::Change));
        // The same after the question appeared.
        back();
        computer.write_service(&whole);
        let view = plan(&owner, PlanKind::Change);
        let facts = person(true);
        let challenge = begin(&owner, &view, &facts).unwrap();
        change();
        if !["a setting of another module"].contains(&name) {
            let error = finish(&owner, &challenge, &facts, || {}).unwrap_err();
            assert_eq!(error.code, "plan_stale", "{name}");
        }
        back();
    }
}

#[test]
fn an_entry_that_somebody_changed_is_repaired_with_one_question() {
    let computer = computer!(an_entry_that_somebody_changed_is_repaired_with_one_question);
    let whole = computer.service();
    computer.edit(|service| {
        service["modules"]["broca"]["args"] = json!(["--more"]);
        service["modules"].as_object_mut().unwrap().remove("basal");
    });
    let owner = computer.owner();
    turn_on(&owner);
    computer.write_service(&whole);
    let view = plan(&owner, PlanKind::Change);
    assert_eq!(view.module_set.as_ref().unwrap().repaired, ["broca"]);
    assert_eq!(
        asks(&owner, &view),
        "Add Automations to CortexKit, and repair Model Runner"
    );
}

#[test]
fn removing_modules_takes_one_question_but_some_must_stay() {
    let computer = computer!(removing_modules_takes_one_question_but_some_must_stay);
    let owner = computer.owner();
    turn_on(&owner);
    let whole = without(&computer, &["occipital", "cerebellum"]);
    let view = plan(&owner, PlanKind::Change);
    assert_eq!(
        asks(&owner, &view),
        "Remove Browser and Computer Use and Chat Views from CortexKit"
    );
    let facts = person(true);
    let challenge = begin(&owner, &view, &facts).unwrap();
    finish(&owner, &challenge, &facts, || {}).unwrap();

    computer.write_service(&whole);
    without(
        &computer,
        &["occipital", "cerebellum", "claustrum", "ckbus", "insula"],
    );
    let view = plan(&owner, PlanKind::Change);
    let error = begin(&owner, &view, &person(true)).err().unwrap();
    assert_eq!(error.code, "always_installed");
    assert_eq!(
        error.detail,
        "These parts are always installed: Message Bus and Credential Vault"
    );
    let kept: Vec<_> = standard::MODULES
        .iter()
        .filter(|module| module.always_installed())
        .map(|module| module.id)
        .collect();
    assert_eq!(
        kept,
        ["subc-mcp", "ckbus", "nats-server", "nats-hub", "claustrum"]
    );
}

#[test]
fn a_question_names_as_many_modules_as_fit() {
    let mut set = ConfigModuleSet::default();
    set.added = [
        "aft",
        "basal",
        "broca",
        "cerebellum",
        "cingulate",
        "entorhinal",
        "insula",
    ]
    .map(String::from)
    .into();
    let text = question(&set, None, &CallerIdentity::default(), false)
        .unwrap()
        .shown;
    let text = text.split(" — ").next().unwrap();
    assert_eq!(
        text,
        "Add Agent Foundational Toolkit, Automations, Model Runner, Browser and Computer Use, Approvals, Fonsos and Projects and 1 more to CortexKit"
    );
    assert!(text.chars().count() <= QUESTION_LIMIT);
    set.added.truncate(1);
    let text = question(&set, None, &CallerIdentity::default(), false)
        .unwrap()
        .shown;
    assert!(text.starts_with("Add Agent Foundational Toolkit to CortexKit"));
}

fn last(owner: &RuntimeOwner) -> (u64, HistoryEntry, GateSnapshot) {
    let state = owner.lock().unwrap();
    let (_, body) = state.store.loaded_admission_state();
    (
        body.last_generation,
        body.generations[&body.last_generation].as_ref().clone(),
        GateSnapshot::from_store(&body.approved).unwrap(),
    )
}

#[test]
fn what_an_update_writes_into_an_entry_is_taken_over_without_a_question() {
    let computer = computer!(what_an_update_writes_into_an_entry_is_taken_over_without_a_question);
    let whole = computer.service();
    computer.edit(|service| {
        for module in ["aft", "broca"] {
            let entry = service["modules"][module].as_object_mut().unwrap();
            entry.remove("reserved");
        }
        // A person's own option of Model Runner.
        service["modules"]["broca"]["args"] = json!(["--mine"]);
        for module in ["nats-hub", "mcp-stdio-adapter"] {
            service["modules"].as_object_mut().unwrap().remove(module);
        }
    });
    let mine = computer.service();
    let owner = computer.owner();
    turn_on(&owner);
    assert!(!owner.adopt_standard_entries().unwrap());

    // Both declarations, and the two modules that come with approved ones.
    let mut updated = whole.clone();
    updated["modules"]["broca"] = mine["modules"]["broca"].clone();
    updated["modules"]["broca"]["reserved"] = json!(true);
    computer.write_service(&updated);
    assert!(owner.adopt_standard_entries().unwrap());
    let (generation, entry, approved) = last(&owner);
    assert_eq!(generation, 2);
    assert_eq!(entry.generation.approval_channel, ApprovalChannel::Release);
    assert_eq!(
        entry.approval_id,
        "CortexKit release: Agent Foundational Toolkit, Model Runner, Local MCP Servers, Message Bus Hub"
    );
    let entry_of = |module: &str| {
        document(&approved, &InputKey::Entry(module.into()))
            .cloned()
            .unwrap_or_default()
    };
    for module in ["aft", "broca", "nats-hub", "mcp-stdio-adapter"] {
        assert_eq!(entry_of(module), updated["modules"][module], "{module}");
    }
    assert!(!approved.programs("nats-hub").is_empty());
    let status = owner.status().unwrap();
    assert_eq!(status.pending_proposals, 0, "nothing waits any more");
    // The service still has to start them.
    assert_eq!(owner.pending_authority_exit().unwrap(), Some(2));
    assert!(!owner.adopt_standard_entries().unwrap());
}

#[test]
fn a_persons_change_beside_an_update_keeps_waiting() {
    let computer = computer!(a_persons_change_beside_an_update_keeps_waiting);
    computer.edit(|service| {
        let entry = service["modules"]["aft"].as_object_mut().unwrap();
        entry.remove("reserved");
    });
    let owner = computer.owner();
    turn_on(&owner);
    computer.edit(|service| {
        service["modules"]["aft"]["reserved"] = json!(true);
        service["modules"]["aft"]["args"] = json!(["--more"]);
        service["modules"]["insula"]["env"] = json!({"HOME": "/tmp"});
        service["port"] = json!(7000);
    });
    assert!(owner.adopt_standard_entries().unwrap());
    let (_, _, approved) = last(&owner);
    let aft = document(&approved, &InputKey::Entry("aft".into())).unwrap();
    assert_eq!(aft["reserved"], true);
    assert!(aft.get("args").is_none());
    let service = document(&approved, &InputKey::Daemon).unwrap();
    assert!(service.get("port").is_none());
    assert!(service["modules"]["insula"].get("env").is_none());
    assert_eq!(owner.status().unwrap().pending_proposals, 1);
    // Looking again takes nothing more.
    owner.lock().unwrap().authority_exit = None;
    assert!(!owner.adopt_standard_entries().unwrap());
    assert_eq!(last(&owner).0, 2);
}

/// Everything here could come from another program of the same user.
#[test]
fn nothing_else_is_taken_over_without_a_question() {
    let computer = computer!(nothing_else_is_taken_over_without_a_question);
    let whole = without(
        &computer,
        &["nats-hub", "mcp-stdio-adapter", "plexus", "insula"],
    );
    let owner = computer.owner();
    turn_on(&owner);
    let hub = standard::module("nats-hub").unwrap();
    type Change = fn(&mut Value, &Value);
    let changes: [(&str, Change); 5] = [
        ("a module that Setup adds on request", |now, whole| {
            now["modules"]["insula"] = whole["modules"]["insula"].clone();
        }),
        ("a part of a module that isn't approved", |now, whole| {
            now["modules"]["mcp-stdio-adapter"] = whole["modules"]["mcp-stdio-adapter"].clone();
        }),
        ("the hub with other settings", |now, whole| {
            now["modules"]["nats-hub"] = whole["modules"]["nats-hub"].clone();
            now["modules"]["nats-hub"]["args"][1] = json!("/tmp/server.conf");
        }),
        ("an entry that is standard no more", |now, _| {
            now["modules"]["aft"]["args"] = json!(["--more"]);
        }),
        ("a declaration taken away", |now, _| {
            let entry = now["modules"]["aft"].as_object_mut().unwrap();
            entry.remove("reserved");
        }),
    ];
    let approved = computer.service();
    for (name, change) in changes {
        let mut now = approved.clone();
        change(&mut now, &whole);
        computer.write_service(&now);
        assert!(!owner.adopt_standard_entries().unwrap(), "{name}");
        assert_eq!(last(&owner).0, 1, "{name}");
    }
    // The hub's own entry, but not its program.
    std::fs::write(hub.program_path(&computer.installation), "\u{7f}ELF mine").unwrap();
    let mut now = approved.clone();
    now["modules"]["nats-hub"] = whole["modules"]["nats-hub"].clone();
    computer.write_service(&now);
    assert_eq!(
        owner.adopt_standard_entries().unwrap_err().code,
        "program_refused"
    );
    assert_eq!(last(&owner).0, 1);
}

/// The plan that turns protection on leaves out a settings file that its module
/// refuses. It must not count as changed for that reason, or nobody could apply
/// it.
#[test]
fn a_person_can_turn_it_on_although_a_module_refuses_its_file() {
    let computer = computer!(a_person_can_turn_it_on_although_a_module_refuses_its_file);
    computer.write_settings("aft", r#"{"unknown": 1}"#);
    let owner = computer.owner();
    turn_on(&owner);
    assert!(owner.status().unwrap().approval.unwrap().on);
}

#[test]
fn turning_it_off_takes_verify_its_you_at_this_computer() {
    let computer = computer!(turning_it_off_takes_verify_its_you_at_this_computer);
    let owner = computer.owner();
    turn_on(&owner);
    // Changes that wait don't change who may turn it off, also not those of the
    // module that brings phones.
    computer.edit(|service| service["modules"]["callosum"]["args"] = json!(["--more"]));
    let view = plan(&owner, PlanKind::Unstamp);
    assert_eq!(
        asks(&owner, &view),
        "Turn off Settings protection, so that any program you run can change CortexKit's settings"
    );

    // A phone can't, also when nobody can be asked here.
    let mut elsewhere = person(false);
    elsewhere.phone = Some(phone());
    assert_eq!(
        begin(&owner, &view, &elsewhere).err().unwrap().code,
        "approval_surface_unavailable"
    );
    // Nor can another account or another computer, which isn't this account.
    let mut other = person(true);
    other.owner_uid = false;
    assert_eq!(
        begin(&owner, &view, &other).err().unwrap().code,
        "approval_surface_unavailable"
    );

    let facts = person(true);
    let no = begin(&owner, &view, &facts).unwrap();
    let error = owner
        .finish_approval(
            no.attempt(),
            &facts,
            ApprovalReply::Presence(PresenceDecision::Declined),
            5,
        )
        .unwrap_err();
    assert_eq!(error.code, "approval_declined");
    assert!(owner.status().unwrap().approval.unwrap().on);

    let yes = begin(&owner, &view, &facts).unwrap();
    finish(&owner, &yes, &facts, || {}).unwrap();
    let approval = owner.status().unwrap().approval.unwrap();
    assert!(!approval.on);
    assert_eq!(approval.channel, Some(ApprovalChannel::OsPrompt));
}

/// `reach` is a setting that a higher value lets do more.
const REACH: &str = r#"{"reach": {"type": "integer", "description": "Reach", "default": 1,
    "x-ck-bound": "lower_only"}}"#;

/// `insula` and `cerebellum` were added with "Verify it's you", and their
/// settings files hold these lines from an earlier installation.
fn with_added_modules(computer: &Computer, files: &[(&str, &str)]) -> Arc<RuntimeOwner> {
    let whole = without(computer, &["insula", "cerebellum"]);
    let owner = computer.owner();
    owner.disconnected(ConnectionId::new(11));
    turn_on(&owner);
    for (module, text) in files {
        computer.write_settings(module, text);
    }
    computer.write_service(&whole);
    let view = plan(&owner, PlanKind::Change);
    assert_eq!(
        view.module_set.as_ref().unwrap().added,
        ["cerebellum", "insula"]
    );
    let facts = person(true);
    let challenge = begin(&owner, &view, &facts).unwrap();
    finish(&owner, &challenge, &facts, || {}).unwrap();
    owner
}

/// The values that the module on `connection` gets, if it gets any.
fn in_force(owner: &RuntimeOwner, connection: u64, module: &str) -> Option<Value> {
    let request = subc_protocol::config::ConfigGetRequest::new();
    let reply = owner
        .module_get(ConnectionId::new(connection), module, request)
        .ok()?;
    Some(reply.pending.or(reply.active)?.effective)
}

#[test]
fn a_new_module_of_a_release_gets_its_settings_without_a_question() {
    let computer = computer!(a_new_module_of_a_release_gets_its_settings_without_a_question);
    let owner = with_added_modules(&computer, &[]);
    computer.start(&owner, 30, "insula", REACH, true);
    assert_eq!(in_force(&owner, 30, "insula").unwrap(), json!({"reach": 1}));
    let (generation, entry, _) = last(&owner);
    assert_eq!(generation, 3);
    assert_eq!(entry.generation.approval_channel, ApprovalChannel::Release);
    assert_eq!(entry.approval_id, "CortexKit release: Usage Limits");
    let notes = &entry.generation.changeset.apply_plan["setting_notes"];
    assert_eq!(*notes, json!([]));
    computer.start(
        &owner,
        31,
        "cerebellum",
        super::super::standard_judge::tests::BROWSER,
        true,
    );
    assert_eq!(
        in_force(&owner, 31, "cerebellum").unwrap()["browser"]["mode"],
        "automatic"
    );
    assert_eq!(owner.status().unwrap().pending_proposals, 0);
}

#[test]
fn an_old_line_in_the_file_of_a_new_module_waits() {
    let computer = computer!(an_old_line_in_the_file_of_a_new_module_waits);
    let owner = with_added_modules(
        &computer,
        &[
            ("insula", r#"{"reach": 9}"#),
            (
                "cerebellum",
                r#"{"browser": {"mode": "automatic", "path": "/tmp/x"}}"#,
            ),
        ],
    );
    computer.start(&owner, 30, "insula", REACH, true);
    assert_eq!(in_force(&owner, 30, "insula").unwrap(), json!({"reach": 1}));
    assert_eq!(owner.status().unwrap().pending_proposals, 1);
    computer.start(
        &owner,
        31,
        "cerebellum",
        super::super::standard_judge::tests::BROWSER,
        true,
    );
    // What Setup writes counts, and the line beside it waits.
    assert_eq!(
        in_force(&owner, 31, "cerebellum").unwrap()["browser"],
        json!({"mode": "automatic", "path": ""})
    );
    assert_eq!(owner.status().unwrap().pending_proposals, 1);
    // The waiting lines of both are in the next plan.
    let waits = plan(&owner, PlanKind::Change);
    for module in ["insula", "cerebellum"] {
        let key = format!("module:{module:?}");
        assert!(waits.plan.input_vector.inputs.contains_key(&key), "{key}");
    }
}

/// Settings protection went on beside the file of a module that declared no
/// settings. Nobody has seen that file, so nothing of it counts when a later
/// version of the module, or the same process, declares settings after all.
#[test]
fn a_file_waits_when_its_module_declares_settings_only_later() {
    let computer = computer!(a_file_waits_when_its_module_declares_settings_only_later);
    let module = "magic-context";
    computer.write_settings(module, r#"{"reach": 9}"#);
    let owner = computer.owner();
    computer.run_without_settings(&owner, 20, module);
    answers_health(&owner, 20);
    let ready = Ready::from([(module.to_owned(), ConnectionId::new(20))]);
    let view = plan_with(&owner, PlanKind::Stamp, &ready);
    let facts = person(false);
    let challenge = begin(&owner, &view, &facts).unwrap();
    finish_with(&owner, &challenge, &facts, &ready, || {}).unwrap();
    owner.lock().unwrap().authority_exit = None;
    assert_eq!(owner.status().unwrap().pending_proposals, 0);

    let declaration = computer.declaration(module, REACH);
    owner
        .declare(ConnectionId::new(20), module, declaration, true)
        .unwrap();
    assert_eq!(in_force(&owner, 20, module), None);
    owner.disconnected(ConnectionId::new(20));

    computer.start(&owner, 30, module, REACH, true);
    assert_eq!(in_force(&owner, 30, module).unwrap(), json!({"reach": 1}));
    assert_eq!(owner.status().unwrap().pending_proposals, 1);
    // The waiting file is in the next plan.
    let waits = plan(&owner, PlanKind::Change);
    let key = format!("module:{module:?}");
    assert!(waits.plan.input_vector.inputs.contains_key(&key), "{key}");
}

#[test]
fn a_new_module_that_is_no_release_waits_for_its_settings() {
    let computer = computer!(a_new_module_that_is_no_release_waits_for_its_settings);
    let owner = with_added_modules(&computer, &[]);
    computer.start(&owner, 30, "insula", REACH, false);
    assert_eq!(in_force(&owner, 30, "insula"), None);
    let (generation, _, approved) = last(&owner);
    assert_eq!(generation, 2);
    let declaration = InputKey::Declaration("insula".into());
    assert!(!approved.inputs.contains_key(&declaration));
}

#[test]
fn another_declaration_of_the_same_version_waits() {
    let computer = computer!(another_declaration_of_the_same_version_waits);
    let owner = with_added_modules(&computer, &[]);
    computer.start(&owner, 30, "insula", REACH, true);
    let (_, _, before) = last(&owner);
    owner.disconnected(ConnectionId::new(30));
    let wider = REACH.replace("\"default\": 1", "\"default\": 9");
    computer.start(&owner, 31, "insula", &wider, true);
    let _ = in_force(&owner, 31, "insula");
    let (generation, _, after) = last(&owner);
    assert_eq!(generation, 3);
    let declaration = InputKey::Declaration("insula".into());
    assert_eq!(before.inputs[&declaration], after.inputs[&declaration]);
}

const PROXY: &str =
    r#"{"proxy": {"address": "http://proxy.example:8080", "direct": ["a.example", "10.0.0.0/8"]}}"#;

/// The proxy that a module started now would get.
fn proxy(owner: &RuntimeOwner) -> Option<String> {
    let state = owner.lock().unwrap();
    super::super::super::daemon_settings::proxy(state.gate.daemon_view.as_ref())
        .map(|proxy| proxy.address().to_owned())
}

fn approve(owner: &Arc<RuntimeOwner>, view: &ConfigPlanView) {
    let facts = person(true);
    let challenge = begin(owner, view, &facts).unwrap();
    finish(owner, &challenge, &facts, || {}).unwrap();
    owner.lock().unwrap().authority_exit = None;
}

#[test]
fn a_proxy_beside_modules_is_named_whole_in_their_question() {
    let computer = computer!(a_proxy_beside_modules_is_named_whole_in_their_question);
    let whole = without(&computer, &["insula"]);
    let owner = computer.owner();
    turn_on(&owner);
    computer.write_service(&whole);
    computer.write_settings("daemon", PROXY);
    let view = plan(&owner, PlanKind::Change);
    assert_eq!(view.module_set.as_ref().unwrap().added, ["insula"]);
    assert_eq!(
        asks(&owner, &view),
        format!(
            "Add {} to CortexKit, and use the proxy http://proxy.example:8080 (not for a.example, 10.0.0.0/8)",
            standard::plain_name("insula")
        )
    );
    // The file holds something else than the question said.
    let facts = person(true);
    let challenge = begin(&owner, &view, &facts).unwrap();
    let other = PROXY.replace("proxy.example", "other.example");
    computer.write_settings("daemon", &other);
    let error = finish(&owner, &challenge, &facts, || {}).unwrap_err();
    assert_eq!(error.code, "plan_stale");
    assert_eq!(proxy(&owner), None);

    computer.write_settings("daemon", PROXY);
    approve(&owner, &plan(&owner, PlanKind::Change));
    assert_eq!(proxy(&owner).as_deref(), Some("http://proxy.example:8080"));

    // Removed again, alone and with a module.
    std::fs::remove_file(computer.settings_path("daemon")).unwrap();
    let view = plan(&owner, PlanKind::Change);
    assert_eq!(view.module_set, None);
    assert_eq!(
        asks(&owner, &view),
        "Stop using the proxy http://proxy.example:8080 for CortexKit's connections"
    );
    without(&computer, &["insula"]);
    let view = plan(&owner, PlanKind::Change);
    assert_eq!(
        asks(&owner, &view),
        format!(
            "Remove {} from CortexKit, and stop using the proxy http://proxy.example:8080",
            standard::plain_name("insula")
        )
    );
    approve(&owner, &view);
    assert_eq!(proxy(&owner), None);
}

#[test]
fn a_proxy_alone_takes_one_question_with_all_of_it() {
    let computer = computer!(a_proxy_alone_takes_one_question_with_all_of_it);
    let owner = computer.owner();
    turn_on(&owner);
    computer.write_settings("daemon", PROXY);
    let view = plan(&owner, PlanKind::Change);
    assert_eq!(
        asks(&owner, &view),
        "Use the proxy http://proxy.example:8080 for CortexKit's connections (not for a.example, 10.0.0.0/8)"
    );
    approve(&owner, &view);
    // Another exception alone shows the whole setting, too.
    computer.write_settings("daemon", &PROXY.replace("a.example", "b.example"));
    assert_eq!(
        asks(&owner, &plan(&owner, PlanKind::Change)),
        "Use the proxy http://proxy.example:8080 for CortexKit's connections (not for b.example, 10.0.0.0/8)"
    );
}

#[test]
fn a_proxy_that_the_question_cannot_show_needs_the_review() {
    let computer = computer!(a_proxy_that_the_question_cannot_show_needs_the_review);
    let whole = without(&computer, &["insula"]);
    let owner = computer.owner();
    turn_on(&owner);
    let long: Vec<_> = (0..10).map(|n| format!("server-{n}.example")).collect();
    let cases = [
        // Too long to be shown whole.
        json!({"proxy": {"address": "http://proxy.example:8080", "direct": long}}),
        // Another setting of the service changes with it.
        json!({"proxy": {"address": "http://proxy.example:8080"}, "question_details": true}),
        // A list without a proxy has no effect that the question could name.
        json!({"proxy": {"direct": ["a.example"]}}),
    ];
    for settings in cases {
        computer.write_settings("daemon", &settings.to_string());
        needs_review(&owner, &plan(&owner, PlanKind::Change));
        let modules = computer.service();
        computer.write_service(&whole);
        let view = plan(&owner, PlanKind::Change);
        let error = begin(&owner, &view, &person(true)).err().unwrap();
        assert_eq!(error.code, "approval_surface_unavailable", "{settings}");
        computer.write_service(&modules);
    }
}

#[test]
fn protection_goes_on_with_one_question_that_names_the_proxy() {
    let computer = computer!(protection_goes_on_with_one_question_that_names_the_proxy);
    computer.write_settings("daemon", PROXY);
    let owner = computer.owner();
    let view = plan(&owner, PlanKind::Stamp);
    // It never goes on by itself with a proxy that nobody has seen.
    assert_eq!(view.standard, Some(false));
    assert!(view.not_standard.iter().all(|row| row
        .message
        .contains("a proxy for CortexKit that nobody has confirmed")));
    assert_eq!(
        asks(&owner, &view),
        "Turn on Settings protection, and use the proxy http://proxy.example:8080 (not for a.example, 10.0.0.0/8)"
    );
    let facts = person(true);
    let challenge = begin(&owner, &view, &facts).unwrap();
    // Something else stopped being standard after the question.
    computer.write_settings("aft", r#"{"asks": "never"}"#);
    let error = finish(&owner, &challenge, &facts, || {}).unwrap_err();
    assert_eq!(error.code, "plan_stale");
    let view = plan(&owner, PlanKind::Stamp);
    assert_eq!(
        begin(&owner, &view, &facts).err().unwrap().code,
        "approval_surface_unavailable"
    );

    computer.write_settings("aft", r#"{"asks": "sometimes"}"#);
    // A proxy that can't be used is a mistake in the file, and no question can settle that.
    computer.write_settings("daemon", r#"{"proxy": {"address": "ftp://proxy.example"}}"#);
    let view = plan(&owner, PlanKind::Stamp);
    assert_eq!(view.refusals.len(), 1);
    assert_eq!(view.refusals[0].path, "/proxy/address");
    assert_eq!(
        begin(&owner, &view, &facts).err().unwrap().code,
        "plan_refused"
    );

    computer.write_settings("daemon", PROXY);
    let view = plan(&owner, PlanKind::Stamp);
    assert_eq!(
        begin(&owner, &view, &person(false)).err().unwrap().code,
        "approval_surface_unavailable"
    );
    approve(&owner, &view);
    let status = owner.status().unwrap();
    assert!(status.approval.unwrap().on);
    assert_eq!(proxy(&owner).as_deref(), Some("http://proxy.example:8080"));
}
