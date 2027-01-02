use super::*;
use crate::config_gate::runtime::covered_by_a_card;
use crate::config_gate::runtime::daemon_review;

type Change = (String, Value, Value);

fn settings(count: usize) -> Vec<Change> {
    (0..count)
        .map(|index| (format!("/limit{index}"), json!(index), json!(index + 100)))
        .collect()
}

impl Rig {
    /// The plan after the settings file of `a` changed in these settings.
    fn change_settings(
        &mut self,
        changes: &[Change],
        adjust: impl Fn(&mut Changeset),
    ) -> ConfigPlanView {
        self.edit(layer("a", "user"), json!({"changed": changes.len()}));
        let current = self.current.clone();
        self.gate
            .plan(
                &mut self.store,
                PlanKind::Change,
                current.clone(),
                &current,
                |_, _| {
                    let mut changeset = Changeset::new();
                    changeset.fields = changes
                        .iter()
                        .map(|(path, old, new)| {
                            FieldChange::new(
                                "a",
                                path.clone(),
                                RecordedValue::new(old.clone()),
                                RecordedValue::new(new.clone()),
                                ApplyKind::Live,
                            )
                        })
                        .collect();
                    adjust(&mut changeset);
                    Ok(changeset)
                },
            )
            .unwrap()
    }

    /// The plan after `subc.jsonc` changed from the one that is approved.
    fn change_service_file(&mut self, document: Value) -> ConfigPlanView {
        self.edit(InputKey::Daemon, document);
        let current = self.current.clone();
        self.gate
            .plan(
                &mut self.store,
                PlanKind::Change,
                current.clone(),
                &current,
                daemon_review,
            )
            .unwrap()
    }

    fn listed(&self, view: &ConfigPlanView) -> Option<String> {
        self.gate.plans[&view.digest]
            .list_question(&CallerIdentity::default(), false, None, None)
            .map(|question| question.shown)
    }
}

fn stamped() -> Rig {
    let mut rig = Rig::new();
    rig.stamp();
    rig
}

#[test]
fn setting_list_names_every_change_with_both_values() {
    let mut rig = stamped();
    let view = rig.change_settings(
        &[
            ("/limit".into(), json!(1), json!(2)),
            ("/name".into(), json!("old \"one\""), json!("new")),
            ("/on".into(), json!(false), json!(true)),
        ],
        |_| {},
    );
    assert_eq!(
        rig.listed(&view).unwrap(),
        "Change these 3 settings of a:\n\
         /limit from 1 to 2. It counts at once.\n\
         /name from \"old \\\"one\\\"\" to \"new\". It counts at once.\n\
         /on from false to true. It counts at once.\n\
         Requested by: a program that CortexKit can't identify"
    );
    let view = rig.change_settings(&settings(10), |_| {});
    let text = rig.listed(&view).unwrap();
    assert_eq!(text.lines().count(), 12);
    assert!(text.contains("/limit9 from 9 "), "{text}");
}

#[test]
fn settings_question_samples_keep_paths_for_unmarked_programs_and_details() {
    let mut rig = stamped();
    let mut view = rig.change_settings(
        &[(
            "/bash/foreground_wait_window_ms".into(),
            json!(15000),
            json!(20000),
        )],
        |_| {},
    );
    view.plan.changeset.fields[0].module_id = "aft".into();
    view.field_texts = serde_json::from_value(json!([{
        "module_id":"aft", "path":"/bash/foreground_wait_window_ms", "module_name":"Agent Foundational Toolkit",
        "title":"Foreground wait window", "from":"15 seconds", "to":"20 seconds"
    }]))
    .unwrap();
    let sample: Value = serde_json::from_str(include_str!(
        "../../../../vectors/config-settings-v1/presence-setting-questions.json"
    ))
    .unwrap();
    for (key, module, details) in [
        ("checked", Some("aft"), false),
        ("checked_with_details", Some("aft"), true),
        ("not_checked", None, false),
    ] {
        let question = super::super::setting_list::field_question(
            &view,
            &view.plan.changeset.fields[0],
            &CallerIdentity::default(),
            details,
            module,
            None,
        )
        .unwrap();
        assert_eq!(question.shown, sample[key].as_str().unwrap(), "{key}");
    }

    view.field_texts[0].title = "a".repeat(120);
    let question = super::super::setting_list::field_question(
        &view,
        &view.plan.changeset.fields[0],
        &CallerIdentity::default(),
        false,
        Some("aft"),
        None,
    )
    .unwrap();
    assert_eq!(question.shown, sample["not_checked"].as_str().unwrap());

    let mut field = view.plan.changeset.fields[0].clone();
    field.old = RecordedValue::new(json!(20000));
    field.old_source = subc_config::Layer::Default;
    field.new_source = subc_config::Layer::User;
    field.apply = ApplyKind::NewSessions;
    assert_eq!(
        super::super::setting_list::field_change(&field).unwrap(),
        "from 20000 (default) to 20000 (user). It counts for new chats."
    );
}

#[test]
fn settings_question_labels_follow_the_mark_of_the_same_program() {
    use crate::spawn_authority::SpawnAuthorityRecord;
    use subc_protocol::peer::CallerOrigin;

    let current = snapshot();
    let base = super::super::program::approved_base(&current, "a");
    let can_name = |snapshot: &GateSnapshot, record: &SpawnAuthorityRecord, base: &Digest| {
        super::super::approval::marked_question_program(snapshot, "a", record, Some(base))
    };
    for (number, origin) in [(1, CallerOrigin::Release), (2, CallerOrigin::Development)] {
        let record = SpawnAuthorityRecord::new("settings-question", number, "a");
        record.set_origin_for_test(origin);
        assert!(!can_name(&current, &record, &base));
        assert!(record.activate(|_| Ok::<_, ()>(())).unwrap());
        assert!(can_name(&current, &record, &base));
        let mut exchanged = current.clone();
        exchanged
            .inputs
            .insert(program("a"), captured(json!("another program")));
        assert!(!can_name(&exchanged, &record, &base));
    }
    let foreign = SpawnAuthorityRecord::new("settings-question", 3, "a");
    assert!(!can_name(&current, &foreign, &base));
}

/// The titles come from the module's own declaration, so only the module whose program
/// was checked may put its words into the question.
#[test]
fn settings_question_takes_titles_only_from_the_checked_module() {
    let mut rig = stamped();
    let mut view = rig.change_settings(&settings(1), |_| {});
    view.field_texts = serde_json::from_value(json!([{
        "module_id":"a", "path":"/limit0", "module_name":"Part A", "title":"Limit",
        "from":"0", "to":"100"
    }]))
    .unwrap();
    let field = &view.plan.changeset.fields[0];
    let labels = |checked| super::super::plan_texts::question_labels(&view, field, checked);
    assert_eq!(labels(Some("a")), Some(("Part A", "Limit")));
    assert_eq!(labels(Some("b")), None);
    assert_eq!(labels(None), None);
}

#[test]
fn settings_question_for_a_project_file_keeps_the_title_and_audit_path() {
    let mut rig = stamped();
    let mut view = rig.change_settings(&settings(1), |_| {});
    view.plan.changeset.fields[0].project_id = Some("A".into());
    view.field_texts = serde_json::from_value(json!([{
        "module_id":"a", "project_id":"A", "path":"/limit0", "module_name":"Part A",
        "title":"Limit", "from":"0", "to":"100"
    }]))
    .unwrap();
    let question = super::super::setting_list::field_question(
        &view,
        &view.plan.changeset.fields[0],
        &CallerIdentity::default(),
        false,
        Some("a"),
        Some("/work/a/.cortexkit/a.jsonc"),
    )
    .unwrap();
    assert_eq!(
        question.shown,
        "Change \"Limit\" of Part A for /work/a/.cortexkit/a.jsonc from 0 to 100. It counts at once. — requested by a program that CortexKit can't identify"
    );
    assert_eq!(
        question.record,
        "Change \"Limit\" of Part A (a /limit0) for /work/a/.cortexkit/a.jsonc from 0 to 100. It counts at once. — requested by an unidentified local process"
    );
}

#[test]
fn settings_question_refuses_a_different_inherited_project_value() {
    let mut rig = stamped();
    let view = rig.change_settings(&settings(1), |changes| {
        let mut project = changes.fields[0].clone();
        project.project_id = Some("A".into());
        project.new = RecordedValue::new(json!(101));
        changes.fields.push(project);
        changes.affected_projects.push("A".into());
    });
    let facts = ApprovalFacts {
        phone: None,
        ..facts(false)
    };
    let error = rig.approve(&view, &facts).unwrap_err();
    assert_eq!(error.code, "approval_surface_unavailable");
    assert!(error
        .detail
        .contains(subc_control::config::WITHOUT_A_QUESTION_HERE));
}

#[test]
fn settings_question_lists_a_personal_change_only_once_when_a_project_inherits_it() {
    let mut rig = stamped();
    let view = rig.change_settings(&settings(2), |changes| {
        let mut project = changes.fields[0].clone();
        project.project_id = Some("A".into());
        changes.fields.push(project);
        changes.affected_projects.push("A".into());
    });
    assert_eq!(
        rig.listed(&view).unwrap(),
        "Change these 2 settings of a:\n\
         /limit0 from 0 to 100. It counts at once.\n\
         /limit1 from 1 to 101. It counts at once.\n\
         Requested by: a program that CortexKit can't identify"
    );
}

/// What one line in the routing file of a server changes: a new entry of a group,
/// whose other settings get their built-in values.
fn new_group_entry() -> Vec<Change> {
    vec![
        (
            "/providers".into(),
            json!({}),
            json!({"one": {"resets": "automatic", "pin_only": false, "limit": {"percent": 0.0}}}),
        ),
        (
            "/providers/one/limit/percent".into(),
            json!(null),
            json!(0.0),
        ),
        ("/providers/one/pin_only".into(), json!(null), json!(false)),
        (
            "/providers/one/resets".into(),
            json!(null),
            json!("automatic"),
        ),
    ]
}

#[test]
fn setting_list_names_the_settings_of_a_new_group_and_not_the_group() {
    let mut rig = stamped();
    let view = rig.change_settings(&new_group_entry(), |_| {});
    assert_eq!(
        rig.listed(&view).unwrap(),
        "Change these 3 settings of a:\n\
         /providers/one/limit/percent from not set to 0.0. It counts at once.\n\
         /providers/one/pin_only from not set to false. It counts at once.\n\
         /providers/one/resets from not set to \"automatic\". It counts at once.\n\
         Requested by: a program that CortexKit can't identify"
    );
}

#[test]
fn setting_list_refuses_a_group_that_says_more_than_its_members() {
    let mut rig = stamped();
    let mut refused = |why: &str, adjust: &dyn Fn(&mut Changeset)| {
        let view = rig.change_settings(&new_group_entry(), adjust);
        assert_eq!(rig.listed(&view), None, "{why}");
    };
    refused("a setting without a row", &|changeset| {
        changeset.fields.remove(2);
    });
    refused("a row with another value", &|changeset| {
        changeset.fields[2].new = RecordedValue::new(json!(true));
    });
    refused("a row with another old value", &|changeset| {
        changeset.fields[2].old = RecordedValue::new(json!(true));
    });
    refused("a row of another module", &|changeset| {
        changeset.fields[2].module_id = "b".into();
    });
    refused("a row that counts at another time", &|changeset| {
        changeset.fields[2].apply = ApplyKind::ModuleRestart;
    });
    refused("a group with a reason to look closer", &|changeset| {
        changeset.fields[0].reasons = vec!["more rights".into()];
    });
}

#[test]
fn setting_list_is_whole_or_there_is_none() {
    let mut rig = stamped();
    let mut refused = |why: &str, changes: Vec<Change>, adjust: &dyn Fn(&mut Changeset)| {
        let view = rig.change_settings(&changes, adjust);
        assert_eq!(rig.listed(&view), None, "{why}");
    };
    refused("eleven changes", settings(11), &|_| {});
    let long = |letters: usize| {
        let mut changes = settings(10);
        for change in &mut changes {
            change.2 = json!("x".repeat(letters));
        }
        changes
    };
    refused("1,500 characters", long(110), &|_| {});
    refused(
        "a value that is too long alone",
        vec![
            ("/a".into(), json!(1), json!(2)),
            ("/b".into(), json!(1), json!("x".repeat(200))),
        ],
        &|_| {},
    );
    for value in [json!(null), json!([1]), json!({"x": 1}), json!("a\nb")] {
        let mut changes = settings(2);
        changes[1].2 = value.clone();
        refused(&format!("{value}"), changes, &|changeset| {
            changeset.fields[1].new_source = Layer::User;
        });
    }
    refused("a hidden value", settings(2), &|changeset| {
        changeset.fields[1].new = RecordedValue::redacted(&json!("secret")).unwrap();
    });
    refused(
        "a change with a reason to look closer",
        settings(2),
        &|changeset| {
            changeset.fields[1].reasons = vec!["more rights".into()];
        },
    );
    refused("two modules", settings(2), &|changeset| {
        changeset.fields[1].module_id = "b".into();
    });
    refused("another row", settings(2), &|changeset| {
        changeset
            .policy_changes
            .push(json!({"path": "declaration"}));
    });
    // Ten lines of the same kind fit when they are a little shorter.
    let view = rig.change_settings(&long(60), |_| {});
    assert!(rig.listed(&view).unwrap().chars().count() < 1500);
}

#[test]
fn setting_list_refuses_values_that_can_look_the_same() {
    let mut rig = stamped();
    for (old, new) in [
        ("A B", "A  B"),
        ("A B", "A\tB"),
        ("A B", "A\r\nB"),
        ("A B", "A\u{00a0}B"),
        ("A B", "A\u{2800}B"),
        ("AB", "A\u{200b}B"),
        ("AB", "A\u{202e}B"),
        ("AB", "A\u{fe0f}B"),
        ("caf\u{e9}", "cafe\u{301}"),
        ("alpha", "\u{430}lpha"),
    ] {
        let view = rig.change_settings(
            &[
                ("/name".into(), json!(old), json!(new)),
                ("/limit".into(), json!(1), json!(2)),
            ],
            |_| {},
        );
        assert_eq!(rig.listed(&view), None, "{old:?} versus {new:?}");
        let changed_name = view
            .plan
            .changeset
            .fields
            .iter()
            .find(|field| field.path == "/name")
            .unwrap();
        assert!(super::super::setting_list::field_change(changed_name).is_none());
    }
    let view = rig.change_settings(
        &[("/name".into(), json!("Málaga"), json!("Zürich"))],
        |_| {},
    );
    let question = rig.listed(&view).unwrap();
    #[cfg(target_os = "linux")]
    let question = subc_presence::polkit::shown_text(&question);
    assert!(question.contains("\"Málaga\"") && question.contains("\"Zürich\""));
}

#[test]
#[cfg(target_os = "linux")]
fn setting_list_refuses_a_service_value_that_polkit_would_rewrite() {
    let old = "A B";
    let new = "A  B";
    let shown = |value| subc_presence::polkit::shown_text(&json!(value).to_string());
    assert_eq!(shown(old), shown(new));

    let mut rig = Rig::new();
    rig.edit(
        InputKey::Daemon,
        json!({"log": {"file": old}, "port": 4000}),
    );
    rig.stamp();
    let view = rig.change_service_file(json!({"log": {"file": new}, "port": 4001}));
    assert_eq!(rig.listed(&view), None);
}

#[test]
fn setting_list_shows_plain_settings_of_the_service_file() {
    let entry = |extra: Value| {
        let mut entry = json!({"program": "/opt/a", "args": ["run"]});
        entry
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        entry
    };
    let mut rig = Rig::new();
    rig.edit(
        InputKey::Daemon,
        json!({"version": 1, "port": 4000, "modules": {"a": entry(json!({}))}}),
    );
    rig.stamp();
    let view = rig.change_service_file(json!({
        "version": 1, "port": 4001, "drain_timeout_ms": 5000,
        "modules": {"a": entry(json!({"enabled": false, "restart": {"max_restarts": 5}}))},
    }));
    assert_eq!(
        rig.listed(&view).unwrap(),
        "Change these 4 settings of subc.jsonc:\n\
         /drain_timeout_ms from not set to 5000\n\
         /modules/a/enabled from not set to false\n\
         /modules/a/restart/max_restarts from not set to 5\n\
         /port from 4000 to 4001\n\
         Requested by: a program that CortexKit can't identify"
    );

    let whole = |a: Value| json!({"version": 1, "port": 4001, "modules": {"a": a}});
    for (why, document) in [
        ("another program", {
            let mut entry = entry(json!({}));
            entry["program"] = json!("/opt/other");
            whole(entry)
        }),
        ("another argument", {
            let mut entry = entry(json!({}));
            entry["args"] = json!(["other"]);
            whole(entry)
        }),
        ("a variable", whole(entry(json!({"env": {"PATH": "/x"}})))),
        ("more rights", whole(entry(json!({"reserved": true})))),
        ("an unknown member", whole(entry(json!({"new": 1})))),
        (
            "another module",
            json!({"version": 1, "port": 4001, "modules": {"a": entry(json!({})), "b": entry(json!({}))}}),
        ),
        (
            "the owner of scopes",
            json!({"version": 1, "port": 4001, "federated_scope_owner": "x", "modules": {"a": entry(json!({}))}}),
        ),
        (
            "an empty group",
            json!({"version": 1, "port": 4001, "log": {}, "modules": {"a": entry(json!({}))}}),
        ),
    ] {
        let view = rig.change_service_file(document);
        assert_eq!(rig.listed(&view), None, "{why}");
    }
}

#[test]
fn setting_list_is_asked_here_on_linux_and_the_refusal_says_what_helps() {
    let without_phone = ApprovalFacts {
        phone: None,
        ..facts(false)
    };
    let mut rig = stamped();
    let view = rig.change_settings(&settings(2), |_| {});
    if cfg!(target_os = "linux") {
        assert_eq!(rig.approve(&view, &without_phone).unwrap(), 2);
    } else {
        assert_eq!(
            rig.approve(&view, &without_phone).unwrap_err().code,
            "approval_surface_unavailable"
        );
    }
    let view = rig.change_settings(&settings(11), |_| {});
    let refused = rig.approve(&view, &without_phone).unwrap_err();
    assert_eq!(refused.code, "approval_surface_unavailable");
    assert_eq!(
        refused.detail,
        "This computer can't ask you about this change. You can make the change on the part's page in Alfonso, approve it on a paired phone, change fewer settings at a time, or take it back with ck config revert."
    );
    // `ck config revert` never touches this file.
    let view = rig.change_service_file(json!({"modules": {"a": {"program": "/opt/a"}}}));
    let refused = rig.approve(&view, &without_phone).unwrap_err();
    assert!(
        refused
            .detail
            .contains("change subc.jsonc back, or run ck config protect off"),
        "{refused:?}"
    );
}

#[test]
fn a_row_of_policy_beside_the_settings_keeps_the_question_away() {
    let without_phone = ApprovalFacts {
        phone: None,
        ..facts(false)
    };
    let mut rig = stamped();
    let view = rig.change_settings(&settings(1), |changeset| {
        changeset
            .policy_changes
            .push(json!({"module_id": "a", "path": "declaration", "old": "one", "new": "two"}));
    });
    assert_eq!(rig.listed(&view), None);
    assert!(covered_by_a_card(&rig.gate.plans[&view.digest]).is_none());
    assert_eq!(
        rig.approve(&view, &without_phone).unwrap_err().code,
        "approval_surface_unavailable"
    );
}
