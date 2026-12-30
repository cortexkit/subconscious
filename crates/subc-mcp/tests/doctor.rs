use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

use cortexkit_doctor::{CheckOutput, Severity};
use cortexkit_doctor_conformance::{Adapter, Outcome};
use cortexkit_test_support::ScratchDir;

const PROGRAM: &str = env!("CARGO_BIN_EXE_ck-subc-mcp");

fn command(home: &Path) -> Command {
    let mut child = Command::new(PROGRAM);
    child
        .env_clear()
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_STATE_HOME", home.join("state"))
        .arg("doctor");
    child
}

fn check(home: &Path) -> CheckOutput {
    let output = command(home).args(["check", "--json"]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    CheckOutput::decode(&output.stdout).unwrap()
}

fn settings(config: &Path, names: &[&str]) -> io::Result<PathBuf> {
    let config = config.join("cortexkit");
    fs::create_dir_all(&config)?;
    for name in names {
        fs::write(config.join(name), b"{}\n")?;
    }
    Ok(config)
}

#[test]
fn doctor_reports_two_settings_files() {
    let home = ScratchDir::new("mcp-doctor-conflict");
    settings(&home.join("config"), &["mcp.jsonc", "subc-mcp.jsonc"]).unwrap();
    let report = check(home.path());
    let [finding] = report.findings() else {
        panic!("expected one finding, got {:?}", report.findings());
    };
    assert_eq!(finding.id().as_str(), "settings.two_files");
    assert_eq!(finding.severity(), Severity::Error);
    assert_eq!(finding.evidence()[0].name(), "old_path");
    assert_eq!(finding.evidence()[1].name(), "new_path");
}

#[test]
fn doctor_one_settings_file_is_healthy() {
    for file in ["subc-mcp.jsonc", "mcp.jsonc"] {
        let home = ScratchDir::new("mcp-doctor-one-file");
        settings(&home.join("config"), &[file]).unwrap();
        assert!(check(home.path()).findings().is_empty());
    }
}

/// The gateway reads its settings through such a link, so the check has to, too.
#[cfg(unix)]
#[test]
fn doctor_reads_a_settings_folder_that_is_a_link() {
    let home = ScratchDir::new("mcp-doctor-linked-folder");
    let real = settings(&home.join("dotfiles"), &["subc-mcp.jsonc"]).unwrap();
    fs::create_dir_all(home.join("config")).unwrap();
    std::os::unix::fs::symlink(&real, home.join("config/cortexkit")).unwrap();
    assert!(check(home.path()).findings().is_empty());

    settings(&home.join("dotfiles"), &["mcp.jsonc"]).unwrap();
    let report = check(home.path());
    assert_eq!(report.findings()[0].id().as_str(), "settings.two_files");

    fs::remove_dir_all(&real).unwrap();
    assert!(
        check(home.path()).findings().is_empty(),
        "a link to nothing"
    );
}

#[test]
fn doctor_does_not_change_settings_or_make_a_data_home() {
    let home = ScratchDir::new("mcp-doctor-read-only");
    let config = settings(&home.join("config"), &["mcp.jsonc", "subc-mcp.jsonc"]).unwrap();
    let snapshot = || {
        let mut files: Vec<_> = fs::read_dir(&config)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.file_name(),
                    fs::read(entry.path()).unwrap(),
                    entry.metadata().unwrap().modified().unwrap(),
                )
            })
            .collect();
        files.sort();
        (config.metadata().unwrap().modified().unwrap(), files)
    };
    let before = snapshot();
    assert_eq!(check(home.path()).findings().len(), 1);
    assert_eq!(snapshot(), before);
    assert!(!home.join("data").exists());
    assert!(!home.join("state").exists());
}

#[test]
fn doctor_unknown_flag_is_not_handled_as_a_gateway_argument() {
    let home = ScratchDir::new("mcp-doctor-dispatch");
    let output = command(home.path())
        .args(["check", "--unknown"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("doctor check --help"));
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

struct Gateway;

impl Adapter for Gateway {
    fn program(&self) -> &Path {
        Path::new(PROGRAM)
    }

    fn seed(&mut self, _data: &Path, config: &Path) -> io::Result<()> {
        settings(config, &["mcp.jsonc", "subc-mcp.jsonc"])?;
        Ok(())
    }
}

#[test]
fn doctor_conformance() {
    for rule in cortexkit_doctor_conformance::run(&mut Gateway) {
        if rule.name.starts_with("fix.") {
            assert!(matches!(rule.outcome, Outcome::Skipped { .. }), "{rule:?}");
        } else {
            assert!(matches!(rule.outcome, Outcome::Passed), "{rule:?}");
        }
    }
}
