//! Modules that the daemon runs without recognising their program.

use std::{collections::BTreeSet, io::Read, path::Path};

use cortexkit_release_index::kept::{self, ReadError, SettledError};
use serde_json::{json, Value};
use subc_control::{CatalogEntry, CatalogOrigin, CatalogState, SupervisorEntry};

use crate::setup::{digest_file, Component};

use super::{
    report::{Finding, Layer, Severity},
    DoctorHost,
};

/// The daemon ignores a placement record above this size.
const RECORD_LIMIT: u64 = 4 * 1024;

/// The modules that could carry the first-party mark but whose program is
/// neither an admitted release nor a recorded development placement.
///
/// `stamped` is whether a person approved the daemon's settings, or `None` when
/// the daemon didn't say. With approved settings, the daemon decides the mark
/// from them, so `other` doesn't mean the same.
pub(super) fn unrecognized<'a>(
    catalog: &'a [CatalogEntry],
    supervised: &[SupervisorEntry],
    stamped: Option<bool>,
) -> Vec<&'a CatalogEntry> {
    if stamped != Some(false) {
        return Vec::new();
    }
    // Modules of a paired computer are in the catalog but not supervised here.
    // The mark needs a first successful health check, so a module that was
    // never asked is still starting.
    let settled = supervised
        .iter()
        .filter(|row| row.enabled && row.live && row.state == "running")
        .filter(|row| row.last_probe_ms.is_some())
        .map(|row| row.module_id.as_str())
        .collect::<BTreeSet<_>>();
    catalog
        .iter()
        .filter(|entry| settled.contains(entry.module_id.as_str()))
        .filter(|entry| entry.state == Some(CatalogState::Running) && entry.ready)
        // Only an explicit `false` makes a module eligible for the mark, and
        // only a daemon that reports origins says `other`.
        .filter(|entry| entry.hosts_third_party_code == Some(false))
        .filter(|entry| entry.origin == Some(CatalogOrigin::Other))
        // An origin newer than this `ck` also reads as `other`; the mark tells
        // them apart.
        .filter(|entry| entry.first_party != Some(true))
        .collect()
}

/// Whether development builds are placed on this computer. Only the placement
/// scripts create the folder.
pub(super) fn developer_computer(host: &dyn DoctorHost) -> bool {
    host.data_directory()
        .is_ok_and(|data| data.join("run/dev-origin").is_dir())
}

/// Whether the service still waits for its first list of our releases, as right
/// after an update from a version that kept none. Until it has one, it can't
/// recognise any program, so that says nothing about the programs.
pub(super) fn awaits_first_list(host: &dyn DoctorHost) -> bool {
    host.data_directory().is_ok_and(|data| {
        matches!(
            kept::current_generation(&data.join("release-index")),
            Err(ReadError::Settled(SettledError::CurrentAbsent))
        )
    })
}

/// What is on disk for one module, for the finding's evidence only.
#[derive(Default)]
pub(super) struct ProgramFacts {
    path: Option<String>,
    sha256: Option<String>,
    recorded_sha256: Option<String>,
}

impl ProgramFacts {
    pub(super) fn read(host: &dyn DoctorHost, module: &str) -> Self {
        let path = host.module_program(module);
        Self {
            sha256: path.as_deref().and_then(|path| digest_file(path).ok()),
            path: path.map(|path| path.to_string_lossy().into_owned()),
            recorded_sha256: host
                .data_directory()
                .ok()
                .and_then(|data| recorded_sha256(&data, module)),
        }
    }
}

fn recorded_sha256(data: &Path, module: &str) -> Option<String> {
    subc_protocol::module_id::module_id_path_hazard(module).ok()?;
    let path = data.join("run/dev-origin").join(format!("{module}.json"));
    let mut bytes = Vec::new();
    subc_os::open_regular_nofollow(&path)
        .ok()?
        .take(RECORD_LIMIT)
        .read_to_end(&mut bytes)
        .ok()?;
    let record: Value = serde_json::from_slice(&bytes).ok()?;
    Some(record["program_sha256"].as_str()?.to_owned())
}

/// The finding for one unrecognised module. On a computer without development
/// builds, only a module that setup installs has a version to go back to, so
/// any other module gives no finding there.
pub(super) fn finding(
    entry: &CatalogEntry,
    developer: bool,
    facts: ProgramFacts,
) -> Option<Finding> {
    let id = entry.module_id.as_str();
    let name = Component::module_name(entry.display_name.as_deref(), id);
    let (summary, remedy) = if developer {
        (
            format!("{name} runs a build without a matching placement record. Write one with scripts/fleet/write-dev-origin-record.sh before the next start."),
            None,
        )
    } else {
        // `ck upgrade` compares the recorded release, not the file, and skips a
        // changed program whose release is current. Setup compares the file.
        let command = format!("ck setup {}", Component::setup_name(id)?);
        (
            format!("{name} isn't running the version that CortexKit installed. Some of its functions may be refused. Run {command} to install it again."),
            Some(command),
        )
    };
    Some(
        Finding::new(
            "module.not_recognized",
            Layer::Module,
            Severity::Warning,
            summary,
            json!({
                "remedy": remedy,
                "module_version": entry.module_version,
                "program": facts.path,
                "program_sha256": facts.sha256,
                "recorded_sha256": facts.recorded_sha256,
            }),
        )
        .for_module(id),
    )
}
