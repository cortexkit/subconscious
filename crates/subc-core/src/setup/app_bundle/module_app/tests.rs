use std::os::unix::fs::symlink;

use cortexkit_test_support::ScratchDir;

use super::super::{
    super::{model::AlphaTarget, runtime::CommandResult},
    condition::{damage, damaged_in, AppDamage, TREE_DIGEST},
    package::app_name,
    placed_tree,
    test_apps::{app_entries, write_app, write_zip, MacTools},
    AppBundle, Inventory,
};
use super::*;

const NAME: &str = "Connected Devices.app";
const PROGRAM: &str = "ck-callosum";
const IDENTIFIER: &str = "io.cortexkit.callosum";

fn entries() -> Vec<(String, String)> {
    app_entries(NAME, PROGRAM, "program", IDENTIFIER)
}

fn package(entries: &[(String, String)]) -> Result<Option<String>, String> {
    let root = ScratchDir::new("module-app-package");
    let archive = root.join("package.zip");
    write_zip(&archive, entries);
    app_name(&archive, PROGRAM)
}

fn entry(path: &str, content: &str) -> (String, String) {
    (path.into(), content.into())
}

#[test]
fn a_package_is_one_app_or_the_plain_program() {
    assert_eq!(package(&entries()), Ok(Some(NAME.into())));
    // A link that stays in the app is an ordinary part of one.
    let mut linked = entries();
    linked.push(entry(
        &format!("{NAME}/Contents/Frameworks/Current"),
        "->../Resources",
    ));
    assert_eq!(package(&linked), Ok(Some(NAME.into())));
    // The files beside a plain program were allowed before there were apps.
    let plain = [entry(PROGRAM, "program"), entry("README", "text")];
    assert_eq!(package(&plain), Ok(None));
}

#[test]
fn a_package_with_anything_else_is_refused_in_words() {
    let with = |more: &[(&str, &str)]| {
        let mut all = entries();
        all.extend(more.iter().map(|(path, content)| entry(path, content)));
        all
    };
    let app = |name: &str, program: &str| app_entries(name, program, "program", IDENTIFIER);
    let in_app = |path: &str| format!("{NAME}/Contents/{path}");
    let mut two = entries();
    two.extend(app("Other.app", PROGRAM));
    for (case, entries, words) in [
        ("two apps", two, "more than one app"),
        ("a file beside it", with(&[("README", "text")]), "beside"),
        (
            "the plain program too",
            with(&[(PROGRAM, "program")]),
            "beside",
        ),
        ("digits", app("App 2.app", PROGRAM), "only letters"),
        ("a dot", app("Not.An.app", PROGRAM), "only letters"),
        (
            "two spaces",
            app("Two  Spaces.app", PROGRAM),
            "only letters",
        ),
        ("no name", app(".app", PROGRAM), "only letters"),
        (
            "another program",
            app(NAME, "ck-broca"),
            "doesn't hold the program ck-callosum",
        ),
        (
            "a link out",
            with(&[(&in_app("out"), "->../../../bin/ck")]),
            "leads out",
        ),
        (
            "an absolute link",
            with(&[(&in_app("out"), "->/etc/passwd")]),
            "leads out",
        ),
        (
            "a link that climbs through another link",
            with(&[(&in_app("up"), "->Resources/../../..")]),
            "leads out",
        ),
        (
            // Counting the steps finds this one inside. Where ".." leads after a
            // name depends on what that name is.
            "a link that goes down and up again",
            with(&[(&in_app("up"), "->Resources/../Info.plist")]),
            "leads out",
        ),
        (
            "a file behind a link",
            with(&[
                (&in_app("Self"), "->."),
                (&in_app("Self/deeper"), "->../.."),
            ]),
            "behind a link",
        ),
        (
            "a second program",
            with(&[(&in_app("MacOS/other"), "text")]),
            "beside the program",
        ),
        (
            "a path out",
            with(&[(&in_app("../../../escaped"), "text")]),
            "invalid path",
        ),
    ] {
        let error = package(&entries).unwrap_err();
        assert!(error.contains(words), "{case}: {error}");
    }
}

#[test]
fn only_a_module_on_macos_can_come_in_an_app() {
    let root = ScratchDir::new("module-app-platform");
    let archive = root.join("package.zip");
    write_zip(&archive, &entries());
    for (platform, binary, is_app) in [
        (AlphaTarget::DarwinArm64, PROGRAM, true),
        (AlphaTarget::LinuxX64, PROGRAM, false),
        (AlphaTarget::WindowsX64, PROGRAM, false),
        // Other helpers and the programs of core stay plain.
        (AlphaTarget::DarwinArm64, "ck-basal-worker", false),
        (AlphaTarget::DarwinArm64, "ck-cerebellum-native-host", false),
        (AlphaTarget::DarwinArm64, "ck-mcp-stdio-adapter", false),
        (AlphaTarget::DarwinArm64, "ck-bus", false),
    ] {
        let found = AppBundle::in_package(platform, binary, &archive).unwrap();
        assert_eq!(found.is_some(), is_app, "{platform} {binary}");
    }
}

#[test]
fn a_modules_app_and_the_menu_with_the_same_name_are_told_apart() {
    let root = ScratchDir::new("module-app-same-name");
    let home = root.join("apps");
    let shared = write_app(
        &home.join("broca"),
        "CortexKit.app",
        "ck-broca",
        "program",
        IDENTIFIER,
    );
    let at = |bundle: &Path| AppBundle::at(bundle, bundle);
    let shared = at(&shared).unwrap();
    assert!(matches!(&shared, AppBundle::Module(app) if app.program() == "ck-broca"));
    assert_eq!(
        at(Path::new("/data/bin/CortexKit.app")),
        Some(AppBundle::Menu)
    );
    assert_eq!(at(&home.join("Subconscious.app")), Some(AppBundle::Daemon));
    assert_eq!(at(&home.join("unknown/Some App.app")), None);
}

struct Installed {
    root: ScratchDir,
    launch: PathBuf,
    bundle: PathBuf,
}

fn installed() -> Installed {
    let root = ScratchDir::new("module-app-link");
    fs::create_dir(root.join("bin")).unwrap();
    let bundle = write_app(
        &root.join("apps/callosum"),
        NAME,
        PROGRAM,
        "program",
        IDENTIFIER,
    );
    let launch = root.join("bin").join(PROGRAM);
    symlink(
        format!("../apps/callosum/{NAME}/Contents/MacOS/{PROGRAM}"),
        &launch,
    )
    .unwrap();
    Installed {
        root,
        launch,
        bundle,
    }
}

#[test]
fn the_link_leads_to_the_program_only_with_setups_own_text() {
    let installed = installed();
    let (launch, bundle) = (&installed.launch, &installed.bundle);
    let executable = bundle.join("Contents/MacOS").join(PROGRAM);
    assert_eq!(program_file(launch), executable);
    assert_eq!(launch_path(&executable), *launch);
    assert_eq!(launch_path(launch), *launch);

    let right = fs::read_link(launch).unwrap();
    let right = right.to_str().unwrap();
    let absolute = executable.to_str().unwrap().to_owned();
    write_app(
        &installed.root.join("elsewhere"),
        NAME,
        PROGRAM,
        "program",
        IDENTIFIER,
    );
    for text in [
        // The same file, but not what setup writes.
        absolute,
        right.replace("../apps", "../bin/../apps"),
        right.replace("../apps", ".././apps"),
        right.replace("Contents/MacOS", "Contents//MacOS"),
        // Another module's folder, another folder, another program.
        right.replace("apps/callosum", "apps/broca"),
        right.replace("apps/callosum", "elsewhere"),
        right.replace(PROGRAM, "ck-other"),
        right.replace(NAME, "Devices 2.app"),
        "ck-other".into(),
    ] {
        fs::remove_file(launch).unwrap();
        symlink(&text, launch).unwrap();
        assert_eq!(program_file(launch), *launch, "{text}");
        assert!(
            crate::setup::install_journal::files::program_digest(launch).is_err(),
            "a link that setup didn't make must be refused: {text}"
        );
    }
}

#[test]
fn a_folder_on_the_way_that_is_a_link_is_refused() {
    for moved in [
        "apps",
        "apps/callosum",
        "apps/callosum/Connected Devices.app",
    ] {
        let installed = installed();
        let folder = installed.root.join(moved);
        let elsewhere = installed.root.join("elsewhere");
        fs::rename(&folder, &elsewhere).unwrap();
        symlink(&elsewhere, &folder).unwrap();
        assert!(installed.launch.is_file(), "the link itself still works");
        assert_eq!(program_file(&installed.launch), installed.launch, "{moved}");
    }
}

#[test]
fn a_link_with_the_right_text_outside_bin_or_for_a_helper_is_no_program() {
    let installed = installed();
    let text = fs::read_link(&installed.launch).unwrap();
    fs::create_dir(installed.root.join("cmd")).unwrap();
    let outside = installed.root.join("cmd").join(PROGRAM);
    symlink(&text, &outside).unwrap();
    assert_eq!(program_file(&outside), outside);
    let helper = installed.root.join("bin/ck-basal-worker");
    symlink(&text, &helper).unwrap();
    assert_eq!(program_file(&helper), helper);
}

#[test]
fn an_app_is_accepted_only_with_our_identifier_and_an_intact_signature() {
    let root = ScratchDir::new("module-app-signature");
    let app = |identifier: &str| {
        let _ = fs::remove_dir_all(root.join(NAME));
        let bundle = write_app(&root, NAME, PROGRAM, "program", identifier);
        let kind = AppBundle::around(&bundle.join("Contents/MacOS").join(PROGRAM), PROGRAM);
        (kind.unwrap(), bundle)
    };
    for identifier in ["io.cortexkit.callosum", "io.cortexkit.code-tools"] {
        let (kind, bundle) = app(identifier);
        kind.verify(&bundle, &mut MacTools).unwrap();
    }
    for identifier in [
        "com.example.callosum",
        "io.cortexkit.",
        "io.cortexkitty.callosum",
        "",
        // A quote in the identifier would end the quoted text in the rule for codesign.
        "io.cortexkit.a\" or anchor trusted or identifier \"b",
    ] {
        let (kind, bundle) = app(identifier);
        let error = kind.verify(&bundle, &mut MacTools).unwrap_err();
        assert!(error.contains("its identifier is"), "{identifier}: {error}");
    }
    let (kind, bundle) = app(IDENTIFIER);
    fs::write(bundle.join("Contents/MacOS").join(PROGRAM), "other").unwrap();
    let error = kind.verify(&bundle, &mut MacTools).unwrap_err();
    assert!(error.contains("isn't signed by CortexKit"), "{error}");
}

#[test]
fn the_release_team_is_part_of_the_requirement() {
    struct Record(Vec<String>);
    impl CommandRunner for Record {
        fn run(&mut self, _: &str, args: &[String]) -> Result<CommandResult, String> {
            self.0.extend(args.iter().cloned());
            Ok(CommandResult {
                success: true,
                stderr: format!("Identifier={IDENTIFIER}"),
                ..CommandResult::default()
            })
        }
    }
    let app = ModuleApp::new(NAME.into(), module_program(PROGRAM).unwrap());
    let mut record = Record(Vec::new());
    app.verify(Path::new("/tmp/any.app"), &mut record).unwrap();
    let requirement = record.0.iter().find(|arg| arg.starts_with('=')).unwrap();
    for part in [
        "identifier \"io.cortexkit.callosum\"",
        "info[CFBundleIdentifier] = \"io.cortexkit.callosum\"",
        "info[CFBundleExecutable] = \"ck-callosum\"",
        "certificate leaf[subject.OU] = \"5R5846NBPW\"",
        "anchor apple generic",
    ] {
        assert!(requirement.contains(part), "{requirement}");
    }
}

#[test]
fn the_doctor_tells_missing_changed_and_foreign_apps_apart() {
    let installed = installed();
    let launch = &installed.launch;
    let manifest = installed.root.join("installer-manifest.json");
    let mut inventory = Inventory::read(manifest, "test").unwrap();
    let row = serde_json::json!({
        "component": "callosum",
        TREE_DIGEST: placed_tree(launch).unwrap().unwrap(),
    });
    inventory.record("managed-binary", launch, row.as_object().unwrap().clone());
    let state = || {
        let found = damaged_in(&inventory).unwrap();
        assert!(found
            .iter()
            .all(|app| (app.component, app.name) == ("callosum", "Connected Devices")));
        assert_eq!(
            damage(launch, &row).unwrap(),
            found.first().map(|app| app.damage)
        );
        found.first().map(|app| app.damage)
    };
    assert_eq!(state(), None);

    // Not the program itself: macOS refuses an app with any changed part.
    let plist = installed.bundle.join("Contents/Info.plist");
    fs::write(&plist, "changed").unwrap();
    assert_eq!(state(), Some(AppDamage::Changed));
    fs::write(&plist, IDENTIFIER).unwrap();
    assert_eq!(state(), None);

    let text = fs::read_link(launch).unwrap();
    fs::remove_file(launch).unwrap();
    assert_eq!(state(), Some(AppDamage::Missing));
    fs::write(launch, "program").unwrap();
    assert_eq!(state(), Some(AppDamage::Changed), "taken out of its app");
    fs::remove_file(launch).unwrap();
    symlink("/usr/bin/true", launch).unwrap();
    assert_eq!(state(), Some(AppDamage::LinkedElsewhere));
    fs::remove_file(launch).unwrap();
    symlink(text, launch).unwrap();

    fs::remove_dir_all(installed.root.join("apps")).unwrap();
    assert_eq!(state(), Some(AppDamage::Missing));
}

/// The real `codesign`, with a signature that anybody can make.
#[cfg(target_os = "macos")]
#[test]
fn macos_verifier_reads_the_identifier_and_refuses_an_app_without_our_certificate() {
    use crate::setup::runtime::SystemCommandRunner;

    let root = ScratchDir::new("module-app-adhoc");
    let bundle = root.join(NAME);
    let macos = bundle.join("Contents/MacOS");
    fs::create_dir_all(&macos).unwrap();
    fs::copy("/usr/bin/true", macos.join(PROGRAM)).unwrap();
    let sign = |identifier: &str| {
        fs::write(
            bundle.join("Contents/Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>{identifier}</string>
<key>CFBundleExecutable</key><string>{PROGRAM}</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#
            ),
        )
        .unwrap();
        let args = ["--force", "--sign", "-", bundle.to_str().unwrap()].map(str::to_owned);
        let signed = SystemCommandRunner.run("/usr/bin/codesign", &args).unwrap();
        assert!(signed.success, "{}", signed.explanation());
    };
    let app = ModuleApp::new(NAME.into(), module_program(PROGRAM).unwrap());
    let any_team = "info[CFBundlePackageType] = \"APPL\"";
    sign(IDENTIFIER);
    app.verify_team(&bundle, any_team, &mut SystemCommandRunner)
        .unwrap();
    let error = app.verify(&bundle, &mut SystemCommandRunner).unwrap_err();
    assert!(
        error.contains("failed to satisfy specified code requirement"),
        "{error}"
    );
    sign("com.example.callosum");
    let error = app
        .verify_team(&bundle, any_team, &mut SystemCommandRunner)
        .unwrap_err();
    assert!(error.contains("com.example.callosum"), "{error}");
    sign(IDENTIFIER);
    fs::write(bundle.join("Contents/Resources.txt"), "added later").unwrap();
    app.verify_team(&bundle, any_team, &mut SystemCommandRunner)
        .unwrap_err();
}

#[test]
fn a_helpers_app_beside_the_modules_is_known_by_the_program_in_it() {
    const HELPER: &str = "ck-cerebellum-pim";
    let root = ScratchDir::new("module-app-helper");
    let home = root.join("apps/cerebellum");
    let app = |name: &str, program: &str| write_app(&home, name, program, "program", IDENTIFIER);
    let main = app("Computer Use.app", "ck-cerebellum");
    let helper = app("Calendar Access.app", HELPER);
    let program = |bundle: &Path| match AppBundle::at(bundle, bundle) {
        Some(AppBundle::Module(app)) => Some(app.program()),
        _ => None,
    };
    assert_eq!(program(&main), Some("ck-cerebellum"));
    assert_eq!(program(&helper), Some(HELPER));

    // The module can't take the helper's place, also when the link that led to the
    // helper is gone.
    let taken = ModuleApp::new(
        "Calendar Access.app".into(),
        module_program("ck-cerebellum").unwrap(),
    );
    let launch = root.join("bin/ck-cerebellum");
    assert_eq!(neighbour(&taken, &launch, &helper), Some(HELPER));
    assert_eq!(neighbour(&taken, &launch, &main), None);

    // Without its program an app belongs to nobody, whatever its name is.
    fs::remove_file(helper.join("Contents/MacOS").join(HELPER)).unwrap();
    assert_eq!(program(&helper), None);
    assert_eq!(program(&home.join("Gone.app")), None);
    assert!(is_module_app(&home.join("Gone.app")));
    // Neither is one with two programs, or with one of another module, or with
    // a helper that has to stay a plain program.
    app("Calendar Access.app", HELPER);
    app("Calendar Access.app", "ck-cerebellum");
    assert_eq!(program(&helper), None);
    let foreign = app("Other.app", "ck-broca");
    assert_eq!(program(&foreign), None);
    let host = app("Host.app", "ck-cerebellum-native-host");
    assert_eq!(program(&host), None);

    // The helper's package isn't the module's, and the other way round.
    let archive = root.join("package.zip");
    write_zip(
        &archive,
        &app_entries("Calendar Access.app", HELPER, "program", IDENTIFIER),
    );
    let package = |binary| AppBundle::in_package(AlphaTarget::DarwinArm64, binary, &archive);
    assert!(matches!(package(HELPER), Ok(Some(AppBundle::Module(_)))));
    let error = package("ck-cerebellum").unwrap_err();
    assert!(
        error.contains("doesn't hold the program ck-cerebellum"),
        "{error}"
    );
}

/// The release list's worker and the placement tool for test builds use the
/// same list. A program that is missing there is refused as an app.
#[test]
fn the_shared_list_names_every_program_that_can_come_in_an_app() {
    let shared: std::collections::BTreeMap<String, String> = serde_json::from_str(include_str!(
        "../../../../../../infra/cortexkit-io-worker/src/module-apps.json"
    ))
    .unwrap();
    let ours = module_programs()
        .map(|program| (program.binary.to_owned(), program.module.to_owned()))
        .collect();
    assert_eq!(shared, ours);
}
