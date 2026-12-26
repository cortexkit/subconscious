use serde_json::{from_value, json, to_value};
use subc_control::config::{
    ApprovalChannel, ConfigApprovalRecord, ConfigControlRequest, ConfigControlResponse,
    ConfigPlanView, Generation, Plan, SafetyLevel, SafetyLevelDirection,
};
use subc_control::{
    ops, CatalogEntry, SupervisorAuthorizeModuleControlReply,
    SupervisorAuthorizeModuleControlRequest,
};

#[test]
fn safety_control_wire_config_requests_are_strict() {
    for (wire, expected) in [
        (
            json!({"op": "config.safety_levels"}),
            ConfigControlRequest::SafetyLevels {},
        ),
        (
            json!({"op": "config.safety_question"}),
            ConfigControlRequest::SafetyQuestion {},
        ),
        (
            json!({"op": "config.safety_asked"}),
            ConfigControlRequest::SafetyAsked {},
        ),
        (
            json!({"op": "config.plan_level", "level": "locked"}),
            ConfigControlRequest::PlanLevel {
                level: SafetyLevel::Locked,
            },
        ),
        (
            json!({"op": "config.plan_level_all", "level": "careful"}),
            ConfigControlRequest::PlanLevelAll {
                level: SafetyLevel::Careful,
            },
        ),
    ] {
        assert_eq!(expected.op(), wire["op"]);
        assert_eq!(to_value(&expected).unwrap(), wire);
        assert_eq!(
            from_value::<ConfigControlRequest>(wire.clone()).unwrap(),
            expected
        );

        let mut extra = wire;
        extra["level_plan"] = json!("open");
        let error = from_value::<ConfigControlRequest>(extra).unwrap_err();
        assert!(
            error.to_string().contains("unknown field `level_plan`"),
            "{error}"
        );
    }
    for wire in [
        json!({"op": "config.plan_level"}),
        json!({"op": "config.plan_level", "level": "extra_safe"}),
        json!({"op": "config.plan_level_all"}),
        json!({"op": "config.plan_level_all", "level": "extra_safe"}),
    ] {
        assert!(from_value::<ConfigControlRequest>(wire).is_err());
    }
    for (level, name) in SafetyLevel::ALL
        .into_iter()
        .zip(["open", "balanced", "careful", "locked"])
    {
        assert_eq!(level.as_str(), name);
        assert_eq!(to_value(level).unwrap(), json!(name));
        assert_eq!(from_value::<SafetyLevel>(json!(name)).unwrap(), level);
    }
}

#[test]
fn safety_control_wire_level_entries_keep_approved_delivery_pending_and_file_errors() {
    let wire = json!({
        "op": "config.safety_levels",
        "stamped": true,
        "matches": null,
        "nearest": "balanced",
        "entries": [
            {
                "module_id": "demo",
                "display_name": "Demo",
                "path": "/enabled",
                "levels": { "balanced": { "value": true, "line": "Turn it on" } },
                "current": true,
                "matched_levels": ["balanced"],
                "delivery_pending": true
            },
            {
                "module_id": "sample",
                "display_name": "Sample",
                "path": "/limit",
                "levels": { "balanced": { "value": 10, "line": "Set a limit" } },
                "current": null,
                "matched_levels": [],
                "file_error": { "code": "invalid_file", "message": "Invalid settings" }
            }
        ],
        "differs": [{ "module_id": "sample", "path": "/limit" }]
    });
    let mut extended = wire.clone();
    extended["future_reply_member"] = json!(true);
    extended["entries"][0]["levels"]["future_level"] = json!({"value": false, "line": "Future"});
    extended["entries"][1]["future_entry_member"] = json!(true);
    let reply: ConfigControlResponse = from_value(extended).unwrap();
    let ConfigControlResponse::SafetyLevels { entries, .. } = &reply else {
        panic!("expected a safety levels reply");
    };
    assert!(entries[0].delivery_pending);
    assert_eq!(entries[0].matched_levels, [SafetyLevel::Balanced]);
    assert_eq!(
        entries[0].levels.get(SafetyLevel::Balanced).unwrap().value,
        true
    );
    assert!(entries[0].levels.get(SafetyLevel::Locked).is_none());
    assert!(!entries[1].delivery_pending);
    assert!(entries[1].current.is_null());
    assert_eq!(entries[1].file_error.as_ref().unwrap().code, "invalid_file");
    assert_eq!(to_value(&reply).unwrap(), wire);

    let mut preview = wire;
    preview["entries"][0]["levels"]["balanced"]["direction"] = json!("same");
    let reply: ConfigControlResponse = from_value(preview.clone()).unwrap();
    assert_eq!(to_value(&reply).unwrap(), preview);
    preview["entries"][0]["levels"]["balanced"]["direction"] = json!("future_direction");
    let ConfigControlResponse::SafetyLevels { entries, .. } = from_value(preview).unwrap() else {
        panic!("expected a safety levels reply");
    };
    assert_eq!(
        entries[0]
            .levels
            .get(SafetyLevel::Balanced)
            .unwrap()
            .direction,
        Some(SafetyLevelDirection::Unknown)
    );
}

#[test]
fn safety_control_wire_question_and_answer_replies_accept_extensions() {
    let question = json!({"op":"config.safety_question", "asked":false, "texts":{
        "open":{"sentence":"A short sentence", "nutshell":["One detail"],
            "headline":[{"module_id":"daemon", "path":"/settings_changes"}]}
    }});
    let mut extended = question.clone();
    extended["future_reply_member"] = json!(true);
    extended["texts"]["open"]["future_card_member"] = json!(true);
    assert_eq!(
        to_value(from_value::<ConfigControlResponse>(extended).unwrap()).unwrap(),
        question
    );
    let mut with_copy = question;
    with_copy["default"] = json!("balanced");
    with_copy["never_changes"] = json!(["One rule", "Another rule"]);
    assert_eq!(
        to_value(from_value::<ConfigControlResponse>(with_copy.clone()).unwrap()).unwrap(),
        with_copy
    );

    let marked = from_value::<ConfigControlResponse>(
        json!({"op":"config.safety_asked", "asked":true, "extra":42}),
    )
    .unwrap();
    assert_eq!(marked, ConfigControlResponse::safety_asked(true));
    assert_eq!(
        to_value(marked).unwrap(),
        json!({"op":"config.safety_asked","asked":true})
    );
}

#[test]
fn safety_control_wire_plan_level_returns_plan_views_and_reads_reply_extensions() {
    let first = ConfigPlanView::new(Plan::new(
        1,
        0,
        "daemon",
        Default::default(),
        Default::default(),
    ))
    .unwrap();
    let second = ConfigPlanView::new(Plan::new(
        2,
        0,
        "daemon",
        Default::default(),
        Default::default(),
    ))
    .unwrap();
    for plans in [vec![], vec![first.clone()], vec![first, second]] {
        let wire = json!({"op": "config.plan_level", "plans": plans});
        let mut extended = wire.clone();
        extended["future_reply_member"] = json!(true);
        let reply: ConfigControlResponse = from_value(extended).unwrap();
        assert_eq!(reply, ConfigControlResponse::PlanLevel { plans });
        assert_eq!(to_value(reply).unwrap(), wire);
    }
}

#[test]
fn safety_control_wire_field_directions_are_outside_the_plan() {
    use subc_config::{ApplyKind, Changeset, FieldChange, RecordedValue};
    use subc_control::config::FieldDirection;

    let mut field = FieldChange::new(
        "demo",
        "/limit",
        RecordedValue::new(json!(8)),
        RecordedValue::new(json!(4)),
        ApplyKind::Live,
    );
    field.project_id = Some("project-a".into());
    let mut changeset = Changeset::new();
    changeset.fields.push(field);
    let bare =
        ConfigPlanView::new(Plan::new(1, 0, "daemon", Default::default(), changeset)).unwrap();
    let mut wire = to_value(&bare).unwrap();
    assert!(wire.get("field_directions").is_none());
    wire["field_directions"] = json!([{
        "module_id":"demo", "project_id":"project-a", "path":"/limit", "direction":"tightens"
    }]);
    let labeled: ConfigPlanView = from_value(wire.clone()).unwrap();
    assert_eq!(to_value(&labeled).unwrap(), wire);
    assert_eq!(labeled.plan, bare.plan);
    assert_eq!(labeled.plan.digest().unwrap(), bare.digest);

    wire["field_directions"][0]["direction"] = json!("a_future_direction");
    let labeled: ConfigPlanView = from_value(wire).unwrap();
    assert_eq!(
        labeled.field_directions[0].direction,
        FieldDirection::Unknown
    );
}

#[test]
fn safety_control_wire_field_texts_are_outside_the_plan() {
    let bare = ConfigPlanView::new(Plan::new(
        1,
        0,
        "daemon",
        Default::default(),
        subc_config::Changeset::new(),
    ))
    .unwrap();
    let mut wire = to_value(&bare).unwrap();
    assert!(wire.get("field_texts").is_none());
    wire["field_texts"] = json!([{
        "module_id":"demo", "path":"/wait", "project_id":"project-a", "module_name":"Demo",
        "title":"Waiting time", "from":"30 min", "to":"2 h 15 min"
    }]);
    let labeled: ConfigPlanView = from_value(wire.clone()).unwrap();
    assert_eq!(to_value(&labeled).unwrap(), wire);
    assert_eq!(labeled.plan.digest().unwrap(), bare.digest);

    // A later service can add members to a row.
    wire["field_texts"][0]["later"] = json!(true);
    assert_eq!(from_value::<ConfigPlanView>(wire).unwrap(), labeled);
}

#[test]
fn safety_control_wire_authors_are_outside_the_plan() {
    let bare = ConfigPlanView::new(Plan::new(
        1,
        0,
        "daemon",
        Default::default(),
        subc_config::Changeset::new(),
    ))
    .unwrap();
    let mut wire = to_value(&bare).unwrap();
    for member in ["authors", "field_authors", "service_file_authors"] {
        assert!(wire.get(member).is_none(), "{member}");
    }
    wire["authors"] = json!([{"agent_id":"agent_a","by":"tool"}, {"by":"command","worker":true}]);
    wire["field_authors"] = json!([{"authors":[0]}, {"others":true}]);
    wire["service_file_authors"] = json!({"authors":[1],"others":true});
    let named: ConfigPlanView = from_value(wire.clone()).unwrap();
    assert_eq!(to_value(&named).unwrap(), wire);
    assert_eq!(named.plan.digest().unwrap(), bare.digest);
}

#[test]
fn safety_control_wire_authorize_module_control_has_strict_request_and_tolerant_reply() {
    let request = SupervisorAuthorizeModuleControlRequest::Authorize {};
    let wire = json!({"op": "supervisor.authorize_module_control"});
    assert_eq!(ops::SUPERVISOR_AUTHORIZE_MODULE_CONTROL, wire["op"]);
    assert_eq!(to_value(&request).unwrap(), wire);
    assert_eq!(
        from_value::<SupervisorAuthorizeModuleControlRequest>(wire.clone()).unwrap(),
        request
    );
    let mut extra = wire;
    extra["required"] = json!(false);
    let error = from_value::<SupervisorAuthorizeModuleControlRequest>(extra).unwrap_err();
    assert!(
        error.to_string().contains("unknown field `required`"),
        "{error}"
    );

    for (reply, wire) in [
        (
            SupervisorAuthorizeModuleControlReply::not_required(),
            json!({"op": "supervisor.authorize_module_control", "required": false}),
        ),
        (
            SupervisorAuthorizeModuleControlReply::approved(1_800_000),
            json!({"op": "supervisor.authorize_module_control", "required": true, "expires_in_ms": 1_800_000}),
        ),
    ] {
        let mut extended = wire.clone();
        extended["future_reply_member"] = json!(true);
        assert_eq!(
            from_value::<SupervisorAuthorizeModuleControlReply>(extended).unwrap(),
            reply
        );
        assert_eq!(to_value(reply).unwrap(), wire);
    }
}

#[test]
fn safety_control_wire_accepts_unknown_approval_channels_in_every_config_reader() {
    let plan = Plan::new(1, 0, "daemon", Default::default(), Default::default());
    let generation = Generation::new(
        1,
        ApprovalChannel::OsPrompt,
        plan.digest().unwrap(),
        Default::default(),
        Default::default(),
    );
    for (incoming, channel, outgoing) in [
        (
            "future_approval",
            ApprovalChannel::Unrecognized,
            "unrecognized",
        ),
        (
            "no_check_by_setting",
            ApprovalChannel::NoCheckBySetting,
            "no_check_by_setting",
        ),
    ] {
        let mut wire = to_value(&generation).unwrap();
        wire["approval_channel"] = json!(incoming);
        let retained: Generation = from_value(wire.clone()).unwrap();
        assert_eq!(retained.approval_channel, channel);
        assert_eq!(to_value(&retained).unwrap()["approval_channel"], outgoing);

        let history: ConfigControlResponse = from_value(json!({
            "op": "config.history", "generations": [wire], "pruned": []
        }))
        .unwrap();
        assert_eq!(
            history,
            ConfigControlResponse::History {
                generations: vec![retained],
                pruned: vec![]
            }
        );
        assert_eq!(
            to_value(history).unwrap()["generations"][0]["approval_channel"],
            outgoing
        );

        let approval: ConfigApprovalRecord =
            from_value(json!({"generation": 1, "channel": incoming})).unwrap();
        assert_eq!(approval.channel, channel);
        assert_eq!(
            to_value(approval).unwrap(),
            json!({"generation": 1, "channel": outgoing})
        );
    }
}

#[test]
fn safety_control_wire_catalog_mirrors_routine_operations_and_omits_absence() {
    let entry = CatalogEntry::new("demo", vec![], vec![])
        .with_confirm_operations(Some(vec!["first".into(), "second".into()]));
    assert!(!to_value(&entry)
        .unwrap()
        .as_object()
        .unwrap()
        .contains_key("routine_operations"));

    for routines in [vec!["second".to_string()], vec![]] {
        let with_routines = entry
            .clone()
            .with_routine_operations(Some(routines.clone()));
        let wire = to_value(&with_routines).unwrap();
        assert_eq!(wire["confirm_operations"], json!(["first", "second"]));
        assert_eq!(wire["routine_operations"], json!(routines));
        let read: CatalogEntry = from_value(wire).unwrap();
        assert_eq!(read.routine_operations, Some(routines));
        assert_eq!(
            to_value(read.with_routine_operations(None)).unwrap(),
            to_value(&entry).unwrap()
        );
    }
}

#[test]
fn an_approval_card_gets_the_same_direction_rows() {
    use subc_control::config::ConfigFieldDirection;

    for direction in ["tightens", "loosens", "ordinary", "a_later_one"] {
        for project in [None, Some("project-a")] {
            let mut wire = serde_json::json!({
                "module_id": "vault", "path": "/share", "direction": direction,
            });
            if let Some(project) = project {
                wire["project_id"] = project.into();
            }
            let row: ConfigFieldDirection = serde_json::from_value(wire).unwrap();
            let card = subc_config::ConfigFieldDirection::from(&row);
            assert_eq!(
                serde_json::to_value(&card).unwrap(),
                serde_json::to_value(&row).unwrap()
            );
        }
    }
}
