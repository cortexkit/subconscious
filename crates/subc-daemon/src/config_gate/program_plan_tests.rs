//! `config.plan_program`, and the program rows of a plan's view.

use super::*;
use crate::config_gate::InputKey;
use subc_control::config::{
    ConfigProgram, ConfigProgramOrigin, ConfigSignerState, ConfigStatus as Status,
};

/// A computer with the module `a`, which has a second program file and a
/// settings file, and the module `b`.
struct Two {
    computer: Computer,
    helper: PathBuf,
    other: PathBuf,
}

impl Two {
    fn new(computer: Computer) -> Self {
        let root = &computer.rig.path;
        let two = Self {
            helper: root.join("helper"),
            other: root.join("other"),
            computer,
        };
        two.write(&two.helper, "helper");
        two.write(&two.other, "other");
        two.settings(2);
        let module = |program: PathBuf, files: &[&PathBuf]| json!({"program": program, "registration_channel": true, "program_files": files});
        std::fs::write(
            two.computer.rig.path.join("subc.jsonc"),
            json!({"version": 1, "modules": {
                "a": module(two.computer.rig.path.join(BINARY), &[&two.helper]),
                "b": module(two.other.clone(), &[]),
            }})
            .to_string(),
        )
        .unwrap();
        two
    }

    fn write(&self, file: &std::path::Path, release: &str) {
        std::fs::write(file, self.computer.program(release)).unwrap();
    }

    fn settings(&self, limit: u64) {
        let settings = json!({"limit": limit});
        std::fs::write(
            &self.computer.rig.declaration.user_file,
            settings.to_string(),
        )
        .unwrap();
    }

    /// A service with approval on and everything approved as it is now.
    fn stamped(&self, name: &str) -> RuntimeOwner {
        let owner = self.computer.rig.owner(name);
        self.computer.rig.declare(&owner, 10);
        self.computer.rig.stamp(&owner);
        owner
    }
}

fn plan(owner: &RuntimeOwner, module: &str) -> Result<ConfigPlanView> {
    let mut prepared = owner.prepare_program_plan(module)?;
    prepared.describe_programs(&BTreeMap::new());
    owner.finish_plan(prepared, daemon_review)
}

fn begin(owner: &RuntimeOwner, view: &ConfigPlanView) -> Result<u64> {
    owner
        .desktop_view_delivered(ConnectionId::new(7), view)
        .unwrap();
    let challenge = owner.begin_approval(&view.digest, &Rig::facts())?;
    assert!(
        matches!(challenge, ApprovalChallenge::Desktop { .. }),
        "a person has to confirm it"
    );
    Ok(challenge.attempt())
}

fn finish(owner: &RuntimeOwner, attempt: u64) -> Result<u64> {
    owner.finish_approval(
        attempt,
        &Rig::facts(),
        ApprovalReply::Presence(crate::config_gate::PresenceDecision::InteractiveApproval),
        2,
    )
}

/// The keys whose approved content differs, without the kind of input.
fn changed(
    before: &crate::config_store::StoreBody,
    after: &crate::config_store::StoreBody,
) -> Vec<InputKey> {
    let read =
        |body: &crate::config_store::StoreBody| GateSnapshot::from_store(&body.approved).unwrap();
    let (before, after) = (read(before), read(after));
    before.changed_keys(&after).into_iter().cloned().collect()
}

fn program_key(module: &str, path: &std::path::Path) -> InputKey {
    InputKey::Program {
        module: module.into(),
        path: path.to_string_lossy().into_owned(),
    }
}

fn waiting(status: &Status) -> Vec<&str> {
    status
        .waiting_programs
        .iter()
        .map(|waiting| waiting.module_id.as_str())
        .collect()
}

#[test]
fn a_program_plan_approves_the_files_of_one_module_and_nothing_that_waits_beside_them() {
    let two = Two::new(computer!(
        a_program_plan_approves_the_files_of_one_module_and_nothing_that_waits_beside_them
    ));
    let owner = two.stamped("alone");
    two.computer.install("self-built");
    two.write(&two.other, "self-built");
    two.settings(5);
    owner.follow_program_files().unwrap();
    let status = owner.status().unwrap();
    assert_eq!(status.pending_proposals, 3, "{:?}", waiting(&status));
    let before = body(&owner);

    let view = plan(&owner, "a").unwrap();
    assert!(view.plan.changeset.fields.is_empty());
    assert!(view.plan.changeset.policy_changes.is_empty());
    assert_eq!(
        view.plan
            .changeset
            .launch_manifests
            .keys()
            .collect::<Vec<_>>(),
        ["a"]
    );
    assert!(view.settings_file_change.is_none());
    // Older readers offer only declining when they don't know a member there.
    for member in view.plan.changeset.apply_plan.as_object().unwrap().keys() {
        assert!(subc_config::plan_member(member).is_some(), "{member}");
    }
    // Pages that show changed settings don't take this plan for one of them.
    assert_eq!(owner.lock().unwrap().gate.pending_file_plan("a"), None);

    let attempt = begin(&owner, &view).unwrap();
    // A settings file may change while the person reads, and waits then, too.
    two.settings(6);
    finish(&owner, attempt).unwrap();

    let after = body(&owner);
    let program = two.computer.rig.path.join(BINARY);
    assert_eq!(changed(&before, &after), [program_key("a", &program)]);
    assert!(after.settings_wait_for_approval());
    two.computer.start(&owner).unwrap();
    let status = owner.status().unwrap();
    assert_eq!(waiting(&status), ["b"]);
    assert_eq!(status.pending_proposals, 2);
    // The approval of everything still shows the settings with the new value.
    let rest = owner
        .finish_plan(owner.prepare(PlanKind::Change).unwrap(), daemon_review)
        .unwrap();
    let rest = &rest.plan.changeset;
    assert!(rest.launch_manifests.contains_key("b"));
    assert!(rest
        .policy_changes
        .iter()
        .any(|change| change["kind"] == "layer_file" && change["module_id"] == "a"));
}

#[test]
fn a_program_file_that_changes_after_the_plan_isnt_approved() {
    let two = Two::new(computer!(
        a_program_file_that_changes_after_the_plan_isnt_approved
    ));
    let owner = two.stamped("changed-later");
    let approved = body(&owner).last_generation;
    two.computer.install("self-built");
    let view = plan(&owner, "a").unwrap();
    two.computer.install("something else");
    assert_eq!(begin(&owner, &view).unwrap_err().code, "plan_stale");

    // Also while the person is asked, and for the module's other file.
    let view = plan(&owner, "a").unwrap();
    let attempt = begin(&owner, &view).unwrap();
    two.write(&two.helper, "something else");
    assert_eq!(finish(&owner, attempt).unwrap_err().code, "plan_stale");
    assert_eq!(body(&owner).last_generation, approved);

    // Files of another module don't matter.
    let view = plan(&owner, "a").unwrap();
    let attempt = begin(&owner, &view).unwrap();
    two.write(&two.other, "something else");
    finish(&owner, attempt).unwrap();
}

#[test]
fn a_program_plan_has_every_changed_file_of_the_module_and_no_unchanged_one() {
    let two = Two::new(computer!(
        a_program_plan_has_every_changed_file_of_the_module_and_no_unchanged_one
    ));
    let owner = two.stamped("every-file");
    let program = two.computer.rig.path.join(BINARY);
    let paths = |view: &ConfigPlanView| -> Vec<String> {
        view.program_changes
            .iter()
            .map(|change| change.path.clone())
            .collect()
    };
    two.write(&two.helper, "new helper");
    let one = plan(&owner, "a").unwrap();
    assert_eq!(paths(&one), [two.helper.to_string_lossy()]);
    two.computer.install("self-built");
    let both = plan(&owner, "a").unwrap();
    assert_eq!(
        paths(&both),
        [two.helper.to_string_lossy(), program.to_string_lossy()]
    );
    let sha256 =
        |release: &str| format!("{:x}", sha2::Sha256::digest(two.computer.program(release)));
    let helper = &both.program_changes[0];
    assert_eq!(helper.old.as_ref().unwrap().sha256, sha256("helper"));
    let new = helper.new.as_ref().unwrap();
    assert_eq!(new.sha256, sha256("new helper"));
    assert_eq!(new.bytes, two.computer.program("new helper").len() as u64);
    // The stored view is the same, and the plan itself knows nothing of it.
    let stored = owner.plan_get(&both.digest).unwrap();
    assert_eq!(stored, both);
    assert_eq!(both.plan.digest().unwrap(), both.digest);

    let attempt = begin(&owner, &both).unwrap();
    finish(&owner, attempt).unwrap();
    assert_eq!(
        plan(&owner, "a").unwrap_err().code,
        "nothing_to_approve",
        "both files were approved"
    );
}

#[test]
fn a_program_plan_is_refused_when_there_is_nothing_to_approve() {
    let two = Two::new(computer!(
        a_program_plan_is_refused_when_there_is_nothing_to_approve
    ));
    two.computer.keep(10, "1.0.0");
    two.computer.install("1.0.0");
    let owner = two.computer.rig.owner("nothing");
    two.computer.rig.declare(&owner, 10);
    let refused = |module: &str, code: &str| {
        let error = plan(&owner, module).unwrap_err();
        assert_eq!(error.code, code, "{error}");
        for word in ["stamp", "generation", "digest", "snapshot"] {
            assert!(!error.detail.contains(word), "{error}");
        }
    };
    refused("a", "not_stamped");
    two.computer.rig.stamp(&owner);
    refused("nobody", "unknown_module");
    refused(
        crate::config_gate::daemon_settings::DAEMON_SETTINGS_MODULE,
        "unknown_module",
    );
    refused("a", "nothing_to_approve");
    // Only the settings changed.
    two.settings(5);
    refused("a", "nothing_to_approve");
    // This release starts without a question.
    two.computer.keep(20, "1.1.0");
    two.computer.install("1.1.0");
    refused("a", "nothing_to_approve");
    // An older one is asked about, and is still a release.
    two.computer.start(&owner).unwrap();
    two.computer.install("1.0.0");
    owner
        .lock()
        .unwrap()
        .store
        .forget_replaced_programs_for_test("a");
    let view = plan(&owner, "a").unwrap();
    let new = view.program_changes[0].new.as_ref().unwrap();
    assert_eq!(new.origin, ConfigProgramOrigin::Release);
    assert_eq!(new.version.as_deref(), Some("1.0.0"));

    std::fs::remove_file(two.computer.rig.path.join(BINARY)).unwrap();
    let error = plan(&owner, "a").unwrap_err();
    assert!(error.detail.starts_with("CortexKit can't read"), "{error}");
}

/// Taking back a program plan is no way to put settings files back.
#[test]
fn a_program_plan_cant_be_used_to_restore_settings_files() {
    let two = Two::new(computer!(
        a_program_plan_cant_be_used_to_restore_settings_files
    ));
    let owner = Arc::new(two.stamped("no-revert"));
    two.computer.install("self-built");
    two.settings(5);
    let view = plan(&owner, "a").unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let error = runtime
        .block_on(owner.revert_capture_plan(view.digest))
        .unwrap_err();
    assert_eq!(error.code, "revert_not_capture");
    let settings = std::fs::read_to_string(&two.computer.rig.declaration.user_file).unwrap();
    assert!(settings.contains('5'));
}

/// Every file that turning approval on approves has a row. The page counts
/// the releases and names the others.
#[test]
fn turning_approval_on_names_every_program_with_its_origin() {
    let two = Two::new(computer!(
        turning_approval_on_names_every_program_with_its_origin
    ));
    let computer = &two.computer;
    computer.install("1.2.0");
    let mut listed = computer.entry(json!("1.2.0"), "1.2.0");
    // The list names the file `other` with a checksum that it doesn't have.
    let programs = &mut listed["assets"][current_target().unwrap()];
    programs["other"] = programs[BINARY].clone();
    computer.keep_components(10, json!({"widget": listed}));
    #[cfg(unix)]
    {
        // A program that tells when it is started.
        use std::os::unix::fs::PermissionsExt;
        let script = format!("#!/bin/sh\ntouch {}/started\n", computer.rig.path.display());
        std::fs::write(&two.helper, script).unwrap();
        std::fs::set_permissions(&two.helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    place_development_record("b", &computer.program("other"));

    let owner = computer.rig.owner("rows");
    computer.rig.declare(&owner, 10);
    // The service asks macOS about signatures from inside its runtime.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _inside = runtime.enter();
    let mut prepared = owner.prepare(PlanKind::Stamp).unwrap();
    let names = BTreeMap::from([("a".to_owned(), "Module A".to_owned())]);
    assert_eq!(
        prepared.program_modules(),
        BTreeSet::from(["a".into(), "b".into()])
    );
    prepared.describe_programs(&names);
    let view = owner.finish_plan(prepared, daemon_review).unwrap();
    let rows: BTreeMap<&str, &ConfigProgram> = view
        .programs
        .iter()
        .map(|row| {
            let file = std::path::Path::new(&row.path).file_name().unwrap();
            (file.to_str().unwrap(), row)
        })
        .collect();
    assert_eq!(rows.len(), 3);
    let release = rows[BINARY];
    assert_eq!(release.origin, ConfigProgramOrigin::Release);
    assert_eq!(release.version.as_deref(), Some("1.2.0"));
    assert_eq!(
        (release.module_id.as_str(), &*release.name),
        ("a", "Module A")
    );
    let helper = rows["helper"];
    assert_eq!(helper.origin, ConfigProgramOrigin::Other);
    assert_eq!(helper.version, None);
    let placed = rows["other"];
    let expected = if cfg!(feature = "dev-placement") {
        ConfigProgramOrigin::Development
    } else {
        ConfigProgramOrigin::Other
    };
    assert_eq!(placed.origin, expected);
    assert_eq!(placed.version, None);
    assert_eq!(placed.name, "b", "without a name, its id");
    // On a Mac the test program has a signature, and the bytes that tell its
    // releases apart come after it, so it doesn't fit. The script has none.
    let states = [BINARY, "helper", "other"].map(|file| rows[file].signer.state);
    let expected = if cfg!(target_os = "macos") {
        [
            ConfigSignerState::Invalid,
            ConfigSignerState::Unsigned,
            ConfigSignerState::Invalid,
        ]
    } else {
        [ConfigSignerState::NotChecked; 3]
    };
    assert_eq!(states, expected);
    assert!(
        !computer.rig.path.join("started").exists(),
        "a program was started before anybody approved it"
    );
    assert_eq!(view.plan.digest().unwrap(), view.digest);
    assert!(!serde_json::to_string(&view.plan)
        .unwrap()
        .contains("Module A"));
    // Other plans have no rows.
    let mut prepared = {
        computer.rig.stamp(&owner);
        owner.prepare(PlanKind::Unstamp).unwrap()
    };
    prepared.describe_programs(&names);
    let view = owner.finish_plan(prepared, daemon_review).unwrap();
    assert!(view.programs.is_empty() && view.program_changes.is_empty());
}

fn place_development_record(module: &str, program: &[u8]) {
    let folder = crate::daemon_config::default_data_home().join("cortexkit/run/dev-origin");
    std::fs::create_dir_all(&folder).unwrap();
    let record = json!({"schema": 1, "module_id": module, "published_commit": "a".repeat(40),
        "program_sha256": format!("{:x}", sha2::Sha256::digest(program))});
    std::fs::write(folder.join(format!("{module}.json")), record.to_string()).unwrap();
}

/// macOS itself tells who signed an installed file.
#[cfg(target_os = "macos")]
#[test]
fn a_mac_names_the_signer_of_a_file_that_fits_its_signature() {
    let two = Two::new(computer!(
        a_mac_names_the_signer_of_a_file_that_fits_its_signature
    ));
    std::fs::copy("/bin/ls", &two.other).unwrap();
    let mut spoiled = std::fs::read("/bin/ls").unwrap();
    // A word of the program's own text, so the signature covers it. The first
    // one is in the part for Intel Macs, which other Macs don't run.
    let word = b"usage: ls";
    let place = spoiled
        .windows(word.len())
        .position(|bytes| bytes == word)
        .unwrap();
    spoiled[place] ^= 0xff;
    std::fs::write(&two.helper, spoiled).unwrap();
    let owner = two.computer.rig.owner("signers");
    two.computer.rig.declare(&owner, 10);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _inside = runtime.enter();
    let mut prepared = owner.prepare(PlanKind::Stamp).unwrap();
    prepared.describe_programs(&BTreeMap::new());
    let view = owner.finish_plan(prepared, daemon_review).unwrap();
    let signer = |file: &str| {
        let row = view.programs.iter().find(|row| row.path.ends_with(file));
        row.unwrap().signer.clone()
    };
    let signed = signer("/other");
    assert_eq!(signed.state, ConfigSignerState::Signed);
    assert!(signed.name.unwrap().contains("Software Signing"));
    assert_eq!(signed.team, None);
    assert_eq!(signer("/helper").state, ConfigSignerState::Invalid);
    assert_eq!(signer("/program").state, ConfigSignerState::Unsigned);
}

#[test]
fn status_says_since_when_approval_is_on_or_off_also_after_a_restart() {
    let two = Two::new(computer!(
        status_says_since_when_approval_is_on_or_off_also_after_a_restart
    ));
    let rig = &two.computer.rig;
    let approval = |owner: &RuntimeOwner| {
        let status = owner.status().unwrap();
        // The apps and the `ck` command read the polled status.
        assert_eq!(owner.polled_status().unwrap().approval, status.approval);
        serde_json::to_value(status.approval).unwrap()
    };
    let unknown = |on: bool| json!({"on": on, "since_ms": null, "channel": null});
    let owner = rig.owner("since");
    rig.declare(&owner, 10);
    assert_eq!(approval(&owner), unknown(false));
    rig.stamp(&owner);
    let on = json!({"on": true, "since_ms": 1, "channel": "attested_desktop"});
    assert_eq!(approval(&owner), on);
    drop(owner);
    let owner = rig.owner("since-restarted");
    rig.declare(&owner, 10);
    assert_eq!(approval(&owner), on);

    let view = owner
        .finish_plan(owner.prepare(PlanKind::Unstamp).unwrap(), daemon_review)
        .unwrap();
    let attempt = begin(&owner, &view).unwrap();
    let generation = finish(&owner, attempt).unwrap();
    owner.complete_authority_exit_for_test(generation).unwrap();
    let off = json!({"on": false, "since_ms": 2, "channel": "attested_desktop"});
    assert_eq!(approval(&owner), off);
    drop(owner);
    let owner = rig.owner("since-off-restarted");
    rig.declare(&owner, 10);
    assert_eq!(approval(&owner), off);

    // An older service that writes the store drops the member it doesn't know.
    rig.stamp(&owner);
    drop(owner);
    let store = rig.path.join("store").join(crate::config_store::STORE_FILE);
    let mut written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
    let body = written["body"].as_object_mut().unwrap();
    assert!(body.remove("approval_switch").is_some());
    std::fs::write(&store, serde_json::to_vec(&written).unwrap()).unwrap();
    let owner = rig.owner("since-unknown");
    assert_eq!(approval(&owner), unknown(true));

    // Nobody can say it while the approved settings can't be read.
    drop(owner);
    std::fs::write(&store, b"tampered").unwrap();
    let owner = rig.owner("since-unreadable");
    assert_eq!(approval(&owner), serde_json::Value::Null);
}
