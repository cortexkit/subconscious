//! A component's ownership is saved only when its journal is sealed. Each
//! setter takes the transaction explicitly so ordinary observations and caches
//! cannot start an install transaction as a side effect.

use super::{files, Journal, JournalKind, Outcome, Recovery};
#[cfg(unix)]
use crate::setup::runtime::CommandRunner;
use crate::setup::{app_lock::AppLock, inventory::Inventory};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub(in crate::setup) struct Transaction {
    manifest: PathBuf,
    journal: Journal,
    desktop: bool,
    app_lock: Option<AppLock>,
}

impl Transaction {
    pub fn id(&self) -> &str {
        self.journal.id()
    }
    pub fn begin(manifest: &Path) -> Result<Self, String> {
        Self::begin_with_kind(manifest, JournalKind::Install)
    }

    pub fn begin_with_kind(manifest: &Path, kind: JournalKind) -> Result<Self, String> {
        Ok(Self {
            manifest: manifest.to_owned(),
            journal: Journal::create_with_kind(manifest, kind)?,
            desktop: false,
            app_lock: None,
        })
    }

    pub fn resume(manifest: &Path) -> Result<Self, String> {
        let journal = Journal::open(manifest)?
            .ok_or("refusal: install journal disappeared while waiting for confirmation")?;
        Ok(Self {
            manifest: manifest.to_owned(),
            journal,
            desktop: false,
            app_lock: None,
        })
    }

    pub fn journal(&mut self) -> &mut Journal {
        &mut self.journal
    }

    /// Keep the desktop app from starting until this transaction is committed
    /// or undone.
    pub fn hold_app(&mut self, lock: AppLock) {
        self.app_lock = Some(lock);
    }

    pub fn finish_desktop(&mut self) {
        self.desktop = true;
    }

    pub fn has_desktop_steps(&self) -> bool {
        self.desktop
    }

    pub fn write(&mut self, target: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
        files::place(
            &mut self.journal,
            target,
            files::Kind::File,
            files::Content::Bytes(bytes, mode),
        )
    }

    pub fn write_create_only(
        &mut self,
        target: &Path,
        bytes: &[u8],
        mode: u32,
    ) -> Result<bool, String> {
        files::create_only(&mut self.journal, target, bytes, mode)
    }

    pub fn replace(&mut self, target: &Path, candidate: &Path) -> Result<(), String> {
        files::place(
            &mut self.journal,
            target,
            files::Kind::File,
            files::Content::File(candidate),
        )
    }

    pub fn prepare_replacement(
        &mut self,
        target: &Path,
        candidate: &Path,
    ) -> Result<usize, String> {
        let index = files::prepare(
            &mut self.journal,
            target,
            files::Kind::File,
            &files::Content::File(candidate),
        )?;
        files::retain_previous(&self.journal, index)?;
        files::stage_next(&self.journal, index, candidate)?;
        Ok(index)
    }

    pub fn apply_replacement(&mut self, index: usize, candidate: &Path) -> Result<(), String> {
        #[cfg(feature = "test-support")]
        super::crash_hook("file-write-ahead");
        files::act(&self.journal, index, files::Content::File(candidate))?;
        #[cfg(feature = "test-support")]
        super::crash_hook("file-act");
        self.journal.done(index)
    }

    /// Write a replacement ahead that puts a module's program into an app, or
    /// takes it out of one. `None` if a plain file replaces a plain file.
    #[cfg(unix)]
    pub fn prepare_module_app(
        &mut self,
        target: &Path,
        candidate: &Path,
        runner: &mut impl CommandRunner,
    ) -> Result<Option<super::program::Placement>, String> {
        super::program::prepare(&mut self.journal, target, candidate, runner)
    }

    #[cfg(unix)]
    pub fn place_module_app(
        &mut self,
        placement: &super::program::Placement,
        runner: &mut impl CommandRunner,
    ) -> Result<(), String> {
        placement.apply(&mut self.journal, runner)
    }

    pub fn remove(&mut self, target: &Path) -> Result<(), String> {
        files::place(
            &mut self.journal,
            target,
            files::Kind::File,
            files::Content::Absent,
        )
    }

    pub fn commit(
        mut self,
        inventory: &Inventory,
        recovery: &mut impl Recovery,
    ) -> Result<Outcome, String> {
        if self.journal.next_index() == 0 && !inventory.has_changes() {
            return self.journal.recover(recovery);
        }
        if self.journal.state.index_only() && !inventory.has_changes() {
            return self.journal.commit(recovery);
        }
        let bytes = inventory.serialized();
        let placed = files::place(
            &mut self.journal,
            &self.manifest,
            files::Kind::Inventory,
            files::Content::Bytes(bytes.as_bytes(), 0o644),
        );
        #[cfg(feature = "test-support")]
        if placed.is_ok() && self.journal.state.kind == JournalKind::Removal {
            super::crash_hook("removal-inventory-published");
        }
        if self.desktop {
            let closed = placed
                .and_then(|()| super::super::desktop::fault("commit"))
                .and_then(|()| self.journal.close_committed());
            if let Err(error) = closed {
                return match self.recover(recovery, true) {
                    Ok(_) => Err(error),
                    Err(undo) => Err(format!("{error}; install recovery stopped: {undo}")),
                };
            }
            return self.journal.cleanup_committed(recovery);
        }
        placed?;
        self.journal.commit(recovery)
    }

    /// Have recovery finish this transaction from now on. It keeps the files of
    /// the steps so far with `inventory`, so everything that those need must lie
    /// ready. `program` are the steps that place the main program. Only this
    /// command itself can still undo the transaction.
    pub fn keep_new(&mut self, inventory: String, program: Vec<usize>) -> Result<(), String> {
        self.journal.append(super::Record::KeepNew {
            manifest: Some(super::NextManifest {
                path: self.manifest.clone(),
                contents: inventory,
            }),
            program,
        })
    }

    /// Prepare the ownership update without publishing it. Recovery can
    /// publish it after the daemon or module proves it is running the new
    /// release; otherwise recovery restores the previous installation.
    pub fn leave_unconfirmed(mut self, inventory: &Inventory) -> Result<(), String> {
        let data = inventory.serialized();
        files::prepare(
            &mut self.journal,
            &self.manifest,
            files::Kind::Inventory,
            &files::Content::Bytes(data.as_bytes(), 0o644),
        )?;
        Ok(())
    }

    pub fn undo(self, recovery: &mut impl Recovery) -> Result<Outcome, String> {
        self.recover(recovery, true)
    }

    fn recover(self, recovery: &mut impl Recovery, force_undo: bool) -> Result<Outcome, String> {
        if self.journal.poisoned {
            let id = self.journal.id().to_owned();
            drop(self.journal);
            let journal = Journal::open(&self.manifest)?.ok_or_else(|| {
                format!(
                    "refusal: {} disappeared after an append error",
                    Journal::path(&self.manifest).display()
                )
            })?;
            if journal.state.id.as_deref() != Some(id.as_str()) {
                return Err(format!(
                    "refusal: {} changed identity after an append error",
                    Journal::path(&self.manifest).display()
                ));
            }
            return journal.recover_with(recovery, force_undo);
        }
        self.journal.recover_with(recovery, force_undo)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::install_journal::{
        activation, bootstrap::FileRecovery, Action, Build, Step, Undo,
    };
    use serde_json::{Map, Value};
    use std::fs;

    #[test]
    fn undo_reopens_a_poisoned_journal_and_restores_the_previous_bytes() {
        use crate::setup::install_journal::{Record, Undo};
        use std::io::Write;

        let root = cortexkit_test_support::ScratchDir::new("poisoned-undo");
        let manifest = root.join("manifest");
        let target = root.join("settings");
        fs::write(&target, "old settings").unwrap();
        let mut transaction = Transaction::begin(&manifest).unwrap();
        transaction.write(&target, b"new settings", 0o600).unwrap();
        transaction
            .journal
            .append_with(
                Record::Undo {
                    phase: Undo::Quiesce,
                },
                |file, bytes| {
                    file.write_all(&bytes[..3])?;
                    Err(std::io::Error::other("injected append I/O failure"))
                },
            )
            .unwrap_err();
        assert_eq!(fs::read_to_string(&target).unwrap(), "new settings");
        assert_eq!(
            transaction.undo(&mut FileRecovery).unwrap(),
            Outcome::Undone
        );
        assert_eq!(fs::read_to_string(target).unwrap(), "old settings");
        assert!(!Journal::exists(&manifest).unwrap());
    }

    #[test]
    fn a_component_error_does_not_undo_an_earlier_committed_component() {
        let scratch = cortexkit_test_support::ScratchDir::new("journal-component-isolation");
        let root = fs::canonicalize(scratch.path()).unwrap();
        let manifest = root.join("manifest");
        let target = root.join("component");
        let config = root.join("config");
        let candidate = root.join("candidate");
        fs::write(&candidate, b"installed image").unwrap();
        let mut ownership = Inventory::read(manifest.clone(), "test").unwrap();
        let mut first = Transaction::begin(&manifest).unwrap();
        first.replace(&target, &candidate).unwrap();
        first.write(&config, b"core settings", 0o600).unwrap();
        ownership.record(
            "managed-binary",
            &target,
            Map::from_iter([("component".into(), Value::String("core".into()))]),
        );
        assert!(!manifest.exists());
        assert_eq!(
            first.commit(&ownership, &mut FileRecovery).unwrap(),
            Outcome::Committed
        );
        let mut second = Transaction::begin(&manifest).unwrap();
        second.remove(&target).unwrap();
        second
            .write(&config, b"optional component settings", 0o600)
            .unwrap();
        assert_eq!(second.undo(&mut FileRecovery).unwrap(), Outcome::Undone);
        assert_eq!(fs::read(&config).unwrap(), b"core settings");
        assert_eq!(fs::read(&target).unwrap(), b"installed image");
        assert!(Inventory::read(manifest, "test")
            .unwrap()
            .owns_path("managed-binary", &target));
    }

    #[test]
    fn a_sealed_unconfirmed_transaction_leaves_the_manifest_unchanged_until_recovered() {
        let scratch = cortexkit_test_support::ScratchDir::new("journal-unconfirmed");
        let root = fs::canonicalize(scratch.path()).unwrap();
        let manifest = root.join("manifest");
        let target = root.join("binary");
        let mut ownership = Inventory::read(manifest.clone(), "test").unwrap();
        let mut transaction = Transaction::begin(&manifest).unwrap();
        assert_eq!(transaction.journal().next_index(), 0);
        transaction.write(&target, b"new", 0o700).unwrap();
        ownership.record("managed-binary", &target, Map::new());
        transaction.leave_unconfirmed(&ownership).unwrap();
        assert!(!manifest.exists());
        assert_eq!(
            Journal::open(&manifest)
                .unwrap()
                .unwrap()
                .recover(&mut FileRecovery)
                .unwrap(),
            Outcome::Committed
        );
        assert!(Inventory::read(manifest, "test")
            .unwrap()
            .owns_path("managed-binary", &target));
    }

    /// The new version of a module doesn't start.
    #[derive(Default)]
    struct BrokenModule {
        started: usize,
        undone: usize,
    }

    impl Recovery for BrokenModule {
        fn is_applied(&mut self, step: &Step) -> Result<bool, String> {
            match step.action {
                Action::Activation { .. } => Ok(false),
                _ => FileRecovery.is_applied(step),
            }
        }
        fn can_replay(&mut self, id: &str, step: &Step) -> Result<bool, String> {
            match step.action {
                Action::Activation { .. } => Ok(false),
                _ => FileRecovery.can_replay(id, step),
            }
        }
        fn replay(&mut self, id: &str, step: &Step) -> Result<(), String> {
            FileRecovery.replay(id, step)
        }
        fn start_new_again(&mut self, _step: &Step) -> Result<(), String> {
            self.started += 1;
            Ok(())
        }
        fn undo(&mut self, id: &str, phase: Undo, step: &Step) -> Result<(), String> {
            self.undone += 1;
            match step.action {
                Action::Activation { .. } => Ok(()),
                _ => FileRecovery.undo(id, phase, step),
            }
        }
    }

    #[test]
    fn recovery_keeps_a_broken_new_version_only_if_the_journal_says_so() {
        for keep_new in [true, false] {
            let scratch = cortexkit_test_support::ScratchDir::new("journal-keep-new");
            let root = fs::canonicalize(scratch.path()).unwrap();
            let manifest = root.join("manifest");
            let target = root.join("binary");
            fs::write(&target, "old").unwrap();
            let ownership = Inventory::read(manifest.clone(), "test").unwrap();
            let mut transaction = Transaction::begin(&manifest).unwrap();
            activation::prepare_with_before(
                transaction.journal(),
                &target,
                Some("module"),
                activation::Prior::module(None, true),
                Some(Build::Image {
                    sha256: "ab".repeat(32),
                }),
            )
            .unwrap();
            transaction.write(&target, b"new", 0o700).unwrap();
            if keep_new {
                transaction
                    .keep_new(ownership.serialized(), vec![1])
                    .unwrap();
            }
            transaction.leave_unconfirmed(&ownership).unwrap();
            let mut backend = BrokenModule::default();
            let outcome = Journal::open(&manifest)
                .unwrap()
                .unwrap()
                .recover(&mut backend)
                .unwrap();
            if keep_new {
                assert_eq!(outcome, Outcome::Committed);
                assert_eq!((backend.started, backend.undone), (1, 0));
                assert_eq!(fs::read_to_string(&target).unwrap(), "new");
            } else {
                assert_eq!(outcome, Outcome::Undone);
                assert_eq!(fs::read_to_string(&target).unwrap(), "old");
            }
            assert!(!Journal::exists(&manifest).unwrap());
        }
    }

    /// The main program shows whether an undo was past the point from which it goes
    /// on. In both cases, every file is of the same version afterwards.
    #[test]
    fn an_undo_that_was_cut_off_goes_on_only_once_the_main_program_is_back() {
        use crate::setup::install_journal::CUT_OFF_AFTER;

        let mut ends = Vec::new();
        for points in 0.. {
            let scratch = cortexkit_test_support::ScratchDir::new("journal-undo-cut-off");
            let root = fs::canonicalize(scratch.path()).unwrap();
            let manifest = root.join("manifest");
            let files = ["helper", "program", "notices"].map(|name| root.join(name));
            let ownership = Inventory::read(manifest.clone(), "test").unwrap();
            let mut transaction = Transaction::begin(&manifest).unwrap();
            for file in &files {
                fs::write(file, "old").unwrap();
                transaction.write(file, b"new", 0o700).unwrap();
            }
            transaction
                .keep_new(ownership.serialized(), vec![1])
                .unwrap();
            CUT_OFF_AFTER.set(Some(points));
            let undo = std::panic::AssertUnwindSafe(|| transaction.undo(&mut FileRecovery));
            let undone = std::panic::catch_unwind(undo);
            CUT_OFF_AFTER.set(None);
            if undone.is_ok() {
                break;
            }
            let read = || {
                files
                    .each_ref()
                    .map(|file| fs::read_to_string(file).unwrap())
            };
            let main = read()[1].clone();
            if main == "new" {
                assert_eq!(read(), ["new"; 3], "the main program goes back first");
            }
            let outcome = Journal::open(&manifest)
                .unwrap()
                .unwrap()
                .recover(&mut FileRecovery)
                .unwrap();
            assert_eq!(read(), [main.as_str(); 3], "after {points}");
            assert_eq!(outcome == Outcome::Committed, main == "new");
            ends.push(main);
        }
        assert!(ends.contains(&"new".to_owned()) && ends.contains(&"old".to_owned()));
    }

    /// An older `ck` wrote the decision first and then, in a second step, the
    /// ownership record. It could be cut off between them.
    #[test]
    fn a_decision_for_the_new_version_that_cannot_be_finished_changes_nothing() {
        let scratch = cortexkit_test_support::ScratchDir::new("journal-keep-new-alone");
        let root = fs::canonicalize(scratch.path()).unwrap();
        let manifest = root.join("manifest");
        let target = root.join("binary");
        fs::write(&target, "old").unwrap();
        let mut transaction = Transaction::begin(&manifest).unwrap();
        activation::prepare_with_before(
            transaction.journal(),
            &target,
            Some("aft"),
            activation::Prior::module(None, true),
            Some(Build::Image {
                sha256: "ab".repeat(32),
            }),
        )
        .unwrap();
        transaction.write(&target, b"new", 0o700).unwrap();
        transaction
            .journal
            .append(super::super::Record::KeepNew {
                manifest: None,
                program: Vec::new(),
            })
            .unwrap();
        drop(transaction);
        let path = Journal::path(&manifest);
        let journal = fs::read(&path).unwrap();
        // Trying again ends in the same way and changes nothing either.
        for _ in 0..2 {
            let mut backend = BrokenModule::default();
            let error = Journal::open(&manifest)
                .unwrap()
                .unwrap()
                .recover(&mut backend)
                .unwrap_err();
            for part in [
                "Agent Foundational Toolkit",
                "`ck upgrade` again",
                "help@cortexkit.io",
            ] {
                assert!(error.contains(part), "{error}");
            }
            assert_eq!((backend.started, backend.undone), (0, 0));
            assert_eq!(fs::read_to_string(&target).unwrap(), "new");
            assert_eq!(fs::read(&path).unwrap(), journal);
            assert!(!manifest.exists());
        }
    }
}
