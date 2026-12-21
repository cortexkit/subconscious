use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

use cortexkit_doctor::{CheckOutput, Severity};
use cortexkit_doctor_conformance::{Adapter, Outcome};
use tempfile::TempDir;

struct Server {
    _scratch: TempDir,
    program: PathBuf,
    engine: PathBuf,
    home: PathBuf,
}

impl Server {
    fn new() -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let home = scratch.path().join("data");
        fs::create_dir(&home).unwrap();
        let bin = scratch.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let original = Path::new(env!("CARGO_BIN_EXE_ck-nats-server"));
        let program = bin.join(original.file_name().unwrap());
        // A fork in another test can inherit a writable descriptor from an
        // in-process copy and hold it long enough to make exec fail with a busy file.
        // Let the copy's child process own that descriptor instead.
        #[cfg(unix)]
        assert!(Command::new("cp")
            .arg("-p")
            .arg(original)
            .arg(&program)
            .status()
            .unwrap()
            .success());
        #[cfg(not(unix))]
        fs::copy(original, &program).unwrap();
        let engine = bin.join(if cfg!(windows) {
            "ck-nats-engine.exe"
        } else {
            "ck-nats-engine"
        });
        Self {
            _scratch: scratch,
            program,
            engine,
            home,
        }
    }

    fn install_engine(&self) {
        // The check must never run the engine: a file with the executable bit
        // is enough to exercise its metadata check, even without an executable body.
        fs::write(&self.engine, b"engine fixture\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.engine, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    fn check(&self) -> CheckOutput {
        let output = Command::new(&self.program)
            .env_clear()
            .env("XDG_DATA_HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.home)
            .env("XDG_STATE_HOME", &self.home)
            .args(["doctor", "check", "--json"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        CheckOutput::decode(&output.stdout).unwrap()
    }
}

#[test]
fn doctor_reports_missing_engine() {
    let server = Server::new();
    let report = server.check();
    assert_eq!(report.findings().len(), 1);
    assert_eq!(report.findings()[0].id().as_str(), "engine.missing");
    assert_eq!(report.findings()[0].severity(), Severity::Error);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn doctor_reports_engine_without_execute_permission() {
    use std::os::unix::fs::PermissionsExt;

    let server = Server::new();
    fs::write(&server.engine, b"fixture").unwrap();
    fs::set_permissions(&server.engine, fs::Permissions::from_mode(0o600)).unwrap();
    let report = server.check();
    assert_eq!(report.findings().len(), 1);
    assert_eq!(report.findings()[0].id().as_str(), "engine.not_executable");
    assert_eq!(report.findings()[0].severity(), Severity::Error);
    assert_eq!(report.findings()[0].evidence()[0].name(), "engine_path");
}

#[test]
fn doctor_present_engine_is_healthy_and_left_unchanged() {
    let server = Server::new();
    server.install_engine();
    let snapshot = || {
        let engine = server.engine.metadata().unwrap();
        (
            fs::read(&server.engine).unwrap(),
            engine.modified().unwrap(),
            server
                .engine
                .parent()
                .unwrap()
                .metadata()
                .unwrap()
                .modified()
                .unwrap(),
            server.home.metadata().unwrap().modified().unwrap(),
        )
    };
    let before = snapshot();
    assert!(server.check().findings().is_empty());
    assert_eq!(snapshot(), before);
    assert_eq!(fs::read_dir(&server.home).unwrap().count(), 0);
}

impl Adapter for Server {
    fn program(&self) -> &Path {
        &self.program
    }

    fn seed(&mut self, data: &Path, _config: &Path) -> io::Result<()> {
        fs::create_dir(data.join("cortexkit"))
    }
}

#[test]
fn doctor_conformance() {
    for rule in cortexkit_doctor_conformance::run(&mut Server::new()) {
        if rule.name.starts_with("fix.") {
            assert!(matches!(rule.outcome, Outcome::Skipped { .. }), "{rule:?}");
        } else {
            assert!(matches!(rule.outcome, Outcome::Passed), "{rule:?}");
        }
    }
}
