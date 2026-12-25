//! The answer "Add this computer to my other computers". It counts until this
//! computer has joined them, also for updates and later setups, which would
//! otherwise make a computer without a hub its own.

use std::{path::Path, time::Duration};

use serde_json::{Map, Value};

use crate::setup::{
    inventory::Inventory,
    model::{PlatformObservation, SetupComputer},
    presentation::log,
    upgrade::{current_manifest, load_current_inventory},
};

/// The install manifest's row about the answer. It stands under the install home
/// and goes with the rest of CortexKit.
const KIND: &str = "computer-answer";
const JOINS: &str = "joins_others";
/// Another installer command may hold the lock for a moment.
const WAIT: Duration = Duration::from_secs(5);

fn joins(inventory: &Inventory) -> bool {
    inventory.paths_for_kind(KIND).iter().any(|path| {
        inventory
            .entry_for_path(KIND, path)
            .is_some_and(|row| row[JOINS] == true)
    })
}

/// Whether the person said that this computer joins others, and nothing has
/// ended that since. An installation that can't be read says no.
#[doc(hidden)]
pub fn joins_other_computers() -> bool {
    load_current_inventory().is_ok_and(|inventory| joins(&inventory))
}

/// Keep the answer to setup's question about the person's computers. Without the
/// note, the next update decides as if nobody had been asked, so a failure goes to
/// the log.
#[doc(hidden)]
pub fn remember_computer(answer: SetupComputer) {
    if joins_other_computers() == (answer == SetupComputer::Additional) {
        return;
    }
    let platform = PlatformObservation::current().to_string();
    if let Err(error) = current_manifest().and_then(|manifest| note(&manifest, &platform, answer)) {
        log(format!(
            "could not note whether this computer joins others: {error}"
        ));
    }
}

fn note(manifest: &Path, platform: &str, answer: SetupComputer) -> Result<(), String> {
    let mut inventory = Inventory::load_locked(manifest, platform, "ck setup", WAIT)?;
    let home = manifest.parent().ok_or("the manifest has no folder")?;
    match answer {
        SetupComputer::Additional => {
            let fields = Map::from_iter([(JOINS.to_owned(), Value::Bool(true))]);
            inventory.persist_retained(KIND, home, fields)
        }
        SetupComputer::First => inventory.drop_retained(KIND, home),
    }
}

/// CortexKit is being removed.
pub(in crate::setup) fn forget(inventory: &mut Inventory) {
    for path in inventory.paths_for_kind(KIND) {
        inventory.remove_owned_path(KIND, &path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    #[test]
    fn the_answer_holds_until_another_one_or_the_removal() {
        let root = ScratchDir::new("joining-answer");
        let manifest = root.join("installer-manifest.json");
        let read = || Inventory::load_snapshot(&manifest, "test").unwrap();
        assert!(!joins(&read()), "an installation without an answer");

        note(&manifest, "test", SetupComputer::Additional).unwrap();
        assert!(joins(&read()));
        note(&manifest, "test", SetupComputer::First).unwrap();
        assert!(!joins(&read()));

        note(&manifest, "test", SetupComputer::Additional).unwrap();
        let mut inventory = read();
        forget(&mut inventory);
        assert!(!joins(&inventory));
    }
}
