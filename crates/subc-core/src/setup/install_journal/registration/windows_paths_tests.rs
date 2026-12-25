use super::super::system::SystemRecovery;
use super::*;
use crate::setup::{definition::canonical, inventory::Inventory, model::RuntimeState};
use cortexkit_test_support::ScratchDir;
use serde_json::Map;
use std::{fs, path::PathBuf};

const PLATFORM: RuntimePlatform = RuntimePlatform::Windows;
const FILENAME: &str = "cortexkit-subc-daemon.xml";

#[derive(Default)]
struct Scheduler {
    xml: Option<String>,
    imports: Vec<PathBuf>,
}

impl CommandRunner for Scheduler {
    fn run(&mut self, program: &str, args: &[String]) -> Result<runtime::CommandResult, String> {
        let stdout = if program == "powershell.exe" {
            let script = args.last().unwrap();
            if runtime::asks_for_windows_task_state(program, args) {
                Some(
                    if self.xml.is_some() {
                        "Running"
                    } else {
                        "Missing"
                    }
                    .into(),
                )
            } else if script.contains("Export-ScheduledTask") {
                self.xml.clone()
            } else {
                assert!(script.contains("Set-ScheduledTask"), "{script}");
                let (_, rest) = script.split_once("Get-Content -LiteralPath '").unwrap();
                let (path, _) = rest.split_once("' -Raw -Encoding UTF8").unwrap();
                self.imports.push(PathBuf::from(path));
                self.xml = Some(fs::read_to_string(path).unwrap());
                Some(String::new())
            }
        } else {
            assert_eq!(program, "schtasks.exe");
            let args: Vec<_> = args.iter().filter(|arg| *arg != "/HRESULT").collect();
            assert_eq!(args[1], "/TN");
            assert_eq!(args[2], PLATFORM.identifier());
            match args[0].as_str() {
                "/Query" if *args.last().unwrap() == "/XML" => self.xml.clone(),
                "/Query" => self.xml.as_ref().map(|_| String::new()),
                "/Create" => {
                    assert_eq!(args[3], "/XML");
                    let copy = PathBuf::from(args[4]);
                    self.xml = Some(runtime::login_start::decode_task_xml(
                        &fs::read(&copy).unwrap(),
                    ));
                    // The copy is named after the definition and lies beside it.
                    self.imports
                        .push(copy.with_extension("").with_extension("xml"));
                    Some(String::new())
                }
                "/Delete" => self.xml.take(),
                "/End" | "/Change" => Some(String::new()),
                command => panic!("unexpected Task Scheduler command: {command}"),
            }
        };
        Ok(runtime::CommandResult {
            success: stdout.is_some(),
            exit_code: Some(i32::from(stdout.is_none())),
            stdout: stdout.unwrap_or_default(),
            stderr: String::new(),
        })
    }
}

struct Fixture {
    root: ScratchDir,
    home: PathBuf,
    old: PathBuf,
    new: RuntimePaths,
    inventory: Inventory,
    scheduler: Scheduler,
}

impl Fixture {
    fn new() -> Self {
        let root = ScratchDir::new("windows-definition-location");
        let home = root.join("profile");
        let data = root.join("override/cortexkit");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&data).unwrap();
        Self {
            root,
            old: home.join(FILENAME),
            new: runtime::runtime_paths(PLATFORM, &data.join("bin"), &home),
            home,
            inventory: Inventory::load(data.join("installer-manifest.json"), "windows-x64")
                .unwrap(),
            scheduler: Scheduler::default(),
        }
    }

    fn select(&mut self) -> Result<RuntimePaths, String> {
        let definition = runtime::windows_definition_path(
            &self.new,
            &self.home,
            &self.inventory,
            &mut self.scheduler,
        )?;
        Ok(RuntimePaths {
            definition,
            ..self.new.clone()
        })
    }

    fn desired(&self) -> String {
        runtime::desired_definition_checked(PLATFORM, &self.new).unwrap()
    }

    fn own(&mut self, path: &Path, xml: &str) {
        fs::write(path, xml).unwrap();
        self.inventory.record(
            "runtime-definition",
            path,
            Map::from_iter([(
                "definition_semantics".into(),
                canonical(PLATFORM, xml).unwrap().into(),
            )]),
        );
    }

    fn recovery<'a>(
        paths: &'a RuntimePaths,
        runner: &'a mut Scheduler,
    ) -> SystemRecovery<'a, Scheduler> {
        SystemRecovery {
            module_control: None,
            lifecycle: Lifecycle::Normal,
            executable: Path::new("ck.exe"),
            connection: None,
            platform: PLATFORM,
            paths,
            runner,
        }
    }
}

#[test]
fn windows_definition_location_fresh_setup_and_rollback() {
    let mut f = Fixture::new();
    let paths = f.select().unwrap();
    assert_eq!(
        paths.definition,
        f.root.join("override/cortexkit").join(FILENAME)
    );
    f.inventory.start_transaction().unwrap();
    let mut recovery = Fixture::recovery(&paths, &mut f.scheduler);
    recovery
        .service()
        .install_for_setup(&mut f.inventory)
        .unwrap();
    assert_eq!(
        f.scheduler.imports.as_slice(),
        std::slice::from_ref(&paths.definition)
    );
    assert_eq!(fs::read_to_string(&paths.definition).unwrap(), f.desired());
    assert!(!f.old.exists());
    assert_eq!(
        f.select().unwrap(),
        paths,
        "the receipt must outlive registration"
    );

    // The next process may not have a receipt yet. Rollback uses the path in
    // the journal even if the live task makes path selection fall back to home.
    let on_disk = Inventory::load_snapshot(f.inventory.manifest(), "windows-x64").unwrap();
    let fallback =
        runtime::windows_definition_path(&f.new, &f.home, &on_disk, &mut f.scheduler).unwrap();
    assert_eq!(fallback, f.old);
    let recovery_paths = RuntimePaths {
        definition: fallback,
        ..paths.clone()
    };
    let mut recovery = Fixture::recovery(&recovery_paths, &mut f.scheduler);
    f.inventory.undo_transaction(&mut recovery).unwrap();
    assert!(!paths.definition.exists());
    assert!(!f.old.exists());
    assert!(f.scheduler.xml.is_none());
    assert_eq!(f.select().unwrap(), paths);
}

#[test]
fn windows_definition_location_foreign_home_file_survives_fresh_setup() {
    let mut f = Fixture::new();
    let foreign = b"notes that do not belong to setup\r\n";
    fs::write(&f.old, foreign).unwrap();
    let paths = f.select().unwrap();
    f.inventory.start_transaction().unwrap();
    let mut recovery = Fixture::recovery(&paths, &mut f.scheduler);
    recovery
        .service()
        .install_for_setup(&mut f.inventory)
        .unwrap();
    f.inventory.commit_transaction(&mut recovery).unwrap();
    assert_eq!(
        f.scheduler.imports.as_slice(),
        std::slice::from_ref(&f.new.definition)
    );
    assert_eq!(fs::read(&f.old).unwrap(), foreign);
    assert_eq!(f.select().unwrap(), f.new);
}

#[test]
fn windows_definition_location_registered_task_without_receipt_uses_legacy_refusal() {
    let mut f = Fixture::new();
    f.scheduler.xml = Some(f.desired());
    let paths = f.select().unwrap();
    assert_eq!(paths.definition, f.old);
    let observed = runtime::observe(PLATFORM, &mut f.scheduler).unwrap();
    let state =
        runtime::definition_state(PLATFORM, &paths, observed, &mut f.scheduler, &f.inventory)
            .unwrap();
    assert!(
        matches!(state, RuntimeState::Unowned { reason } if reason.contains("registered service has no owned definition file"))
    );
}

#[test]
fn windows_definition_location_upgrade_and_journal_undo_keep_old_path() {
    let mut f = Fixture::new();
    let old = f.old.clone();
    let desired = f.desired();
    let earlier = desired.replace("<Count>255</Count>", "<Count>10</Count>");
    assert_ne!(earlier, desired);
    f.own(&old, &earlier);
    f.inventory.save().unwrap();
    assert_eq!(
        f.select().unwrap().definition,
        old,
        "an owned but unregistered definition stays put"
    );
    f.scheduler.xml = Some(earlier.clone());

    let paths = f.select().unwrap();
    assert_eq!(paths.definition, old);
    f.inventory.start_transaction().unwrap();
    let mut recovery = Fixture::recovery(&paths, &mut f.scheduler);
    recovery.service().install(&mut f.inventory).unwrap();
    assert_eq!(fs::read_to_string(&old).unwrap(), desired);
    assert_eq!(recovery.runner.xml.as_deref(), Some(desired.as_str()));
    f.inventory.undo_transaction(&mut recovery).unwrap();
    assert_eq!(fs::read_to_string(&old).unwrap(), earlier);
    assert_eq!(f.scheduler.xml.as_deref(), Some(earlier.as_str()));
    assert_eq!(f.scheduler.imports, [old.clone(), old.clone()]);
    assert!(!f.new.definition.exists());

    fs::write(&old, "edited by the owner").unwrap();
    assert_eq!(f.select().unwrap().definition, old);
    let mut recovery = Fixture::recovery(&paths, &mut f.scheduler);
    let error = recovery.service().install(&mut f.inventory).unwrap_err();
    assert!(error.contains("user-edited contents"), "{error}");
    assert_eq!(fs::read_to_string(old).unwrap(), "edited by the owner");
}

#[test]
fn windows_definition_location_both_owned_need_a_receipt_or_one_task_match() {
    let mut f = Fixture::new();
    let old = f.old.clone();
    let new = f.new.definition.clone();
    let desired = f.desired();
    let earlier = desired.replace("<Count>255</Count>", "<Count>10</Count>");
    assert_ne!(earlier, desired);
    f.own(&old, &earlier);
    f.own(&new, &desired);

    f.scheduler.xml = Some(earlier.clone());
    assert_eq!(f.select().unwrap().definition, old);
    f.scheduler.xml = Some(desired.clone());
    assert_eq!(f.select().unwrap().definition, new);

    for registered in [None, Some(desired.replace("ck-subc", "another-program"))] {
        f.scheduler.xml = registered;
        let error = f.select().unwrap_err();
        for path in [&old, &new] {
            assert!(error.contains(&path.display().to_string()), "{error}");
        }
    }
    // Both owned XML files may be identical; a matching export cannot tell
    // which path supplied the definition in that case.
    f.inventory.remove_owned_path("runtime-definition", &old);
    f.own(&old, &desired);
    f.scheduler.xml = Some(desired);
    let error = f.select().unwrap_err();
    assert!(error.contains(&old.display().to_string()), "{error}");
    assert!(error.contains(&new.display().to_string()), "{error}");

    f.inventory.record("runtime-registration", &old, Map::new());
    assert_eq!(f.select().unwrap().definition, old);
    assert!(f.scheduler.imports.is_empty());
}

#[test]
fn windows_definition_location_after_complete_removal_fresh_setup_uses_data_root() {
    let mut f = Fixture::new();
    let old = f.old.clone();
    let desired = f.desired();
    f.own(&old, &desired);
    f.inventory.record("runtime-registration", &old, Map::new());
    f.scheduler.xml = Some(desired);
    let paths = f.select().unwrap();
    f.inventory.start_transaction().unwrap();
    crate::setup::uninstall::uninstall(
        PLATFORM,
        &paths,
        None,
        &mut f.scheduler,
        &mut f.inventory,
        Path::new("settings"),
        &[],
    )
    .unwrap();
    let mut recovery = Fixture::recovery(&paths, &mut f.scheduler);
    f.inventory.commit_transaction(&mut recovery).unwrap();
    assert!(!old.exists());
    assert!(f.scheduler.xml.is_none());
    assert_eq!(f.select().unwrap(), f.new);
}
