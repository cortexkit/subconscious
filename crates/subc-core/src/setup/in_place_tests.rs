use std::collections::VecDeque;

use subc_control::upgrade_in_place::{UPGRADE_RELEASE_REFUSED, UPGRADE_TARGET_INCOMPATIBLE};

use super::*;

/// A service that gives these answers in turn.
#[derive(Default)]
struct Script {
    prepares: VecDeque<Result<(), Refused>>,
    commits: VecDeque<HandOver>,
    looks: VecDeque<HandOver>,
    said: Vec<&'static str>,
}

impl InPlaceService for Script {
    fn running(&mut self) -> Option<RunningService> {
        unreachable!("the hand-over doesn't decide whether it is possible")
    }
    fn prepare(&mut self, _: &str) -> Result<(), Refused> {
        self.said.push("prepare");
        self.prepares.pop_front().expect("one more prepare")
    }
    fn commit(&mut self) -> HandOver {
        self.said.push("commit");
        self.commits.pop_front().expect("one more commit")
    }
    fn look_again(&mut self) -> HandOver {
        self.said.push("look");
        self.looks.pop_front().expect("one more look")
    }
}

fn refused(code: &str) -> Refused {
    Refused {
        code: code.into(),
        reason: None,
    }
}

fn run(
    prepares: impl Into<VecDeque<Result<(), Refused>>>,
    commits: impl Into<VecDeque<HandOver>>,
    looks: impl Into<VecDeque<HandOver>>,
    down: bool,
) -> (Ended, Vec<&'static str>) {
    run_within(evidence(), prepares, commits, looks, down)
}

fn run_within(
    evidence: Duration,
    prepares: impl Into<VecDeque<Result<(), Refused>>>,
    commits: impl Into<VecDeque<HandOver>>,
    looks: impl Into<VecDeque<HandOver>>,
    down: bool,
) -> (Ended, Vec<&'static str>) {
    let mut script = Script {
        prepares: prepares.into(),
        commits: commits.into(),
        looks: looks.into(),
        said: Vec::new(),
    };
    let Asked::Approved(approved) = prepare(&mut script, "00") else {
        panic!("not approved");
    };
    let ended = hand_over_within(&mut script, approved, evidence, || down);
    (ended, script.said)
}

#[test]
fn a_busy_service_is_asked_again_before_and_after_the_program_is_placed() {
    let busy = || refused(UPGRADE_BUSY);
    let (ended, said) = run(
        [Err(busy()), Ok(()), Err(busy()), Ok(())],
        [HandOver::StillOld(busy()), HandOver::Replaced],
        [],
        false,
    );
    assert_eq!(ended, Ended::Done);
    assert_eq!(
        said,
        ["prepare", "prepare", "commit", "prepare", "prepare", "commit"]
    );
}

/// Each of these ends in one restart, and the service isn't asked again.
#[test]
fn a_final_refusal_leads_to_a_restart_once() {
    for code in [
        UPGRADE_TARGET_INCOMPATIBLE,
        "upgrade_failed",
        "upgrade_executable_mismatch",
    ] {
        let (ended, said) = run([Ok(())], [HandOver::StillOld(refused(code))], [], false);
        assert_eq!(ended, Ended::Restart, "{code}");
        assert_eq!(said, ["prepare", "commit"], "{code}");
    }
    let (ended, said) = run([Ok(())], [HandOver::ModuleHeld], [], false);
    assert_eq!(ended, Ended::Restart);
    assert_eq!(said, ["prepare", "commit"]);

    let mut script = Script {
        prepares: [Err(refused(UPGRADE_RELEASE_REFUSED))].into(),
        ..Default::default()
    };
    assert!(matches!(prepare(&mut script, "00"), Asked::NotPossible));
    assert_eq!(script.said, ["prepare"]);
}

/// Restarting the service instead would go around the person's answer.
#[test]
fn no_yes_from_the_person_never_leads_to_a_restart() {
    for code in [
        OPERATOR_DECLINED,
        OPERATOR_PRESENCE_UNAVAILABLE,
        "control_request_timed_out",
    ] {
        let mut script = Script {
            prepares: [Err(refused(code))].into(),
            ..Default::default()
        };
        assert!(
            matches!(prepare(&mut script, "00"), Asked::NotConfirmed),
            "{code}"
        );
    }
    let (ended, _) = run(
        [Ok(()), Err(refused(OPERATOR_DECLINED))],
        [HandOver::StillOld(refused(UPGRADE_NOT_PREPARED))],
        [],
        false,
    );
    assert_eq!(ended, Ended::NotConfirmed);
}

#[test]
fn an_unknown_outcome_waits_for_evidence_and_starts_nothing_meanwhile() {
    let (ended, said) = run(
        [Ok(())],
        [HandOver::Unknown],
        [HandOver::Unknown, HandOver::Replaced],
        false,
    );
    assert_eq!(ended, Ended::Done);
    assert_eq!(said, ["prepare", "commit", "look", "look"]);
    // Only a service that is gone may be started.
    let (ended, said) = run([Ok(())], [HandOver::Unknown], [], true);
    assert_eq!(ended, Ended::Restart);
    assert_eq!(said, ["prepare", "commit"]);
    // No evidence in time isn't one that the service is gone.
    let (ended, _) = run_within(Duration::ZERO, [Ok(())], [HandOver::Unknown], [], false);
    assert_eq!(ended, Ended::Unknown);
}

#[test]
fn only_a_newer_release_or_the_program_before_can_take_over_at_the_startup_path() {
    let running = RunningService {
        executable: "/kit/bin/ck-subc".into(),
        core_version: "1.4.0".into(),
        executable_sha256: "11".into(),
        takes_releases: true,
        replaced_sha256: Some("22".into()),
    };
    let candidate = |sha256, newer, destination: &'static str| Candidate {
        sha256,
        newer,
        destination: Path::new(destination),
    };
    let place = "/kit/bin/ck-subc";
    let fits = |running: &RunningService, candidate: Candidate<'_>| {
        why_not(Some(running), &candidate).is_none()
    };
    assert!(fits(&running, candidate("33", Some("1.4.1"), place)));
    assert!(fits(&running, candidate("22", None, place)));
    assert!(!fits(&running, candidate("33", None, place)));
    for version in ["1.4.0", "1.3.9", "1.4.0+later", "unknown"] {
        assert!(!fits(&running, candidate("33", Some(version), place)));
    }
    // An app bundle replaces the program, which then lies somewhere else.
    let elsewhere = "/kit/CortexKit.app/Contents/MacOS/ck-subc";
    assert!(!fits(&running, candidate("33", Some("1.4.1"), elsewhere)));
    let older = RunningService {
        takes_releases: false,
        ..running
    };
    assert!(!fits(&older, candidate("33", Some("1.4.1"), place)));
    assert!(why_not(None, &candidate("33", Some("1.4.1"), place)).is_some());
}
