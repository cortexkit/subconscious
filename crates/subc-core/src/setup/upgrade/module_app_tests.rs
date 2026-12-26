//! A module's program moves into an app, from app to app and back again, with
//! the real update and the real undo. Only the macOS tools and the service are
//! stand-ins.

use super::*;
use crate::setup::{
    app_bundle::{
        linked_app, program_file,
        test_apps::{app_entries, tree, write_zip, MacTools},
        TREE_DIGEST,
    },
    execute_upgrade,
    install_journal::files,
    install_lock, menu_lifecycle,
    model::PlatformObservation,
    plan_upgrade,
    runtime::{CommandResult, CommandRunner},
    test_exec::write_executable,
    upgrade_backup::plan_backup_at,
};
use crate::window::{RevertOutcome, Windows};
use serde_json::json;

const FIRST: &str = "Connected Devices.app";
const SECOND: &str = "Paired Computers.app";

/// `None` is the plain program.
type Form = Option<&'static str>;

fn script(binary: &str, version: &str) -> String {
    format!("#!/bin/sh\necho '{binary} {version}'\n")
}

/// The service, reduced to what an update asks it about one module.
#[derive(Clone)]
struct Service {
    root: PathBuf,
    module: &'static str,
    binary: &'static str,
}

impl Service {
    fn file(&self, name: &str) -> PathBuf {
        self.root.join("service").join(name)
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.file(name)).unwrap_or_default()
    }

    fn start(&self) {
        let count = self.read("starts").len();
        fs::write(self.file("starts"), "x".repeat(count + 1)).unwrap();
        // The service opens the path in `bin/`, whatever it leads to.
        let program = fs::read(self.root.join("bin").join(self.binary)).unwrap();
        fs::write(self.file("running"), program).unwrap();
    }
}

impl CommandRunner for Service {
    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
        if let Some(answer) = MacTools::answer(program, args) {
            return answer;
        }
        if self.file("restart-asked").exists() {
            fs::remove_file(self.file("restart-asked")).unwrap();
            self.start();
        }
        let running = self.file("running").exists();
        let args = args.iter().map(String::as_str).collect::<Vec<_>>();
        let stdout = match args.as_slice() {
            ["--json", "catalog"] => "[]".into(),
            ["--json", "module", "list"] => json!({"modules": [{
                "module_id": self.module, "enabled": running, "live": running,
                "configured_enabled": true, "state": if running { "running" } else { "stopped" },
            }]})
            .to_string(),
            ["--json", "module", "status", _] => json!({
                "module": {"live": running, "enabled": running, "state": "running"},
                "health": {"status": "healthy"},
            })
            .to_string(),
            ["--json", "provenance", _] => {
                let observed = if running {
                    let installed =
                        fs::read_to_string(self.root.join("bin").join(self.binary)).ok();
                    let same = installed.as_deref() == Some(self.read("running").as_str());
                    let pid = self.read("starts").len();
                    json!({
                        "pid": pid, "spawned_at_ms": pid,
                        "running_image": {"status": if same { "match" } else { "mismatch" }},
                    })
                } else {
                    json!({"running_image": {"reason": "not_running"}})
                };
                json!({"modules": [{"module_id": self.module, "daemon_observed": observed}]})
                    .to_string()
            }
            ["module", "stop", _] => {
                fs::remove_file(self.file("running")).unwrap();
                String::new()
            }
            ["module", "start", _] => {
                self.start();
                String::new()
            }
            ["--user", "is-active", ..] => "active".into(),
            ["--user", "is-enabled", ..] => "enabled".into(),
            ["print", ..] => "state = running".into(),
            ["print-disabled", ..] => "{}".into(),
            _ => panic!("unexpected command {program} {args:?}"),
        };
        Ok(CommandResult {
            success: true,
            exit_code: Some(0),
            stdout,
            ..CommandResult::default()
        })
    }
}

struct Mac {
    root: PathBuf,
    _scratch: cortexkit_test_support::ScratchDir,
    service: Service,
    module: UpgradeTarget,
    /// Each helper beside the program, and the app it comes in, if any.
    helpers: Vec<(UpgradeTarget, Form)>,
    running: bool,
}

impl Mac {
    /// An installation with the plain program of version 1.0.0.
    fn new(binary: &'static str, helpers: &[(&'static str, Form)], running: bool) -> Self {
        let scratch = tests::fixture_dir("module-app-upgrade");
        let root = fs::canonicalize(scratch.path()).unwrap();
        for folder in ["bin", "service", "releases"] {
            fs::create_dir(root.join(folder)).unwrap();
        }
        let module = tests::upgrade_target(binary);
        let mac = Self {
            service: Service {
                root: root.clone(),
                module: module.module_id().unwrap(),
                binary,
            },
            root,
            _scratch: scratch,
            module,
            helpers: helpers
                .iter()
                // The roster of the computer that runs the test can lack them.
                .map(|&(binary, form)| {
                    let helper = UpgradeTarget {
                        component: module.component,
                        binary,
                        module_id: None,
                    };
                    (helper, form)
                })
                .collect(),
            running,
        };
        let mut inventory =
            Inventory::load(mac.root.join("installer-manifest.json"), "darwin-arm64").unwrap();
        for target in mac.targets() {
            let path = mac.root.join("bin").join(target.binary);
            write_executable(&path, script(target.binary, "1.0.0").as_bytes());
            let row = json!({
                "component": target.component.label(), "version": "1.0.0",
                "sha256": files::digest(&path).unwrap(), "archive_sha256": "11".repeat(32),
            });
            inventory.record("managed-binary", &path, row.as_object().unwrap().clone());
        }
        let config = mac.root.join("subc.jsonc");
        // Without its own data home, the undo would read this computer's real one.
        let settings = json!({
            "version": 1, "modules": {},
            "storage": {"backend": "sqlite", "data_home": mac.root.join("data")},
        });
        fs::write(&config, settings.to_string()).unwrap();
        inventory.record("configuration", &config, serde_json::Map::new());
        inventory.save().unwrap();
        // `ck module restart` is a real process; everything else is asked here.
        write_executable(
            &mac.root.join("ck"),
            b"#!/bin/sh\ntouch \"$(dirname \"$0\")/service/restart-asked\"\necho '{\"applied\":true}'\n",
        );
        if running {
            mac.service.start();
        }
        mac
    }

    fn targets(&self) -> Vec<UpgradeTarget> {
        let helpers = self.helpers.iter().map(|(helper, _)| *helper);
        helpers.chain([self.module]).collect()
    }

    fn launch(&self) -> PathBuf {
        self.root.join("bin").join(self.module.binary)
    }

    /// The form of `target` in a release that brings the module as `form`. The
    /// first installation has only plain programs.
    fn form_of(&self, target: UpgradeTarget, form: Form, version: &str) -> Form {
        let helper = self.helpers.iter().find(|(helper, _)| *helper == target);
        match helper {
            Some((_, own)) => own.filter(|_| version != "1.0.0"),
            None => form,
        }
    }

    /// The release list with one version of the module.
    fn release(&self, version: &str, form: Form) -> ReleaseIndex {
        let mut assets = serde_json::Map::new();
        for target in self.targets() {
            let archive = self
                .root
                .join(format!("releases/{}-{version}.zip", target.binary));
            let content = script(target.binary, version);
            match self.form_of(target, form, version) {
                Some(name) => write_zip(
                    &archive,
                    &app_entries(name, target.binary, &content, "io.cortexkit.test"),
                ),
                None => write_zip(&archive, &[(target.binary.to_owned(), content)]),
            }
            assets.insert(
                target.binary.into(),
                json!({
                    "url": format!("file://{}", archive.display()),
                    "sha256": files::digest(&archive).unwrap(),
                    "bytes": fs::metadata(&archive).unwrap().len(),
                }),
            );
        }
        serde_json::from_value(json!({
            "schema": 1, "channel": "alpha", "generated_at_ms": 0,
            "components": {self.module.component.label(): {
                "release": format!("v{version}"), "version": version,
                "assets": {"darwin-arm64": assets},
            }},
        }))
        .unwrap()
    }

    fn backend(&self, index: &ReleaseIndex, version: &str) -> SystemUpgradeBackend {
        let mut backend = tests::managed_backend(
            &self.root.join("service"),
            self.module,
            &self.root.join("unused"),
        );
        backend.platform = AlphaTarget::DarwinArm64;
        backend.runner = Box::new(self.service.clone());
        backend.executable = self.root.join("ck");
        backend.config_path = self.root.join("subc.jsonc");
        backend.assets = ReleaseUpgradeAssetFetcher::from_index(index.clone());
        backend.inventory = Inventory::load_locked(
            self.root.join("installer-manifest.json"),
            "darwin-arm64",
            "module app test",
            install_lock::WAIT,
        )
        .unwrap();
        backend.targets.clear();
        for target in self.targets() {
            let destination = self.root.join("bin").join(target.binary);
            let installed_archive_sha256 =
                inventory_string(&backend.inventory, &destination, "archive_sha256");
            backend.targets.insert(
                target.label().into(),
                ManagedUpgradeTarget {
                    target,
                    destination,
                    installed_version: "before".into(),
                    installed_archive_sha256,
                    registration_channel_missing: false,
                    waiting_archive_sha256: None,
                },
            );
            backend.set_expected_version(target, version.into());
        }
        if self.running {
            backend.set_supervised_modules([self.service.module.to_owned()].into());
        }
        backend
    }

    fn upgrade(&self, version: &str, form: Form) {
        self.try_upgrade(version, form).unwrap();
        self.assert_installed(version, form);
    }

    fn try_upgrade(&self, version: &str, form: Form) -> Result<(), String> {
        let index = self.release(version, form);
        let mut backend = self.backend(&index, version);
        let mut observed = UpgradeObserved::for_roster(self.targets());
        observed.platform = PlatformObservation::Supported(AlphaTarget::DarwinArm64);
        observed.supervised_modules = backend.supervised_modules.clone();
        for target in self.targets() {
            observed.targets.insert(
                target.label().into(),
                UpgradeState::UpdateAvailable {
                    from: "before".into(),
                    to: version.into(),
                    reason: None,
                },
            );
        }
        let plan = plan_upgrade(&observed);
        assert!(plan.is_authorized(), "{}", plan.render());
        let discovered = backend.targets.values().cloned().collect::<Vec<_>>();
        let backup = plan_backup_at(
            self.root.clone(),
            &backend.inventory,
            &plan,
            &discovered,
            &index,
            None,
            false,
        )
        .unwrap();
        backup
            .apply(None, true, || {
                execute_upgrade(&plan, &mut backend)
                    .map(drop)
                    .map_err(|error| {
                        if backend.inventory.transaction_is_open() {
                            backend.close_upgrade_journal(false).unwrap();
                        }
                        error.to_string()
                    })
            })
            .unwrap()
            .result
    }

    fn undo(&self) {
        let result = Windows::at(&self.root, None)
            .unwrap()
            .undo_with_test_stack();
        assert_eq!(
            result.outcome,
            RevertOutcome::Reverted,
            "{}",
            result.human()
        );
        if self.running {
            self.service.start();
        }
    }

    fn assert_installed(&self, version: &str, form: Form) {
        let launch = self.launch();
        let context = format!("{version} as {form:?}");
        assert_eq!(binary_version(&launch).unwrap(), version, "{context}");
        let app = linked_app(&launch);
        assert_eq!(
            app.as_ref().map(|app| app.bundle.clone()),
            form.map(|name| self.root.join("apps").join(self.service.module).join(name)),
            "{context}"
        );
        assert_eq!(launch.is_symlink(), form.is_some(), "{context}");

        // Nothing is left of any other form or of the work itself.
        let apps = fs::read_dir(self.root.join("apps").join(self.service.module))
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let apps = BTreeSet::from_iter(apps);
        let expected = self
            .targets()
            .into_iter()
            .filter_map(|target| self.form_of(target, form, version))
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        assert_eq!(apps, expected, "{context}");
        let mut bin = tree(&self.root.join("bin"))
            .into_iter()
            .map(|(path, _)| path.to_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        bin.sort();
        let mut expected = self
            .targets()
            .iter()
            .map(|target| target.binary.to_owned())
            .collect::<Vec<_>>();
        expected.sort();
        assert_eq!(bin, expected, "{context}");
        for (helper, _) in &self.helpers {
            let path = self.root.join("bin").join(helper.binary);
            let own = self.form_of(*helper, form, version);
            assert_eq!(
                linked_app(&path).map(|app| app.bundle),
                own.map(|name| self.root.join("apps").join(self.service.module).join(name)),
                "{context}"
            );
            assert_eq!(path.is_symlink(), own.is_some(), "{context}");
            assert_eq!(
                fs::read_to_string(path).unwrap(),
                script(helper.binary, version),
                "{context}"
            );
        }

        let inventory =
            Inventory::load_snapshot(self.root.join("installer-manifest.json"), "test").unwrap();
        let row = inventory
            .entry_for_path("managed-binary", &launch)
            .unwrap_or_else(|| panic!("{context}: no longer in the inventory"));
        assert_eq!(
            row["sha256"].as_str(),
            files::digest(&program_file(&launch)).unwrap().as_deref(),
            "{context}"
        );
        assert_eq!(row[TREE_DIGEST].is_string(), form.is_some(), "{context}");
    }
}

/// Every way between the forms, each taken back at once.
fn each_way_and_back(binary: &'static str, helpers: &[(&'static str, Form)], running: bool) {
    let mac = Mac::new(binary, helpers, running);
    mac.assert_installed("1.0.0", None);
    let mut before = ("1.0.0", None);
    for (version, form) in [
        ("2.0.0", Some(FIRST)),
        ("3.0.0", Some(FIRST)),
        ("4.0.0", Some(SECOND)),
        ("5.0.0", None),
        ("6.0.0", Some(FIRST)),
    ] {
        mac.upgrade(version, form);
        mac.undo();
        mac.assert_installed(before.0, before.1);
        // And the same update once more after its undo.
        mac.upgrade(version, form);
        before = (version, form);
    }
}

#[test]
fn a_running_module_moves_between_all_forms_and_back() {
    each_way_and_back("ck-callosum", &[], true);
}

#[test]
fn a_module_with_a_helper_moves_between_all_forms_and_back() {
    each_way_and_back("ck-basal", &[("ck-basal-worker", None)], true);
}

#[test]
fn a_stopped_module_with_a_helper_moves_between_all_forms_and_back() {
    each_way_and_back("ck-basal", &[("ck-basal-worker", None)], false);
}

const CEREBELLUM_HELPERS: [(&str, Form); 3] = [
    ("ck-cerebellum-native-host", None),
    ("ck-cerebellum-pim", Some("Calendar Access.app")),
    ("ck-cerebellum-fda", Some("Mail Access.app")),
];

#[test]
fn a_module_beside_its_helpers_apps_moves_between_all_forms_and_back() {
    each_way_and_back("ck-cerebellum", &CEREBELLUM_HELPERS, true);
}

#[test]
fn a_helper_can_stay_a_plain_program_beside_the_app_of_another() {
    let mut helpers = CEREBELLUM_HELPERS;
    helpers[2].1 = None;
    each_way_and_back("ck-cerebellum", &helpers, false);
}

#[test]
fn a_module_cannot_take_the_name_of_its_helpers_app() {
    let mac = Mac::new("ck-cerebellum", &CEREBELLUM_HELPERS, false);
    mac.upgrade("2.0.0", Some(FIRST));
    let error = mac
        .try_upgrade("3.0.0", Some("Mail Access.app"))
        .unwrap_err();
    assert!(error.contains("is the app of ck-cerebellum-fda"), "{error}");
    mac.assert_installed("2.0.0", Some(FIRST));
}

#[test]
fn several_updates_in_a_row_are_undone_one_by_one_down_to_the_plain_program() {
    let mac = Mac::new("ck-callosum", &[], true);
    let versions = [
        ("1.0.0", None),
        ("2.0.0", Some(FIRST)),
        ("3.0.0", Some(FIRST)),
        ("4.0.0", Some(SECOND)),
        ("5.0.0", None),
        ("6.0.0", Some(SECOND)),
    ];
    for (version, form) in &versions[1..] {
        mac.upgrade(version, *form);
    }
    for (version, form) in versions[..5].iter().rev() {
        mac.undo();
        mac.assert_installed(version, *form);
    }
    assert!(
        !mac.root.join("apps").exists(),
        "nothing of an app may be left beside the plain program"
    );
    let kept = tree(&mac.root.join("windows"))
        .into_iter()
        .filter(|(path, _)| path.components().any(|part| part.as_os_str() == "aside"))
        .collect::<Vec<_>>();
    assert_eq!(kept, [], "the undo kept an app that it took away");
}

#[test]
fn a_refused_app_leaves_the_running_plain_program_alone() {
    let mac = Mac::new("ck-callosum", &[], true);
    // Somebody else's folder at the place of the app.
    let taken = mac.root.join("apps/callosum").join(FIRST);
    fs::create_dir_all(&taken).unwrap();
    fs::write(taken.join("mine"), "not setup's").unwrap();
    let error = mac.try_upgrade("2.0.0", Some(FIRST)).unwrap_err();
    assert!(error.contains("is not owned by setup"), "{error}");
    assert!(!mac.launch().is_symlink());
    assert_eq!(binary_version(&mac.launch()).unwrap(), "1.0.0");
    assert_eq!(
        fs::read_to_string(taken.join("mine")).unwrap(),
        "not setup's"
    );
}

#[test]
fn an_undo_refuses_an_app_that_somebody_changed() {
    let mac = Mac::new("ck-callosum", &[], true);
    mac.upgrade("2.0.0", Some(FIRST));
    let app = linked_app(&mac.launch()).unwrap().bundle;
    fs::write(app.join("Contents/Info.plist"), "changed").unwrap();
    let result = Windows::at(&mac.root, None).unwrap().undo_with_test_stack();
    assert_eq!(result.outcome, RevertOutcome::RefusedBeforeChange);
    assert!(mac.launch().is_symlink());
}

/// The menu's app has this name, too, and an undo that removes the menu first asks
/// it to end.
#[test]
fn an_app_with_the_name_of_the_menus_is_not_taken_for_it() {
    let mac = Mac::new("ck-engram", &[], true);
    mac.upgrade("2.0.0", Some("CortexKit.app"));
    mac.undo();
    mac.assert_installed("1.0.0", None);

    let home = mac.root.join("apps/engram/CortexKit.app");
    assert_eq!(menu_lifecycle::program_at_removal(&home, true), None);
    let menu = mac.root.join("bin/CortexKit.app");
    assert_eq!(
        menu_lifecycle::program_at_removal(&menu, true),
        Some(menu.join("Contents/MacOS/ck-menu"))
    );
}
