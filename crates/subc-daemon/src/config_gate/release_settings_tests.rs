//! What a new version may change in the settings of its module. Each test
//! starts from approved settings, installs a release with another schema and
//! looks at the first values the new version gets.

use super::*;
use std::sync::Arc;
use subc_control::config::{
    setting_note_codes as notes, ConfigControlResponse, ConfigSettingNote, ConfigShowReply,
};
use subc_protocol::config::{ConfigAppliedRequest, ConfigApplyResult, ConfigGetRequest};

fn setting(kind: &str, default: serde_json::Value) -> serde_json::Value {
    let mut setting =
        json!({"type": kind, "description": "A setting", "x-ck-apply": "module_restart"});
    if default.is_null() {
        setting["x-ck-required"] = json!(false);
    } else {
        setting["default"] = default;
    }
    setting
}

fn number(default: i64) -> serde_json::Value {
    setting("integer", json!(default))
}

/// A module whose versions differ in their settings.
struct Module {
    computer: Computer,
    owner: Option<Arc<RuntimeOwner>>,
    connection: u64,
    made: u64,
}

impl Module {
    /// Version 1.0.0 with these settings, approved and running.
    fn new(
        mut computer: Computer,
        settings: serde_json::Value,
        file: Option<serde_json::Value>,
    ) -> Self {
        declare(&mut computer.rig, settings);
        if let Some(file) = file {
            std::fs::write(&computer.rig.declaration.user_file, file.to_string()).unwrap();
        }
        computer.keep(10, "1.0.0");
        computer.install("1.0.0");
        let owner = Arc::new(computer.rig.owner("settings"));
        computer.rig.declare(&owner, 10);
        computer.rig.stamp(&owner);
        let mut module = Self {
            computer,
            owner: Some(owner),
            connection: 10,
            made: 10,
        };
        let generation = module.last_generation();
        module.start().unwrap();
        module.apply(generation);
        module
    }

    fn owner(&self) -> &RuntimeOwner {
        self.owner.as_ref().unwrap()
    }

    fn last_generation(&self) -> u64 {
        body(self.owner()).last_generation
    }

    fn disk(&self) -> String {
        std::fs::read_to_string(&self.computer.rig.declaration.user_file).unwrap()
    }

    fn write(&self, file: serde_json::Value) {
        std::fs::write(
            &self.computer.rig.declaration.user_file,
            serde_json::to_string_pretty(&file).unwrap(),
        )
        .unwrap();
    }

    /// Install a version with these settings and start it.
    fn update(&mut self, version: &str, settings: serde_json::Value) -> Option<serde_json::Value> {
        self.made += 10;
        self.computer.keep(self.made, version);
        self.install(version, settings)
    }

    fn install(&mut self, version: &str, settings: serde_json::Value) -> Option<serde_json::Value> {
        declare(&mut self.computer.rig, settings);
        self.computer.install(version);
        self.start()
    }

    /// Start the installed program, and return the values it gets first, as
    /// the settings it has to apply. `None` when it gets only the approved
    /// ones of the version before.
    fn start(&mut self) -> Option<serde_json::Value> {
        let owner = self.owner.as_ref().unwrap();
        let admission = owner.prepare_spawn(&spec(&self.computer.rig)).unwrap();
        owner
            .delivery_spawned_for_admission_in_slot(
                "a",
                &admission,
                tokio::time::Instant::now(),
                Duration::ZERO,
                Duration::ZERO,
                true,
                None,
            )
            .unwrap()
            .unwrap();
        self.connection += 1;
        self.computer.rig.declare(owner, self.connection);
        let reply = owner
            .module_get(
                ConnectionId::new(self.connection),
                "a",
                ConfigGetRequest::new(),
            )
            .unwrap();
        if reply.declaration_pending.is_some() {
            return None;
        }
        let view = reply.pending.or(reply.active).unwrap();
        if let Some(attempt) = view.attempt {
            owner
                .delivery_written(
                    ConnectionId::new(self.connection),
                    view.generation,
                    attempt,
                    tokio::time::Instant::now(),
                )
                .unwrap();
            let applied = owner
                .module_applied(
                    ConnectionId::new(self.connection),
                    "a",
                    ConfigAppliedRequest::new(
                        view.generation,
                        attempt,
                        ConfigApplyResult::Ack,
                        vec![],
                    ),
                )
                .unwrap();
            assert_eq!(applied, delivery::AppliedDisposition::Active);
        }
        Some(view.effective)
    }

    fn apply(&self, generation: u64) {
        let mut state = self.owner().lock().unwrap();
        state
            .store
            .record_delivery(
                &crate::config_store::Tuple {
                    module: "a".into(),
                    project: None,
                },
                generation,
                true,
            )
            .unwrap();
    }

    fn restart_service(&mut self) {
        self.owner = None;
        self.owner = Some(Arc::new(self.computer.rig.owner("settings-restarted")));
    }

    /// The value in force, its source and the notes of `config.show`.
    fn show(&self) -> (serde_json::Value, serde_json::Value, Vec<ConfigSettingNote>) {
        let shown = self
            .owner()
            .settings_show(BTreeSet::new(), "a".into(), None, &BTreeSet::new(), "linux")
            .unwrap();
        let wire = serde_json::to_value(&shown).unwrap();
        let ConfigShowReply { show, notes, .. } = serde_json::from_value(wire.clone()).unwrap();
        let ConfigControlResponse::Show { effective, .. } = *show else {
            unreachable!()
        };
        (effective, wire["sources"].clone(), notes)
    }

    fn note(&self, path: &str) -> Option<ConfigSettingNote> {
        let (_, _, notes) = self.show();
        let mut found = notes.into_iter().filter(|note| note.path == path);
        let note = found.next();
        assert!(found.next().is_none(), "one note for {path}");
        note
    }

    #[track_caller]
    fn assert_note(&self, path: &str, code: &str, message: &str) -> ConfigSettingNote {
        let note = self
            .note(path)
            .unwrap_or_else(|| panic!("no note for {path}"));
        assert_eq!((note.code.as_str(), note.message.as_str()), (code, message));
        note
    }

    fn waits(&self) -> bool {
        self.owner().polled_status().unwrap().pending_proposals > 0
    }

    /// A person approves the settings files as they are now.
    fn approve(&self) -> u64 {
        approve_change(self.owner())
    }
}

fn approve_change(owner: &RuntimeOwner) -> u64 {
    let prepared = owner.prepare(PlanKind::Change).unwrap();
    let plan = owner.finish_plan(prepared, daemon_review).unwrap();
    owner
        .desktop_view_delivered(ConnectionId::new(7), &plan)
        .unwrap();
    let challenge = owner.begin_approval(&plan.digest, &Rig::facts()).unwrap();
    owner
        .finish_approval(
            challenge.attempt(),
            &Rig::facts(),
            ApprovalReply::Presence(crate::config_gate::PresenceDecision::InteractiveApproval),
            2,
        )
        .unwrap()
}

fn declare(rig: &mut Rig, settings: serde_json::Value) {
    rig.declaration.schema["properties"] = settings;
}

#[test]
fn a_new_setting_starts_with_its_built_in_value() {
    let computer = computer!(a_new_setting_starts_with_its_built_in_value);
    let mut module = Module::new(
        computer,
        json!({"limit": number(1)}),
        Some(json!({"limit": 5})),
    );
    let before = body(module.owner());
    let disk = module.disk();
    let first = module.update(
        "1.4.0",
        json!({"limit": number(1), "added": setting("string", json!("fresh"))}),
    );
    // The first values are complete, so nothing restarts it a second time.
    assert_eq!(first, Some(json!({"limit": 5, "added": "fresh"})));
    assert!(module.owner().pending_config_restarts().unwrap().is_empty());

    let after = body(module.owner());
    // One generation for the program and one for its settings.
    assert_eq!(after.last_generation, before.last_generation + 2);
    let entry = &after.generations[&after.last_generation];
    assert_eq!(entry.generation.approval_channel, ApprovalChannel::Release);
    assert_eq!(entry.approval_id, "CortexKit release: widget 1.4.0");
    let (history, _) = module.owner().history().unwrap();
    let named = &history.last().unwrap().changeset.apply_plan["setting_notes"];
    assert_eq!(named[0]["path"], "/added");
    assert_eq!(named[0]["message"], "New in version 1.4.0.");
    let note = module.assert_note("/added", notes::NEW, "New in version 1.4.0.");
    assert_eq!(note.version.as_deref(), Some("1.4.0"));
    assert_eq!(module.note("/limit"), None);
    assert!(!module.waits(), "nothing is left to approve");
    assert!(module
        .owner()
        .polled_status()
        .unwrap()
        .setting_notes
        .is_empty());
    assert_eq!(module.disk(), disk, "the file isn't changed");

    // The next start brings nothing new.
    module.restart_service();
    assert_eq!(module.start(), Some(json!({"limit": 5, "added": "fresh"})));
    assert_eq!(module.last_generation(), after.last_generation);
}

/// A page shows what is new as often as it's opened, so the note may not
/// depend on whether somebody has seen or changed the setting.
#[test]
fn a_note_about_a_new_setting_stays_until_an_update_changes_the_settings() {
    let computer = computer!(a_note_about_a_new_setting_stays_until_an_update_changes_the_settings);
    let mut module = Module::new(computer, json!({"limit": number(1)}), None);
    let settings = json!({"limit": number(1), "added": setting("string", json!("fresh"))});
    module.update("1.4.0", settings.clone());
    let is_new = |module: &Module| {
        module.assert_note("/added", notes::NEW, "New in version 1.4.0.");
    };
    is_new(&module);
    is_new(&module);
    module.write(json!({"added": "mine"}));
    let generation = module.approve();
    module.apply(generation);
    assert_eq!(module.show().0["added"], "mine");
    is_new(&module);
    module.restart_service();
    module.start().unwrap();
    is_new(&module);
    module.update("1.4.1", settings.clone());
    is_new(&module);
    let mut settings = settings;
    settings["later"] = number(3);
    module.update("1.5.0", settings);
    assert_eq!(module.note("/added"), None);
    module.assert_note("/later", notes::NEW, "New in version 1.5.0.");
}

#[test]
fn a_changed_built_in_value_is_only_a_suggestion() {
    let computer = computer!(a_changed_built_in_value_is_only_a_suggestion);
    let old = json!({"limit": number(60), "mine": number(1)});
    let mut module = Module::new(computer, old, Some(json!({"mine": 7})));
    let new = json!({"limit": number(30), "mine": number(2)});
    assert_eq!(
        module.update("1.4.0", new.clone()),
        Some(json!({"limit": 60, "mine": 7}))
    );
    let check = |module: &Module| {
        let (effective, sources, _) = module.show();
        assert_eq!(effective["limit"], 60);
        assert_eq!(sources["/limit"], "default", "a word every reader knows");
        let note = module.assert_note(
            "/limit",
            notes::KEPT,
            "Version 1.4.0 suggests 30 instead of 60.",
        );
        assert_eq!(note.source.as_deref(), Some("earlier_version"));
        assert_eq!(note.suggested, Some(json!(30)));
        // The person set this one, so the new built-in value doesn't matter.
        assert_eq!(module.note("/mine"), None);
        let status = module.owner().polled_status().unwrap();
        assert_eq!(status.setting_notes["a"], [note]);
        assert_eq!(status.pending_proposals, 0);
    };
    check(&module);
    module.restart_service();
    assert_eq!(module.start(), Some(json!({"limit": 60, "mine": 7})));
    check(&module);

    // Another change leaves it alone.
    module.write(json!({"mine": 8}));
    let generation = module.approve();
    module.apply(generation);
    assert_eq!(module.show().0, json!({"limit": 60, "mine": 8}));
    check_kept_through_another_update(&mut module);

    // Taking the suggestion is an ordinary change, and answers the note.
    module.write(json!({"limit": 20, "mine": 8}));
    module.apply(module.approve());
    assert_eq!(module.show().0["limit"], 20);
    assert_eq!(module.note("/limit"), None);
    // Without the person's own value the built-in one of this version counts.
    module.write(json!({"mine": 8}));
    module.apply(module.approve());
    assert_eq!(module.show().0["limit"], 20);
    assert_eq!(module.note("/limit"), None);
}

fn check_kept_through_another_update(module: &mut Module) {
    let next = json!({"limit": number(20), "mine": number(2)});
    assert_eq!(
        module.update("1.5.0", next),
        Some(json!({"limit": 60, "mine": 8}))
    );
    module.assert_note(
        "/limit",
        notes::KEPT,
        "Version 1.5.0 suggests 20 instead of 60.",
    );
}

/// The built-in value inside a map's entries counts for each entry.
#[test]
fn built_in_values_inside_a_map_stay_too() {
    let computer = computer!(built_in_values_inside_a_map_stay_too);
    let servers = |timeout: i64, more: serde_json::Value| {
        let mut members = json!({"url": setting("string", json!("")), "timeout": number(timeout)});
        members
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        json!({"servers": {"type": "object", "description": "Servers",
            "unevaluatedProperties": false, "patternProperties": {"^[a-z]+$": {
                "type": "object", "description": "A server", "unevaluatedProperties": false,
                "x-ck-required": false, "properties": members}}}})
    };
    let mut module = Module::new(
        computer,
        servers(5, json!({})),
        Some(json!({"servers": {"one": {"url": "x"}}})),
    );
    assert_eq!(
        module.update("1.1.0", servers(9, json!({"retries": number(3)}))),
        Some(json!({"servers": {"one": {"url": "x", "timeout": 5, "retries": 3}}}))
    );
    module.assert_note("/servers/one/retries", notes::NEW, "New in version 1.1.0.");
    module.assert_note(
        "/servers/one/timeout",
        notes::KEPT,
        "Version 1.1.0 suggests 9 instead of 5.",
    );
}

#[test]
fn a_value_that_isnt_valid_any_more_gives_way_to_the_built_in_one() {
    let computer = computer!(a_value_that_isnt_valid_any_more_gives_way_to_the_built_in_one);
    let limited = |default: i64, maximum: i64| {
        let mut limit = number(default);
        limit["maximum"] = json!(maximum);
        limit
    };
    let feature = |modes: serde_json::Value| {
        let mut mode = setting("string", json!(null));
        mode["x-ck-required"] = json!(true);
        mode["enum"] = modes;
        json!({"type": "object", "description": "A feature", "unevaluatedProperties": false,
            "x-ck-required": false, "properties": {"mode": mode, "size": number(4)}})
    };
    let mut module = Module::new(
        computer,
        json!({"limit": limited(60, 1000), "own": limited(1, 1000), "feature": feature(json!(["old", "new"])),
            "unset": setting("integer", json!(null)), "optional": setting("integer", json!(null))}),
        Some(json!({"own": 500, "feature": {"mode": "old", "size": 2}})),
    );
    let disk = module.disk();
    // One setting without a value has to have one now, and the other can do
    // without.
    let mut optional = number(7);
    optional["x-ck-required"] = json!(false);
    let settings = json!({"limit": limited(10, 20), "own": limited(3, 20), "feature": feature(json!(["new"])),
        "unset": number(6), "optional": optional});
    // The feature needs a mode, and there is none, so it's off.
    assert_eq!(
        module.update("1.4.0", settings),
        Some(json!({"limit": 10, "own": 3, "unset": 6}))
    );
    let note = module.assert_note(
        "/unset",
        notes::REPLACED,
        "Version 1.4.0 needs a value for this, so 6 applies.",
    );
    assert_eq!(note.previous, None);
    module.assert_note(
        "/optional",
        notes::KEPT,
        "Version 1.4.0 suggests 7. This setting has no value now.",
    );
    module.assert_note(
        "/limit",
        notes::REPLACED,
        "Version 1.4.0 doesn't accept 60 any more, so 10 applies.",
    );
    let note = module.assert_note(
        "/own",
        notes::REPLACED,
        "Version 1.4.0 doesn't accept 500 any more, so 3 applies.",
    );
    assert_eq!(
        note.previous,
        Some(subc_config::RecordedValue::new(json!(500)))
    );
    module.assert_note(
        "/feature/mode",
        notes::REPLACED,
        "Version 1.4.0 doesn't accept “old” any more, so this is off until you set it again.",
    );
    assert_eq!(module.disk(), disk);
    assert!(!module.waits());
    // The file still has the old line, and other settings can change.
    module.write(json!({"own": 500, "limit": 12, "feature": {"mode": "old", "size": 2}}));
    module.apply(module.approve());
    assert_eq!(module.show().0, json!({"limit": 12, "own": 3, "unset": 6}));
    // Another value there is checked as usual.
    module.write(json!({"own": 7, "limit": 12}));
    module.apply(module.approve());
    assert_eq!(module.show().0, json!({"limit": 12, "own": 7, "unset": 6}));
    assert_eq!(module.note("/own"), None);
}

/// A limit that would become looser waits for a person, with everything else
/// the version brings. The module goes on with the approved settings.
#[test]
fn a_replaced_value_never_allows_more() {
    let computer = computer!(a_replaced_value_never_allows_more);
    let limit = |default: i64, minimum: i64| {
        let mut limit = number(default);
        limit["x-ck-bound"] = json!("lower_only");
        limit["minimum"] = json!(minimum);
        limit
    };
    let mut module = Module::new(
        computer,
        json!({"limit": limit(9, 0)}),
        Some(json!({"limit": 1})),
    );
    let before = module.last_generation();
    let new = json!({"limit": limit(9, 5), "added": number(1)});
    assert_eq!(module.update("1.1.0", new), None);
    assert_eq!(module.last_generation(), before + 1, "only the program");
    let (effective, _, all) = module.show();
    assert_eq!(effective, json!({"limit": 1}));
    assert_eq!(all.len(), 1);
    assert_eq!(
        (all[0].path.as_str(), all[0].code.as_str()),
        ("", notes::WAITING)
    );
    assert!(all[0].message.contains("wait for an approval in Alfonso"));
}

/// Connected Devices takes changed settings only from Alfonso on this
/// computer, so a new one starts by itself only when nothing is tighter.
#[test]
fn a_new_setting_of_connected_devices_starts_only_when_it_allows_least() {
    let node = |bound: &str, more: serde_json::Value| {
        let mut node = json!({"x-ck-bound": bound});
        node.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        node
    };
    use crate::config_gate::runtime::release_settings::{stricter, tightest};
    assert!(stricter("callosum") && !stricter("a"));
    let levels = json!({"x-ck-ordering": ["off", "ask", "always"]});
    for (node, value, expected) in [
        (node("lower_only", levels.clone()), json!("off"), true),
        (node("lower_only", levels.clone()), json!("ask"), false),
        (node("raise_only", levels.clone()), json!("always"), true),
        (node("raise_only", levels), json!("off"), false),
        (node("lower_only", json!({"minimum": 0})), json!(0), true),
        (node("lower_only", json!({})), json!(0), false),
        (node("subset_only", json!({})), json!([]), true),
        (node("subset_only", json!({})), json!(["x"]), false),
        (json!({}), json!(false), false),
    ] {
        assert_eq!(tightest(&node, &value), expected, "{node} {value}");
    }
}

#[test]
fn a_line_that_only_the_new_version_understands_waits() {
    let computer = computer!(a_line_that_only_the_new_version_understands_waits);
    let mut module = Module::new(
        computer,
        json!({"limit": number(1)}),
        Some(json!({"limit": 5})),
    );
    // Forgotten in the file, which the approved version refuses.
    module.write(json!({"limit": 5, "added": 99}));
    assert_eq!(
        module.update("1.4.0", json!({"limit": number(1), "added": number(3)})),
        Some(json!({"limit": 5, "added": 3}))
    );
    let expected = "Your settings file sets this, and the setting is new in version 1.4.0. The line isn't used until you approve it in Alfonso.";
    let (_, _, all) = module.show();
    let waiting: Vec<_> = all
        .iter()
        .filter(|note| note.code == notes::WAITING)
        .collect();
    assert_eq!(waiting.len(), 1);
    assert_eq!(
        (waiting[0].path.as_str(), waiting[0].message.as_str()),
        ("/added", expected)
    );
    assert!(module.waits());
    let status = module.owner().polled_status().unwrap();
    assert_eq!(status.setting_notes["a"], [waiting[0].clone()]);

    module.apply(module.approve());
    assert_eq!(module.show().0, json!({"limit": 5, "added": 99}));
    assert!(!module.waits());
    module.assert_note("/added", notes::NEW, "New in version 1.4.0.");
}

/// The service looks at the file again when the new version starts, although
/// nobody touched the file since the version before left the change unused.
#[tokio::test]
async fn a_line_that_only_the_new_version_understands_is_asked_about_after_the_update() {
    use crate::supervise::{RestartPolicy, Supervisor, SupervisorHandle};
    let computer =
        computer!(a_line_that_only_the_new_version_understands_is_asked_about_after_the_update);
    let mut module = Module::new(
        computer,
        json!({"limit": number(1)}),
        Some(json!({"limit": 5})),
    );
    let owner = module.owner.clone().unwrap();
    let registry = Arc::new(crate::Registry::default());
    let handle = SupervisorHandle::new();
    let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::default())
        .with_handle(handle.clone())
        .with_config_runtime(owner.clone());
    let mut handler = crate::ControlHandler::new(registry)
        .with_supervisor(handle)
        .with_supervisor_rescan(
            supervisor,
            module.computer.rig.path.join("subc.jsonc"),
            None,
        )
        .with_config_runtime(owner.clone());
    handler.config_review_test_reply = Some(subc_protocol::config::ConfigReviewReply::new(
        vec![],
        vec![],
    ));
    tokio::time::pause();
    let worker = Arc::new(handler).spawn_pending_settings_worker().unwrap();
    // Without a phone, the reason why no card came shows that one is due.
    let asks = || owner.pending_settings_card_reason().unwrap().is_some();
    module.write(json!({"limit": 5, "added": 99}));
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert!(
        asks(),
        "the older version offers approval for the file, not the unknown line"
    );
    assert_eq!(
        module.update("1.4.0", json!({"limit": number(1), "added": number(3)})),
        Some(json!({"limit": 5, "added": 3}))
    );
    tokio::time::timeout(Duration::from_secs(60), async {
        while !asks() {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("the line must wait for an approval");
    module.apply(module.approve());
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(!asks());
    assert_eq!(module.show().0, json!({"limit": 5, "added": 99}));
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
}

#[test]
fn a_line_in_a_changed_file_stays_unused_when_a_removed_setting_returns() {
    let computer = computer!(a_line_in_a_changed_file_stays_unused_when_a_removed_setting_returns);
    let both = json!({"limit": number(1), "old": number(1)});
    let mut module = Module::new(computer, both.clone(), Some(json!({"limit": 5, "old": 9})));
    let disk = module.disk();
    assert_eq!(
        module.update("1.1.0", json!({"limit": number(1)})),
        Some(json!({"limit": 5}))
    );
    module.assert_note(
        "/old",
        subc_control::config::left_out_codes::UNKNOWN,
        "This version doesn't know this setting, so it isn't used. A newer version may know it.",
    );
    assert!(!module.waits());
    let status = module.owner().polled_status().unwrap();
    assert!(status.file_errors.is_empty(), "the file is still valid");
    // Changing another setting keeps the unused line out.
    module.write(json!({"limit": 6, "old": 9}));
    module.apply(module.approve());
    assert_eq!(module.show().0, json!({"limit": 6}));

    // The setting comes back, and the line in the file with it.
    assert_eq!(
        module.update("1.2.0", both),
        Some(json!({"limit": 6, "old": 1}))
    );
    assert!(!module.waits(), "the approved bytes are unchanged");
    let (_, _, all) = module.show();
    assert!(all
        .iter()
        .any(|note| note.path == "/old" && note.code == notes::WAITING));
    module.write(json!({"limit": 6, "old": 8}));
    module.apply(module.approve());
    assert_eq!(module.show().0, json!({"limit": 6, "old": 8}));
    assert_ne!(module.disk(), disk);
    assert!(module.disk().contains("\"old\": 8"));
    // The old number is an ordinary edit once the unused line was replaced.
    module.write(json!({"limit": 6, "old": 9}));
    module.apply(module.approve());
    assert_eq!(module.show().0, json!({"limit": 6, "old": 9}));
}

#[test]
fn an_undo_brings_back_the_values_and_the_schema_from_before() {
    let computer = computer!(an_undo_brings_back_the_values_and_the_schema_from_before);
    let limited = |default: i64, maximum: i64| {
        let mut limit = number(default);
        limit["maximum"] = json!(maximum);
        limit
    };
    let old = json!({"limit": limited(60, 1000), "own": limited(1, 1000), "gone": number(4), "kept": number(8)});
    let new = json!({"limit": limited(10, 20), "own": limited(3, 20), "added": number(2), "kept": number(9)});
    let mut module = Module::new(computer, old.clone(), Some(json!({"own": 500, "gone": 5})));
    let before = json!({"limit": 60, "own": 500, "gone": 5, "kept": 8});
    let after = json!({"limit": 10, "own": 3, "added": 2, "kept": 8});
    assert_eq!(module.show().0, before);
    // A copy of the program is another file with the same content.
    let settings = |module: &Module| {
        let mut approved = (*body(module.owner()).approved).clone();
        approved.retain(|key, _| !key.contains("Program"));
        approved
    };
    let approved = settings(&module);
    for _ in 0..2 {
        assert_eq!(module.update("1.1.0", new.clone()), Some(after.clone()));
        assert_eq!(module.install("1.0.0", old.clone()), Some(before.clone()));
        let (effective, _, notes) = module.show();
        assert_eq!(effective, before);
        assert_eq!(notes, [], "nothing is left of the update");
        assert_eq!(settings(&module), approved);
        assert!(!module.waits());
    }
}

/// Whether the module's very first settings may start by themselves depends on
/// a file that is already there: some version may have used it.
#[test]
fn the_first_settings_of_a_module_start_only_without_a_file() {
    let computer = computer!(the_first_settings_of_a_module_start_only_without_a_file);
    for file in [None, Some(json!({"limit": 5}))] {
        computer.keep(10, "1.0.0");
        computer.install("1.0.0");
        let owner = computer.rig.owner("first-settings");
        computer.rig.stamp(&owner);
        let present = file.is_some();
        if let Some(file) = file {
            std::fs::write(&computer.rig.declaration.user_file, file.to_string()).unwrap();
        }
        computer.keep(20, "1.1.0");
        computer.install("1.1.0");
        let admission = owner.prepare_spawn(&spec(&computer.rig)).unwrap();
        owner
            .delivery_spawned_for_admission_in_slot(
                "a",
                &admission,
                tokio::time::Instant::now(),
                Duration::ZERO,
                Duration::ZERO,
                true,
                None,
            )
            .unwrap();
        computer.rig.declare(&owner, 20);
        let reply = owner.module_get(ConnectionId::new(20), "a", ConfigGetRequest::new());
        if present {
            assert_eq!(reply.unwrap_err().code, "config_gated");
        } else {
            assert_eq!(
                reply.unwrap().pending.unwrap().effective,
                json!({"limit": 1})
            );
        }
        drop(owner);
        std::fs::remove_dir_all(computer.rig.path.join("store")).unwrap();
        std::fs::create_dir(computer.rig.path.join("store")).unwrap();
        std::fs::remove_dir_all(&computer.lists).unwrap();
    }
}

/// Only the process of the new version decides, once. Later settings of the
/// same program wait for an approval, as before.
#[test]
fn only_the_first_start_of_a_release_brings_settings() {
    let computer = computer!(only_the_first_start_of_a_release_brings_settings);
    let old = json!({"limit": number(1)});
    let mut module = Module::new(computer, old.clone(), None);
    module.made += 10;
    module.computer.keep(module.made, "1.1.0");
    module.computer.install("1.1.0");
    let owner = module.owner();
    owner.prepare_spawn(&spec(&module.computer.rig)).unwrap();
    // The process of the version before declares its settings once more.
    module.computer.rig.declare(owner, 99);
    let due = |owner: &RuntimeOwner| body(owner).releases.modules["a"].settings_due.is_some();
    assert!(due(owner));
    assert_eq!(module.start(), Some(json!({"limit": 1})));
    assert!(!due(module.owner()));

    let generation = module.last_generation();
    declare(
        &mut module.computer.rig,
        json!({"limit": number(1), "added": number(2)}),
    );
    assert_eq!(module.start(), None);
    assert_eq!(module.last_generation(), generation);
}

/// Without settings approval a module takes the values of its new version.
#[test]
fn without_settings_approval_nothing_is_kept() {
    let computer = computer!(without_settings_approval_nothing_is_kept);
    let mut module = Module::new(computer, json!({"limit": number(60)}), None);
    module.update("1.1.0", json!({"limit": number(30)}));
    assert_eq!(module.show().0, json!({"limit": 60}));
    let owner = module.owner();
    let prepared = owner.prepare(PlanKind::Unstamp).unwrap();
    let plan = owner.finish_plan(prepared, daemon_review).unwrap();
    owner
        .desktop_view_delivered(ConnectionId::new(7), &plan)
        .unwrap();
    let challenge = owner.begin_approval(&plan.digest, &Rig::facts()).unwrap();
    let generation = owner
        .finish_approval(
            challenge.attempt(),
            &Rig::facts(),
            ApprovalReply::Presence(crate::config_gate::PresenceDecision::InteractiveApproval),
            2,
        )
        .unwrap();
    owner.complete_authority_exit_for_test(generation).unwrap();
    assert!(body(owner).releases.modules["a"].settings.is_none());
    let (effective, _, notes) = module.show();
    assert_eq!(effective, json!({"limit": 30}));
    assert!(notes.is_empty());
}

/// The samples in `vectors/config-settings-v1` for what an update does.
#[test]
fn samples_of_an_updates_settings_match() {
    let computer = computer!(samples_of_an_updates_settings_match);
    let title = |mut setting: serde_json::Value, title: &str| {
        setting["title"] = json!(title);
        setting
    };
    let mut threads = title(number(16), "Threads");
    threads["maximum"] = json!(64);
    let old = json!({"interval": title(number(60), "Interval"), "threads": threads});
    threads = title(number(4), "Threads");
    threads["maximum"] = json!(8);
    let new = json!({
        "interval": title(number(30), "Interval"),
        "threads": threads,
        "language": title(setting("string", json!("en")), "Language"),
        "proxy": title(setting("string", json!("")), "Proxy"),
    });
    let mut module = Module::new(computer, old, Some(json!({"threads": 32})));
    module.write(json!({"threads": 32, "proxy": "http://127.0.0.1:3128"}));
    module.update("1.4.0", new).unwrap();

    let show = serde_json::to_value(
        module
            .owner()
            .settings_show(BTreeSet::new(), "a".into(), None, &BTreeSet::new(), "linux")
            .unwrap(),
    )
    .unwrap();
    let status = module.owner().polled_status().unwrap();
    let mut status = serde_json::to_value(ConfigControlResponse::Status { status }).unwrap();
    assert_eq!(status["status"]["approved_but_inactive"], json!([]));
    // These differ between builds and computers.
    status["status"]["development_switches"] = json!([]);
    status["status"]["warnings"] = json!([]);
    // The sample is older than this member and keeps its bytes.
    assert!(status["status"]
        .as_object_mut()
        .unwrap()
        .remove("approval")
        .is_some());
    let (generations, _) = module.owner().history().unwrap();
    let generation = generations.last().unwrap();
    let history = json!({
        "id": generation.id,
        "approval_channel": generation.approval_channel,
        "changeset": {
            "fields": generation.changeset.fields,
            "apply_plan": {
                "module_transitions": generation.changeset.apply_plan["module_transitions"],
                "setting_notes": generation.changeset.apply_plan["setting_notes"],
            },
        },
    });
    let case = |code: &str| {
        let mut show = show.clone();
        show["notes"]
            .as_array_mut()
            .unwrap()
            .retain(|note| note["code"] == code);
        assert!(!show["notes"].as_array().unwrap().is_empty(), "{code}");
        show
    };
    // One update brings all of them; each sample shows the notes of one kind.
    let mut samples = vec![
        ("show-update.new.reply.json", case(notes::NEW)),
        ("show-update.kept.reply.json", case(notes::KEPT)),
        ("show-update.replaced.reply.json", case(notes::REPLACED)),
        ("show-update.waiting.reply.json", case(notes::WAITING)),
        ("show-update.reply.json", show.clone()),
        ("status-update.reply.json", status),
        ("history-update.generation.json", history),
    ];
    let directory =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/config-settings-v1");
    let sums_file = directory.join("SHA256SUMS");
    let update = std::env::var_os("UPDATE_GOLDEN").is_some();
    for (name, value) in &mut samples {
        let value: serde_json::Value =
            serde_json::from_slice(&subc_config::canonical_json(value).unwrap()).unwrap();
        let mut bytes = serde_json::to_vec_pretty(&value).unwrap();
        bytes.push(b'\n');
        let row = format!("{:x}  {name}", sha2::Sha256::digest(&bytes));
        if update {
            std::fs::write(directory.join(*name), &bytes).unwrap();
            let sums = std::fs::read_to_string(&sums_file).unwrap();
            let mut rows: Vec<_> = sums
                .lines()
                .filter(|row| row.split_once("  ").unwrap().1 != *name)
                .map(str::to_owned)
                .collect();
            rows.push(row.clone());
            rows.sort_by(|a, b| {
                a.split_once("  ")
                    .unwrap()
                    .1
                    .cmp(b.split_once("  ").unwrap().1)
            });
            std::fs::write(&sums_file, rows.join("\n") + "\n").unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(directory.join(*name)).unwrap(),
            String::from_utf8(bytes).unwrap(),
            "{name}; regenerate with UPDATE_GOLDEN=1"
        );
        let sums = std::fs::read_to_string(&sums_file).unwrap();
        assert!(sums.lines().any(|saved| saved == row), "{row}");
        let text = value.to_string();
        assert!(
            !text.contains("scratch"),
            "{name} holds a path of this computer"
        );
    }
    // A reader that knows nothing of the new members reads the same values.
    let mut older = show;
    older.as_object_mut().unwrap().remove("notes");
    let ConfigControlResponse::Show {
        effective, sources, ..
    } = serde_json::from_value(older).unwrap()
    else {
        unreachable!()
    };
    assert_eq!(effective["interval"], 60);
    assert_eq!(sources["/interval"], subc_config::Layer::Default);
}
