use super::*;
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
            .list_question(&CallerIdentity::default(), false)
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
    let source = serde_json::to_value(view.plan.changeset.fields[0].old_source).unwrap();
    let source = source.as_str().unwrap();
    assert_eq!(
        rig.listed(&view).unwrap(),
        format!(
            "Change these 3 settings of a:\n\
             /limit from 1 ({source}) to 2 ({source}); live\n\
             /name from \"old \\\"one\\\"\" ({source}) to \"new\" ({source}); live\n\
             /on from false ({source}) to true ({source}); live\n\
             Requested by: a program that CortexKit can't identify"
        )
    );
    let view = rig.change_settings(&settings(10), |_| {});
    let text = rig.listed(&view).unwrap();
    assert_eq!(text.lines().count(), 12);
    assert!(text.contains("/limit9 from 9 "), "{text}");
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
        refused(&format!("{value}"), changes, &|_| {});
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
        "This computer can't ask you about this change. You can approve it in Alfonso or on a paired phone, change fewer settings at a time, or take it back with ck config revert."
    );
    // `ck config revert` never touches this file.
    let view = rig.change_service_file(json!({"modules": {"a": {"program": "/opt/a"}}}));
    let refused = rig.approve(&view, &without_phone).unwrap_err();
    assert!(
        refused.detail.ends_with("or change subc.jsonc back."),
        "{refused:?}"
    );
}
