//! Ladder row "Grant generation" (slice 2). served-by: none -- the row opens no
//! Claustrum or Callosum route and starts no server.
//!
//! The generator in `src/grants`, fed the fixed fixture identities the foundation pins
//! (`PINNED_GOLDEN_FIXTURE`), emits the participant, bus-module and system-account
//! permission sets. Rendered as a document, they must equal the naming crate's committed
//! reference document `permission_golden.txt` (commons, vendored under
//! `tests/fixtures/foundation/`) except for the header line and the subjects named in
//! `live_permissions.txt`. The controls show that a partial-token wildcard, a `deny` entry and
//! an out-of-lexicon account are each refused.

#[allow(dead_code)]
#[path = "../src/grants/mod.rs"]
mod grants;
#[allow(dead_code)]
mod harness;
// The grant area implements a runtime seam, so it names `crate::runtime`; this gives it
// the seam definitions without the rest of the binary.
#[allow(dead_code)]
#[path = "../src/runtime/seams.rs"]
mod runtime;

use std::{collections::BTreeSet, fs, path::PathBuf};

use cortexkit_bus_naming::{AllowEntry, GrantError, Operation, Principal, PINNED_GOLDEN_FIXTURE};
use grants::{GrantRefusal, GrantRole};
use harness::data_home;
use sha2::{Digest, Sha256};

const ROW: &str = "Grant generation";
const SERVED_BY: &str = "none";

/// Explicit local additions, kept separate so the upstream golden retains its SOURCE
/// digest. These pin the principal and operation as well as the subject of every line.
const LIVE_GOLDEN: &str = include_str!("fixtures/live_permissions.txt");

#[test]
fn box_jwt_denies_inbound_federation_publishes_for_every_role() {
    let account = grants::derive_account("box_example").unwrap();
    let user = "credential";
    for grant in [
        grants::issued_grant(&account, "other", user, &[]).unwrap(),
        grants::issued_grant(&account, "prefrontal", user, &[]).unwrap(),
        grants::issued_grant(&account, "basal", user, &[]).unwrap(),
        grants::bus_module_grant(&account, user).unwrap(),
        grants::system_account_grant(&account, user).unwrap(),
    ] {
        let jwt = grant.jwt_permissions();
        assert!(
            jwt["pub"]["deny"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("ck.box_example.*.fed.>")),
            "{:?}",
            grant.role()
        );
        assert!(jwt["sub"].get("deny").is_none());
    }
}

#[test]
fn cerebellum_can_read_raw_run_events_outside_its_existing_durables() {
    let account = grants::derive_account("box_example").unwrap();
    let cerebellum = grants::issued_grant(&account, "cerebellum", "credential", &[]).unwrap();
    let other = grants::issued_grant(&account, "other", "credential", &[]).unwrap();
    let consumers = cortexkit_bus_naming::event_consumer_specs(&account).unwrap();
    for state in ["started", "paused", "ended"] {
        let subject = format!("ck.box_example.event.broca.run.{state}.v1");
        assert!(cerebellum.subscribe_allow().contains(&subject));
        assert!(!other.subscribe_allow().contains(&subject));
        for consumer in consumers
            .iter()
            .filter(|spec| spec.consumer.durable.starts_with("m_cerebellum"))
        {
            assert!(!consumer
                .consumer
                .filter_subjects
                .iter()
                .any(|filter| subject_matches(filter, &subject)));
        }
    }
}

/// Run explicitly after a reviewed naming-table update; ordinary suites never write fixtures.
#[test]
#[ignore = "explicit fixture regeneration only"]
fn regenerate_local_permission_fixture() {
    let rendered = grants::render_fixture_document(PINNED_GOLDEN_FIXTURE).unwrap();
    let additions = golden_diff(&vendored_golden(), &rendered).unwrap();
    fs::write(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/live_permissions.txt"),
        format!("{}\n", additions.join("\n")),
    )
    .unwrap();
}

#[test]
fn liveness_bucket_has_no_stream_delete_grant() {
    let account = grants::derive_account("box_retiregrant").unwrap();
    let delete = "$JS.API.STREAM.DELETE.KV_CK_BOX_RETIREGRANT_PREFRONTAL_SESSION_LIVENESS";
    for grant in [
        grants::bus_module_grant(&account, "credential").unwrap(),
        grants::issued_grant(&account, "prefrontal", "credential", &[]).unwrap(),
        grants::issued_grant(&account, "entorhinal", "credential", &[]).unwrap(),
        grants::issued_grant(&account, "other", "credential", &[]).unwrap(),
    ] {
        assert!(
            !grant
                .publish_allow()
                .iter()
                .any(|pattern| subject_matches(pattern, delete)),
            "{:?}",
            grant.role()
        );
    }
}

#[test]
fn module_bucket_only_principal_is_in_the_validated_permission_golden() {
    let fixture = PINNED_GOLDEN_FIXTURE;
    let names = grants::derive_account(fixture.account).unwrap();
    let golden = extended_golden();
    grants::validate_document(&golden, &names).unwrap();
    let writes = "$KV.CK_BOX_GOLDENFIXTURE_ENTORHINAL_CHANGES.>";
    let watch = "$JS.API.CONSUMER.CREATE.KV_CK_BOX_GOLDENFIXTURE_PREFRONTAL_SESSION_LIVENESS";
    let allowed = golden_allows(
        &golden,
        Principal::EventConsumer("entorhinal"),
        Operation::Publish,
    );
    assert!(allowed.contains(writes));
    assert!(allowed.contains(watch));
    assert!(!allowed.contains("$KV.CK_BOX_GOLDENFIXTURE_PREFRONTAL_SESSION_LIVENESS.>"));
}

#[test]
fn module_durables_are_granted_by_explicit_owner_for_every_table_row() {
    let names = grants::derive_account("box_multidurables").unwrap();
    for module in cortexkit_bus_naming::EVENT_CONSUMERS
        .iter()
        .map(|row| row.module_id)
    {
        let grant = grants::issued_grant(&names, module, "credential", &[]).unwrap();
        for row in cortexkit_bus_naming::EVENT_CONSUMERS {
            for subject in [
                format!(
                    "$JS.API.CONSUMER.INFO.{}.{}",
                    names.streams().event,
                    row.durable
                ),
                format!(
                    "$JS.API.CONSUMER.MSG.NEXT.{}.{}",
                    names.streams().event,
                    row.durable
                ),
                format!("$JS.ACK.{}.{}.1", names.streams().event, row.durable),
            ] {
                assert_eq!(
                    grant
                        .publish_allow()
                        .iter()
                        .any(|pattern| subject_matches(pattern, &subject)),
                    row.module_id == module,
                    "{module}: {subject}"
                );
            }
        }
    }
    let astrocyte = grants::issued_grant(&names, "astrocyte", "credential", &[]).unwrap();
    for durable in [
        "m_astrocyte",
        "m_astrocyte_media_usage",
        "m_astrocyte_catalog",
        "m_astrocyte_attribution",
    ] {
        assert!(astrocyte.publish_allow().contains(&format!(
            "$JS.API.CONSUMER.MSG.NEXT.{}.{durable}",
            names.streams().event
        )));
    }
    assert!(!astrocyte.publish_allow().contains(&format!(
        "$JS.API.CONSUMER.MSG.NEXT.{}.m_astrocyte_payer",
        names.streams().event
    )));
}

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/foundation")
}

fn read_fixture(name: &str) -> String {
    let path = fixture_dir().join(name);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn vendored_golden() -> String {
    read_fixture("permission_golden.txt")
}

fn extended_golden() -> String {
    format!("{}\n{LIVE_GOLDEN}", vendored_golden())
}

fn report(outcome: &str, detail: &str) {
    eprintln!(
        "{}",
        serde_json::json!({
            "row": ROW,
            "served_by": SERVED_BY,
            "outcome": outcome,
            "detail": detail,
        })
    );
}

/// Applies the golden diff rule: the first line of each document is its generator
/// header and must name a generator; every other vendored line appears unchanged and in
/// order in the regenerated document; extra lines must be declared permissions or
/// refusal expectations. Returns the full added lines for comparison with the local golden.
fn golden_diff(vendored: &str, regenerated: &str) -> Result<Vec<String>, String> {
    let mut vendored_lines = vendored.lines();
    let mut regenerated_lines = regenerated.lines();
    let vendored_header = vendored_lines.next().ok_or("vendored golden is empty")?;
    let regenerated_header = regenerated_lines
        .next()
        .ok_or("regenerated document is empty")?;
    for header in [vendored_header, regenerated_header] {
        if !header.starts_with("# Generated by ") {
            return Err(format!("header line does not name a generator: {header:?}"));
        }
    }

    let mut added = Vec::new();
    let mut pending = vendored_lines.peekable();
    for line in regenerated_lines {
        if pending.peek() == Some(&line) {
            pending.next();
            continue;
        }
        match line.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["allow", _, _, _] | ["expect-refused", _, _, _, _] => added.push(line.to_owned()),
            _ => {
                return Err(format!(
                    "regenerated line is neither golden nor an added permission: {line:?}"
                ))
            }
        }
    }
    if let Some(missing) = pending.next() {
        return Err(format!("golden line removed or modified: {missing:?}"));
    }
    Ok(added)
}

/// NATS subject matching with whole-token wildcards: `*` matches one token, a final `>`
/// matches one or more.
fn subject_matches(pattern: &str, subject: &str) -> bool {
    let pattern = pattern.split('.').collect::<Vec<_>>();
    let subject = subject.split('.').collect::<Vec<_>>();
    for (index, token) in pattern.iter().enumerate() {
        if *token == ">" {
            return subject.len() > index;
        }
        match subject.get(index) {
            Some(value) if *token == "*" || token == value => {}
            _ => return false,
        }
    }
    pattern.len() == subject.len()
}

fn golden_allows(golden: &str, principal: Principal, operation: Operation) -> BTreeSet<String> {
    golden
        .lines()
        .filter_map(
            |line| match line.split_whitespace().collect::<Vec<_>>().as_slice() {
                ["allow", p, o, subject]
                    if *p == principal.as_str() && *o == operation.as_str() =>
                {
                    Some((*subject).to_owned())
                }
                _ => None,
            },
        )
        .collect()
}

#[test]
fn reliable_delivery_grants_are_authority_only_and_scoped_to_its_durables() {
    let account = grants::derive_account("box_deliverygrants").unwrap();
    let participant = grants::issued_grant(&account, "runner-one", "credential", &[]).unwrap();
    let authority = grants::issued_grant(&account, "prefrontal", "credential", &[]).unwrap();
    let permits = |grant: &grants::Grant, subject: &str| {
        grant
            .publish_allow()
            .iter()
            .any(|pattern| subject_matches(pattern, subject))
    };
    for suffix in [
        "inbox.head.token.ready",
        "inbox.worker.token.ready",
        "core_work.effect.token.run",
        "core_work.consult.token.run",
        "core_work.work.token.run",
        "core_work.campaign.token.run",
        "core_work.hire.token.run",
        "core_work.spec.token.run",
        "delivery.dead",
    ] {
        let subject = format!("ck.box_deliverygrants.{suffix}");
        assert!(permits(&authority, &subject), "{subject}");
        assert!(!permits(&participant, &subject), "{subject}");
    }
    for stream in ["INBOX", "CORE_WORK"] {
        for subject in [
            format!("$JS.ACK.CK_BOX_DELIVERYGRANTS_{stream}.m_prefrontal.1"),
            format!("$JS.API.CONSUMER.MSG.NEXT.CK_BOX_DELIVERYGRANTS_{stream}.m_prefrontal"),
            format!("$JS.API.CONSUMER.INFO.CK_BOX_DELIVERYGRANTS_{stream}.m_prefrontal"),
        ] {
            assert!(permits(&authority, &subject), "{subject}");
            assert!(!permits(&participant, &subject), "{subject}");
            assert!(!permits(
                &authority,
                &subject.replace("m_prefrontal", "m_other")
            ));
        }
        assert!(!permits(
            &authority,
            &format!("$JS.API.CONSUMER.CREATE.CK_BOX_DELIVERYGRANTS_{stream}")
        ));
    }
    for subject in [
        "ck.box_deliverygrants.core_work.unknown.token.run",
        "ck.box_deliverygrants.inbox.unknown.token.ready",
        "ck.foreign.inbox.head.token.ready",
        "$JS.API.CONSUMER.MSG.NEXT.CK_BOX_DELIVERYGRANTS_DELIVERY_DEAD.c_ckbus_dead",
    ] {
        assert!(!permits(&authority, subject), "{subject}");
    }
}

#[test]
fn a_participant_may_publish_only_its_own_live_hints() {
    let account = grants::derive_account("box_livefixture").unwrap();
    let grant = grants::issued_grant(&account, "runner-one", "credential", &[]).unwrap();
    let live = grant
        .publish_allow()
        .iter()
        .filter(|subject| subject.starts_with("ck.box_livefixture.live."))
        .map(String::as_str)
        .collect::<Vec<_>>();
    assert_eq!(live, ["ck.box_livefixture.live.runner-one.>"]);
    assert!(grant.publish_allow().iter().any(|pattern| {
        subject_matches(
            pattern,
            "ck.box_livefixture.live.runner-one.step.finished.v1",
        )
    }));
    for subject in [
        "ck.box_livefixture.live.runner-two.step.finished.v1",
        "ck.box_livefixture.live.basal.step.finished.v1",
        "ck.otheraccount.live.runner-one.step.finished.v1",
    ] {
        assert!(
            grant
                .publish_allow()
                .iter()
                .all(|pattern| !subject_matches(pattern, subject)),
            "foreign live publish must be refused: {subject}"
        );
    }
}

#[test]
fn routing_preferences_are_an_exact_live_hint() {
    let account = grants::derive_account("box_livefixture").unwrap();
    let hint = "ck.box_livefixture.live.striatum.preferences_changed.v1";
    for module in ["striatum", "prefrontal", "magic-context", "runner-one"] {
        let grant = grants::issued_grant(&account, module, "credential", &[]).unwrap();
        let allows = |patterns: &std::collections::BTreeSet<String>, name: &str| {
            patterns.iter().any(|p| subject_matches(p, name))
        };
        assert_eq!(allows(grant.publish_allow(), hint), module == "striatum");
        assert_eq!(
            allows(grant.subscribe_allow(), hint),
            matches!(module, "prefrontal" | "magic-context")
        );
        for other in [
            "ck.other.live.striatum.preferences_changed.v1",
            "ck.box_livefixture.live.striatum.preferences_changed.v2",
            "ck.box_livefixture.event.striatum.preferences_changed.v1",
        ] {
            assert!(!allows(grant.subscribe_allow(), other), "{module}: {other}");
        }
    }
}

#[test]
fn live_subscriptions_preserve_event_reader_boundaries() {
    let account = grants::derive_account("box_livefixture").unwrap();
    let participant = grants::issued_grant(&account, "runner-one", "credential", &[]).unwrap();
    let authority = grants::issued_grant(&account, "prefrontal", "credential", &[]).unwrap();
    let flow = grants::issued_grant(&account, "basal", "credential", &[]).unwrap();
    let routing = grants::issued_grant(&account, "striatum", "credential", &[]).unwrap();
    for (grant, allowed, refused) in [
        (
            &participant,
            vec![],
            vec![
                "ck.box_livefixture.live.runner-one.step.finished.v1",
                "ck.box_livefixture.live.*.step.finished.v1",
            ],
        ),
        (
            &authority,
            vec![
                "ck.box_livefixture.live.broca.run.v1",
                "ck.box_livefixture.live.basal.flow_instance_created.v1",
                "ck.box_livefixture.live.plexus.plugin_access_changed.v1",
            ],
            vec![
                "ck.box_livefixture.live.basal.>",
                "ck.box_livefixture.live.basal.step.finished.v1",
                "ck.box_livefixture.live.*.step.finished.v1",
                "ck.box_livefixture.live.plexus.>",
                "ck.box_livefixture.event.plexus.plugin_access_changed.v1",
            ],
        ),
        (
            &flow,
            vec![
                "ck.box_livefixture.live.runner-one.step.finished.v1",
                "ck.box_livefixture.live.*.step.finished.v1",
            ],
            vec!["ck.otheraccount.live.runner-one.step.finished.v1"],
        ),
        (
            &routing,
            vec!["ck.box_livefixture.live.insula.quota_sampled.v1"],
            vec![
                "ck.box_livefixture.live.broca.run.v1",
                "ck.box_livefixture.live.thalamus-harness.run.v1",
                "ck.box_livefixture.live.broca.step.finished.v1",
                "ck.box_livefixture.live.thalamus-harness.step.finished.v1",
                "ck.box_livefixture.live.thalamus.step.finished.v1",
                "ck.box_livefixture.live.thalamus-pi.step.finished.v1",
                "ck.box_livefixture.live.magic-context.compaction.started.v1",
                "ck.box_livefixture.live.*.step.finished.v1",
            ],
        ),
    ] {
        for subject in allowed {
            assert!(
                grant
                    .subscribe_allow()
                    .iter()
                    .any(|pattern| subject_matches(pattern, subject)),
                "authorized live subscribe must be allowed: {subject}"
            );
        }
        for subject in refused {
            assert!(
                grant
                    .subscribe_allow()
                    .iter()
                    .all(|pattern| !subject_matches(pattern, subject)),
                "unauthorized live subscribe must be refused: {subject}"
            );
        }
    }
    let durable_subject = "ck.box_livefixture.event.plexus.plugin_access_changed.v1";
    let specs = cortexkit_bus_naming::event_consumer_specs(&account).unwrap();
    let readers = specs
        .iter()
        .filter(|spec| spec.consumer.durable.starts_with("m_prefrontal"))
        .flat_map(|spec| {
            spec.consumer
                .filter_subjects
                .iter()
                .map(|filter| (spec.consumer.durable.as_str(), filter.as_str()))
        })
        .filter(|(_, filter)| subject_matches(filter, durable_subject))
        .collect::<Vec<_>>();
    assert_eq!(readers, [("m_prefrontal", durable_subject)]);
}

#[test]
fn striatum_has_no_step_live_hints_or_durable_rights() {
    let account = grants::derive_account("box_livefixture").unwrap();
    let routing = grants::issued_grant(&account, "striatum", "credential", &[]).unwrap();
    assert_eq!(
        routing.subscribe_allow(),
        &BTreeSet::from([
            "$KV.CK_BOX_LIVEFIXTURE_CENSUS.>".to_owned(),
            "_INBOX.credential.>".to_owned(),
            "ck.box_livefixture.live.broca.route_fact.v1".to_owned(),
            "ck.box_livefixture.live.colliculus.route_fact.v1".to_owned(),
            "ck.box_livefixture.live.fusiform.catalog_changed.v1".to_owned(),
            "ck.box_livefixture.live.insula.>".to_owned(),
            "ck.box_livefixture.live.plexus.route_fact.v1".to_owned(),
            "ck.box_livefixture.live.prefrontal.route_fact.v1".to_owned(),
            "ck.box_livefixture.live.thalamus-harness.route_fact.v1".to_owned(),
        ])
    );
    let permits = |subject: &str| {
        routing
            .publish_allow()
            .iter()
            .any(|pattern| subject_matches(pattern, subject))
    };
    for subject in [
        "$JS.API.CONSUMER.CREATE.CK_BOX_LIVEFIXTURE_EVENT",
        "$JS.API.CONSUMER.CREATE.CK_BOX_LIVEFIXTURE_EVENT.m_striatum",
        "$JS.API.CONSUMER.CREATE.CK_BOX_LIVEFIXTURE_EVENT.m_striatum.ck.box_livefixture.event.broca.step.finished.v1",
        "$JS.API.CONSUMER.DURABLE.CREATE.CK_BOX_LIVEFIXTURE_EVENT.m_striatum",
        "$JS.ACK.CK_BOX_LIVEFIXTURE_EVENT.m_broca.1",
        "$JS.ACK.CK_BOX_LIVEFIXTURE_EVENT.m_thalamus-harness.1",
    ] {
        assert!(!permits(subject), "routing must not be granted {subject}");
    }

    // ACK subjects name a durable, not an event subject. Routing must only be able
    // to ACK its own durable, whose filters must exclude step events.
    let readers = cortexkit_bus_naming::event_consumer_specs(&account).unwrap();
    for reader in readers {
        let ack = format!(
            "$JS.ACK.{}.{}.1",
            account.streams().event,
            reader.consumer.durable
        );
        if permits(&ack) {
            assert_eq!(reader.consumer.durable, "m_striatum");
            for step in ["broca", "thalamus-harness", "thalamus"] {
                let subject = format!("ck.box_livefixture.event.{step}.step.finished.v1");
                assert!(
                    reader
                        .consumer
                        .filter_subjects
                        .iter()
                        .all(|filter| !subject_matches(filter, &subject)),
                    "routing must not be able to ACK step events: {subject}"
                );
            }
        }
    }
    assert!(permits("$JS.ACK.CK_BOX_LIVEFIXTURE_EVENT.m_striatum.1"));
}

#[test]
fn naming_032_permission_document_has_no_thalamus_pi_rows() {
    let document = grants::render_fixture_document(PINNED_GOLDEN_FIXTURE).unwrap();
    for line in document.lines() {
        assert!(
            !line.contains("thalamus-pi"),
            "removed runner permission row: {line}"
        );
    }
}

#[test]
fn grant_generation_matches_vendored_golden_under_the_diff_rule() {
    let operator_dir = data_home::operator_module_dir();
    let operator_before = data_home::fingerprint(operator_dir.as_deref());

    let regenerated = grants::render_fixture_document(PINNED_GOLDEN_FIXTURE)
        .expect("the pinned golden literals must generate");
    let vendored = vendored_golden();
    assert_eq!(
        regenerated.lines().next(),
        Some(grants::GENERATOR_HEADER),
        "the regenerated document must carry the ck-bus generator header"
    );
    assert_ne!(
        regenerated.lines().next(),
        vendored.lines().next(),
        "the header line is the one line that names a different generator"
    );
    let added = golden_diff(&vendored, &regenerated)
        .unwrap_or_else(|error| panic!("golden diff rule violated: {error}"));
    assert_eq!(
        added,
        LIVE_GOLDEN.lines().collect::<Vec<_>>(),
        "every added permission and refusal must be pinned in the local live golden"
    );

    assert_eq!(
        data_home::fingerprint(operator_dir.as_deref()),
        operator_before,
        "the row must write nothing under the operator's real data home"
    );
    report(
        "passed",
        "upstream golden preserved; live additions equal the local permission golden",
    );
}

#[test]
fn grant_generation_emits_each_role_set_from_the_pinned_literals() {
    let fixture = PINNED_GOLDEN_FIXTURE;
    let golden = extended_golden();
    let account = grants::derive_account(fixture.account).expect("pinned account derives");
    let participant = grants::participant_grant(
        &account,
        fixture.module_id,
        fixture.module_id,
        &[fixture.bound_room],
    )
    .expect("participant grant");
    let delivery = grants::delivery_authority_grant(
        &account,
        fixture.delivery_authority_module,
        fixture.delivery_authority_module,
        &[fixture.bound_room],
    )
    .expect("delivery-authority grant");
    let bus = grants::bus_module_grant(&account, fixture.module_id).expect("bus-module grant");
    let system = grants::system_account_grant(&account, fixture.system_credential)
        .expect("system-account grant");
    let flow_engine = grants::flow_engine_grant(
        &account,
        fixture.flow_engine_module,
        fixture.flow_engine_module,
    )
    .expect("flow-engine grant");
    let basal = grants::issued_grant(
        &account,
        fixture.flow_engine_module,
        fixture.flow_engine_module,
        &[],
    )
    .expect("basal's issued flow-engine grant");
    let astrocyte = grants::issued_grant(&account, "astrocyte", "astrocyte", &[])
        .expect("astrocyte's issued participant grant");
    let broca = grants::issued_grant(&account, "broca", "broca", &[])
        .expect("broca's issued participant grant");
    let magic_context = grants::issued_grant(&account, "magic-context", "magic-context", &[])
        .expect("magic-context's issued participant grant");
    let routing = grants::issued_grant(&account, "striatum", "striatum", &[])
        .expect("striatum's issued participant grant");
    let thalamus_harness =
        grants::issued_grant(&account, "thalamus-harness", "thalamus-harness", &[])
            .expect("thalamus-harness's issued participant grant");
    let cerebellum = grants::issued_grant(&account, "cerebellum", "cerebellum", &[])
        .expect("cerebellum's issued participant grant");
    let aft = grants::issued_grant(&account, "aft", "aft", &[]).unwrap();
    let plexus = grants::issued_grant(&account, "plexus", "plexus", &[]).unwrap();
    let colliculus = grants::issued_grant(&account, "colliculus", "colliculus", &[]).unwrap();
    let wernicke = grants::issued_grant(&account, "wernicke", "wernicke", &[]).unwrap();
    let entorhinal = grants::issued_grant(&account, "entorhinal", "entorhinal", &[]).unwrap();
    let occipital = grants::issued_grant(&account, "occipital", "occipital", &[]).unwrap();
    let cingulate = grants::issued_grant(&account, "cingulate", "cingulate", &[]).unwrap();
    let claustrum = grants::issued_grant(&account, "claustrum", "claustrum", &[]).unwrap();
    let by_role = [
        (Principal::Participant, &participant),
        (Principal::DeliveryAuthority, &delivery),
        (Principal::Bus, &bus),
        (Principal::System, &system),
        (Principal::FlowEngine, &flow_engine),
        (Principal::EventConsumer("astrocyte"), &astrocyte),
        (Principal::EventConsumer("basal"), &basal),
        (Principal::EventConsumer("broca"), &broca),
        (Principal::EventConsumer("magic-context"), &magic_context),
        (Principal::EventConsumer("striatum"), &routing),
        (
            Principal::EventConsumer("thalamus-harness"),
            &thalamus_harness,
        ),
        (Principal::EventConsumer("cerebellum"), &cerebellum),
        (Principal::EventConsumer("aft"), &aft),
        (Principal::EventConsumer("plexus"), &plexus),
        (Principal::EventConsumer("colliculus"), &colliculus),
        (Principal::EventConsumer("wernicke"), &wernicke),
        (Principal::EventConsumer("entorhinal"), &entorhinal),
        (Principal::EventConsumer("occipital"), &occipital),
        (Principal::EventConsumer("cingulate"), &cingulate),
        (Principal::EventConsumer("claustrum"), &claustrum),
    ];

    for (principal, grant) in by_role {
        assert_eq!(
            grant.publish_allow(),
            &golden_allows(&golden, principal, Operation::Publish),
            "{:?} publish set must equal the golden's {} publish lines",
            grant.role(),
            principal.as_str()
        );
        assert_eq!(
            grant.subscribe_allow(),
            &golden_allows(&golden, principal, Operation::Subscribe),
            "{:?} subscribe set must equal the golden's {} subscribe lines",
            grant.role(),
            principal.as_str()
        );

        let claim = grant.jwt_permissions();
        let claim = claim.as_object().expect("permissions claim is an object");
        assert_eq!(
            claim.keys().collect::<Vec<_>>(),
            ["pub", "sub"],
            "the JWT permissions carry only pub and sub"
        );
        for (direction, subjects) in [
            ("pub", grant.publish_allow()),
            ("sub", grant.subscribe_allow()),
        ] {
            let lists = claim[direction]
                .as_object()
                .expect("direction is an object");
            if direction == "pub" {
                let mut denies = BTreeSet::from(["ck.box_goldenfixture.*.fed.>".to_owned()]);
                if matches!(
                    grant.role(),
                    grants::GrantRole::Participant | grants::GrantRole::FlowEngine
                ) {
                    let reader = "m_prefrontal";
                    for stream in ["CK_BOX_GOLDENFIXTURE_PEER", "CK_BOX_GOLDENFIXTURE_WAKE"] {
                        denies.extend([
                            format!("$JS.API.CONSUMER.INFO.{stream}.{reader}"),
                            format!("$JS.API.CONSUMER.MSG.NEXT.{stream}.{reader}"),
                            format!("$JS.ACK.{stream}.{reader}.>"),
                        ]);
                    }
                }
                assert_eq!(lists.keys().collect::<Vec<_>>(), ["allow", "deny"]);
                assert_eq!(lists["deny"], serde_json::json!(denies));
            } else {
                assert_eq!(lists.keys().collect::<Vec<_>>(), ["allow"]);
            }
            let allow = lists["allow"]
                .as_array()
                .expect("allow is a list")
                .iter()
                .map(|value| value.as_str().expect("subject string").to_owned())
                .collect::<BTreeSet<_>>();
            assert_eq!(
                &allow,
                subjects,
                "{:?} {direction} allow list",
                grant.role()
            );
        }
    }

    // Every refusal the golden expects must be outside the generated allow set of its
    // principal, so the grants cannot pass a refused act the live-server arm checks.
    let mut expectations = 0;
    for line in golden.lines() {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        let ["expect-refused", principal, operation, subject, reason] = fields.as_slice() else {
            continue;
        };
        expectations += 1;
        let (_, grant) = by_role
            .iter()
            .find(|(candidate, _)| candidate.as_str() == *principal)
            .expect("known principal");
        let allowed = if *operation == "publish" {
            grant.publish_allow()
        } else {
            grant.subscribe_allow()
        };
        let covering = allowed
            .iter()
            .filter(|pattern| subject_matches(pattern, subject))
            .collect::<Vec<_>>();
        assert!(
            covering.is_empty(),
            "{principal} {operation} {subject} is expected refused ({reason}) but the generated grant allows it via {covering:?}"
        );
    }
    assert!(
        expectations > 0,
        "the vendored golden must carry expect-refused lines"
    );
    report(
        "passed",
        "participant, delivery-authority, bus-module, system-account and flow-engine sets equal the golden's lines",
    );
}

#[test]
fn control_partial_token_wildcard_is_refused_by_the_generator() {
    let account = grants::derive_account(PINNED_GOLDEN_FIXTURE.account).expect("account");
    let bus = grants::bus_module_grant(&account, PINNED_GOLDEN_FIXTURE.module_id).expect("bus");
    let mut entries = bus.allow_entries();
    let partial = format!("$JS.API.STREAM.INFO.CK_{}_*", account.account_upper());
    entries.push(AllowEntry {
        principal: Principal::Bus,
        operation: Operation::Publish,
        subject: partial.clone(),
    });
    let refusal = grants::Grant::from_entries(GrantRole::BusModule, &account, entries)
        .expect_err("a partial-token CK_{ACCT}_* wildcard must be refused");
    assert!(
        refusal.to_string().contains("whole subject token"),
        "the refusal must name the whole-token rule: {refusal}"
    );
}

#[test]
fn control_deny_entry_is_refused_by_the_document_validator() {
    let account = grants::derive_account(PINNED_GOLDEN_FIXTURE.account).expect("account");
    let document = grants::render_fixture_document(PINNED_GOLDEN_FIXTURE).expect("document");
    grants::validate_document(&document, &account).expect("the generated document validates");
    let with_deny = format!(
        "{document}deny participant publish {}\n",
        account.sentinel_ping()
    );
    let refusal =
        grants::validate_document(&with_deny, &account).expect_err("a deny entry must be refused");
    assert!(
        refusal.to_string().contains("deny entries are forbidden"),
        "the refusal must name the deny rule: {refusal}"
    );
}

#[test]
fn control_out_of_lexicon_account_is_refused_at_derivation() {
    let mut fixture = PINNED_GOLDEN_FIXTURE;
    fixture.account = "box_a-b";
    let refusal = grants::render_fixture_document(fixture)
        .expect_err("an out-of-lexicon account must not emit a document");
    let GrantRefusal::Generator(GrantError::Naming(naming)) = &refusal else {
        panic!("the refusal must come from account derivation, got {refusal:?}");
    };
    assert_eq!(
        naming.token(),
        "box_a-b",
        "the refusal names the offending token"
    );
    assert!(refusal.to_string().contains("box_a-b"));
    grants::derive_account("box_a_b").expect("the in-lexicon neighbour is accepted");
}

#[test]
fn vendored_foundation_and_golden_match_their_source_record() {
    let source = read_fixture("SOURCE");
    let field = |name: &str| {
        source
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{name}: ")))
            .unwrap_or_else(|| panic!("SOURCE must record {name}"))
            .to_owned()
    };
    assert_eq!(
        field("source_commit"),
        "b9e827c69d98fb0c1241925961ebb5184752a25a"
    );
    // Keep the baseline for local NATS account permissions fixed and record additions separately.
    assert_eq!(
        field("golden_commit"),
        "30b83ace432a4e3700de7026d4e5cdc392bec3de"
    );
    assert_eq!(field("golden_crate_version"), "cortexkit-bus-naming 0.5.14");
    assert_eq!(
        field("hub_golden_commit"),
        "260ca168caea30dab40578c5e002dce05ab8092c"
    );
    assert_eq!(
        field("hub_golden_crate_version"),
        "cortexkit-bus-naming 0.5.33"
    );
    for (file, digest_field) in [
        ("nats-message-plane-foundation.md", "source_sha256"),
        ("permission_golden.txt", "golden_sha256"),
        ("hub.json", "hub_golden_sha256"),
    ] {
        let bytes = fs::read(fixture_dir().join(file)).expect("vendored file");
        let digest = Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(
            digest,
            field(digest_field),
            "{file} must match its SOURCE digest"
        );
    }
    assert!(
        read_fixture("nats-message-plane-foundation.md")
            .contains("## Amendment 2026-09-23: per-spawn credential custody"),
        "the vendored foundation must carry the credential-custody amendment"
    );
}

/// First cells of a markdown table whose header row starts with `header`.
fn table_first_cells(text: &str, header: &str) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    let mut lines = text.lines().skip_while(|line| !line.starts_with(header));
    lines.next();
    for line in lines {
        if !line.starts_with('|') {
            break;
        }
        let cells = line.split('|').map(str::trim).collect::<Vec<_>>();
        if cells.len() < 3 || cells[1].starts_with("---") {
            continue;
        }
        rows.push((cells[1].to_owned(), cells[2..].join("|")));
    }
    rows
}

#[test]
fn disposition_mapping_covers_every_foundation_row() {
    let foundation = read_fixture("nats-message-plane-foundation.md");
    let mapping = read_fixture("DISPOSITION-MAPPING.md");
    let spec_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/ck-bus.md");
    let spec = fs::read_to_string(&spec_path).expect("read the ck-bus spec");
    let ladder_rows = table_first_cells(&spec, "| Ladder row |")
        .into_iter()
        .map(|(name, _)| name)
        .collect::<BTreeSet<_>>();
    assert!(
        ladder_rows.contains(ROW),
        "the spec's ladder must name this row"
    );

    let foundation_rows = table_first_cells(&foundation, "| Arm | External item |");
    assert_eq!(
        foundation_rows.len(),
        9,
        "the foundation disposition table has A1 to A9"
    );
    let mapped = table_first_cells(&mapping, "| Foundation row |");
    let acts = table_first_cells(&mapping, "| F-PROV act |");
    assert_eq!(
        acts.len(),
        5,
        "the mapping must dispose of all five F-PROV acts"
    );

    let claims_a_row = |cell: &str| {
        cell.split('`')
            .skip(1)
            .step_by(2)
            .any(|name| ladder_rows.contains(name))
    };
    for (arm, _) in &foundation_rows {
        let (_, cell) = mapped
            .iter()
            .find(|(name, _)| name == arm)
            .unwrap_or_else(|| panic!("foundation row {arm:?} is not mapped"));
        assert!(
            cell.contains("Named exclusion") || claims_a_row(cell),
            "foundation row {arm:?} must map to a ladder row or a named exclusion: {cell}"
        );
    }
    assert_eq!(
        mapped.len(),
        foundation_rows.len(),
        "the mapping has no invented rows"
    );
    for (act, cell) in &acts {
        assert!(
            claims_a_row(cell),
            "F-PROV act {act:?} must map to a ladder row: {cell}"
        );
    }
}

#[test]
fn wired_grant_seam_generates_own_user_grants_for_the_given_account_and_key() {
    use runtime::{GrantGeneration, OwnUser};
    let fixture = PINNED_GOLDEN_FIXTURE;
    let account = grants::derive_account(fixture.account).expect("pinned account derives");
    let golden = extended_golden();
    let bus = grants::GrantSeam
        .own_user_grant(OwnUser::BusModule, &account, fixture.module_id)
        .expect("the wired seam generates the bus-module grant");
    assert_eq!(
        bus.publish,
        golden_allows(&golden, Principal::Bus, Operation::Publish)
    );
    assert_eq!(
        bus.subscribe,
        golden_allows(&golden, Principal::Bus, Operation::Subscribe)
    );
    let system = grants::GrantSeam
        .own_user_grant(OwnUser::SystemAccount, &account, fixture.system_credential)
        .expect("the wired seam generates the system-account grant");
    assert_eq!(
        system.publish,
        golden_allows(&golden, Principal::System, Operation::Publish)
    );
    assert_eq!(
        system.subscribe,
        golden_allows(&golden, Principal::System, Operation::Subscribe)
    );
    // The user key names the inbox, so a different key yields a different grant: the
    // seam really takes it as an argument.
    let other = grants::GrantSeam
        .own_user_grant(OwnUser::SystemAccount, &account, "cksysother")
        .expect("another system user key");
    assert!(other.subscribe.contains("_INBOX.cksysother.>"));
    assert_ne!(other, system);
    // A key outside the credential lexicon is refused by name, never issued.
    let refused = grants::GrantSeam
        .own_user_grant(OwnUser::BusModule, &account, "bad.key")
        .expect_err("a dotted user key must be refused");
    assert!(
        matches!(refused, runtime::GrantSeamError::Refused(_)),
        "{refused:?}"
    );
}
