//! Stand-ins for the macOS tools and for signed apps, so that everything except
//! the real signature check is tested on every system.

use std::{
    fs,
    io::Write as _,
    os::unix::fs::{symlink, PermissionsExt as _},
    path::{Path, PathBuf},
    process::Command,
};

use sha2::{Digest as _, Sha256};
use zip::{write::SimpleFileOptions, ZipWriter};

use crate::setup::{
    runtime::{CommandResult, CommandRunner},
    test_exec::write_executable,
};

const SEAL: &str = "Contents/_CodeSignature/CodeResources";

/// The entries of an app whose program is `program` with the content `script`.
/// Its stand-in signature names `identifier` and seals the program.
pub(in crate::setup) fn app_entries(
    name: &str,
    program: &str,
    script: &str,
    identifier: &str,
) -> Vec<(String, String)> {
    let seal = format!("{:x}", Sha256::digest(script));
    [
        ("Contents/Info.plist".to_owned(), identifier.to_owned()),
        (format!("Contents/MacOS/{program}"), script.to_owned()),
        (
            "Contents/Resources/THIRD-PARTY-NOTICES.md".to_owned(),
            format!("licenses of {program}"),
        ),
        (SEAL.to_owned(), seal),
    ]
    .into_iter()
    .map(|(path, content)| (format!("{name}/{path}"), content))
    .collect()
}

pub(in crate::setup) fn write_app(
    folder: &Path,
    name: &str,
    program: &str,
    script: &str,
    identifier: &str,
) -> PathBuf {
    for (path, content) in app_entries(name, program, script, identifier) {
        let path = folder.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        if path.ends_with(Path::new("MacOS").join(program)) {
            write_executable(&path, content.as_bytes());
        } else {
            fs::write(path, content).unwrap();
        }
    }
    folder.join(name)
}

/// Write a ZIP. An entry whose content starts with `->` is a link.
pub(in crate::setup) fn write_zip(archive: &Path, entries: &[(String, String)]) {
    let mut zip = ZipWriter::new(fs::File::create(archive).unwrap());
    for (path, content) in entries {
        if let Some(target) = content.strip_prefix("->") {
            zip.add_symlink(path, target, SimpleFileOptions::default())
                .unwrap();
            continue;
        }
        let mode = if path.contains("/MacOS/") || !path.contains('/') {
            0o755
        } else {
            0o644
        };
        zip.start_file(path, SimpleFileOptions::default().unix_permissions(mode))
            .unwrap();
        zip.write_all(content.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
}

fn unpack(archive: &Path, folder: &Path) {
    let mut zip = zip::ZipArchive::new(fs::File::open(archive).unwrap()).unwrap();
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).unwrap();
        let path = folder.join(entry.name());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut content = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut content).unwrap();
        if entry.is_symlink() {
            symlink(String::from_utf8(content).unwrap(), &path).unwrap();
            continue;
        }
        write_executable(&path, &content);
        let mode = entry.unix_mode().unwrap() & 0o777;
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    }
}

/// `ditto` and `codesign`. The stand-in signature is valid while the program is
/// the sealed one.
#[derive(Clone, Copy, Debug, Default)]
pub(in crate::setup) struct MacTools;

impl MacTools {
    pub(in crate::setup) fn answer(
        program: &str,
        args: &[String],
    ) -> Option<Result<CommandResult, String>> {
        let done = |success: bool, stderr: String| {
            Some(Ok(CommandResult {
                success,
                exit_code: Some(i32::from(!success)),
                stderr,
                ..CommandResult::default()
            }))
        };
        match (program, args) {
            ("ditto", [extract, _, archive, folder]) if extract == "-x" => {
                unpack(Path::new(archive), Path::new(folder));
                done(true, String::new())
            }
            ("ditto", [from, to]) => {
                let copied = Command::new("cp").arg("-Rp").args([from, to]).status();
                done(copied.unwrap().success(), String::new())
            }
            ("/usr/bin/codesign", [display, _, bundle]) if display == "--display" => {
                match fs::read_to_string(Path::new(bundle).join("Contents/Info.plist")) {
                    Ok(identifier) => done(true, format!("Identifier={identifier}\n")),
                    Err(_) => done(false, "code object is not signed at all".into()),
                }
            }
            ("/usr/bin/codesign", [verify, strict, r, requirement, bundle]) => {
                assert_eq!([verify, strict, r], ["--verify", "--strict", "-R"]);
                assert!(requirement.contains(super::RELEASE_TEAM), "{requirement}");
                let bundle = Path::new(bundle);
                let seal = fs::read_to_string(bundle.join(SEAL)).unwrap_or_default();
                let program = fs::read_dir(bundle.join("Contents/MacOS"))
                    .unwrap()
                    .map(|entry| entry.unwrap())
                    .find(|entry| {
                        let name = entry.file_name();
                        requirement.contains(&format!(
                            "info[CFBundleExecutable] = \"{}\"",
                            name.to_str().unwrap()
                        ))
                    });
                let valid = program.is_some_and(|entry| {
                    seal == format!("{:x}", Sha256::digest(fs::read(entry.path()).unwrap()))
                });
                done(valid, "a sealed resource is missing or invalid".into())
            }
            _ => None,
        }
    }
}

impl CommandRunner for MacTools {
    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
        Self::answer(program, args)
            .unwrap_or_else(|| panic!("unexpected command {program} {args:?}"))
    }
}

/// Everything in a folder, with what each file or link holds.
pub(in crate::setup) fn tree(folder: &Path) -> Vec<(PathBuf, String)> {
    fn walk(root: &Path, folder: &Path, found: &mut Vec<(PathBuf, String)>) {
        let Ok(entries) = fs::read_dir(folder) else {
            return;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(root).unwrap().to_owned();
            if path.is_symlink() {
                let target = fs::read_link(&path).unwrap();
                found.push((name, format!("->{}", target.display())));
            } else if path.is_dir() {
                walk(root, &path, found);
            } else {
                found.push((name, fs::read_to_string(&path).unwrap()));
            }
        }
    }
    let mut found = Vec::new();
    walk(folder, folder, &mut found);
    found.sort();
    found
}
