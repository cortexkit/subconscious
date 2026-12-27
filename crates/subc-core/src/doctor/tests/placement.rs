//! Running modules whose program the daemon doesn't recognise.

use super::*;
use cortexkit_release_index::kept;
use subc_control::{CatalogEntry, CatalogOrigin, CatalogState};

const ID: &str = "module.not_recognized";

/// Usage Limits, running and healthy, with a program the daemon doesn't know.
struct Case {
    row: SupervisorEntry,
    entry: CatalogEntry,
    stamped: bool,
}

/// The service of `host` has loaded a list of CortexKit's releases.
fn keep_a_list(host: &Fixture) {
    let root = host.data.join("release-index");
    let list = kept::stage_generation(&root, b"{}", "signature").unwrap();
    let current = kept::current_path(&root);
    #[cfg(unix)]
    std::os::unix::fs::symlink(list, current).unwrap();
    #[cfg(windows)]
    fs::write(current, list.to_str().unwrap()).unwrap();
}

impl Case {
    fn new() -> Self {
        let mut row = module("insula", "running");
        row.last_probe_ms = Some(42);
        let mut entry = CatalogEntry::new("insula", vec![], vec![])
            .with_ready(true)
            .with_nonce_verified(true);
        entry.state = Some(CatalogState::Running);
        entry.hosts_third_party_code = Some(false);
        entry.first_party = Some(false);
        entry.origin = Some(CatalogOrigin::Other);
        Self {
            row,
            entry,
            stamped: false,
        }
    }

    fn recognized(origin: CatalogOrigin) -> Self {
        let mut case = Self::new();
        case.entry.origin = Some(origin);
        case.entry.first_party = Some(true);
        case
    }

    fn host(self, name: &str) -> Fixture {
        let host = self.host_without_a_list(name);
        keep_a_list(&host);
        host
    }

    fn host_without_a_list(self, name: &str) -> Fixture {
        let mut host = Fixture::new(name);
        host.set_daemon(FakeDaemon {
            modules: vec![self.row],
            catalog_rows: vec![self.entry],
            stamped: self.stamped,
            ..FakeDaemon::default()
        });
        host
    }

    fn assert_silent(self) {
        let result = execute(self.host("doctor-placement-silent"));
        assert!(!ids(&result).contains(&ID), "{:?}", ids(&result));
    }
}

#[test]
fn doctor_placement_recognized_release_is_silent() {
    Case::recognized(CatalogOrigin::Release).assert_silent();
}

#[test]
fn doctor_placement_recognized_development_build_is_silent() {
    let case = Case::recognized(CatalogOrigin::Development);
    let host = case.host("doctor-placement-development");
    fs::create_dir_all(host.data.join("run/dev-origin")).unwrap();
    assert!(!ids(&execute(host)).contains(&ID));
}

/// A reader decodes an origin it doesn't know as `other`, but the mark still
/// says that the daemon recognised the program.
#[test]
fn doctor_placement_marked_module_with_a_newer_origin_is_silent() {
    Case::recognized(serde_json::from_value(json!("later-origin")).unwrap()).assert_silent();
}

#[test]
fn doctor_placement_module_that_is_not_ready_is_silent() {
    let mut warming = Case::new();
    warming.entry.ready = false;
    warming.assert_silent();
}

#[test]
fn doctor_placement_module_before_its_first_health_check_is_silent() {
    let mut unprobed = Case::new();
    unprobed.row.last_probe_ms = None;
    unprobed.assert_silent();
}

#[test]
fn doctor_placement_starting_module_is_silent() {
    let mut starting = Case::new();
    starting.row.state = "starting".into();
    starting.entry.state = Some(CatalogState::Restarting);
    starting.assert_silent();
}

#[test]
fn doctor_placement_module_of_a_paired_computer_is_silent() {
    let mut case = Case::new();
    case.entry.module_id = "fed:peer:insula".into();
    let host = case.host("doctor-placement-federated");
    // A developer computer reports modules that setup doesn't install, so only
    // the missing supervisor row keeps this one out.
    fs::create_dir_all(host.data.join("run/dev-origin")).unwrap();
    assert!(!ids(&execute(host)).contains(&ID));
}

#[test]
fn doctor_placement_older_daemon_without_origins_is_silent() {
    let mut case = Case::new();
    case.entry.origin = None;
    case.entry.first_party = None;
    case.assert_silent();
}

#[test]
fn doctor_placement_stamped_daemon_is_silent() {
    let mut case = Case::new();
    case.stamped = true;
    case.assert_silent();
}

#[test]
fn doctor_placement_module_without_a_hosting_declaration_is_silent() {
    for declared in [None, Some(true)] {
        let mut case = Case::new();
        case.entry.hosts_third_party_code = declared;
        case.assert_silent();
    }
}

#[test]
fn doctor_placement_with_a_connection_override_is_silent() {
    let result = run_with(
        Arc::new(Case::new().host("doctor-placement-override")),
        DoctorOptions {
            connection_override: Some("other-daemon.json".into()),
            ..DoctorOptions::default()
        },
        Arc::new(FakeLogs::default()),
        &fixture_limits(),
    );
    assert!(result.document.daemon_answered);
    assert!(!ids(&result).contains(&ID));
}

/// Setup can't put back a module it never installed, so an ordinary computer
/// has nothing true to say about it.
#[test]
fn doctor_placement_module_of_someone_else_is_silent_on_an_ordinary_computer() {
    let mut case = Case::new();
    case.row.module_id = "private-tool".into();
    case.entry.module_id = "private-tool".into();
    case.assert_silent();
}

#[test]
fn doctor_placement_ordinary_computer_names_setup() {
    let result = execute(Case::new().host("doctor-placement-ordinary"));
    let row = finding(&result, ID);
    assert_eq!(
        row.summary,
        "Usage Limits isn't running the version that CortexKit installed. Some of its functions may be refused. Run ck setup insula to install it again."
    );
    assert_eq!(row.severity, Severity::Warning);
    assert_eq!(row.owner, "insula");
    assert_eq!(result.exit_code, 0, "a warning never fails the doctor");
    assert_eq!(ids(&result).into_iter().filter(|id| *id == ID).count(), 1);
}

/// Right after an update from a version that kept no list of CortexKit's releases,
/// the service knows no program until it has loaded its first list.
#[test]
fn doctor_placement_before_the_first_release_list_is_silent() {
    let host = Case::new().host_without_a_list("doctor-placement-no-list");
    fs::create_dir_all(host.data.join("release-index")).unwrap();
    assert!(!ids(&execute(host)).contains(&ID));
}

/// The JSON document carries the hashes in `evidence`, never in the sentence.
#[test]
fn doctor_placement_developer_computer_names_the_record_script_in_json() {
    let mut case = Case::new();
    case.entry = case
        .entry
        .with_module_version(Some("0.31.0".into()))
        .with_display_name(Some("Usage Limits".into()));
    let mut host = case.host("doctor-placement-developer");
    let program = host.data.join("swapped-program");
    fs::write(&program, b"abc").unwrap();
    host.programs.insert("insula".into(), program.clone());
    let records = host.data.join("run/dev-origin");
    fs::create_dir_all(&records).unwrap();
    fs::write(
        records.join("insula.json"),
        json!({
            "schema": 1,
            "module_id": "insula",
            "program_sha256": "a".repeat(64),
            "published_commit": "b".repeat(40),
        })
        .to_string(),
    )
    .unwrap();

    let document = serde_json::to_value(&execute(host).document).unwrap();
    let rows = document["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["id"] == ID)
        .collect::<Vec<_>>();
    assert_eq!(
        rows,
        [&json!({
            "id": ID,
            "layer": "module",
            "severity": "warning",
            "owner": "insula",
            "summary": "Usage Limits runs a build without a matching placement record. Write one with scripts/fleet/write-dev-origin-record.sh before the next start.",
            "causes": [{
                "module": "ck",
                "code": "module_unrecognized",
                "group": "update",
                "values": {"module": {"id": "insula"}},
            }],
            "evidence": {
                "remedy": null,
                "module_version": "0.31.0",
                "program": program.to_string_lossy(),
                // The published SHA-256 test value for "abc".
                "program_sha256": "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
                "recorded_sha256": "a".repeat(64),
            },
        })]
    );
    assert_eq!(document["ok"], true);
}

/// The folder alone marks a developer computer, also for a module that never
/// had a record.
#[test]
fn doctor_placement_developer_computer_without_a_record_for_the_module() {
    let host = Case::new().host("doctor-placement-no-record");
    fs::create_dir_all(host.data.join("run/dev-origin")).unwrap();
    let result = execute(host);
    let row = finding(&result, ID);
    assert!(
        row.summary.contains("without a matching placement record"),
        "{}",
        row.summary
    );
    assert!(row.evidence["recorded_sha256"].is_null());
    assert!(row.evidence["program_sha256"].is_null());
}

#[test]
fn doctor_placement_gives_one_finding_for_each_module() {
    let mut host = Fixture::new("doctor-placement-several");
    keep_a_list(&host);
    let mut modules = Vec::new();
    let mut catalog_rows = Vec::new();
    for id in ["insula", "broca"] {
        let mut case = Case::new();
        case.row.module_id = id.into();
        case.entry.module_id = id.into();
        modules.push(case.row);
        catalog_rows.push(case.entry);
    }
    host.set_daemon(FakeDaemon {
        modules,
        catalog_rows,
        ..FakeDaemon::default()
    });
    let result = execute(host);
    let owners = result
        .document
        .findings
        .iter()
        .filter(|row| row.id == ID)
        .map(|row| row.owner.as_str())
        .collect::<Vec<_>>();
    assert_eq!(owners, ["broca", "insula"]);
}
