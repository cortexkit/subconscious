//! Every way from one form of a module's program to another, cut off between
//! any two steps.

use super::super::{bundle, Outcome, Recovery, Undo};
use super::*;
use crate::setup::{
    app_bundle::{
        program_file,
        test_apps::{tree, write_app, MacTools},
    },
    install_lock::InstallHold,
    inventory::Inventory,
    test_exec::write_executable,
};
use std::time::Duration;

const PROGRAM: &str = "ck-callosum";
const FIRST: &str = "Connected Devices.app";
const SECOND: &str = "Paired Computers.app";

/// `None` is the plain program.
type Form = Option<&'static str>;

fn script(version: &str) -> String {
    format!("#!/bin/sh\necho 'ck-callosum {version}'\n")
}

struct Rig {
    root: PathBuf,
    _scratch: cortexkit_test_support::ScratchDir,
}

impl Rig {
    fn new() -> Self {
        let scratch = cortexkit_test_support::ScratchDir::new("module-program-journal");
        let root = fs::canonicalize(scratch.path()).unwrap();
        fs::create_dir(root.join("bin")).unwrap();
        fs::write(root.join("bin/ck-other"), "stays").unwrap();
        Self {
            root,
            _scratch: scratch,
        }
    }

    fn manifest(&self) -> PathBuf {
        self.root.join("installer-manifest.json")
    }

    fn launch(&self) -> PathBuf {
        self.root.join("bin").join(PROGRAM)
    }

    fn candidate(&self, version: &str, form: Form) -> PathBuf {
        let folder = self.root.join(format!("candidate-{version}"));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir(&folder).unwrap();
        match form {
            Some(name) => write_app(
                &folder,
                name,
                PROGRAM,
                &script(version),
                "io.cortexkit.callosum",
            )
            .join("Contents/MacOS")
            .join(PROGRAM),
            None => {
                let path = folder.join(PROGRAM);
                write_executable(&path, script(version).as_bytes());
                path
            }
        }
    }

    fn installed(&self) -> Vec<(PathBuf, String)> {
        let mut found = tree(&self.root.join("bin"));
        found.extend(tree(&self.root.join("apps")));
        found
    }

    fn assert_complete(&self, versions: &[&str], context: &str) {
        let read = fs::read_to_string(program_file(&self.launch()))
            .unwrap_or_else(|error| panic!("{context}: no program at bin/: {error}"));
        assert!(
            versions.iter().any(|version| read == script(version)),
            "{context}: half a program: {read}"
        );
        if let Some(app) = linked_app(&self.launch()) {
            AppBundle::at(&app.bundle, &app.bundle)
                .unwrap()
                .verify(&app.bundle, &mut MacTools)
                .unwrap_or_else(|error| panic!("{context}: {error}"));
        }
    }

    /// Put a first version there, plain or in an app, and commit it.
    fn install(&self, version: &str, form: Form) {
        let candidate = self.candidate(version, form);
        let mut journal = Journal::create(&self.manifest()).unwrap();
        match prepare(&mut journal, &self.launch(), &candidate, &mut MacTools).unwrap() {
            Some(placement) => placement.apply(&mut journal, &mut MacTools).unwrap(),
            None => files::place(
                &mut journal,
                &self.launch(),
                files::Kind::File,
                files::Content::File(&candidate),
            )
            .unwrap(),
        }
        self.seal(&mut journal);
        assert_eq!(
            journal.recover(&mut Steps::all()).unwrap(),
            Outcome::Committed
        );
    }

    fn seal(&self, journal: &mut Journal) {
        let inventory = Inventory::read(self.manifest(), "test").unwrap();
        files::prepare(
            journal,
            &self.manifest(),
            files::Kind::Inventory,
            &files::Content::Bytes(inventory.serialized().as_bytes(), 0o644),
        )
        .unwrap();
    }

    fn recover(&self, steps: &mut Steps) -> Result<Outcome, String> {
        Journal::open(&self.manifest())
            .unwrap()
            .unwrap()
            .recover(steps)
    }
}

/// The file part of the real recovery, which can be cut off after some steps.
struct Steps {
    left: usize,
}

impl Steps {
    fn all() -> Self {
        Self { left: usize::MAX }
    }

    fn count(&mut self) -> Result<(), String> {
        if self.left == 0 {
            return Err("cut off".into());
        }
        self.left -= 1;
        Ok(())
    }
}

impl Recovery for Steps {
    fn is_applied(&mut self, step: &Step) -> Result<bool, String> {
        match step.action {
            Action::Bundle(_) => bundle::is_applied(step, &mut MacTools),
            Action::Program(_) => is_applied(step),
            _ => files::verify(step),
        }
    }

    fn can_replay(&mut self, id: &str, step: &Step) -> Result<bool, String> {
        match step.action {
            Action::Bundle(_) => bundle::can_replay(id, step),
            Action::Program(_) => can_replay(id, step),
            _ => files::can_replay(id, step),
        }
    }

    fn replay(&mut self, id: &str, step: &Step) -> Result<(), String> {
        match step.action {
            Action::Bundle(_) => bundle::replay(id, step, &mut MacTools),
            Action::Program(_) => replay(id, step),
            _ => files::replay(id, step),
        }
    }

    fn undo(&mut self, id: &str, phase: Undo, step: &Step) -> Result<(), String> {
        if phase != Undo::Restore {
            return Ok(());
        }
        match step.action {
            Action::Bundle(_) => bundle::undo(id, step, &mut MacTools)?,
            Action::Program(_) => restore(id, step)?,
            _ => files::restore(id, step)?,
        }
        // After the change and before the journal knows of it.
        self.count()
    }
}

const WAYS: &[(Form, Form)] = &[
    (None, Some(FIRST)),
    (Some(FIRST), Some(FIRST)),
    (Some(FIRST), Some(SECOND)),
    (Some(FIRST), None),
];

/// Do `acts` of the prepared steps. The last one can miss its done mark, as when
/// the process dies right after the change.
fn act_until(journal: &mut Journal, placement: &Placement, acts: usize, marked: bool, rig: &Rig) {
    for (done, &index) in placement.0.iter().take(acts).enumerate() {
        let id = journal.id().to_owned();
        Steps::all().replay(&id, journal.step(index)).unwrap();
        rig.assert_complete(&["1.0.0", "2.0.0"], &format!("after act {done}"));
        if done + 1 < acts || marked {
            journal.done(index).unwrap();
        }
    }
}

#[test]
fn a_placement_cut_off_between_any_two_steps_is_taken_back_completely() {
    for &(old, new) in WAYS {
        for acts in 0..=3 {
            for marked in [true, false] {
                if acts == 0 && !marked {
                    continue;
                }
                for undos in 0..=3 {
                    let rig = Rig::new();
                    let _hold = InstallHold::take(&rig.manifest(), "test", Duration::ZERO).unwrap();
                    rig.install("1.0.0", old);
                    let before = rig.installed();
                    let candidate = rig.candidate("2.0.0", new);
                    let mut journal = Journal::create(&rig.manifest()).unwrap();
                    let placement = prepare(&mut journal, &rig.launch(), &candidate, &mut MacTools)
                        .unwrap()
                        .unwrap();
                    let context =
                        format!("{old:?} to {new:?}, {acts} acts, marked {marked}, {undos} undos");
                    act_until(&mut journal, &placement, acts, marked, &rig);
                    drop(journal);

                    // The recovery itself can be cut off as well.
                    let _ = rig.recover(&mut Steps { left: undos });
                    rig.assert_complete(&["1.0.0", "2.0.0"], &context);
                    if Journal::exists(&rig.manifest()).unwrap() {
                        assert_eq!(
                            rig.recover(&mut Steps::all()).unwrap(),
                            Outcome::Undone,
                            "{context}"
                        );
                    }
                    assert_eq!(rig.installed(), before, "{context}");
                    if old.is_none() {
                        assert!(!rig.root.join("apps").exists(), "{context}");
                    }
                }
            }
        }
    }
}

#[test]
fn a_sealed_placement_that_was_cut_off_is_finished() {
    for &(old, new) in WAYS {
        for acts in 0..=3 {
            let rig = Rig::new();
            let _hold = InstallHold::take(&rig.manifest(), "test", Duration::ZERO).unwrap();
            rig.install("1.0.0", old);
            let candidate = rig.candidate("2.0.0", new);
            let mut journal = Journal::create(&rig.manifest()).unwrap();
            let placement = prepare(&mut journal, &rig.launch(), &candidate, &mut MacTools)
                .unwrap()
                .unwrap();
            act_until(&mut journal, &placement, acts, true, &rig);
            rig.seal(&mut journal);
            drop(journal);
            assert_eq!(rig.recover(&mut Steps::all()).unwrap(), Outcome::Committed);

            let context = format!("{old:?} to {new:?}, {acts} acts");
            rig.assert_complete(&["2.0.0"], &context);
            assert_eq!(
                linked_app(&rig.launch()).map(|app| app.bundle),
                new.map(|name| rig.root.join("apps/callosum").join(name)),
                "{context}"
            );
            // Only the new form is there, and nobody's files were touched.
            let apps = tree(&rig.root.join("apps"));
            assert!(
                apps.iter().all(|(path, _)| new
                    .is_some_and(|name| path.starts_with(Path::new("callosum").join(name)))),
                "{context}: {apps:?}"
            );
            assert_eq!(rig.root.join("apps").exists(), new.is_some(), "{context}");
            assert_eq!(tree(&rig.root.join("bin")).len(), 2, "{context}");
        }
    }
}

#[test]
fn a_first_placement_is_taken_back_to_nothing() {
    for acts in 0..=2 {
        let rig = Rig::new();
        let _hold = InstallHold::take(&rig.manifest(), "test", Duration::ZERO).unwrap();
        let candidate = rig.candidate("2.0.0", Some(FIRST));
        let mut journal = Journal::create(&rig.manifest()).unwrap();
        let placement = prepare(&mut journal, &rig.launch(), &candidate, &mut MacTools)
            .unwrap()
            .unwrap();
        for &index in placement.0.iter().take(acts) {
            let id = journal.id().to_owned();
            Steps::all().replay(&id, journal.step(index)).unwrap();
            // Whoever finds the link finds a complete app behind it.
            assert!(!rig.launch().is_symlink() || rig.launch().is_file());
        }
        drop(journal);
        assert_eq!(rig.recover(&mut Steps::all()).unwrap(), Outcome::Undone);
        assert_eq!(tree(&rig.root.join("bin")).len(), 1);
        assert!(!rig.root.join("apps").exists());
    }
}

#[test]
fn a_program_that_somebody_changed_meanwhile_is_not_overwritten_when_taking_back() {
    let rig = Rig::new();
    let _hold = InstallHold::take(&rig.manifest(), "test", Duration::ZERO).unwrap();
    rig.install("1.0.0", None);
    let candidate = rig.candidate("2.0.0", Some(FIRST));
    let mut journal = Journal::create(&rig.manifest()).unwrap();
    let placement = prepare(&mut journal, &rig.launch(), &candidate, &mut MacTools)
        .unwrap()
        .unwrap();
    act_until(&mut journal, &placement, 2, true, &rig);
    drop(journal);
    fs::remove_file(rig.launch()).unwrap();
    fs::write(rig.launch(), "somebody else's program").unwrap();

    let error = rig.recover(&mut Steps::all()).unwrap_err();
    assert!(
        error.contains("no longer matches the recorded replacement"),
        "{error}"
    );
    assert_eq!(
        fs::read_to_string(rig.launch()).unwrap(),
        "somebody else's program"
    );
}

#[test]
fn a_link_that_setup_did_not_make_is_never_replaced() {
    let rig = Rig::new();
    let _hold = InstallHold::take(&rig.manifest(), "test", Duration::ZERO).unwrap();
    symlink("/usr/bin/true", rig.launch()).unwrap();
    let candidate = rig.candidate("2.0.0", Some(FIRST));
    let mut journal = Journal::create(&rig.manifest()).unwrap();
    let error = prepare(&mut journal, &rig.launch(), &candidate, &mut MacTools).unwrap_err();
    assert!(
        error.contains("is a link that setup didn't place"),
        "{error}"
    );
    drop(journal);
    rig.recover(&mut Steps::all()).unwrap();
    assert_eq!(
        fs::read_link(rig.launch()).unwrap(),
        Path::new("/usr/bin/true")
    );
    assert!(!rig.root.join("apps").exists());
}

#[test]
fn an_app_with_a_broken_signature_is_refused_before_anything_changes() {
    let rig = Rig::new();
    let _hold = InstallHold::take(&rig.manifest(), "test", Duration::ZERO).unwrap();
    rig.install("1.0.0", None);
    let candidate = rig.candidate("2.0.0", Some(FIRST));
    fs::write(&candidate, "not what was signed").unwrap();
    let mut journal = Journal::create(&rig.manifest()).unwrap();
    let error = prepare(&mut journal, &rig.launch(), &candidate, &mut MacTools).unwrap_err();
    assert!(error.contains("isn't signed by CortexKit"), "{error}");
    assert_eq!(journal.next_index(), 0);
    rig.assert_complete(&["1.0.0"], "a refused app");
}

/// Hands everything to [`MacTools`] and keeps the apps that macOS is told about.
#[cfg(target_os = "macos")]
#[derive(Default)]
struct Introductions(Vec<PathBuf>);

#[cfg(target_os = "macos")]
impl CommandRunner for Introductions {
    fn run(
        &mut self,
        program: &str,
        args: &[String],
    ) -> Result<crate::setup::runtime::CommandResult, String> {
        if !program.ends_with("/lsregister") {
            return MacTools.run(program, args);
        }
        self.0.push(args.last().unwrap().into());
        Ok(crate::setup::runtime::CommandResult {
            success: true,
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_hears_of_the_app_that_a_placement_brings_and_not_of_the_old_one() {
    let scratch = cortexkit_test_support::ScratchDir::new("module-program-known");
    let home = fs::canonicalize(scratch.path()).unwrap();
    let root = home.join(".local/share/cortexkit");
    fs::create_dir_all(root.join("bin")).unwrap();
    let rig = Rig {
        root,
        _scratch: scratch,
    };
    rig.install("1.0.0", Some(FIRST));
    let candidate = rig.candidate("2.0.0", Some(SECOND));
    let mut journal = Journal::create(&rig.manifest()).unwrap();
    let mut runner = Introductions::default();
    prepare(&mut journal, &rig.launch(), &candidate, &mut runner)
        .unwrap()
        .unwrap()
        .apply_for(&mut journal, Some(&home), &mut runner)
        .unwrap();
    assert_eq!(runner.0, [rig.root.join("apps/callosum").join(SECOND)]);
}
