use std::{fs, io, path::Path, process::ExitCode};

use cortexkit_doctor::{
    module::{self, CheckError, FixOutcome, PreflightError},
    Evidence, EvidenceValue, Finding, Fix, PathCategory, Severity,
};
use subc_os::{open_directory_nofollow_all, retained_regular_file_at};

use crate::managed_settings::{self, LEGACY_FILE, USER_FILE};

pub(super) fn run() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(2).collect();
    module::run(
        &args,
        |_| check(&managed_settings::config_dir().map_err(|_| CheckError)?),
        |_| Err(PreflightError::Failed),
        |_| FixOutcome::failed("not_supported", vec![]).expect("valid failure code"),
        include_str!("../doctor-manifest.json"),
    )
}

fn check(config_dir: &Path) -> Result<Vec<Finding>, CheckError> {
    // People keep this folder in their dotfiles and link to it. The gateway reads its
    // settings through that link, so the check does, too. Links inside it still don't count.
    let folder = match fs::canonicalize(config_dir) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(CheckError),
    };
    let dir = open_directory_nofollow_all(&folder).map_err(|_| CheckError)?;
    let old = config_dir.join(LEGACY_FILE);
    let new = config_dir.join(USER_FILE);
    // A lone legacy file is migration input, not a settings conflict.
    if !retained_regular_file_at(&dir, LEGACY_FILE.as_ref())
        || !retained_regular_file_at(&dir, USER_FILE.as_ref())
    {
        return Ok(Vec::new());
    }
    let path = |name, file: &Path| {
        Evidence::new(
            name,
            EvidenceValue::Path {
                category: PathCategory::Config,
                path: file.to_string_lossy().into_owned(),
            },
        )
        .map_err(|_| CheckError)
    };
    Ok(vec![Finding::new(
        "settings.two_files".parse().expect("valid finding id"),
        Severity::Error,
        "The MCP Gateway has two settings files, so apps can't connect through it. Keep the one you want and delete the other.",
        vec![path("old_path", &old)?, path("new_path", &new)?],
        Fix::none(false),
    )
    .map_err(|_| CheckError)?])
}
