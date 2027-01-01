use std::{path::Path, time::Duration};

use super::{components, inventory::Inventory, presentation};

pub(super) mod cuda_bundle;
pub(super) mod nvidia_driver;

/// The runnable embedding that the engine's `models.catalog` marks as its own
/// choice for this computer. (`models.list` has the task's name in the same field.)
#[doc(hidden)]
pub fn marked_search_embedding(rows: &[serde_json::Value]) -> Option<(&str, &serde_json::Value)> {
    rows.iter().find_map(|row| {
        if row["default_for_task"] != true
            || row["task"] != "embed"
            || !row["backends"]
                .as_array()?
                .iter()
                .any(|backend| backend["runnable"] == true)
        {
            return None;
        }
        // Setup puts the ID in a command people can copy into their shell.
        let id = row["id"].as_str()?;
        (!id.is_empty()
            && id.len() <= 100
            && id.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'.')
            }))
        .then_some((id, row))
    })
}

// GPU detection can take about 20 seconds on Linux and Windows.
const BACKEND_CHECK_BOUND: Duration = Duration::from_secs(30);

// This manifest row describes a check, not ownership of a file. Older setup
// and update commands preserve unknown rows without acting on them.
const UNSUPPORTED_KIND: &str = "synapse-backend-unsupported";

fn note_path(inventory: &Inventory) -> std::path::PathBuf {
    inventory.manifest().to_owned()
}

pub(super) fn known_unsupported(inventory: &Inventory, version: &str) -> bool {
    inventory
        .entry_for_path(UNSUPPORTED_KIND, inventory.manifest())
        .is_some_and(|row| {
            row["version"].as_str() == Some(version)
                && row["nvidia_driver"].as_bool() == Some(nvidia_driver::present())
        })
}

pub(super) fn remember_unsupported(inventory: &mut Inventory, version: &str) -> Result<(), String> {
    let fields = serde_json::Map::from_iter([
        ("version".into(), version.into()),
        ("nvidia_driver".into(), nvidia_driver::present().into()),
    ]);
    inventory.persist_retained(UNSUPPORTED_KIND, &note_path(inventory), fields)
}

pub(super) fn forget_unsupported(inventory: &mut Inventory) {
    inventory.remove_owned_path(UNSUPPORTED_KIND, &note_path(inventory));
}

pub(super) fn forget_unsupported_on_disk(inventory: &mut Inventory) -> Result<(), String> {
    let path = note_path(inventory);
    if inventory.owns_path(UNSUPPORTED_KIND, &path) {
        inventory.drop_retained(UNSUPPORTED_KIND, &path)?;
    }
    Ok(())
}

/// Outcome of Local AI Engine's offline hardware check.
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SynapseBackendCheck {
    Usable,
    UsableExperimental,
    ProcessorOnly,
    Unsupported,
    /// The hardware could be used once the person has changed something, for
    /// example restarted the computer. Holds the engine's own sentence.
    Blocked(String),
    Uncertain,
}

impl SynapseBackendCheck {
    pub(super) fn skip_reason(&self) -> Option<&str> {
        match self {
            Self::Usable | Self::UsableExperimental | Self::ProcessorOnly => None,
            Self::Unsupported => Some("not supported on this computer: no usable GPU"),
            Self::Blocked(reason) => Some(reason),
            Self::Uncertain => {
                Some("could not check GPU support; setup will check again next time")
            }
        }
    }

    pub fn experimental_notice(&self) -> Option<&'static str> {
        (*self == Self::UsableExperimental)
            .then_some("Experimental on this computer: not yet tested on this hardware.")
    }
}

pub(super) fn check_backend(binary_home: &Path) -> SynapseBackendCheck {
    let path = components::desired_binary_path(binary_home, "ck-synapse");
    match components::run_probe_with_args(
        &path,
        &["--check-backend", "--json"],
        BACKEND_CHECK_BOUND,
    ) {
        Ok(output) if output.status.success() => check_usable_backends(&output.stdout),
        Ok(output) if output.status.code() == Some(2) => check_unusable_backends(&output.stdout),
        result => {
            match result {
                Ok(output) => presentation::log(format!("backend check exited {}", output.status)),
                Err(error) => presentation::log(format!("could not run backend check: {error}")),
            }
            SynapseBackendCheck::Uncertain
        }
    }
}

fn check_unusable_backends(stdout: &[u8]) -> SynapseBackendCheck {
    #[derive(serde::Deserialize)]
    struct Probe {
        backends: Vec<Backend>,
    }

    #[derive(serde::Deserialize)]
    struct Backend {
        #[serde(default)]
        reason_details: Option<String>,
    }

    // Setup shows this text on one line. If the engine gives none, or one that's
    // too long or has line breaks, the general sentence takes its place.
    serde_json::from_slice::<Probe>(stdout)
        .ok()
        .and_then(|probe| {
            probe
                .backends
                .into_iter()
                .filter_map(|row| row.reason_details)
                .map(|text| text.trim().to_owned())
                .find(|text| {
                    !text.is_empty()
                        && text.chars().count() <= 300
                        && !text.chars().any(char::is_control)
                })
        })
        .map_or(
            SynapseBackendCheck::Unsupported,
            SynapseBackendCheck::Blocked,
        )
}

fn check_usable_backends(stdout: &[u8]) -> SynapseBackendCheck {
    #[derive(serde::Deserialize)]
    struct Probe {
        backends: Vec<Backend>,
    }

    #[derive(serde::Deserialize)]
    struct Backend {
        backend: Option<String>,
        runnable: bool,
        #[serde(default)]
        experimental: bool,
    }

    match serde_json::from_slice::<Probe>(stdout) {
        Ok(probe) => {
            let runnable = probe.backends.iter().filter(|row| row.runnable);
            let mut accelerated = runnable
                .clone()
                .filter(|row| row.backend.as_deref() != Some("cpu"))
                .peekable();
            if accelerated.peek().is_none() && runnable.count() != 0 {
                return SynapseBackendCheck::ProcessorOnly;
            }
            // A processor fallback does not change whether the graphics support is experimental.
            if accelerated.peek().is_some() && accelerated.all(|row| row.experimental) {
                return SynapseBackendCheck::UsableExperimental;
            }
        }
        Err(error) => presentation::log(format!("could not parse backend check JSON: {error}")),
    }
    SynapseBackendCheck::Usable
}

#[cfg(test)]
#[test]
fn synapse_unsupported_inventory_note_round_trips_alongside_existing_rows() {
    let root = cortexkit_test_support::ScratchDir::new("synapse-inventory");
    let manifest = root.join("installer-manifest.json");
    let existing = root.join("existing");
    let snapshot = || Inventory::load_snapshot(&manifest, "test").unwrap();
    let lock =
        || Inventory::load_locked(&manifest, "test", "ck setup", Duration::from_secs(2)).unwrap();

    let mut inventory = lock();
    inventory.record("binary-placement", &existing, serde_json::Map::new());
    inventory.save().unwrap();
    let old = snapshot();
    assert!(old.owns_path("binary-placement", &existing));
    assert!(!known_unsupported(&old, "1.0.0"));

    nvidia_driver::with(true, || remember_unsupported(&mut inventory, "1.0.0")).unwrap();
    drop(inventory);
    let mut inventory = lock();
    inventory.record(
        "runtime-definition",
        &root.join("service"),
        serde_json::Map::new(),
    );
    inventory.save().unwrap();
    let saved = snapshot();
    assert!(saved.owns_path("binary-placement", &existing));
    assert!(!known_unsupported(&saved, "1.0.0"));
    nvidia_driver::with(true, || {
        assert!(known_unsupported(&saved, "1.0.0"));
        assert!(!known_unsupported(&saved, "1.1.0"));
    });
}
