use std::{collections::BTreeMap, fmt::Debug, fs, path::PathBuf};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use subc_config::{
    ApplyKind, Changeset, FieldChange, InputState, InputVector, Plan, RecordedValue,
};
use subc_protocol::{config::*, consent::*, error_codes, ErrorBody};

fn fixture(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden/config_gate")
        .join(format!("{name}.json"));
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

fn golden<T: Serialize + DeserializeOwned + PartialEq + Debug>(name: &str, expected: &T) {
    let value = fixture(name);
    assert_eq!(serde_json::to_value(expected).unwrap(), value, "{name}");
    assert_eq!(
        serde_json::from_value::<T>(value).unwrap(),
        *expected,
        "{name}"
    );
}

fn file(bytes: &[u8]) -> ConfigLayerSnapshot {
    ConfigLayerSnapshot::file(
        "sample",
        ConfigLayer::User,
        "/config/sample.jsonc",
        Some(bytes.to_vec()),
    )
}

fn missing() -> ConfigLayerSnapshot {
    let mut value = ConfigLayerSnapshot::file(
        "sample",
        ConfigLayer::Project,
        "/projects/a/.cortexkit/sample.jsonc",
        None,
    );
    value.project_id = Some("project-a".into());
    value.workspace_id = Some("workspace-a".into());
    value
}

fn active() -> ConfigView {
    ConfigView::new(
        3,
        json!({"limit": 10}),
        BTreeMap::from([("/limit".into(), Layer::User)]),
        vec![file(b"\xef\xbb\xbf{\"limit\":10}\r\n"), missing()],
        ConfigStatus::Active,
    )
}

fn pending() -> ConfigView {
    let mut view = ConfigView::new(
        4,
        json!({"limit": 20}),
        BTreeMap::from([("/limit".into(), Layer::User)]),
        vec![file(b"{\"limit\":20}\r\n"), missing()],
        ConfigStatus::Pending,
    );
    view.attempt = Some(8);
    view
}

#[test]
fn config_wire_unknown_source_round_trips() {
    let wire = include_str!("golden/config_gate/config_view_unknown_source.json").trim_end();
    let mut view: ConfigView = serde_json::from_str(wire).unwrap();
    assert_eq!(view.layers[0].layer.as_str(), "future_site");
    assert_eq!(view.effective["limit"], 10);
    assert_eq!(
        view.sources,
        BTreeMap::from([("/limit".into(), Layer::User)])
    );
    let sources = view.source_layers().collect::<BTreeMap<_, _>>();
    assert_eq!(sources["/limit"], ConfigLayer::User);
    assert_eq!(sources["/mode"], ConfigLayer::Unknown("future_site".into()));
    assert_eq!(serde_json::to_string(&view).unwrap(), wire);

    view.sources.insert("/mode".into(), Layer::Default);
    assert_eq!(view.source_layers().count(), 2);
    assert_eq!(
        serde_json::to_string(&view).unwrap(),
        wire.replace(r#""/mode":"future_site""#, r#""/mode":"default""#)
    );
}

#[test]
fn config_wire_snapshots_pin_exact_bom_crlf_missing_and_empty_bytes() {
    golden(
        "config_snapshot_bom_crlf",
        &file(b"\xef\xbb\xbf{\"limit\":10}\r\n"),
    );
    golden("config_snapshot_missing", &missing());
    golden("config_snapshot_empty", &file(b""));
    let decoded: ConfigLayerSnapshot =
        serde_json::from_value(fixture("config_snapshot_bom_crlf")).unwrap();
    assert_eq!(
        decoded.bytes.as_deref(),
        Some(b"\xef\xbb\xbf{\"limit\":10}\r\n".as_slice())
    );
    assert_ne!(missing().bytes, file(b"").bytes);
}

#[test]
fn config_wire_snapshots_refuse_digest_mismatch_and_incomplete_content() {
    let error =
        serde_json::from_value::<ConfigLayerSnapshot>(fixture("config_snapshot_digest_mismatch"))
            .unwrap_err();
    assert!(
        error.to_string().contains("digest: does not match bytes"),
        "{error}"
    );
    for (remove, field) in [("bytes", "bytes"), ("digest", "digest")] {
        let mut value = fixture("config_snapshot_bom_crlf");
        value.as_object_mut().unwrap().remove(remove);
        let error = serde_json::from_value::<ConfigLayerSnapshot>(value).unwrap_err();
        assert!(error.to_string().contains(field), "{error}");
    }
}

#[test]
fn config_wire_snapshots_refuse_noncanonical_base64() {
    // Each spelling either omits required padding, has nonzero trailing bits,
    // adds whitespace, uses URL-safe alphabet, or adds excess padding.
    for spelling in [
        "77u/eyJsaW1pdCI6MTB9DQo",
        "77u/eyJsaW1pdCI6MTB9DQp=",
        "77u/eyJsaW1pdCI6MTB9DQo=\n",
        "77u_eyJsaW1pdCI6MTB9DQo=",
        "77u/eyJsaW1pdCI6MTB9DQo==",
    ] {
        let mut value = fixture("config_snapshot_bom_crlf");
        value["bytes"] = spelling.into();
        let error = serde_json::from_value::<ConfigLayerSnapshot>(value).unwrap_err();
        assert!(
            error.to_string().contains("bytes:"),
            "{spelling:?}: {error}"
        );
    }
}

#[test]
fn config_wire_review_carries_immutable_base_candidate_and_cross_field_refusals() {
    golden(
        "config_review_request",
        &ConfigReviewRequest::new(3, pending().layers, Some(active())),
    );
    let mut field = FieldChange::new(
        "sample",
        "/limit",
        RecordedValue::new(json!(10)),
        RecordedValue::new(json!(20)),
        ApplyKind::Live,
    );
    field.old_source = Layer::User;
    field.new_source = Layer::Project;
    field.reasons = vec!["Project limit raised".into()];
    let mut refusal = ConfigReviewRefusal::new(
        error_codes::BOUND_VIOLATED,
        vec!["/limit".into(), "/ceiling".into()],
        vec!["Limit exceeds ceiling".into()],
    );
    refusal.project_id = Some("project-a".into());
    golden(
        "config_review_reply",
        &ConfigReviewReply::new(vec![field], vec![refusal]),
    );

    let request = ConfigReviewRequest::new(0, vec![], None);
    assert_eq!(
        serde_json::to_value(request).unwrap(),
        json!({"op":"config.review","base_generation":0,"layers":[],"base":null})
    );
}

#[test]
fn config_wire_declaration_is_separate_from_manifest() {
    let request = ConfigDeclareRequest::new(
        json!({"type":"object","properties":{"limit":{
        "type":"integer","description":"Work limit","default":5,"x-ck-apply":"live",
        "x-ck-layers":["user","project"]}},"unevaluatedProperties":false}),
        "/config/sample.jsonc",
        vec!["/projects/a".into()],
    );
    golden("config_declare_request", &request);
    golden("config_declare_reply", &ConfigDeclareReply::new());
    assert_eq!(CONFIG_REVIEW_OP, "config.review");
    assert_eq!(CONFIG_GATE_CAPABILITY, "config.gate");
    let error = serde_json::from_value::<subc_protocol::manifest::CapabilityDeclarations>(
        json!({"config_gate":true}),
    )
    .unwrap_err();
    assert!(error.to_string().contains("unknown field"), "{error}");
}

#[test]
fn config_wire_get_separates_active_pending_and_first_delivery() {
    golden("config_get_request", &ConfigGetRequest::new());
    let mut request = ConfigGetRequest::new();
    request.project_id = Some("project-a".into());
    request.generation = Some(4);
    request.attempt = Some(8);
    golden("config_get_request_assigned", &request);
    golden(
        "config_get_reply_active",
        &ConfigGetReply::new(Some(active()), None),
    );
    golden(
        "config_get_reply_pending",
        &ConfigGetReply::new(Some(active()), Some(pending())),
    );
    golden(
        "config_get_reply_first_delivery",
        &ConfigGetReply::new(None, Some(pending())),
    );
    let view: ConfigGetReply = serde_json::from_value(fixture("config_get_reply_pending")).unwrap();
    assert_eq!(view.active.unwrap().generation, 3);
    assert_eq!(view.pending.unwrap().generation, 4);
}

#[test]
fn config_wire_no_approved_view_is_an_error_not_empty_config() {
    golden(
        "config_get_error_gated",
        &ErrorBody::new(
            error_codes::CONFIG_GATED,
            "No approved configuration is available",
        ),
    );
    assert!(serde_json::from_value::<ConfigGetReply>(fixture("config_get_error_gated")).is_err());
}

#[test]
fn config_wire_declaration_pending_is_optional_and_extensible() {
    let mut reply = ConfigGetReply::new(Some(active()), None);
    let mut marker = ConfigDeclarationPending::default();
    marker.plan_digest =
        Some(subc_config::Digest::new(format!("sha256:{}", "a".repeat(64))).unwrap());
    reply.declaration_pending = Some(marker);
    golden("config_get_reply_declaration_pending", &reply);
    let mut extended = serde_json::to_value(&reply).unwrap();
    extended["declaration_pending"]["future_member"] = json!(true);
    assert_eq!(
        serde_json::from_value::<ConfigGetReply>(extended).unwrap(),
        reply
    );
    reply.declaration_pending = Some(ConfigDeclarationPending::default());
    assert_eq!(
        serde_json::to_value(&reply).unwrap()["declaration_pending"],
        json!({})
    );
    reply.declaration_pending = None;
    assert!(serde_json::to_value(reply)
        .unwrap()
        .get("declaration_pending")
        .is_none());
}

#[test]
fn config_wire_applied_and_changed_golden() {
    let ack = ConfigAppliedRequest::new(4, 8, ConfigApplyResult::Ack, vec![]);
    assert!(ack.result.is_ack());
    golden("config_applied_request_ack", &ack);
    let mut nack = ConfigAppliedRequest::new(
        4,
        8,
        ConfigApplyResult::Nack,
        vec!["Cannot activate this generation".into()],
    );
    nack.project_id = Some("project-a".into());
    assert!(!nack.result.is_ack());
    golden("config_applied_request_nack", &nack);
    golden("config_applied_reply", &ConfigAppliedReply::new());
    let mut changed = ConfigChanged::new(4, vec!["/limit".into()]);
    changed.project_id = Some("project-a".into());
    golden("config_changed", &changed);
}

#[test]
fn config_wire_fleet_snapshot_and_source_round_trip() {
    let wire: Value = serde_json::from_str(include_str!(
        "../../../vectors/config-settings-v1/fleet-layer.get.reply.json"
    ))
    .unwrap();
    let reply: ConfigGetReply = serde_json::from_value(wire.clone()).unwrap();
    let active = reply.active.as_ref().unwrap();
    assert_eq!(active.layers[0].layer, ConfigLayer::Fleet);
    assert_eq!(active.layers[0].layer.known_layer(), Some(Layer::Fleet));
    assert_eq!(active.sources["/limit"], Layer::Fleet);
    assert_eq!(serde_json::to_value(reply).unwrap(), wire);
}

#[test]
fn config_wire_unknown_result_layer_and_status_never_grant() {
    let request = ConfigAppliedRequest::new(
        4,
        8,
        ConfigApplyResult::Unknown("future_result".into()),
        vec![],
    );
    golden("config_applied_request_unknown", &request);
    let decoded: ConfigAppliedRequest =
        serde_json::from_value(fixture("config_applied_request_unknown")).unwrap();
    assert!(!decoded.result.is_ack());

    let mut snapshot = file(b"\xef\xbb\xbf{\"limit\":10}\r\n");
    snapshot.layer = ConfigLayer::Unknown("future_layer".into());
    golden("config_snapshot_unknown_layer", &snapshot);
    let decoded: ConfigLayerSnapshot =
        serde_json::from_value(fixture("config_snapshot_unknown_layer")).unwrap();
    assert_eq!(decoded.layer.known_layer(), None);

    let mut view = active();
    view.status = ConfigStatus::Unknown("future_status".into());
    golden(
        "config_get_reply_unknown_status",
        &ConfigGetReply::new(Some(view), None),
    );
    let decoded: ConfigGetReply =
        serde_json::from_value(fixture("config_get_reply_unknown_status")).unwrap();
    assert!(!decoded.active.unwrap().status.is_active());
}

fn extensible_fixed_tag<T: Serialize + DeserializeOwned + PartialEq + Debug>(
    name: &str,
    key: &str,
) {
    let original = fixture(name);
    let expected: T = serde_json::from_value(original.clone()).unwrap();
    let mut extended = original.clone();
    extended["future_extension"] = json!({"ignored":true});
    assert_eq!(
        serde_json::from_value::<T>(extended).unwrap(),
        expected,
        "{name}"
    );
    let mut wrong = original.clone();
    wrong[key] = "future.operation".into();
    assert!(
        serde_json::from_value::<T>(wrong).is_err(),
        "{name}: wrong tag accepted"
    );
    let mut missing = original;
    missing.as_object_mut().unwrap().remove(key);
    assert!(
        serde_json::from_value::<T>(missing).is_err(),
        "{name}: missing tag accepted"
    );
}

#[test]
fn config_wire_declare_receipt_keeps_exact_legacy_bytes_without_diagnostics() {
    let mut reply = ConfigDeclareReply::new();
    assert_eq!(
        serde_json::to_vec(&reply).unwrap(),
        br#"{"op":"config.declare"}"#
    );
    let mut problem = ConfigViewProblem::new(Some("sample-project".into()), "value_invalid");
    problem.pointer = Some("/old_key".into());
    problem.rule = Some("undeclared".into());
    reply.problems.view_problems.push(problem);
    reply.problems.more_view_problems = Some(2);
    reply.problems.project_scan_incomplete = true;
    let mut json = serde_json::to_value(&reply).unwrap();
    json["view_problems"][0]["future_field"] = true.into();
    assert_eq!(
        serde_json::from_value::<ConfigDeclareReply>(json).unwrap(),
        reply
    );
}

#[test]
fn config_wire_view_problem_detail_is_optional_and_absent_by_default() {
    let mut problem = ConfigViewProblem::new(None, "value_invalid");
    problem.file = Some("/config/cortexkit/sample.jsonc".into());
    let plain = serde_json::to_value(&problem).unwrap();
    assert!(plain.get("detail").is_none());
    assert_eq!(
        serde_json::from_value::<ConfigViewProblem>(plain).unwrap(),
        problem
    );

    problem.detail = Some("/a stands twice; keep one of the two (second on line 3)".into());
    let detailed = serde_json::to_value(&problem).unwrap();
    assert_eq!(
        detailed["detail"],
        "/a stands twice; keep one of the two (second on line 3)"
    );
    assert_eq!(
        serde_json::from_value::<ConfigViewProblem>(detailed).unwrap(),
        problem
    );
}

#[test]
fn config_wire_readers_ignore_extensions_but_require_operation_tags() {
    extensible_fixed_tag::<ConfigReviewRequest>("config_review_request", "op");
    extensible_fixed_tag::<ConfigReviewReply>("config_review_reply", "op");
    extensible_fixed_tag::<ConfigDeclareRequest>("config_declare_request", "op");
    extensible_fixed_tag::<ConfigDeclareReply>("config_declare_reply", "op");
    extensible_fixed_tag::<ConfigGetRequest>("config_get_request", "op");
    extensible_fixed_tag::<ConfigGetReply>("config_get_reply_pending", "op");
    extensible_fixed_tag::<ConfigAppliedRequest>("config_applied_request_ack", "op");
    extensible_fixed_tag::<ConfigAppliedReply>("config_applied_reply", "op");
    extensible_fixed_tag::<ConfigChanged>("config_changed", "op");
    let mut snapshot = fixture("config_snapshot_bom_crlf");
    snapshot["future_metadata"] = true.into();
    assert_eq!(
        serde_json::from_value::<ConfigLayerSnapshot>(snapshot).unwrap(),
        file(b"\xef\xbb\xbf{\"limit\":10}\r\n")
    );
}

#[test]
fn config_wire_pending_is_optional_for_readers_and_absent_for_old_views() {
    #[derive(Deserialize)]
    struct ActiveOnlyReader {
        active: Option<ConfigView>,
    }
    let legacy: ActiveOnlyReader =
        serde_json::from_value(fixture("config_get_reply_pending")).unwrap();
    assert_eq!(legacy.active.unwrap(), active());
    let current: ConfigGetReply =
        serde_json::from_value(fixture("config_get_reply_active")).unwrap();
    assert!(current.pending.is_none());
    assert!(!serde_json::to_value(current)
        .unwrap()
        .as_object()
        .unwrap()
        .contains_key("pending"));
}

fn consent_request() -> ConsentRequest {
    let mut changeset = Changeset::new();
    changeset.apply_plan = json!({"kind":"live"});
    let mut plan = Plan::new(
        7,
        3,
        "test-daemon",
        InputVector::new(BTreeMap::from([("subc.jsonc".into(), InputState::Absent)])),
        changeset,
    );
    plan.active_generations.insert("sample".into(), 3);
    ConsentRequest::new(plan).unwrap()
}

#[test]
fn consent_request_fresh_answer_is_optional_and_outside_the_plan() {
    let mut request = consent_request();
    let original = serde_json::to_value(&request).unwrap();
    assert!(original.get("fresh_answer").is_none());
    assert!(
        !serde_json::from_value::<ConsentRequest>(original.clone())
            .unwrap()
            .fresh_answer
    );
    request.fresh_answer = true;
    let mut marked = serde_json::to_value(&request).unwrap();
    assert!(
        serde_json::from_value::<ConsentRequest>(marked.clone())
            .unwrap()
            .fresh_answer
    );
    assert_eq!(
        marked.as_object_mut().unwrap().remove("fresh_answer"),
        Some(true.into())
    );
    assert_eq!(marked, original);
    assert!(request.is_consistent());
}

#[test]
fn config_wire_consent_v1_requester_and_responder_decode_shared_golden() {
    let requester = consent_request();
    golden("consent_v1_request", &requester);
    let responder_input: ConsentRequest =
        serde_json::from_value(fixture("consent_v1_request")).unwrap();
    assert!(responder_input.is_consistent());
    let response = ConsentResponse::new(&responder_input, ConsentDecision::Approved);
    golden("consent_v1_response_approved", &response);
    let requester_input: ConsentResponse =
        serde_json::from_value(fixture("consent_v1_response_approved")).unwrap();
    assert!(requester_input.approves(&requester));
    golden(
        "consent_v1_response_declined",
        &ConsentResponse::new(&requester, ConsentDecision::Declined),
    );
    assert!(!ConsentResponse::new(&requester, ConsentDecision::Declined).approves(&requester));
    assert_eq!(CONSENT_V1, "consent/v1");
    extensible_fixed_tag::<ConsentRequest>("consent_v1_request", "protocol");
    extensible_fixed_tag::<ConsentResponse>("consent_v1_response_approved", "protocol");
}

#[test]
fn config_wire_consent_v1_display_rows_are_optional_and_outside_the_binding() {
    let bare = consent_request();
    let mut wire = serde_json::to_value(&bare).unwrap();
    for member in [
        "field_directions",
        "field_texts",
        "authors",
        "field_authors",
    ] {
        assert!(wire.get(member).is_none(), "{member}");
    }
    wire["field_directions"] = json!([{"module_id":"sample","path":"/wait","direction":"loosens"}]);
    wire["field_texts"] = json!([{"module_id":"sample","path":"/wait","module_name":"Sample",
        "title":"Waiting time","from":"30 min","to":"2 h 15 min"}]);
    wire["authors"] = json!([{"agent_id":"agent_a","by":"tool"},
        {"by":"command","worker":true,"description":"Tidy the settings"},
        {"by":"a later way"}]);
    wire["field_authors"] = json!([{"authors":[0,1,2],"others":true}]);
    let shown: ConsentRequest = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(&shown).unwrap(), wire);
    assert_eq!(
        shown,
        bare.clone()
            .with_field_directions(shown.field_directions.clone())
            .with_field_texts(shown.field_texts.clone())
            .with_authors(shown.authors.clone(), shown.field_authors.clone())
    );
    assert!(shown.is_consistent());
    assert_eq!(shown.plan_digest, bare.plan_digest);
    // An answer to the card approves the plan, whichever rows the card had.
    assert!(ConsentResponse::new(&shown, ConsentDecision::Approved).approves(&bare));
}

#[test]
fn config_wire_consent_v1_unknown_decisions_and_wrong_bindings_never_approve() {
    let request = consent_request();
    let unknown =
        ConsentResponse::new(&request, ConsentDecision::Unknown("future_decision".into()));
    golden("consent_v1_response_unknown", &unknown);
    let decoded: ConsentResponse =
        serde_json::from_value(fixture("consent_v1_response_unknown")).unwrap();
    assert!(!decoded.decision.is_approved());
    assert!(!decoded.approves(&request));
    let valid = ConsentResponse::new(&request, ConsentDecision::Approved);
    let mut wrong_digest = valid.clone();
    wrong_digest.plan_digest = subc_config::raw_digest(b"another plan");
    assert!(!wrong_digest.approves(&request));
    let mut wrong_revision = valid.clone();
    wrong_revision.base_revision += 1;
    assert!(!wrong_revision.approves(&request));
    let mut wrong_vector = valid;
    wrong_vector.input_vector.inputs.clear();
    assert!(!wrong_vector.approves(&request));
}

#[test]
fn config_wire_consent_waits_v1_samples_are_the_real_bodies() {
    fn sample<T: Serialize + DeserializeOwned + PartialEq + Debug>(name: &str, expected: &T) {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../vectors/consent-waits-v1")
            .join(format!("{name}.json"));
        let value: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(expected).unwrap(), value, "{name}");
        assert_eq!(serde_json::from_value::<T>(value).unwrap(), *expected);
    }
    let limited = consent_request();
    let waiting = limited.clone().waiting();
    let earlier: subc_config::Digest = format!("sha256:{}", "5".repeat(64)).try_into().unwrap();
    let replacing = waiting.clone().replacing(earlier);
    sample("request-older-surface", &limited);
    sample("request", &waiting);
    sample("request-replaces", &replacing);
    for request in [&waiting, &replacing] {
        assert_eq!(
            request.plan_digest, limited.plan_digest,
            "how long a card waits is not part of what the person approves"
        );
        assert!(request.is_consistent());
    }
    sample(
        "error-approval-plan-too-large",
        &ErrorBody::new(
            error_codes::APPROVAL_PLAN_TOO_LARGE,
            "this change has too many settings for an approval card",
        ),
    );
    sample(
        "error-approval-surface-unavailable",
        &ErrorBody::new(
            error_codes::APPROVAL_SURFACE_UNAVAILABLE,
            "no paired device can answer yet",
        ),
    );
    for (name, decision) in [
        ("response-approved", ConsentDecision::Approved),
        ("response-declined", ConsentDecision::Declined),
        ("response-expired", ConsentDecision::Expired),
    ] {
        let response = ConsentResponse::new(&waiting, decision.clone());
        sample(name, &response);
        assert_eq!(
            response.approves(&waiting),
            decision == ConsentDecision::Approved
        );
    }
    assert_eq!(CONSENT_WAITS_V1, "consent.waits/v1");
    assert_eq!(CONSENT_STRICT_V1, "consent.strict/v1");
}

#[test]
fn config_wire_consent_answers_in_words_count_only_as_the_contract_says() {
    use subc_protocol::consent::{ConsentAnswer, ANSWER_APPROVE, ANSWER_DECLINE};
    let plain = consent_request();
    let wire = serde_json::to_value(&plain).unwrap();
    for member in ["answers", "note", "note_code"] {
        assert!(wire.get(member).is_none(), "{member}");
    }
    assert_eq!(plain.answer_words(), None);

    let mut request = plain.clone();
    // The position says nothing.
    request.answers = vec![
        ConsentAnswer::new(ANSWER_DECLINE, "Keep the approved ones"),
        ConsentAnswer::new(ANSWER_APPROVE, "é".repeat(40)),
    ];
    request.note = Some("n".repeat(240));
    assert!(request.is_consistent(), "outside the digest");
    let words = request.answer_words().unwrap();
    assert_eq!(words.decline, "Keep the approved ones");
    assert_eq!(words.approve.chars().count(), 40);
    assert_eq!(words.note.len(), 240);
    // A code that nobody knows takes nothing away from the words.
    request.note_code = Some("from_a_later_version".into());
    let read: ConsentRequest =
        serde_json::from_value(serde_json::to_value(&request).unwrap()).unwrap();
    assert_eq!(read, request);
    assert!(read.answer_words().is_some());

    type Change = fn(&mut ConsentRequest);
    let wrong: [(&str, Change); 9] = [
        ("no sentence", |request| request.note = None),
        ("a long sentence", |request| {
            request.note = Some("n".repeat(241));
        }),
        ("an empty sentence", |request| {
            request.note = Some(" ".into())
        }),
        ("one answer", |request| {
            request.answers.pop();
        }),
        ("another id", |request| {
            request.answers[0].id = "later".into()
        }),
        ("the same id twice", |request| {
            request.answers[0].id = ANSWER_APPROVE.into();
        }),
        ("a third answer", |request| {
            request.answers.push(ConsentAnswer::new("later", "Later"));
        }),
        ("a long label", |request| {
            request.answers[0].label = "l".repeat(41);
        }),
        ("two lines", |request| {
            request.answers[0].label = "Keep\nthem".into();
        }),
    ];
    for (what, change) in wrong {
        let mut wrong = request.clone();
        change(&mut wrong);
        assert_eq!(wrong.answer_words(), None, "{what}");
    }
}

#[test]
fn config_wire_consent_v1_request_binding_must_describe_its_plan() {
    let request = consent_request();
    assert!(request.is_consistent());
    let mut other_digest = request.clone();
    other_digest.plan_digest = subc_config::raw_digest(b"another plan");
    assert!(!other_digest.is_consistent());
    let mut other_revision = request.clone();
    other_revision.base_revision += 1;
    assert!(!other_revision.is_consistent());
    let mut other_vector = request;
    other_vector.input_vector.inputs.clear();
    assert!(!other_vector.is_consistent());
}

#[test]
fn config_wire_shared_refusal_codes_have_exact_intent_spellings() {
    let codes = [
        error_codes::CONFIG_GATED,
        error_codes::PLAN_STALE,
        error_codes::LAYER_FORBIDDEN,
        error_codes::BOUND_VIOLATED,
        error_codes::VALUE_INVALID,
        error_codes::CREDENTIAL_SHARED,
        error_codes::LAYER_SYMLINK,
        error_codes::LAYER_NOT_REGULAR,
        error_codes::LAYER_HARDLINKED,
        error_codes::LAYER_TOO_LARGE,
        error_codes::LAYER_ROOT_INVALID,
        error_codes::LAYER_ROOT_AMBIGUOUS,
        error_codes::EDIT_SPANS_FILES,
        error_codes::PROJECT_APPLY_KIND_UNSUPPORTED,
        error_codes::CREDENTIAL_LAYER_UNSUPPORTED,
        error_codes::UNKNOWN_WORKSPACE,
        error_codes::WORKSPACE_MISMATCH,
        error_codes::UNKNOWN_PROJECT,
        error_codes::DECLARATION_ORDER,
        error_codes::PROGRAM_REFUSED,
        error_codes::STORE_TAMPERED,
        error_codes::ANCHOR_PENDING,
        error_codes::GENERATION_PRUNED,
        error_codes::APPROVAL_SURFACE_UNAVAILABLE,
        error_codes::APPROVAL_DECLINED,
        error_codes::NOT_DELIVERY_TARGET,
    ];
    assert_eq!(
        codes,
        [
            "config_gated",
            "plan_stale",
            "layer_forbidden",
            "bound_violated",
            "value_invalid",
            "credential_shared",
            "layer_symlink",
            "layer_not_regular",
            "layer_hardlinked",
            "layer_too_large",
            "layer_root_invalid",
            "layer_root_ambiguous",
            "edit_spans_files",
            "project_apply_kind_unsupported",
            "credential_layer_unsupported",
            "unknown_workspace",
            "workspace_mismatch",
            "unknown_project",
            "declaration_order",
            "program_refused",
            "store_tampered",
            "anchor_pending",
            "generation_pruned",
            "approval_surface_unavailable",
            "approval_declined",
            "not_delivery_target"
        ]
    );
}

#[test]
fn config_wire_an_edit_note_names_the_change_completely() {
    use subc_protocol::session::{
        ConfigEditBy, ConfigEditNote, ConfigEditNoteReply, CONFIG_EDIT_NOTE_OP,
    };
    let digest = subc_config::raw_digest(b"{}");
    let mut note = ConfigEditNote::new(
        "/config/a.jsonc",
        None,
        Some(digest.clone()),
        ConfigEditBy::Command,
    );
    note.agent_id = Some("agent_a".into());
    note.description = Some("Raise the limit".into());
    let wire = json!({"op":CONFIG_EDIT_NOTE_OP,"path":"/config/a.jsonc","before":null,
        "after":digest,"by":"command","agent_id":"agent_a","worker":false,
        "description":"Raise the limit"});
    assert_eq!(serde_json::to_value(&note).unwrap(), wire);
    assert_eq!(
        serde_json::from_value::<ConfigEditNote>(wire.clone()).unwrap(),
        note
    );
    let refused = |change: &dyn Fn(&mut serde_json::Map<String, serde_json::Value>)| {
        let mut wire = wire.clone();
        change(wire.as_object_mut().unwrap());
        serde_json::from_value::<ConfigEditNote>(wire).unwrap_err();
    };
    refused(&|wire| drop(wire.insert("sender".into(), json!("another"))));
    refused(&|wire| drop(wire.insert("by".into(), json!("guess"))));
    refused(&|wire| drop(wire.insert("after".into(), json!("sha256:1"))));
    // `null` says that there was no file. Without the member, nobody knows.
    refused(&|wire| drop(wire.remove("before")));
    refused(&|wire| drop(wire.remove("after")));
    assert_eq!(
        serde_json::to_value(ConfigEditNoteReply::new(false)).unwrap(),
        json!({"op":CONFIG_EDIT_NOTE_OP,"recorded":false})
    );
}
