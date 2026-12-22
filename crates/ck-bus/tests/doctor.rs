use std::{fs, io, path::Path};

use cortexkit_doctor_conformance::{Adapter, Outcome};

struct Bus;

impl Adapter for Bus {
    fn program(&self) -> &Path {
        Path::new(env!("CARGO_BIN_EXE_ck-bus"))
    }

    fn seed(&mut self, data: &Path, _config: &Path) -> io::Result<()> {
        let bus = data.join("cortexkit/ckbus");
        fs::create_dir_all(&bus)?;
        fs::write(bus.join("account.json"), b"{\"invalid\":true}")?;
        fs::write(
            bus.join("epoch_high_water.json"),
            b"{\"example.g1\":{\"epoch\":1}}",
        )?;
        Ok(())
    }
}

#[test]
fn doctor_conformance() {
    for rule in cortexkit_doctor_conformance::run(&mut Bus) {
        if rule.name.starts_with("fix.") {
            assert!(matches!(rule.outcome, Outcome::Skipped { .. }), "{rule:?}");
        } else {
            assert!(matches!(rule.outcome, Outcome::Passed), "{rule:?}");
        }
    }
}
