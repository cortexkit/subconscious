use super::*;
use cortexkit_release_index::{current_target, ReleaseIndex};
use serde_json::{json, Value};

fn digest(name: &str) -> String {
    use sha2::Digest as _;
    format!("{:x}", sha2::Sha256::digest(name))
}

fn part(version: &str, lowest: &str, target: &str, program: &str, file: &str) -> Value {
    json!({
        "release": format!("part-v{version}"), "version": version, "min_version": lowest,
        "assets": {target: {program: {
            "url": "https://example.invalid/program.zip",
            "sha256": "11".repeat(32),
            "executable_sha256": digest(file),
        }}},
    })
}

fn list(made: u64, components: Value) -> ReleaseIndex {
    serde_json::from_value(json!({
        "schema": 1, "channel": "alpha", "generated_at_ms": made, "components": components,
    }))
    .unwrap()
}

/// The lists after the releases 1.1.0 and 1.2.0 of the service.
fn lists() -> KeptLists {
    let here = current_target().unwrap();
    let service = |version: &str| part(version, "1.0.0", here, PROGRAM, version);
    KeptLists::default()
        .with(list(100, json!({ COMPONENT: service("1.1.0") })))
        .with(list(200, json!({ COMPONENT: service("1.2.0") })))
}

fn admits(lists: &KeptLists, file: &str) -> std::result::Result<String, &'static str> {
    judge(lists, 0, &digest(file), "1.1.0", false).map(|version| version.to_string())
}

#[test]
fn only_a_newer_release_replaces_the_running_service() {
    assert_eq!(admits(&lists(), "1.2.0"), Ok("1.2.0".into()));
    assert_eq!(admits(&lists(), "1.1.0"), Err(refusals::NOT_NEWER));
    assert_eq!(
        admits(&lists(), "something else"),
        Err(refusals::NOT_LISTED)
    );
    let older = |comes_back| judge(&lists(), 0, &digest("1.1.0"), "1.2.0", comes_back);
    assert_eq!(older(false), Err(refusals::NOT_NEWER));
    assert_eq!(older(true).unwrap().to_string(), "1.1.0");
    let running = "not a version";
    assert_eq!(
        judge(&lists(), 0, &digest("1.2.0"), running, false),
        Err(refusals::NOT_NEWER)
    );
}

#[test]
fn a_withdrawn_release_is_refused_also_when_it_comes_back() {
    let here = current_target().unwrap();
    let lists = lists().with(list(
        300,
        json!({ COMPONENT: part("1.3.0", "1.3.0", here, PROGRAM, "1.3.0") }),
    ));
    assert_eq!(admits(&lists, "1.2.0"), Err(refusals::WITHDRAWN));
    assert_eq!(
        judge(&lists, 0, &digest("1.1.0"), "1.2.0", true),
        Err(refusals::WITHDRAWN)
    );
    assert_eq!(admits(&lists, "1.3.0"), Ok("1.3.0".into()));
}

#[test]
fn a_program_of_another_part_name_or_system_is_not_the_service() {
    let here = current_target().unwrap();
    let elsewhere = if here == "linux-x64" {
        "darwin-arm64"
    } else {
        "linux-x64"
    };
    for (component, target, program) in [
        (COMPONENT, here, "ck-bus"),
        (COMPONENT, elsewhere, PROGRAM),
        ("widget", here, PROGRAM),
    ] {
        let entry = part("1.2.0", "1.0.0", target, program, "file");
        let lists = KeptLists::default().with(list(200, json!({ component: entry })));
        assert_eq!(
            admits(&lists, "file"),
            Err(refusals::NOT_LISTED),
            "{component} {target} {program}"
        );
    }
}

/// Deleting the newest list can't bring an older one back while the service
/// remembers a newer date.
#[test]
fn lists_older_than_the_newest_one_seen_admit_nothing() {
    let judge = |seen| judge(&lists(), seen, &digest("1.2.0"), "1.1.0", false).map(|_| ());
    assert_eq!(judge(200), Ok(()));
    assert_eq!(judge(201), Err(refusals::NO_CURRENT_LIST));
    assert_eq!(
        admits(&KeptLists::default(), "1.2.0"),
        Err(refusals::NO_CURRENT_LIST)
    );
}
