use super::*;
use crate::setup::{
    install_journal::{CleanupRefusal, Recovery, Undo},
    runtime::CommandResult,
    InstallHold,
};
use cortexkit_test_support::ScratchDir;
use std::{process::Command, time::Duration};

#[derive(Default)]
struct Tools {
    refuse: Option<PathBuf>,
    checked: Vec<PathBuf>,
}

impl CommandRunner for Tools {
    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
        let success = match (program, args) {
            ("ditto", [from, to]) => Command::new("/bin/cp")
                .args(["-Rp", from, to])
                .status()
                .unwrap()
                .success(),
            ("/usr/bin/codesign", [_, _, _, _, folder]) => {
                let folder = PathBuf::from(folder);
                self.checked.push(folder.clone());
                self.refuse.as_ref() != Some(&folder) && folder.join("Contents/version").is_file()
            }
            _ => panic!("unexpected command {program} {args:?}"),
        };
        Ok(CommandResult {
            success,
            ..CommandResult::default()
        })
    }
}

impl Recovery for Tools {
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
            undo(id, step)?;
        }
        Ok(())
    }

    fn prepare_discard(
        &mut self,
        id: &str,
        step: &Step,
        _: Outcome,
    ) -> Result<Option<String>, String> {
        files::prepare_discard(id, step)
    }

    fn discard(
        &mut self,
        id: &str,
        step: &Step,
        path: &Path,
        identity: &str,
    ) -> Result<Vec<PathBuf>, CleanupRefusal> {
        files::discard(id, step, path, identity)
    }
}

fn image(folder: &Path, version: &str) -> PathBuf {
    let contents = folder.join("Contents");
    fs::create_dir_all(&contents).unwrap();
    fs::write(contents.join("version"), version).unwrap();
    contents
}

fn inode(folder: &Path) -> u64 {
    fs::metadata(folder).unwrap().ino()
}

#[test]
fn macos_contents_replacement_keeps_the_app_inode_and_checks_the_published_signature() {
    let root = ScratchDir::new("macos-desktop-exchange");
    let manifest = root.join("manifest");
    let _hold = InstallHold::take(&manifest, "test", Duration::ZERO).unwrap();
    let folder = root.join("Applications/Alfonso.app");
    let candidate = root.join("release/Alfonso.app");
    let contents = image(&folder, "old");
    image(&candidate, "new");
    let app_inode = inode(&folder);
    let old_inode = inode(&contents);
    let timestamp = SystemTime::UNIX_EPOCH + Duration::from_secs(1234);
    File::open(&folder)
        .unwrap()
        .set_times(FileTimes::new().set_modified(timestamp))
        .unwrap();
    let mut journal = Journal::create(&manifest).unwrap();
    let mut tools = Tools::default();
    place(&mut journal, &folder, None, &candidate, &mut tools).unwrap();
    assert_eq!(inode(&folder), app_inode);
    assert_ne!(inode(&contents), old_inode);
    assert_eq!(fs::read_to_string(contents.join("version")).unwrap(), "new");
    assert_ne!(
        fs::metadata(&folder).unwrap().modified().unwrap(),
        timestamp
    );
    assert_eq!(tools.checked, [candidate, folder]);
}

#[test]
fn macos_contents_can_be_taken_back_before_during_and_after_exchange() {
    for stop in 0..4 {
        let root = ScratchDir::new("macos-desktop-interrupted");
        let manifest = root.join("manifest");
        let _hold = InstallHold::take(&manifest, "test", Duration::ZERO).unwrap();
        let old = root.join("home/Applications/Alfonso.app");
        let new = root.join("Applications/Alfonso.app");
        fs::create_dir_all(new.parent().unwrap()).unwrap();
        let old_contents = image(&old, "old");
        let original_inode = inode(&old);
        let incoming = image(&root.join("candidate"), "new");
        let mut journal = Journal::create(&manifest).unwrap();
        let index = prepare(
            &mut journal,
            new.join("Contents"),
            bundle::tree_digest(&old_contents).unwrap(),
            bundle::tree_digest(&incoming).unwrap(),
            Some(&old),
            false,
            fs::metadata(&old).unwrap().dev(),
        )
        .unwrap();
        let step = journal.step(index);
        let (file, _, _) = parts(step);
        if stop >= 1 {
            move_new(&old, &new).unwrap();
        }
        let next = file.staged.as_ref().unwrap();
        move_new(&incoming, next).unwrap();
        if stop >= 2 {
            bundle::exchange(next, &step.target).unwrap();
        }
        if stop >= 3 {
            move_new(next, file.previous.as_ref().unwrap()).unwrap();
            journal.done(index).unwrap();
        }
        drop(journal);
        assert_eq!(
            Journal::open(&manifest)
                .unwrap()
                .unwrap()
                .recover(&mut Tools::default())
                .unwrap(),
            Outcome::Undone
        );
        assert_eq!(inode(&old), original_inode, "stop {stop}");
        assert_eq!(
            fs::read_to_string(old_contents.join("version")).unwrap(),
            "old",
            "stop {stop}"
        );
        assert!(!new.exists(), "stop {stop}");
    }
}

#[test]
fn macos_contents_invalid_signature_takes_back_the_replacement() {
    let root = ScratchDir::new("macos-desktop-signature");
    let manifest = root.join("manifest");
    let _hold = InstallHold::take(&manifest, "test", Duration::ZERO).unwrap();
    let folder = root.join("Applications/Alfonso.app");
    let candidate = root.join("release/Alfonso.app");
    let contents = image(&folder, "old");
    image(&candidate, "new");
    let mut journal = Journal::create(&manifest).unwrap();
    let mut tools = Tools {
        refuse: Some(folder.clone()),
        ..Tools::default()
    };
    assert!(place(&mut journal, &folder, None, &candidate, &mut tools)
        .unwrap_err()
        .contains("signature verification"));
    drop(journal);
    assert_eq!(
        Journal::open(&manifest)
            .unwrap()
            .unwrap()
            .recover(&mut tools)
            .unwrap(),
        Outcome::Undone
    );
    assert_eq!(fs::read_to_string(contents.join("version")).unwrap(), "old");
}

#[test]
fn macos_uninstall_only_needs_permission_to_remove_contents() {
    use std::os::unix::fs::PermissionsExt;
    let root = ScratchDir::new("macos-desktop-remove");
    let manifest = root.join("manifest");
    let _hold = InstallHold::take(&manifest, "test", Duration::ZERO).unwrap();
    let parent = root.join("Applications");
    let folder = parent.join("Alfonso.app");
    image(&folder, "old");
    let app_inode = inode(&folder);
    let mut journal = Journal::create(&manifest).unwrap();
    let mut tools = Tools::default();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
    let removed = remove(&mut journal, &folder, &mut tools);
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    removed.unwrap();
    assert_eq!(inode(&folder), app_inode);
    assert!(fs::read_dir(&folder).unwrap().next().is_none());
    files::place(
        &mut journal,
        &manifest,
        files::Kind::Inventory,
        files::Content::Bytes(b"{}", 0o644),
    )
    .unwrap();
    assert_eq!(journal.commit(&mut tools).unwrap(), Outcome::Committed);
    assert!(!folder.exists());
}
