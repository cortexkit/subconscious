//! A program that `ck` puts into the module's own app, or takes out of it
//! again, counts as the program at the same path. Nothing else does.
//!
//! Only macOS has such apps. The rules are the same code on Linux, so these
//! tests run there, too.

use super::*;
use crate::config_gate::{refused_after_restore, refused_by_list};
use crate::program_place::tests::put_into_app;
use std::path::Path;
use subc_control::config::{ConfigNewProgram, ConfigProgramCheck};

/// A computer whose module `a` is started by `bin/program`, beside the folder
/// with the release lists, as on a real one.
struct Installation {
    computer: Computer,
    data: PathBuf,
}

const APP: &str = "Module A";

impl Installation {
    fn new(computer: Computer) -> Self {
        let data = computer.lists.parent().unwrap().to_owned();
        std::fs::create_dir_all(data.join("bin")).unwrap();
        let installation = Self { computer, data };
        installation.start_by(&installation.program());
        installation
    }

    /// The path in `bin/`.
    fn program(&self) -> PathBuf {
        self.data.join("bin").join(BINARY)
    }

    /// The program inside the module's app.
    fn in_app(&self) -> PathBuf {
        let app = self.data.join("apps/a").join(format!("{APP}.app"));
        app.join("Contents/MacOS").join(BINARY)
    }

    fn start_by(&self, program: &Path) {
        let path = self.computer.rig.path.join("subc.jsonc");
        let mut config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        config["modules"]["a"]["program"] = json!(program);
        std::fs::write(&path, config.to_string()).unwrap();
    }

    /// Put a file at `path` in one step, as `ck` does. A link there is
    /// replaced, never written through.
    fn write(&self, path: &Path, release: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let staged = self.data.join("staged");
        std::fs::write(&staged, self.computer.program(release)).unwrap();
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(staged, path).unwrap();
    }

    fn install_plain(&self, release: &str) {
        self.write(&self.program(), release);
        let _ = std::fs::remove_dir_all(self.data.join("apps/a"));
    }

    fn install_app(&self, release: &str) {
        self.install_plain(release);
        assert_eq!(put_into_app(&self.data, "a", APP, BINARY), self.in_app());
    }

    fn link(&self, target: impl AsRef<Path>) {
        let _ = std::fs::remove_file(self.program());
        std::os::unix::fs::symlink(target, self.program()).unwrap();
    }

    fn stamped(&self, name: &str) -> RuntimeOwner {
        let owner = self.computer.rig.owner(name);
        self.computer.rig.declare(&owner, 10);
        self.computer.rig.stamp(&owner);
        owner
    }
}

/// The path of the approved program, with links resolved.
fn approved_path(owner: &RuntimeOwner) -> PathBuf {
    let approved = GateSnapshot::from_store(&body(owner).approved).unwrap();
    let programs = approved.programs("a");
    let (_, program) = programs.iter().next().unwrap();
    program.program_member("path").unwrap().into()
}

#[test]
fn a_release_that_moves_into_its_app_and_out_again_starts_without_a_question() {
    let at = Installation::new(computer!(
        a_release_that_moves_into_its_app_and_out_again_starts_without_a_question
    ));
    let computer = &at.computer;
    let old = computer.keep(10, "1.0.0");
    at.install_plain("1.0.0");
    let owner = at.stamped("app-moves");
    computer.start(&owner).unwrap();

    computer.keep(20, "1.1.0");
    at.install_app("1.1.0");
    let status = owner.polled_status().unwrap();
    assert!(status.waiting_programs.is_empty());
    assert_eq!(status.pending_proposals, 0);
    computer.start(&owner).unwrap();
    assert_eq!(approved_path(&owner), at.in_app().canonicalize().unwrap());
    let after = body(&owner);
    assert_eq!(
        after.generations[&after.last_generation].approval_id,
        "CortexKit release: widget 1.1.0"
    );

    // The undo works also when no list names the old version any more.
    std::fs::remove_dir_all(old).unwrap();
    at.install_plain("1.0.0");
    computer.start(&owner).unwrap();
    assert_eq!(approved_path(&owner), at.program().canonicalize().unwrap());

    // The same update again, the next one of the app, and its undo.
    at.install_app("1.1.0");
    computer.start(&owner).unwrap();
    computer.keep(30, "1.2.0");
    for release in ["1.2.0", "1.1.0"] {
        at.install_app(release);
        computer.start(&owner).unwrap();
    }

    // It is the approved program now, also without any list and after a restart.
    std::fs::remove_dir_all(&computer.lists).unwrap();
    drop(owner);
    let owner = computer.rig.owner("app-moves-restarted");
    computer.start(&owner).unwrap();
}

#[test]
fn a_program_that_moves_anywhere_else_needs_an_approval() {
    let at = Installation::new(computer!(
        a_program_that_moves_anywhere_else_needs_an_approval
    ));
    let computer = &at.computer;
    computer.keep(10, "1.0.0");
    computer.keep(20, "1.1.0");
    at.install_plain("1.0.0");
    let owner = at.stamped("app-elsewhere");
    let refused = |case: &str| {
        println!("{case}");
        computer.refused(
            &owner,
            codes::NEEDS_APPROVAL,
            "Approve it with ck config approve-program a.",
        );
        assert_eq!(body(&owner).last_generation, 1, "{case}");
    };

    // Each of these is a genuine release with the program's own name.
    let another = "apps/b/Module A.app/Contents/MacOS/program";
    at.write(&at.data.join(another), "1.1.0");
    at.link(Path::new("..").join(another));
    refused("the app of another module");

    let elsewhere = at.data.join("elsewhere").join(BINARY);
    at.write(&elsewhere, "1.1.0");
    at.link(&elsewhere);
    refused("a file elsewhere");

    let beside = "apps/a/Module A.app/Contents/Helpers/program";
    at.write(&at.data.join(beside), "1.1.0");
    at.link(Path::new("..").join(beside));
    refused("another folder of the app");

    at.write(&at.in_app(), "1.1.0");
    std::os::unix::fs::symlink("apps/a", at.data.join("way")).unwrap();
    at.link("../way/Module A.app/Contents/MacOS/program");
    assert_eq!(
        at.program().canonicalize().unwrap(),
        at.in_app().canonicalize().unwrap()
    );
    refused("a link in the middle of the way to the right app");

    std::fs::remove_dir_all(at.data.join("apps/a")).unwrap();
    std::os::unix::fs::symlink("b", at.data.join("apps/a")).unwrap();
    at.link("../apps/a/Module A.app/Contents/MacOS/program");
    refused("the module's folder is a link");
    std::fs::remove_file(at.data.join("apps/a")).unwrap();

    // The right place, and a file that no list names.
    at.install_app("self-built");
    refused("not a release");

    // The right place at last.
    at.install_app("1.1.0");
    computer.start(&owner).unwrap();
}

/// What the store remembers against old versions counts for an app as well.
#[test]
fn an_older_release_in_an_app_is_refused() {
    let at = Installation::new(computer!(an_older_release_in_an_app_is_refused));
    let computer = &at.computer;
    computer.keep(10, "1.0.0");
    computer.keep(20, "1.1.0");
    at.install_plain("1.1.0");
    let owner = at.stamped("app-older");
    at.install_app("1.0.0");
    computer.refused(&owner, codes::OLDER_VERSION, "already had version 1.1.0");
}

/// A development record lets a build start where it was approved. It moves no
/// program into an app.
#[cfg(feature = "dev-placement")]
#[test]
fn a_placed_build_may_not_move_into_an_app() {
    let at = Installation::new(computer!(a_placed_build_may_not_move_into_an_app));
    let computer = &at.computer;
    computer.keep(10, "1.0.0");
    at.install_plain("1.0.0");
    let owner = at.stamped("app-placed");
    let records = at.data.join("run/dev-origin");
    std::fs::create_dir_all(&records).unwrap();
    let sha256 = format!("{:x}", sha2::Sha256::digest(computer.program("self-built")));
    std::fs::write(
        records.join("a.json"),
        json!({"schema": 1, "module_id": "a", "program_sha256": sha256,
            "published_commit": "a".repeat(40)})
        .to_string(),
    )
    .unwrap();
    at.install_app("self-built");
    computer.refused(&owner, codes::NEEDS_APPROVAL, "isn't a CortexKit release");
    at.install_plain("self-built");
    computer.start(&owner).unwrap();
}

/// The page that asks a person names the program as it always did, also when
/// the approved file or the new one lies in an app.
#[test]
fn a_plan_names_a_program_in_an_app_by_its_path_in_bin() {
    let at = Installation::new(computer!(
        a_plan_names_a_program_in_an_app_by_its_path_in_bin
    ));
    let owner = {
        at.install_plain("1.0.0");
        at.stamped("app-plan")
    };
    let known = at.program().canonicalize().unwrap();
    let known = known.to_str().unwrap();
    let plan = || {
        let mut prepared = owner.prepare_program_plan("a").unwrap();
        prepared.describe_programs(&BTreeMap::from([("a".into(), APP.to_owned())]));
        owner.finish_plan(prepared, daemon_review).unwrap()
    };
    for install in [Installation::install_app, Installation::install_plain] {
        let release = format!("self-built {}", body(&owner).last_generation);
        install(&at, &release);
        let view = plan();
        let [change] = &view.program_changes[..] else {
            panic!("{view:?}")
        };
        assert_eq!(change.path, at.program().to_str().unwrap());
        for row in [&change.old, &change.new] {
            let row = row.as_ref().unwrap();
            assert_eq!((&*row.path, &*row.name), (known, APP));
        }
        assert_eq!(
            change.new.as_ref().unwrap().sha256,
            format!("{:x}", sha2::Sha256::digest(at.computer.program(&release)))
        );
        let words = serde_json::to_string(&view.program_changes).unwrap();
        assert!(!words.contains("Contents"), "{words}");

        owner
            .desktop_view_delivered(ConnectionId::new(7), &view)
            .unwrap();
        let challenge = owner.begin_approval(&view.digest, &Rig::facts()).unwrap();
        owner
            .finish_approval(
                challenge.attempt(),
                &Rig::facts(),
                ApprovalReply::Presence(crate::config_gate::PresenceDecision::InteractiveApproval),
                2,
            )
            .unwrap();
        at.computer.start(&owner).unwrap();
        assert_eq!(approved_path(&owner), at.program().canonicalize().unwrap());
        assert_eq!(
            owner.prepare_program_plan("a").err().unwrap().code,
            "nothing_to_approve"
        );
    }
    // A link to anywhere else is still named as the place that it leads to.
    let elsewhere = at.data.join("elsewhere").join(BINARY);
    at.write(&elsewhere, "self-built");
    at.link(&elsewhere);
    let view = plan();
    let new = view.program_changes[0].new.as_ref().unwrap();
    assert_eq!(Path::new(&new.path), elsewhere.canonicalize().unwrap());
}

/// `ck` asks before it installs anything, so neither the app nor the link is
/// there yet. The answer is the one that the start gives.
#[test]
fn a_new_app_and_its_undo_get_the_answer_that_their_start_gives() {
    let at = Installation::new(computer!(
        a_new_app_and_its_undo_get_the_answer_that_their_start_gives
    ));
    let computer = &at.computer;
    computer.keep(10, "1.0.0");
    computer.keep(20, "1.1.0");
    at.install_plain("1.0.0");
    let owner = at.stamped("app-ask");
    computer.start(&owner).unwrap();
    let ask = |file: &Path| {
        let (stamped, mut verdicts) = owner
            .program_check(vec![ConfigProgramCheck {
                module_id: "a".into(),
                programs: vec![ConfigNewProgram::new(
                    at.program().to_string_lossy(),
                    file.to_string_lossy(),
                )],
            }])
            .unwrap();
        assert!(stamped);
        verdicts.remove(0).stopped.map(|reason| reason.code)
    };
    let downloads = at.data.join("downloads");
    let new_app = |release: &str| {
        let file = downloads.join(release).join("Module A.app/Contents/MacOS");
        at.write(&file.join(BINARY), release);
        file.join(BINARY)
    };
    let new_file = |release: &str| {
        let file = downloads.join(format!("{release}.plain"));
        at.write(&file, release);
        file
    };
    assert_eq!(ask(&new_app("1.1.0")), None);
    assert_eq!(
        ask(&new_app("self-built")).as_deref(),
        Some(codes::NEEDS_APPROVAL)
    );
    // `file` has to name the program, not the app's folder.
    let folder = new_app("1.1.0");
    let folder = folder.ancestors().nth(3).unwrap();
    assert_eq!(ask(folder).as_deref(), Some(codes::NEEDS_APPROVAL));
    assert!(at.program().symlink_metadata().unwrap().is_file());

    at.install_app("1.1.0");
    computer.start(&owner).unwrap();
    // Back to the version that the update replaced, and to no other one.
    assert_eq!(ask(&new_file("1.0.0")), None);
    computer.keep(5, "0.9.0");
    assert_eq!(
        ask(&new_file("0.9.0")).as_deref(),
        Some(codes::OLDER_VERSION)
    );
    assert_eq!(
        std::fs::read_link(at.program()).unwrap(),
        Path::new("../apps/a/Module A.app/Contents/MacOS/program")
    );

    // An undo asks the same without the service, by the path that it knows.
    let undo = |saved: &Path, known: &Path| {
        refused_after_restore(&body(&owner), &computer.lists, |path| {
            (path == known).then(|| saved.to_owned())
        })
        .pop()
        .map(|(_, reason)| reason.code)
    };
    let in_app = at.in_app().canonicalize().unwrap();
    for known in [&at.program(), &in_app] {
        assert_eq!(undo(&new_file("1.0.0"), known), None);
        assert_eq!(
            undo(&new_file("0.9.0"), known).as_deref(),
            Some(codes::OLDER_VERSION)
        );
    }
    at.install_plain("1.0.0");
    computer.start(&owner).unwrap();

    // The review before a download has only the list and the path in `bin/`.
    at.install_app("1.1.0");
    computer.start(&owner).unwrap();
    let list = |version: &str| {
        let list: cortexkit_release_index::ReleaseIndex = serde_json::from_value(json!({
            "schema": 1, "channel": "alpha", "generated_at_ms": 30,
            "components": {"widget": computer.entry(json!(version), version)},
        }))
        .unwrap();
        let sha256 = format!("{:x}", sha2::Sha256::digest(computer.program(version)));
        refused_by_list(&body(&owner), &computer.lists, &list, |path| {
            (path == at.program()).then(|| Some(sha256.clone()))
        })
        .pop()
        .map(|(_, reason)| reason.code)
    };
    assert_eq!(list("1.2.0"), None);
    assert_eq!(list("0.8.0").as_deref(), Some(codes::OLDER_VERSION));
}

/// The record of a placed development build names the file behind the link, and
/// neither the link nor the file is written.
#[cfg(feature = "dev-placement")]
#[test]
fn a_placement_records_the_program_behind_the_link() {
    let at = Installation::new(computer!(a_placement_records_the_program_behind_the_link));
    at.install_app("1.0.0");
    let owner = at.stamped("app-place");
    let link = std::fs::read_link(at.program()).unwrap();
    // A new build in the app that is already there.
    at.write(&at.in_app(), "placed");
    let digest = subc_config::raw_digest(&at.computer.program("placed"));
    let app = at.in_app();
    let folder = app.ancestors().nth(3).unwrap();
    let refused = owner
        .place_program("a", folder.to_str().unwrap(), &digest)
        .unwrap_err();
    assert_eq!(refused.code, "program_refused");
    assert_eq!(
        refused.detail,
        "placed path and sha256 do not match a covered program file"
    );
    owner
        .place_program("a", at.program().to_str().unwrap(), &digest)
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read_link(at.program()).unwrap(), link);
    assert_eq!(
        std::fs::read(at.in_app()).unwrap(),
        at.computer.program("placed")
    );
    at.computer.start(&owner).unwrap();
}
