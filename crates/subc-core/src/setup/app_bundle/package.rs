//! What a module's macOS package may hold.

use std::{
    collections::BTreeSet,
    fs::File,
    io::Read,
    path::{Component as Part, Path},
};

use super::module_app::valid_name;

/// Longer than any path in an app, and short enough to read without a limit
/// check of its own.
const LINK_LIMIT: u64 = 4096;

/// The name of the app that the ZIP holds, or `None` if it holds the plain
/// program. A ZIP with an app may hold nothing else, so that nothing it brings
/// goes unnoticed: the app is the only part that is placed.
pub(super) fn app_name(archive: &Path, program: &str) -> Result<Option<String>, String> {
    let file = File::open(archive).map_err(|error| error.to_string())?;
    let mut zip = zip::ZipArchive::new(file).map_err(|error| error.to_string())?;
    let mut tops = BTreeSet::new();
    let mut names = Vec::new();
    let mut links = BTreeSet::new();
    for index in 0..zip.len() {
        let entry = zip.by_index(index).map_err(|error| error.to_string())?;
        let name = entry.name().to_owned();
        tops.insert(name.split('/').next().unwrap_or_default().to_owned());
        if entry.is_symlink() {
            links.insert(name.clone());
        }
        names.push(name);
    }
    let apps: Vec<_> = tops
        .iter()
        .filter(|name| name.to_ascii_lowercase().ends_with(".app"))
        .cloned()
        .collect();
    let app = match apps.as_slice() {
        [] => return Ok(None),
        [app] => app,
        _ => {
            return Err(format!(
                "the package holds more than one app: {}",
                apps.join(", ")
            ))
        }
    };
    if !valid_name(app) {
        return Err(format!(
            "the app in the package is called {app:?}, but an app's name has only letters and single spaces"
        ));
    }
    if let Some(other) = tops.iter().find(|name| *name != app) {
        return Err(format!("the package holds {other:?} beside {app}"));
    }
    let executable = format!("{app}/Contents/MacOS/{program}");
    let programs = format!("{app}/Contents/MacOS/");
    let mut found = false;
    let mut other = None;
    for (index, name) in names.iter().enumerate() {
        let inside = name
            .strip_prefix(app.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
        if !inside
            || name.contains(['\\', '\0'])
            || Path::new(name)
                .components()
                .any(|part| !matches!(part, Part::Normal(_)))
        {
            return Err(format!("the package has an invalid path: {name:?}"));
        }
        if *name != executable {
            other = other.or(name.strip_prefix(&programs).filter(|name| !name.is_empty()));
        }
        // What a link says is judged by where it lies. That holds only if no
        // other link is on the way to it.
        if Path::new(name)
            .ancestors()
            .skip(1)
            .any(|folder| folder.to_str().is_some_and(|folder| links.contains(folder)))
        {
            return Err(format!("{name:?} in the package lies behind a link"));
        }
        let entry = zip.by_index(index).map_err(|error| error.to_string())?;
        if entry.is_symlink() {
            let mut target = String::new();
            entry
                .take(LINK_LIMIT)
                .read_to_string(&mut target)
                .map_err(|error| error.to_string())?;
            if !stays_inside(name, &target) {
                return Err(format!(
                    "the link {name:?} in the package leads out of {app}"
                ));
            }
            continue;
        }
        found |= *name == executable && entry.is_file();
    }
    if !found {
        return Err(format!("{app} doesn't hold the program {program}"));
    }
    // The one program there tells later whose app an installed one is.
    if let Some(other) = other {
        return Err(format!(
            "{app} holds {other:?} beside the program {program}"
        ));
    }
    Ok(Some(app.clone()))
}

/// Whether a link at `link`, a path that starts with the app's name, leads to a
/// place inside the app.
fn stays_inside(link: &str, target: &str) -> bool {
    if target.is_empty() || target.contains(['\\', '\0']) {
        return false;
    }
    // Below the app itself. The link's own name isn't a folder.
    let mut depth = Path::new(link).components().count() as isize - 2;
    let mut descended = false;
    for part in Path::new(target).components() {
        match part {
            Part::Normal(_) => descended = true,
            Part::CurDir => {}
            // After a name, ".." would start from wherever another link leads.
            Part::ParentDir if descended => return false,
            Part::ParentDir => depth -= 1,
            Part::RootDir | Part::Prefix(_) => return false,
        }
    }
    depth >= 0
}
