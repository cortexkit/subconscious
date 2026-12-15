use super::super::{Outcome, Recovery, Undo};
use super::*;
use crate::setup::runtime::CommandResult;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(in crate::setup) struct Runner;

impl CommandRunner for Runner {
    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
        match program {
            "ditto" => {
                assert!(Command::new("cp")
                    .arg("-Rp")
                    .args(args)
                    .status()
                    .unwrap()
                    .success());
            }
            "/usr/bin/codesign" => {
                assert_eq!(&args[..3], ["--verify", "--strict", "-R"]);
                assert!(args[3].starts_with("=identifier \"io.cortexkit.menu\""));
                assert!(args[3].contains("anchor apple generic"));
                assert!(
                    args[3].contains("certificate leaf[field.1.2.840.113635.100.6.1.13] exists")
                );
                assert!(args[3].contains("certificate leaf[subject.OU] = \"5R5846NBPW\""));
                assert!(Path::new(&args[4]).join("Contents/MacOS/ck-menu").is_file());
            }
            "/usr/libexec/PlistBuddy" => {
                return Ok(CommandResult {
                    success: true,
                    exit_code: Some(0),
                    stdout: "5R5846NBPW.io.cortexkit.daemon".into(),
                    stderr: String::new(),
                })
            }
            "codesign" | "security" => {}
            other => panic!("unexpected command {other}"),
        }
        Ok(CommandResult {
            success: true,
            exit_code: Some(0),
            ..CommandResult::default()
        })
    }
}

impl Recovery for Runner {
    fn is_applied(&mut self, step: &Step) -> Result<bool, String> {
        is_applied(step, self)
    }

    fn can_replay(&mut self, id: &str, step: &Step) -> Result<bool, String> {
        can_replay(id, step)
    }

    fn replay(&mut self, id: &str, step: &Step) -> Result<(), String> {
        replay(id, step, self)
    }

    fn undo(&mut self, id: &str, phase: Undo, step: &Step) -> Result<(), String> {
        if phase == Undo::Restore {
            undo(id, step, self)?;
        }
        Ok(())
    }

    fn prepare_discard(
        &mut self,
        id: &str,
        step: &Step,
        _outcome: Outcome,
    ) -> Result<Option<String>, String> {
        files::prepare_discard(id, step)
    }

    fn discard(
        &mut self,
        id: &str,
        step: &Step,
        path: &Path,
        identity: &str,
    ) -> Result<Vec<PathBuf>, crate::setup::install_journal::CleanupRefusal> {
        files::discard(id, step, path, identity)
    }
}

pub(super) fn after_exchange() {
    if let Some(root) = std::env::var_os("CK_TEST_BUNDLE_CRASH") {
        fs::write(PathBuf::from(root).join("swapped"), "ready").unwrap();
        loop {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

#[test]
fn an_interrupted_uninstall_restores_the_entire_bundle() {
    let scratch = cortexkit_test_support::ScratchDir::new("journal-bundle-uninstall");
    let root = fs::canonicalize(scratch.path()).unwrap();
    let manifest = root.join("manifest");
    let bundle = root.join("Subconscious.app");
    fs::create_dir(&bundle).unwrap();
    fs::write(bundle.join("daemon"), "old executable").unwrap();
    fs::write(bundle.join("Info.plist"), "old metadata").unwrap();
    let _lock =
        crate::setup::InstallHold::take(&manifest, "test uninstall", Duration::ZERO).unwrap();
    let mut journal = Journal::create(&manifest).unwrap();
    remove(&mut journal, &bundle, &mut Runner).unwrap();
    assert!(!bundle.exists());
    drop(journal);
    assert_eq!(
        Journal::open(&manifest)
            .unwrap()
            .unwrap()
            .recover(&mut Runner)
            .unwrap(),
        Outcome::Undone
    );
    assert_eq!(
        fs::read_to_string(bundle.join("daemon")).unwrap(),
        "old executable"
    );
    assert_eq!(
        fs::read_to_string(bundle.join("Info.plist")).unwrap(),
        "old metadata"
    );
}

#[test]
#[ignore = "child process for the bundle exchange crash test"]
fn bundle_child() {
    let root = PathBuf::from(std::env::var_os("CK_TEST_BUNDLE_CRASH").unwrap());
    let manifest = root.join("manifest");
    let _lock =
        crate::setup::InstallHold::take(&manifest, "test placement", Duration::ZERO).unwrap();
    let mut journal = Journal::create(&manifest).unwrap();
    let target = std::env::var_os("CK_TEST_BUNDLE_NAME").unwrap();
    place(
        &mut journal,
        &root.join(target),
        &root.join("candidate.app"),
        &mut Runner,
    )
    .unwrap();
    unreachable!("atomic exchange did not reach its crash point");
}

#[test]
fn killed_after_exchange_restores_the_old_bundle_without_missing_the_public_path() {
    recover_interrupted_exchange("Subconscious.app", "daemon");
}

#[test]
fn killed_after_menu_bundle_exchange_restores_the_old_tree() {
    recover_interrupted_exchange("CortexKit.app", "Contents/MacOS/ck-menu");
}

fn recover_interrupted_exchange(bundle_name: &str, executable: &str) {
    let scratch = cortexkit_test_support::ScratchDir::new("journal-bundle-crash");
    let root = fs::canonicalize(scratch.path()).unwrap();
    let manifest = root.join("manifest");
    let bundle = root.join(bundle_name);
    let candidate = root.join("candidate.app");
    for (tree, version) in [(&bundle, "old"), (&candidate, "new")] {
        let image = tree.join(executable);
        fs::create_dir_all(image.parent().unwrap()).unwrap();
        fs::write(image, format!("{version} executable")).unwrap();
        fs::write(tree.join("Info.plist"), format!("{version} metadata")).unwrap();
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "setup::install_journal::bundle::tests::bundle_child",
            "--ignored",
        ])
        .env("CK_TEST_BUNDLE_CRASH", &root)
        .env("CK_TEST_BUNDLE_NAME", bundle_name)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !root.join("swapped").exists() && Instant::now() < deadline {
        assert!(bundle.is_dir(), "the canonical bundle disappeared");
        assert!(
            child.try_wait().unwrap().is_none(),
            "child did not exchange the bundles"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
    assert!(root.join("swapped").exists());
    assert_eq!(
        fs::read_to_string(bundle.join(executable)).unwrap(),
        "new executable"
    );
    let _lock =
        crate::setup::InstallHold::take(&manifest, "test recovery", Duration::ZERO).unwrap();
    let journal = Journal::open(&manifest).unwrap().unwrap();
    assert_eq!(journal.recover(&mut Runner).unwrap(), Outcome::Undone);
    assert_eq!(
        fs::read_to_string(bundle.join(executable)).unwrap(),
        "old executable"
    );
    assert_eq!(
        fs::read_to_string(bundle.join("Info.plist")).unwrap(),
        "old metadata"
    );
}

#[test]
fn journal_bundle_refuses_an_unknown_target_basename() {
    let scratch = cortexkit_test_support::ScratchDir::new("unknown-journal-bundle");
    let root = fs::canonicalize(scratch.path()).unwrap();
    let manifest = root.join("manifest");
    let _lock =
        crate::setup::InstallHold::take(&manifest, "test placement", Duration::ZERO).unwrap();
    let mut journal = Journal::create(&manifest).unwrap();
    let candidate = root.join("candidate");
    fs::create_dir(&candidate).unwrap();
    let target = root.join("Unexpected.app");
    let error = place(&mut journal, &target, &candidate, &mut Runner).unwrap_err();
    assert!(error.contains("unknown managed bundle name"), "{error}");
    assert!(!target.exists());
}
