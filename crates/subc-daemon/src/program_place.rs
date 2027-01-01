//! Where `ck` puts the program of a module.
//!
//! On Linux and Windows it is the file `<data>/bin/<program>`. On macOS it can
//! also lie inside a small app, because macOS names an app by its folder when
//! it asks a person for a permission, and a plain program only by its file
//! name. Then `<data>/bin/<program>` is a relative link to
//! `../apps/<module id>/<Name>.app/Contents/MacOS/<program>`. `subc.jsonc`
//! names the path in `bin/` in both cases, and the service starts that path.
//!
//! Everything here is about these two places and no others. Any other link
//! stays what it always was: a path that leads somewhere else.

use std::{
    ffi::OsStr,
    path::{Component, Path, PathBuf},
};

/// Only macOS has such apps. The tests of this crate run on Linux, too, and
/// check the same rules there.
const APPS: bool = cfg!(any(target_os = "macos", test));

/// The folder that has `bin/` and `apps/`, for the user of this service.
pub(crate) fn data_folder() -> Option<PathBuf> {
    crate::program_origin::unstamped::release_index_root()?
        .parent()
        .map(Path::to_owned)
}

/// The parts of `<data>/apps/<module id>/<Name>.app/Contents/MacOS/<program>`.
struct InApp<'a> {
    data: &'a Path,
    module: &'a OsStr,
    program: &'a OsStr,
}

/// Read `path` as the place of a program inside a module's app. This looks at
/// the words only, so `path` must have its links resolved.
fn in_app(path: &Path) -> Option<InApp<'_>> {
    let app = app_around(path)?;
    let module = app.parent()?;
    let apps = module.parent()?;
    (apps.file_name()? == "apps").then_some(InApp {
        data: apps.parent()?,
        module: module.file_name()?,
        program: path.file_name()?,
    })
}

/// The folder `<Name>.app` when `path` is `<Name>.app/Contents/MacOS/<program>`.
fn app_around(path: &Path) -> Option<&Path> {
    if path
        .components()
        .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return None;
    }
    let app = path
        .parent()
        .filter(|folder| folder.ends_with("Contents/MacOS"))?
        .parent()?
        .parent()?;
    let is_app = app.extension()? == "app" && !app.file_stem()?.is_empty();
    (is_app && path.file_name().is_some()).then_some(app)
}

/// One program of one module, as `subc.jsonc` names it.
#[derive(Clone, Copy)]
pub(crate) struct Installed<'a> {
    /// The folder that has `bin/` and `apps/`.
    pub(crate) data: &'a Path,
    pub(crate) module: &'a str,
    /// The path the module is started by.
    pub(crate) started_by: &'a Path,
}

/// Whether the files that are compared lie in their places already.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Files {
    /// They were read by the path the module is started by.
    Installed,
    /// An update or an undo asks about files it hasn't put there yet.
    Expected,
}

impl Installed<'_> {
    /// Open the one app link Setup places, without following a second link.
    #[cfg(any(target_os = "macos", all(test, unix)))]
    pub(crate) fn app_file(&self) -> Option<(PathBuf, std::fs::File)> {
        let program = self.started_by.file_name()?;
        if self.started_by != self.data.join("bin").join(program) {
            return None;
        }
        let data = self.data.canonicalize().ok()?;
        let bin = data.join("bin");
        subc_os::open_directory_nofollow_all(&bin).ok()?;
        let plain = bin.join(program);
        let link = std::fs::read_link(&plain).ok()?;
        let target = data.join(link.strip_prefix("..").ok()?);
        if !self.is_in_own_app(&plain, &target) || !links_straight_to(&plain, &target) {
            return None;
        }
        let file = subc_os::open_regular_nofollow_all(&target).ok()?;
        Some((target, file))
    }

    /// `<data>/bin/<program>` with links resolved in `<data>`, if that is the
    /// path the module is started by. `None` when `bin` itself is a link.
    fn plain(&self) -> Option<PathBuf> {
        if !APPS {
            return None;
        }
        let bin = self.data.canonicalize().ok()?.join("bin");
        let folder = self.started_by.parent()?.canonicalize().ok()?;
        (folder == bin).then(|| bin.join(self.started_by.file_name().unwrap_or_default()))
    }

    /// Whether `path` is this module's program inside this module's app.
    /// `plain` is [`Self::plain`].
    fn is_in_own_app(&self, plain: &Path, path: &Path) -> bool {
        in_app(path).is_some_and(|place| {
            Some(place.data) == plain.parent().and_then(Path::parent)
                && place.module == self.module
                && Some(place.program) == plain.file_name()
        })
    }

    /// Whether a program that was at `then` is now at `now` because `ck` moved
    /// it into the module's app, out of it again, or into its app with a new
    /// name. Both paths have their links resolved. With settings approval on,
    /// such a move counts as no move.
    ///
    /// This says nothing about the file's content. The caller must know that
    /// the file is a release of CortexKit.
    pub(crate) fn moved_by_ck(&self, then: &Path, now: &Path, files: Files) -> bool {
        let Some(plain) = self.plain() else {
            return false;
        };
        let was_in_app = self.is_in_own_app(&plain, then);
        if now == plain {
            return was_in_app;
        }
        (was_in_app || then == plain)
            && self.is_in_own_app(&plain, now)
            && (files == Files::Expected || links_straight_to(&plain, now))
    }

    /// Where `file` will lie once `ck` has installed it in place of the program
    /// that is at `at` now. A program that lies elsewhere stays where it is.
    pub(crate) fn place_of(&self, file: &Path, at: &str) -> String {
        let stays = || at.to_owned();
        let Some(plain) = self.plain() else {
            return stays();
        };
        let was_in_app = self.is_in_own_app(&plain, Path::new(at));
        if !was_in_app && Path::new(at) != plain {
            return stays();
        }
        let place = if !file
            .parent()
            .is_some_and(|folder| folder.ends_with("Contents/MacOS"))
        {
            Some(plain)
        } else if let Some(name) = app_around(file).and_then(Path::file_name) {
            plain
                .parent()
                .and_then(Path::parent)
                .zip(plain.file_name())
                .map(|(data, program)| {
                    data.join("apps")
                        .join(self.module)
                        .join(name)
                        .join("Contents/MacOS")
                        .join(program)
                })
        } else {
            // A saved app can have another name while it is kept for an undo.
            // Then it goes back to where the app was.
            None
        };
        place
            .and_then(|place| place.into_os_string().into_string().ok())
            .unwrap_or_else(stays)
    }

    /// The words for the program at `path` that a person knows. A program in
    /// the module's own app has the name it always had, the one in `bin/`.
    pub(crate) fn name_for_a_person(&self, path: &str) -> String {
        self.plain()
            .filter(|plain| self.is_in_own_app(plain, Path::new(path)))
            .and_then(|plain| plain.into_os_string().into_string().ok())
            .unwrap_or_else(|| path.to_owned())
    }
}

/// Whether `plain` is the link that `ck` makes to `target`, and not one that
/// takes a way through other links.
fn links_straight_to(plain: &Path, target: &Path) -> bool {
    let Some(inside) = plain
        .parent()
        .and_then(Path::parent)
        .and_then(|data| target.strip_prefix(data).ok())
    else {
        return false;
    };
    std::fs::read_link(plain).is_ok_and(|link| link == Path::new("..").join(inside))
}

/// The regular file of a program of `module`: `<data>/bin/<program>` itself, or
/// the program in the module's own app that this path links to. A link to
/// anywhere else is given back as it is, so that a reader that refuses links
/// refuses it.
#[cfg(any(target_os = "macos", all(test, unix)))]
pub(crate) fn regular_file(data: &Path, module: &str, program: &str) -> PathBuf {
    let started_by = data.join("bin").join(program);
    let installed = Installed {
        data,
        module,
        started_by: &started_by,
    };
    installed.app_file().map_or(started_by, |(path, _)| path)
}

/// The path that a person knows a running program by. The system names a
/// program in an app by its place inside the app, and nobody has seen that
/// path before. If `<data>/bin/<program>` leads to exactly this file, that is
/// its name, and every other path stays as it is.
pub(crate) fn known_path(data: Option<&Path>, executable: PathBuf) -> PathBuf {
    let known = || {
        if !APPS {
            return None;
        }
        let place = in_app(&executable)?;
        let started_by = place.data.join("bin").join(place.program);
        (data?.canonicalize().ok()? == place.data
            && started_by.canonicalize().ok()? == executable
            && links_straight_to(&started_by, &executable))
        .then_some(started_by)
    };
    known().unwrap_or(executable)
}

/// Whether the running file at `path` lies in an app, or `started_by` leads
/// into one. Then the two can have different paths although nobody put another
/// program in place of the module's own.
#[cfg(target_os = "linux")]
pub(crate) fn involves_an_app(path: &Path, started_by: &Path) -> bool {
    app_around(path).is_some()
        || started_by
            .canonicalize()
            .is_ok_and(|file| app_around(&file).is_some())
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// Move the plain program `<data>/bin/<program>` into the app
    /// `<Name>.app` of `module`, as `ck upgrade` does: the app first, then the
    /// link in place of the file, in one step. Returns the file in the app.
    pub(crate) fn put_into_app(data: &Path, module: &str, name: &str, program: &str) -> PathBuf {
        let inside = Path::new("apps")
            .join(module)
            .join(format!("{name}.app/Contents/MacOS"))
            .join(program);
        let file = data.join(&inside);
        let plain = data.join("bin").join(program);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        // Another file object, as a downloaded app is. A module that runs keeps
        // the old one.
        copy(&plain, &file);
        let link = data.join("bin/new-link");
        symlink(Path::new("..").join(inside), &link).unwrap();
        std::fs::rename(link, plain).unwrap();
        file
    }

    /// Copy a program with its mode in a process of its own. Another test of
    /// this process that starts a program at the same moment could otherwise
    /// inherit the file while it is open for writing, and Linux starts no
    /// program that somebody has open for writing.
    pub(crate) fn copy(from: &Path, to: &Path) {
        let copied = std::process::Command::new("cp")
            .arg("-p")
            .args([from, to])
            .status();
        assert!(copied.unwrap().success());
    }

    struct Folder(cortexkit_test_support::ScratchDir);

    impl Folder {
        fn new(name: &str) -> Self {
            let scratch = cortexkit_test_support::ScratchDir::new(name);
            std::fs::create_dir(scratch.join("bin")).unwrap();
            std::fs::write(scratch.join("bin/ck-widget"), "program").unwrap();
            Self(scratch)
        }

        fn data(&self) -> PathBuf {
            self.0.canonicalize().unwrap()
        }
    }

    const APP: &str = "apps/widget/Widget.app/Contents/MacOS/ck-widget";

    #[test]
    fn only_the_same_program_in_the_modules_own_app_is_no_move() {
        let folder = Folder::new("place-moves");
        let data = folder.data();
        let plain = data.join("bin/ck-widget");
        let installed = Installed {
            data: &data,
            module: "widget",
            started_by: &plain,
        };
        let app = put_into_app(&data, "widget", "Widget", "ck-widget");
        let moved = |then: &Path, now: &Path| installed.moved_by_ck(then, now, Files::Installed);
        assert!(moved(&plain, &app));
        assert!(moved(&app, &plain), "the way back");
        let renamed = put_into_app(&data, "widget", "Small Widget", "ck-widget");
        assert!(moved(&app, &renamed), "the app has another name now");
        assert!(!moved(&renamed, &app), "the link doesn't lead there");
        assert!(installed.moved_by_ck(&renamed, &app, Files::Expected));
        put_into_app(&data, "widget", "Widget", "ck-widget");
        for other in [
            "apps/gadget/Widget.app/Contents/MacOS/ck-widget",
            "apps/widget/Widget.app/Contents/MacOS/ck-gadget",
            "apps/widget/Widget.app/Contents/Helpers/ck-widget",
            "apps/widget/Widget/Contents/MacOS/ck-widget",
            "apps/widget/.app/Contents/MacOS/ck-widget",
            "apps/widget/more/Widget.app/Contents/MacOS/ck-widget",
            "elsewhere/widget/Widget.app/Contents/MacOS/ck-widget",
            "bin/ck-gadget",
        ] {
            let other = data.join(other);
            for files in [Files::Installed, Files::Expected] {
                assert!(
                    !installed.moved_by_ck(&plain, &other, files),
                    "{}",
                    other.display()
                );
                assert!(
                    !installed.moved_by_ck(&other, &plain, files),
                    "{}",
                    other.display()
                );
            }
        }
        // The module is started by another path that leads to the same place.
        let alias = data.join("ck-widget");
        symlink("bin/ck-widget", &alias).unwrap();
        let by_alias = Installed {
            started_by: &alias,
            ..installed
        };
        assert!(!by_alias.moved_by_ck(&plain, &app, Files::Installed));
    }

    #[test]
    fn a_link_that_goes_another_way_to_the_app_is_a_move() {
        let folder = Folder::new("place-links");
        let data = folder.data();
        let plain = data.join("bin/ck-widget");
        let installed = Installed {
            data: &data,
            module: "widget",
            started_by: &plain,
        };
        let app = put_into_app(&data, "widget", "Widget", "ck-widget");
        let moved = || installed.moved_by_ck(&plain, &app, Files::Installed);
        assert!(moved());
        symlink("../apps/widget/Widget.app", data.join("bin/way")).unwrap();
        for way in [Path::new("way/Contents/MacOS/ck-widget"), &app] {
            std::fs::remove_file(&plain).unwrap();
            symlink(way, &plain).unwrap();
            assert_eq!(plain.canonicalize().unwrap(), app);
            assert!(!moved(), "{}", way.display());
            assert_eq!(regular_file(&data, "widget", "ck-widget"), plain);
        }
        // `bin` itself is a link.
        std::fs::rename(data.join("bin"), data.join("moved-bin")).unwrap();
        symlink("moved-bin", data.join("bin")).unwrap();
        std::fs::remove_file(&plain).unwrap();
        symlink(Path::new("..").join(APP), &plain).unwrap();
        assert_eq!(plain.canonicalize().unwrap(), app);
        assert!(!moved());
    }

    #[test]
    fn a_new_file_goes_where_its_own_folder_says() {
        let folder = Folder::new("place-expected");
        let data = folder.data();
        let plain = data.join("bin/ck-widget");
        let app = data.join(APP);
        let installed = Installed {
            data: &data,
            module: "widget",
            started_by: &plain,
        };
        let place =
            |file: &str, at: &Path| installed.place_of(Path::new(file), at.to_str().unwrap());
        let in_app = "/new/Widget.app/Contents/MacOS/ck-widget";
        for at in [&plain, &app] {
            assert_eq!(place(in_app, at), app.to_str().unwrap());
            assert_eq!(place("/new/ck-widget", at), plain.to_str().unwrap());
            // A saved app without its name.
            let saved = place("/saved/3/Contents/MacOS/ck-widget", at);
            assert_eq!(saved, at.to_str().unwrap());
        }
        for file in [in_app, "/new/ck-widget"] {
            assert_eq!(place(file, Path::new("/opt/ck-widget")), "/opt/ck-widget");
        }
    }

    #[test]
    fn a_program_in_its_app_keeps_the_name_that_people_know() {
        let folder = Folder::new("place-names");
        let data = folder.data();
        let plain = data.join("bin/ck-widget");
        let known = |path: &Path| known_path(Some(&data), path.to_owned());
        assert_eq!(known(&plain), plain);
        let app = put_into_app(&data, "widget", "Widget", "ck-widget");
        assert_eq!(known(&app), plain);
        assert_eq!(regular_file(&data, "widget", "ck-widget"), app);
        // A copy of the app that no path in `bin/` leads to.
        let copy = put_into_app(&data, "gadget", "Widget", "ck-widget");
        assert_eq!(known(&app), app);
        assert_eq!(known(&copy), plain);
        assert_eq!(known_path(None, app.clone()), app);
        assert_eq!(
            regular_file(&data, "widget", "ck-widget"),
            plain,
            "the app of another module"
        );
        let installed = Installed {
            data: &data,
            module: "widget",
            started_by: &plain,
        };
        let name = |path: &Path| installed.name_for_a_person(path.to_str().unwrap());
        assert_eq!(name(&app), plain.to_str().unwrap());
        assert_eq!(name(&copy), copy.to_str().unwrap());
    }
}
