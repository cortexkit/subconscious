use cortexkit_doctor::module::{self, FixOutcome, PreflightError};
use cortexkit_doctor::Finding;

#[cfg(target_os = "macos")]
mod profiler;

pub(super) fn run() -> std::process::ExitCode {
    let args: Vec<_> = std::env::args_os().skip(2).collect();
    module::run(
        &args,
        |_| Ok(check()),
        |_| Err(PreflightError::Failed),
        |_| FixOutcome::failed("not_supported", vec![]).expect("valid failure code"),
        include_str!("../doctor-manifest.json"),
    )
}

#[cfg(target_os = "macos")]
fn check() -> Vec<Finding> {
    check_sampler(std::path::Path::new(profiler::SAMPLE))
}

#[cfg(not(target_os = "macos"))]
fn check() -> Vec<Finding> {
    Vec::new()
}

#[cfg(any(target_os = "macos", all(test, unix)))]
fn check_sampler(path: &std::path::Path) -> Vec<Finding> {
    use cortexkit_doctor::{Evidence, EvidenceValue, Fix, Severity};
    use std::os::unix::fs::PermissionsExt;

    if path
        .metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    {
        return Vec::new();
    }
    vec![Finding::new(
        "profiler.missing".parse().expect("valid finding id"),
        Severity::Warning,
        "Process Inspector can't record what a program is doing because a system tool is missing. Install the tool shown.",
        vec![Evidence::new("tool", EvidenceValue::Code("sample".into())).expect("valid tool name")],
        Fix::none(false),
    )
    .expect("valid profiler finding")]
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn missing_system_profiler_is_reported() {
        let home = tempfile::tempdir().unwrap();
        let findings = check_sampler(&home.path().join("sample"));
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].id().as_str(), "profiler.missing");
        assert_eq!(findings[0].severity(), cortexkit_doctor::Severity::Warning);
        assert_eq!(findings[0].evidence()[0].name(), "tool");
    }

    #[test]
    fn installed_system_profiler_is_healthy() {
        let home = tempfile::tempdir().unwrap();
        let tool = home.path().join("sample");
        fs::write(&tool, "fixture").unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(check_sampler(&tool).is_empty());
    }
}
