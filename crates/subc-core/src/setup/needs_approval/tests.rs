use super::*;
use crate::setup::components::upgrade_roster;

fn refused(code: &str) -> StoppedReason {
    StoppedReason::new(code, "The service says why.")
}

fn target(label: &str) -> UpgradeTarget {
    upgrade_roster(Component::ALL)
        .into_iter()
        .find(|target| target.label() == label)
        .unwrap()
}

/// CortexKit's own programs, with updates for `labels`.
fn observed(components: &[Component], labels: &[&str]) -> UpgradeObserved {
    let mut observed = UpgradeObserved::for_roster(upgrade_roster(components.iter().copied()));
    for label in labels {
        observed.targets.insert(
            (*label).into(),
            UpgradeState::UpdateAvailable {
                from: "1.0.0".into(),
                to: "2.0.0".into(),
                reason: None,
            },
        );
    }
    observed.supervised_modules = ["aft", "magic-context", "ckbus", "nats-server", "nats-hub"]
        .map(str::to_owned)
        .into();
    observed.installed_core_version = Some("1.0.0".into());
    observed.available_core_version = Some("2.0.0".into());
    observed
}

fn sentence(group: &Group, module: &'static str, code: &str, when: When) -> String {
    group.named(&(module, refused(code)), when, true).sentence
}

#[test]
fn a_person_reads_which_module_stays_why_and_what_to_do() {
    let observed = observed(&[Component::Mc], &["ck-mc"]);
    let groups = groups(&plan_upgrade(&observed), &observed);
    let [group] = groups.as_slice() else {
        panic!("{groups:?}")
    };
    assert_eq!(
        sentence(group, "magic-context", codes::NEEDS_APPROVAL, When::Done),
        "Context and Memory Manager wasn't updated. Settings protection is on, and the new file isn't a CortexKit release this computer can check. Approve it in Alfonso on the module's Settings page, then update again."
    );
    assert_eq!(
        sentence(group, "magic-context", codes::WITHDRAWN_VERSION, When::Review),
        "Context and Memory Manager won't be updated. CortexKit withdrew the new version. Update again when there is a newer one."
    );
    // A reason this version doesn't know comes with its own sentence.
    assert_eq!(
        sentence(group, "magic-context", "later_code", When::Done),
        "Context and Memory Manager wasn't updated. The service says why."
    );
}

#[test]
fn upgrade_without_alfonso_tells_which_release_to_try_next() {
    let observed = observed(&[Component::Mc], &["ck-mc"]);
    let plan = plan_upgrade(&observed);
    for (code, expected) in [
        (codes::NEEDS_APPROVAL, "Settings protection is on, and the new file isn't a CortexKit release this computer can check. Run ck upgrade again later."),
        (codes::OLDER_VERSION, "Settings protection is on, and the new version is older than a version this computer already had. Run ck upgrade to install a newer version."),
    ] {
        let parts = review_refusals(&plan, &observed, vec![("magic-context".into(), refused(code))], false);
        assert_eq!(parts[0].sentence, format!("Context and Memory Manager won't be updated. {expected}"));
    }
}

/// The message bus server can't follow later without another update of the
/// service, so a refusal of it holds back all of CortexKit's own programs, and
/// the modules that need the new service.
#[test]
fn the_service_and_its_message_bus_server_pass_together_or_not_at_all() {
    let core = [
        "ck-subc",
        "ck-nats-engine",
        "ck-nats-server",
        "ck-bus",
        "ck",
    ];
    let mut observed = observed(
        &[Component::Core, Component::Mc, Component::Aft],
        &[&core[..], &["ck-mc", "ck-aft"]].concat(),
    );
    observed.requires_core.insert(Component::Mc, "2.0.0".into());
    let plan = plan_upgrade(&observed);
    assert!(plan.is_authorized(), "{plan:?}");
    let groups = groups(&plan, &observed);
    let service = groups.iter().find(|group| group.service).unwrap();
    assert_eq!(service.modules, ["nats-server", "nats-hub"]);
    assert_eq!(service.targets, core.map(target).into());
    let asked: Vec<_> = service.programs().map(UpgradeTarget::label).collect();
    assert_eq!(asked, ["ck-nats-engine", "ck-nats-server"]);

    let reason = refusal(
        service,
        &[("nats-hub".into(), refused(codes::NEEDS_APPROVAL))],
        &observed.supervised_modules,
    )
    .unwrap();
    let left = |label| service.left_out(target(label), &reason, When::Done);
    for label in core {
        assert!(left(label).unwrap().sentence.starts_with(
            "CortexKit itself wasn't updated, because its Message Bus Hub would no longer start."
        ));
    }
    assert_eq!(
        left("ck-mc").unwrap().sentence,
        "Context and Memory Manager wasn't updated, because it needs the new version of CortexKit itself."
    );
    assert_eq!(left("ck-aft"), None);
}

#[test]
fn a_service_without_a_new_message_bus_server_waits_for_nothing() {
    let observed = observed(&[Component::Core], &["ck-subc", "ck-bus"]);
    let groups = groups(&plan_upgrade(&observed), &observed);
    let modules: Vec<_> = groups.iter().map(|group| group.modules.clone()).collect();
    assert_eq!(modules, [vec!["ckbus"]]);
}

#[test]
fn a_module_that_the_service_doesnt_run_isnt_held_back() {
    let refusal = refused(codes::SETTINGS_NOT_APPROVED);
    let running = BTreeSet::from(["aft".to_owned()]);
    assert!(counts(&refusal, "aft", &running));
    assert!(!counts(&refusal, "insula", &running));
    assert!(counts(&refused(codes::NEEDS_APPROVAL), "insula", &running));
}

#[test]
fn upgrade_review_names_known_refusals_but_not_a_locally_missing_release_list() {
    let observed = observed(&[Component::Aft, Component::Mc], &["ck-aft", "ck-mc"]);
    let plan = plan_upgrade(&observed);
    let preview = |refusals| review_refusals(&plan, &observed, refusals, true);
    let unavailable = ("aft".into(), refused(codes::RELEASE_LIST_MISSING));
    assert!(preview(vec![unavailable.clone()]).is_empty());

    for (code, sentence) in [
        (codes::WITHDRAWN_VERSION, "Context and Memory Manager won't be updated. CortexKit withdrew the new version. Update again when there is a newer one."),
        (codes::NEEDS_APPROVAL, "Context and Memory Manager won't be updated. Settings protection is on, and the new file isn't a CortexKit release this computer can check. Approve it in Alfonso on the module's Settings page, then update again."),
    ] {
        let rows = preview(vec![unavailable.clone(), ("magic-context".into(), refused(code))]);
        let [part] = rows.as_slice() else { panic!("{rows:?}") };
        assert_eq!(part.module_id, "magic-context");
        assert_eq!(part.sentence, sentence);
    }
}
