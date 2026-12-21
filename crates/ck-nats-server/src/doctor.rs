use std::{fs, io, path::Path, process::ExitCode};

use cortexkit_doctor::{
    module::{self, CheckError, FixOutcome, PreflightError},
    Evidence, EvidenceValue, Finding, Fix, PathCategory, Severity,
};

pub(super) fn run() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(2).collect();
    module::run(
        &args,
        |_| check(&super::default_engine().map_err(|_| CheckError)?),
        |_| Err(PreflightError::Failed),
        |_| FixOutcome::failed("not_supported", vec![]).expect("valid failure code"),
        include_str!("../doctor-manifest.json"),
    )
}

fn check(engine: &Path) -> Result<Vec<Finding>, CheckError> {
    let is_missing = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
    let metadata = match fs::symlink_metadata(engine) {
        Ok(metadata) if metadata.is_file() => Some(metadata),
        Ok(_) => None,
        Err(error) if is_missing(&error) => None,
        Err(_) => return Err(CheckError),
    };
    if metadata.is_none() {
        return finding(
            engine,
            "engine.missing",
            "The Message Bus Server's engine program is missing, so no module can send messages. Run `ck setup` to put it back.",
        );
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.is_some_and(|metadata| metadata.permissions().mode() & 0o111 == 0) {
            return finding(
                engine,
                "engine.not_executable",
                "The Message Bus Server's engine program isn't marked as a program, so it can't start. Make the file shown executable, then run `ck module restart nats-server`.",
            );
        }
    }
    Ok(Vec::new())
}

fn finding(engine: &Path, id: &str, summary: &str) -> Result<Vec<Finding>, CheckError> {
    let path = Evidence::new(
        "engine_path",
        EvidenceValue::Path {
            category: PathCategory::Other,
            path: engine.to_string_lossy().into_owned(),
        },
    )
    .map_err(|_| CheckError)?;
    Ok(vec![Finding::new(
        id.parse().expect("valid finding id"),
        Severity::Error,
        summary,
        vec![path],
        Fix::none(false),
    )
    .expect("valid engine finding")])
}
