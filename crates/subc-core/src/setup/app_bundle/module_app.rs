//! The app that a module's program lies in on macOS.

use super::{components, fs, Component, Part, Path, PathBuf};
#[cfg(unix)]
use super::{CommandRunner, RELEASE_TEAM};

const APPS: &str = "apps";
#[cfg(unix)]
const IDENTIFIERS: &str = "io.cortexkit.";

/// Helpers that can come in an app of their own. macOS asks a person separately
/// for each of them, so each needs its own name and identifier. Every other
/// helper stays a plain program, because it never asks for anything.
const HELPERS: [(Component, &str); 2] = [
    (Component::Cerebellum, components::CEREBELLUM_PIM),
    (Component::Cerebellum, components::CEREBELLUM_FDA),
];

/// A program that can lie in an app, and the module it belongs to: the program
/// that the service starts, or one of [`HELPERS`]. Commands, other helpers and
/// the programs of core always stay plain programs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ModuleProgram {
    pub(super) component: Component,
    binary: &'static str,
    module: &'static str,
}

pub(super) fn module_programs() -> impl Iterator<Item = ModuleProgram> {
    Component::ALL
        .into_iter()
        .filter_map(|component| Some((component, components::module_program(component)?)))
        .chain(HELPERS)
        .filter_map(|(component, binary)| {
            Some(ModuleProgram {
                component,
                binary,
                module: components::supervised_module_id(components::module_program(component)?)?,
            })
        })
}

pub(super) fn module_program(binary: &str) -> Option<ModuleProgram> {
    module_programs().find(|program| program.binary == binary)
}

/// The app's name and the module's id, if `bundle` is a place for a module's
/// app. Which program it is for can't be told from the place alone.
fn module_place(bundle: &Path) -> Option<(&str, &str)> {
    let name = bundle
        .file_name()?
        .to_str()
        .filter(|name| valid_name(name))?;
    let folder = bundle.parent()?;
    if folder.parent()?.file_name()? != APPS {
        return None;
    }
    let module = folder.file_name()?.to_str()?;
    module_programs()
        .any(|program| program.module == module)
        .then_some((name, module))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::setup) struct ModuleApp {
    /// With `.app`.
    name: String,
    program: ModuleProgram,
}

/// macOS shows an app's folder name to people, and the name becomes part of a
/// path and of a link. Letters and single spaces between them are enough.
pub(super) fn valid_name(name: &str) -> bool {
    name.strip_suffix(".app").is_some_and(|title| {
        title
            .split(' ')
            .all(|word| !word.is_empty() && word.bytes().all(|byte| byte.is_ascii_alphabetic()))
    })
}

impl ModuleApp {
    pub(super) fn new(name: String, program: ModuleProgram) -> Self {
        Self { name, program }
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    pub(super) fn program(&self) -> &'static str {
        self.program.binary
    }

    /// The app whose place under `apps/<module id>/` is `bundle`. A module can
    /// have several apps there, so the one program in `contents` decides which
    /// it is. `contents` is the app itself or a copy of it that lies elsewhere.
    pub(super) fn at(bundle: &Path, contents: &Path) -> Option<Self> {
        let (name, module) = module_place(bundle)?;
        let mut programs = fs::read_dir(contents.join("Contents/MacOS")).ok()?;
        let program = programs.next()?.ok()?.file_name();
        if programs.next().is_some() {
            return None;
        }
        let program = module_program(program.to_str()?)?;
        (program.module == module).then(|| Self::new(name.to_owned(), program))
    }

    pub(super) fn around(candidate: &Path, binary: &str) -> Option<Self> {
        let program = module_program(binary)?;
        let bundle = candidate.ancestors().nth(3)?;
        let name = bundle
            .file_name()?
            .to_str()
            .filter(|name| valid_name(name))?;
        (bundle.join("Contents/MacOS").join(program.binary) == candidate)
            .then(|| Self::new(name.to_owned(), program))
    }

    /// Where this app lies in the installation that has the program's link at
    /// `launch`.
    pub(in crate::setup) fn place(&self, launch: &Path) -> Option<PathBuf> {
        Some(
            launch
                .parent()?
                .parent()?
                .join(APPS)
                .join(self.program.module)
                .join(&self.name),
        )
    }

    /// What the link at `bin/<program>` says. It is relative, so that a data
    /// folder that is moved or restored elsewhere still works.
    pub(in crate::setup) fn link_text(&self) -> PathBuf {
        PathBuf::from("..")
            .join(APPS)
            .join(self.program.module)
            .join(&self.name)
            .join("Contents/MacOS")
            .join(self.program.binary)
    }

    /// Check that the app is signed as one of ours: by the release team, for
    /// this very program, and under an identifier of CortexKit. macOS keeps a
    /// person's answers under that identifier.
    #[cfg(unix)]
    pub(super) fn verify<R: CommandRunner + ?Sized>(
        &self,
        bundle: &Path,
        runner: &mut R,
    ) -> Result<(), String> {
        self.verify_team(bundle, &team(), runner)
    }

    #[cfg(unix)]
    fn verify_team<R: CommandRunner + ?Sized>(
        &self,
        bundle: &Path,
        team: &str,
        runner: &mut R,
    ) -> Result<(), String> {
        let refusal =
            |detail: String| format!("refusal: {} isn't signed by CortexKit: {detail}", self.name);
        let path = bundle.to_string_lossy().into_owned();
        let shown = runner.run(
            "/usr/bin/codesign",
            &["--display".into(), "--verbose=1".into(), path.clone()],
        )?;
        if !shown.success {
            return Err(refusal(shown.explanation()));
        }
        // codesign describes a signature on stderr.
        let identifier = shown
            .stderr
            .lines()
            .find_map(|line| line.strip_prefix("Identifier="))
            .unwrap_or_default();
        let ours = identifier.strip_prefix(IDENTIFIERS).is_some_and(|rest| {
            rest.starts_with(|first: char| first.is_ascii_alphanumeric())
                && rest
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
        });
        if !ours {
            return Err(refusal(format!("its identifier is {identifier:?}")));
        }
        // The identifier read above can be trusted only because the same
        // requirement names it again.
        let requirement = format!(
            "=identifier \"{identifier}\" and info[CFBundleIdentifier] = \"{identifier}\" and info[CFBundleExecutable] = \"{}\" and {team}",
            self.program.binary
        );
        let checked = runner.run(
            "/usr/bin/codesign",
            &[
                "--verify".into(),
                "--strict".into(),
                "-R".into(),
                requirement,
                path,
            ],
        )?;
        if checked.success {
            Ok(())
        } else {
            Err(refusal(checked.explanation()))
        }
    }
}

/// Test builds can name another rule, because tests have no release certificate.
#[cfg(unix)]
fn team() -> String {
    #[cfg(feature = "test-support")]
    if let Ok(rule) = std::env::var("CK_TEST_MACOS_MODULE_REQUIREMENT") {
        return rule;
    }
    RELEASE_TEAM.into()
}

/// The app of one installed module.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::setup) struct InstalledApp {
    pub app: ModuleApp,
    pub bundle: PathBuf,
    pub executable: PathBuf,
}

/// Only macOS has these links. Unit tests check the rules on every system.
pub(super) fn links_are_used() -> bool {
    cfg!(all(unix, any(test, target_os = "macos")))
}

/// The app that the program at `path` lies in, or `None` if `path` isn't a link
/// that setup places for it. The link must have exactly the text that setup
/// writes, and no folder on the way may lead elsewhere. The app itself can be
/// missing: then the program is missing too, and a repair puts both back.
pub(in crate::setup) fn linked_app(path: &Path) -> Option<InstalledApp> {
    if !links_are_used() {
        return None;
    }
    let program = module_program(path.file_name()?.to_str()?)?;
    let home = path.parent()?;
    if home.file_name()? != "bin" {
        return None;
    }
    let text = fs::read_link(path).ok()?;
    let name = text.components().nth(3).and_then(|part| match part {
        Part::Normal(name) => name.to_str().filter(|name| valid_name(name)),
        _ => None,
    })?;
    let app = ModuleApp::new(name.to_owned(), program);
    // Paths compare by their parts; the text must match byte for byte.
    if app.link_text().as_os_str() != text.as_os_str() {
        return None;
    }
    let bundle = app.place(path)?;
    let executable = bundle.join("Contents/MacOS").join(program.binary);
    let folders = executable.ancestors().skip(1).take(5);
    for folder in folders {
        match fs::symlink_metadata(folder) {
            Ok(info) if info.is_dir() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return None,
        }
    }
    Some(InstalledApp {
        app,
        bundle,
        executable,
    })
}

/// The file that is the program at `path`: `path` itself, or the program in the
/// app that setup's own link leads to. Any other link comes back unchanged, so
/// that the caller's check for a plain file refuses it as before.
pub(crate) fn program_file(path: &Path) -> PathBuf {
    linked_app(path).map_or_else(|| path.to_owned(), |installed| installed.executable)
}

/// The path in `bin/` under which the service starts the program at `path`: the
/// link for a program inside a module's app, otherwise `path` itself.
pub(crate) fn launch_path(path: &Path) -> PathBuf {
    let launch = || {
        let bundle = path.ancestors().nth(3)?;
        let (_, module) = module_place(bundle)?;
        let program = module_program(path.file_name()?.to_str()?)?;
        let inside = bundle.join("Contents/MacOS").join(program.binary);
        (program.module == module && inside == path)
            .then(|| Some(bundle.ancestors().nth(3)?.join("bin").join(program.binary)))?
    };
    launch().unwrap_or_else(|| path.to_owned())
}

/// Where the program lies inside the module's app that has its place at
/// `bundle`, and is itself or as a copy at `contents`.
pub(crate) fn module_app_program(bundle: &Path, contents: &Path) -> Option<PathBuf> {
    let app = ModuleApp::at(bundle, contents)?;
    Some(Path::new("Contents/MacOS").join(app.program.binary))
}

/// Whether `bundle` is a place for a module's app, also when nothing is there.
pub(crate) fn is_module_app(bundle: &Path) -> bool {
    module_place(bundle).is_some()
}

/// Another program of the same module whose app is at `bundle`. Two programs
/// can't share a place, and neither may replace the other's app.
pub(super) fn neighbour(app: &ModuleApp, launch: &Path, bundle: &Path) -> Option<&'static str> {
    if let Some(found) = ModuleApp::at(bundle, bundle) {
        if found.program != app.program {
            return Some(found.program.binary);
        }
    }
    module_programs()
        .filter(|other| other.module == app.program.module && *other != app.program)
        .find(|other| {
            linked_app(&launch.with_file_name(other.binary))
                .is_some_and(|installed| installed.bundle == bundle)
        })
        .map(|other| other.binary)
}

/// Remove `apps/<module id>/` once no app is in it, with the working folders
/// that an interrupted undo left there. The caller holds the install lock.
pub(crate) fn remove_empty_home(bundle: &Path) {
    if !is_module_app(bundle) {
        return;
    }
    let Some(folder) = bundle.parent() else {
        return;
    };
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(".ck-window-"))
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    // Removing a folder fails while something is in it, and that is wanted.
    if fs::remove_dir(folder).is_ok() {
        if let Some(apps) = folder.parent() {
            let _ = fs::remove_dir(apps);
        }
    }
}

#[cfg(all(test, unix))]
mod tests;
