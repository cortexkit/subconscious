use std::collections::BTreeSet;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use subc_protocol::{
    error_codes::{
        OPERATOR_CARRIER_REQUIRED, OPERATOR_DECLINED, OPERATOR_PRESENCE_UNAVAILABLE,
        OPERATOR_REVIEW_INVALID,
    },
    operator_review::{
        verify_canonical_review, CanonicalReviewError, OperatorReview, OperatorReviewHeader,
        OperatorReviewInvalid,
    },
    session::{
        AnyDevicePresenceRequest, OperatorConfirmReply, OperatorConfirmRequest,
        OperatorReviewAnsweredOn, PresenceRequest, PresenceReviewAnswer, PresenceReviewOutcome,
    },
    ErrorBody,
};

const SAMPLES: &[u8] = include_bytes!("../../../vectors/operator-review-v1/samples.json");
const README: &[u8] = include_bytes!("../../../vectors/operator-review-v1/README.md");
const SUMS: &str = include_str!("../../../vectors/operator-review-v1/SHA256SUMS");

#[derive(Deserialize)]
struct Vectors {
    samples: Vec<Sample>,
}

#[derive(Deserialize)]
struct Sample {
    number: usize,
    daemon_frames: Option<String>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    sentinel: Option<String>,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Step {
    Frame(WireFrame),
    Canonicalize(Canonicalize),
    Context {
        event: String,
        #[serde(flatten)]
        fields: Value,
    },
}

#[derive(Deserialize)]
struct WireFrame {
    direction: String,
    peer: String,
    correlation: u32,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    subscription: bool,
    #[serde(default)]
    body: Value,
}

#[derive(Deserialize)]
struct Canonicalize {
    fields: FrozenFields,
    canonical_bytes: usize,
    canonical: Option<String>,
    review_digest: Option<String>,
    check_code: Option<String>,
}

#[derive(Deserialize)]
struct FrozenFields {
    computer_name: String,
    asked_by: String,
    opened_by: String,
    request_id: String,
    expires_at_ms: u64,
}

impl Canonicalize {
    fn header(&self, summary: &str, review: OperatorReview) -> OperatorReviewHeader {
        OperatorReviewHeader::new(
            self.fields.computer_name.clone(),
            self.fields.asked_by.clone(),
            self.fields.opened_by.clone(),
            self.fields.request_id.clone(),
            self.fields.expires_at_ms,
            summary.to_owned(),
            review,
        )
    }
}

impl Case {
    fn frames(&self) -> impl Iterator<Item = &WireFrame> {
        self.steps.iter().filter_map(|step| match step {
            Step::Frame(frame) => Some(frame),
            _ => None,
        })
    }

    fn canonicalizations(&self) -> impl Iterator<Item = &Canonicalize> {
        self.steps.iter().filter_map(|step| match step {
            Step::Canonicalize(canonical) => Some(canonical),
            _ => None,
        })
    }

    fn context(&self, name: &str) -> &Value {
        self.steps
            .iter()
            .find_map(|step| match step {
                Step::Context { event, fields } if event == name => Some(fields),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{}: missing context {name}", self.name))
    }

    fn module_request(&self) -> &WireFrame {
        let requests: Vec<_> = self
            .frames()
            .filter(|f| f.peer == "module" && f.direction == "to_daemon")
            .collect();
        assert_eq!(requests.len(), 1, "{}: module requests", self.name);
        assert_eq!(requests[0].kind, "REQUEST", "{}", self.name);
        requests[0]
    }

    fn module_response(&self, kind: &str) -> &WireFrame {
        let replies: Vec<_> = self
            .frames()
            .filter(|f| f.peer == "module" && f.direction == "from_daemon")
            .collect();
        assert_eq!(replies.len(), 1, "{}: module replies", self.name);
        assert_eq!(replies[0].kind, kind, "{}", self.name);
        assert_eq!(replies[0].correlation, self.module_request().correlation);
        replies[0]
    }

    fn request(&self) -> OperatorConfirmRequest {
        round_trip(&self.module_request().body)
    }
}

fn vectors() -> Vec<Sample> {
    let vectors: Vectors = serde_json::from_slice(SAMPLES).expect("operator review sample pack");
    assert_eq!(vectors.samples.len(), 15);
    for (index, sample) in vectors.samples.iter().enumerate() {
        assert_eq!(sample.number, index + 1);
        assert!(!sample.cases.is_empty(), "sample {}", sample.number);
        if sample.number >= 5 {
            let provenance = sample.daemon_frames.as_deref().unwrap();
            assert!(provenance.starts_with("Recorded by hand; S9/S10"));
        }
    }
    vectors.samples
}

fn round_trip<T: DeserializeOwned + Serialize>(body: &Value) -> T {
    let decoded: T = serde_json::from_value(body.clone()).expect("sample wire body");
    assert_eq!(serde_json::to_value(&decoded).unwrap(), *body);
    decoded
}

fn string<'a>(body: &'a Value, field: &str) -> &'a str {
    body[field]
        .as_str()
        .unwrap_or_else(|| panic!("missing string field {field}"))
}

fn validate_request(
    request: OperatorConfirmRequest,
) -> Result<OperatorReview, OperatorReviewInvalid> {
    let review = OperatorReview::parse_shape(request.review.expect("present review member"))?;
    review.validate_format()?;
    review.validate_content(&request.summary)?;
    Ok(review)
}

#[test]
fn operator_review_vectors_checksums() {
    let expected = [
        format!("{:x}  README.md", Sha256::digest(README)),
        format!("{:x}  samples.json", Sha256::digest(SAMPLES)),
        format!(
            "{:x}  service-samples.json",
            Sha256::digest(include_bytes!(
                "../../../vectors/operator-review-v1/service-samples.json"
            ))
        ),
    ];
    assert_eq!(SUMS.lines().collect::<Vec<_>>(), expected);
}

#[test]
fn operator_review_vectors_canonical_reviews_and_carriers() {
    let samples = vectors();
    let mut frozen_total = 0;
    let mut carriers_total = 0;
    for sample in &samples {
        for case in &sample.cases {
            let req = case.request();
            for record in case.canonicalizations().filter(|c| c.canonical.is_some()) {
                let review = validate_request(req.clone()).expect(&case.name);
                let header = record.header(&req.summary, review);
                let frozen = header.freeze().expect(&case.name);
                let expected = record.canonical.as_deref().unwrap();
                let expected_bytes = URL_SAFE_NO_PAD.decode(expected).unwrap();
                assert_eq!(
                    frozen.bytes().len(),
                    record.canonical_bytes,
                    "{}",
                    case.name
                );
                assert!(
                    frozen.bytes() == expected_bytes,
                    "{}: canonical bytes",
                    case.name
                );
                assert_eq!(frozen.encode(), expected, "{}: base64url", case.name);
                assert_eq!(
                    frozen.digest(),
                    record.review_digest.as_deref().unwrap(),
                    "{}: digest",
                    case.name
                );
                assert_eq!(
                    frozen.check_code(),
                    record.check_code.as_deref().unwrap(),
                    "{}: check code",
                    case.name
                );
                assert_eq!(
                    verify_canonical_review(
                        expected,
                        frozen.digest(),
                        &header.request_id,
                        header.expires_at_ms,
                        &header.summary
                    ),
                    Ok(header.clone()),
                    "{}: recorded canonical review",
                    case.name,
                );
                frozen_total += 1;

                for frame in case.frames().filter(|f| f.direction == "from_daemon") {
                    let body = &frame.body;
                    let encoded = match (body["event"].as_str(), body["op"].as_str()) {
                        (Some("open"), None) => {
                            assert_eq!(frame.kind, "PUSH");
                            string(body, "canonical")
                        }
                        (None, Some("presence.request")) => {
                            assert_eq!(frame.kind, "REQUEST");
                            assert_eq!(body["computer_name"], header.computer_name);
                            assert_eq!(body["asked_by"], header.asked_by);
                            if body.get("device").is_some() {
                                let _: PresenceRequest = round_trip(body);
                                assert_eq!(body["opened_by"], header.opened_by);
                            } else {
                                let _: AnyDevicePresenceRequest = round_trip(body);
                            }
                            string(body, "review")
                        }
                        _ => continue,
                    };
                    assert_eq!(encoded, expected, "{}: carrier bytes", case.name);
                    assert_eq!(
                        verify_canonical_review(
                            encoded,
                            string(body, "review_digest"),
                            string(body, "request_id"),
                            body["expires_at_ms"].as_u64().unwrap(),
                            string(body, "summary")
                        ),
                        Ok(header.clone()),
                        "{}: carrier header bindings",
                        case.name,
                    );
                    carriers_total += 1;
                }
            }
        }
    }
    assert_eq!(frozen_total, 16);
    assert_eq!(carriers_total, 14);

    let at_limit = &samples[1].cases[0];
    assert_eq!(
        at_limit.canonicalizations().next().unwrap().canonical_bytes,
        65_536
    );
    assert_eq!(
        at_limit
            .canonicalizations()
            .next()
            .unwrap()
            .canonical
            .as_ref()
            .unwrap()
            .len(),
        87_382
    );
    let over = &samples[1].cases[1];
    assert_eq!(
        over.canonicalizations().next().unwrap().canonical_bytes,
        65_537
    );
    let mut one_more = at_limit.request().review.unwrap();
    let label = one_more
        .pointer_mut("/sections/0/entries/62/label")
        .unwrap();
    *label = json!(format!("{}x", label.as_str().unwrap()));
    assert_eq!(over.request().review, Some(one_more));

    let [first, second] = samples[2].cases.as_slice() else {
        panic!("two same-summary reviews")
    };
    assert_eq!(first.request().summary, second.request().summary);
    assert_ne!(first.request().review, second.request().review);
    let first = first.canonicalizations().next().unwrap();
    let second = second.canonicalizations().next().unwrap();
    assert_eq!(first.fields.request_id, second.fields.request_id);
    assert_ne!(first.review_digest, second.review_digest);
    assert_ne!(first.check_code, second.check_code);
}

#[test]
fn operator_review_vectors_replay_validation_refusals() {
    let samples = vectors();
    let mut reasons = BTreeSet::new();
    for (sample, case) in samples
        .iter()
        .flat_map(|sample| sample.cases.iter().map(move |case| (sample.number, case)))
        .filter(|(number, case)| *number == 4 || (*number == 2 && case.name == "one-byte-over"))
    {
        let req = case.request();
        let summary = req.summary.clone();
        let refusal = match validate_request(req) {
            Err(error) => error,
            Ok(review) => {
                let record = case.canonicalizations().next().expect(&case.name);
                let header = record.header(&summary, review);
                let uncapped =
                    subc_config::canonical_json(&serde_json::to_value(&header).unwrap()).unwrap();
                assert_eq!(uncapped.len(), 65_537, "{}", case.name);
                assert_eq!(uncapped.len(), record.canonical_bytes);
                match header.freeze() {
                    Err(CanonicalReviewError::Invalid(error)) => error,
                    other => panic!("{}: expected a size refusal, got {other:?}", case.name),
                }
            }
        };
        let detail = serde_json::to_value(&refusal).unwrap();
        let reply = case.module_response("ERROR");
        assert_eq!(
            reply.body,
            json!({"code":OPERATOR_REVIEW_INVALID,"detail":detail}),
            "{}",
            case.name
        );

        if sample == 4 {
            reasons.insert(string(&reply.body["detail"], "reason"));
            let sentinel = case.sentinel.as_deref().expect(&case.name);
            assert!(
                case.module_request().body.to_string().contains(sentinel),
                "{}: sentinel missing from input",
                case.name
            );
            assert!(
                !refusal.to_string().contains(sentinel),
                "{}: sentinel leaked by validator",
                case.name
            );
            let outputs: Vec<_> = case
                .frames()
                .filter(|f| f.direction == "from_daemon")
                .collect();
            assert_eq!(
                outputs.len(),
                1,
                "{}: refusal must be the only output",
                case.name
            );
            for output in outputs {
                assert!(
                    !output.body.to_string().contains(sentinel),
                    "{}: sentinel leaked on wire",
                    case.name
                );
            }
        }
    }
    assert_eq!(
        reasons,
        BTreeSet::from([
            "type_invalid",
            "unknown_member",
            "format",
            "summary_mismatch",
            "no_sections",
            "too_many_sections",
            "too_many_entries",
            "text_invalid",
            "text_too_long",
            "too_large",
        ])
    );
}

fn assert_module_refusal(case: &Case, code: &str, reason: &str) {
    let error = case.module_response("ERROR");
    let parsed: ErrorBody = round_trip(&error.body);
    assert_eq!(parsed.code, code, "{}", case.name);
    assert_eq!(
        parsed.message, "operator confirmation refused",
        "{}",
        case.name
    );
    let (cause, group) = match reason {
        "person" => ("verify_declined", "permission"),
        "timeout" => ("verify_timed_out", "permission"),
        "review_unsupported" => ("verify_failed", "defect"),
        _ => panic!("no cause expectation for {reason}"),
    };
    assert_eq!(
        parsed.detail,
        Some(json!({"reason": reason, "causes": [{
            "code": cause, "group": group, "module": "subc"
        }]})),
        "{}",
        case.name
    );
}

fn assert_confirmed(case: &Case, answered_on: OperatorReviewAnsweredOn, device: Option<&str>) {
    let recorded = case.canonicalizations().next().unwrap();
    let reply: OperatorConfirmReply = round_trip(&case.module_response("RESPONSE").body);
    assert_eq!(
        reply,
        OperatorConfirmReply::confirmed_review(
            recorded.fields.request_id.clone(),
            recorded.review_digest.clone().unwrap(),
            answered_on,
            device.map(str::to_owned),
        ),
        "{}",
        case.name
    );
}

fn desktop_answers(case: &Case) -> Vec<(u32, &str)> {
    case.frames()
        .filter(|f| {
            f.direction == "from_daemon" && f.kind == "RESPONSE" && f.peer.starts_with("desktop")
        })
        .map(|f| {
            let outcome = string(&f.body, "outcome");
            assert_eq!(
                f.body,
                json!({"op":"operator.review_answer","outcome":outcome})
            );
            (f.correlation, outcome)
        })
        .collect()
}

#[test]
fn operator_review_vectors_desktop_exchanges_and_snapshot_order() {
    let samples = vectors();
    let desktop = |number: usize| &samples[number - 1].cases[0];

    for (number, expected) in [
        (5, &[(202, "confirmed")][..]),
        (6, &[(202, "busy"), (203, "confirmed")]),
        (7, &[(202, "check_failed"), (203, "declined")]),
        (8, &[(202, "not_open")]),
        (9, &[(212, "confirmed")]),
        (10, &[(202, "not_open")]),
    ] {
        assert_eq!(
            desktop_answers(desktop(number)),
            expected,
            "sample {number}"
        );
    }
    for number in [5, 6, 9] {
        assert_confirmed(desktop(number), OperatorReviewAnsweredOn::Desktop, None);
    }
    assert_module_refusal(desktop(7), OPERATOR_DECLINED, "person");
    for number in [11, 12] {
        let case = desktop(number);
        let expiry = case.context("set_wall_clock");
        assert_eq!(
            expiry["now_ms"],
            case.canonicalizations()
                .next()
                .unwrap()
                .fields
                .expires_at_ms
        );
        assert!(expiry["monotonic_ms_left"].as_u64().unwrap() > 0);
        assert_module_refusal(case, OPERATOR_PRESENCE_UNAVAILABLE, "timeout");
    }

    let revoked = desktop(10);
    let [error]: [_; 1] = revoked
        .frames()
        .filter(|f| f.kind == "ERROR")
        .collect::<Vec<_>>()
        .try_into()
        .unwrap_or_else(|_| panic!("expected one error after revocation"));
    assert_eq!(
        (
            error.direction.as_str(),
            error.peer.as_str(),
            error.correlation
        ),
        ("from_daemon", "desktop", 203)
    );
    assert_eq!(error.body, json!({"code":OPERATOR_CARRIER_REQUIRED}));
    assert!(revoked
        .frames()
        .any(|f| f.kind == "PUSH" && f.body["reason"] == "withdrawn_here"));
    assert_module_refusal(
        desktop(15),
        OPERATOR_PRESENCE_UNAVAILABLE,
        "review_unsupported",
    );
    assert!(!desktop(15).frames().any(|f| f.peer != "module"));

    for (number, middle) in [(5, "open"), (12, "ended")] {
        let case = desktop(number);
        let watch = case
            .frames()
            .find(|f| f.body["op"] == "operator.review_watch")
            .unwrap();
        assert!(watch.subscription);
        let pushes: Vec<_> = case
            .frames()
            .filter(|f| {
                f.peer == watch.peer && f.correlation == watch.correlation && f.kind == "PUSH"
            })
            .map(|f| &f.body)
            .collect();
        let end = pushes
            .iter()
            .position(|f| f["event"] == "snapshot_end")
            .unwrap();
        let snapshot = &pushes[..=end];
        assert_eq!(
            snapshot
                .iter()
                .map(|f| string(f, "event"))
                .collect::<Vec<_>>(),
            ["snapshot_begin", middle, "snapshot_end"]
        );
        assert_eq!(snapshot[0]["count"], snapshot.len() - 2);
        assert!(snapshot.iter().all(|f| f["watch"] == snapshot[0]["watch"]));
        assert_eq!(
            snapshot[1]["request_id"],
            case.canonicalizations().next().unwrap().fields.request_id
        );
        if number == 12 {
            assert_eq!(
                pushes.len(),
                snapshot.len(),
                "no open was sent after the snapshot"
            );
            assert_eq!(snapshot[1]["reason"], "expired");
        } else {
            assert_eq!(pushes[3]["reason"], "answered");
        }
    }
}

#[test]
fn operator_review_vectors_paired_device_exchanges() {
    let samples = vectors();
    for (number, answered_on) in [
        (8, OperatorReviewAnsweredOn::PairedDevice),
        (13, OperatorReviewAnsweredOn::PairedDevice),
        (14, OperatorReviewAnsweredOn::ThisDevice),
    ] {
        for case in &samples[number - 1].cases {
            let [sent, received]: [&WireFrame; 2] = case
                .frames()
                .filter(|f| f.peer == "connected_devices")
                .collect::<Vec<_>>()
                .try_into()
                .unwrap_or_else(|_| panic!("{}: expected only one delivery leg", case.name));
            assert_eq!(
                (sent.kind.as_str(), sent.direction.as_str()),
                ("REQUEST", "from_daemon")
            );
            assert_eq!(
                (received.kind.as_str(), received.direction.as_str()),
                ("RESPONSE", "to_daemon")
            );
            assert_eq!(sent.correlation, received.correlation);
            assert!(sent.body.get("scope").is_none());
            let answer: PresenceReviewAnswer = round_trip(&received.body);
            assert_eq!(answer.request_id, sent.body["request_id"]);
            assert_eq!(answer.review_digest, sent.body["review_digest"]);

            if number == 14 {
                let binding = case.context("route_binding");
                let device = string(binding, "harness")
                    .strip_prefix("fed-phone:")
                    .unwrap();
                assert_eq!(binding["principal"], "reserved:callosum");
                assert_eq!(sent.body["device"], device);
                assert_eq!(sent.body["opened_by"], "your paired phone");
                assert_eq!(sent.body["computer_name"], "Unnamed computer");
                assert!(sent.body.get("any_device").is_none());
                assert!(!case
                    .frames()
                    .any(|f| f.peer.starts_with("desktop") && f.body["event"] == "open"));
            } else {
                assert_eq!(sent.body["any_device"], true);
                assert!(sent.body.get("device").is_none());
                assert_eq!(sent.body["opened_by"], "Alfonso Desktop");
            }

            match answer.outcome {
                PresenceReviewOutcome::Verified { device }
                    if case.name != "device-cannot-show-review" =>
                {
                    if number == 14 {
                        assert_eq!(sent.body["device"], device);
                    }
                    assert_confirmed(case, answered_on, Some(&device));
                }
                PresenceReviewOutcome::Unavailable { reason }
                    if case.name == "device-cannot-show-review" =>
                {
                    // Connected Devices answers this itself when the device's live
                    // watch can't take reviews; `not_connected` means no watch at all.
                    assert_eq!(reason, "review_unsupported");
                    assert_module_refusal(
                        case,
                        OPERATOR_PRESENCE_UNAVAILABLE,
                        "review_unsupported",
                    );
                }
                other => panic!("{}: unexpected presence answer {other:?}", case.name),
            }
        }
    }
}
