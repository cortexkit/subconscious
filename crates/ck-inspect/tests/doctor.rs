use std::{fs, io, path::Path, process::Command};

use cortexkit_doctor::CheckOutput;
use cortexkit_doctor_conformance::{Adapter, Outcome};

const PROGRAM: &str = env!("CARGO_BIN_EXE_ck-inspect");

#[test]
fn doctor_healthy_folder_is_left_unchanged() {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join("data");
    fs::create_dir(&data).unwrap();
    let marker = data.join("marker");
    fs::write(&marker, b"fixture\n").unwrap();
    let snapshot = || {
        (
            fs::read(&marker).unwrap(),
            marker.metadata().unwrap().modified().unwrap(),
            data.metadata().unwrap().modified().unwrap(),
        )
    };
    let before = snapshot();
    let output = Command::new(PROGRAM)
        .env_clear()
        .env("XDG_DATA_HOME", &data)
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("XDG_STATE_HOME", home.path().join("state"))
        .args(["doctor", "check", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(CheckOutput::decode(&output.stdout)
        .unwrap()
        .findings()
        .is_empty());
    assert_eq!(snapshot(), before);
    assert_eq!(fs::read_dir(&data).unwrap().count(), 1);
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 1);
}

struct Inspector;

impl Adapter for Inspector {
    fn program(&self) -> &Path {
        Path::new(PROGRAM)
    }

    fn seed(&mut self, data: &Path, _config: &Path) -> io::Result<()> {
        fs::write(data.join("marker"), b"fixture\n")
    }
}

#[test]
fn doctor_conformance() {
    for rule in cortexkit_doctor_conformance::run(&mut Inspector) {
        if rule.name.starts_with("fix.") {
            assert!(matches!(rule.outcome, Outcome::Skipped { .. }), "{rule:?}");
        } else {
            assert!(matches!(rule.outcome, Outcome::Passed), "{rule:?}");
        }
    }
}
