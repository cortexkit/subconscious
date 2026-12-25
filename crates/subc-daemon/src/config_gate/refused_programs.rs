//! Program files that wait for something: refused ones, and approved ones whose
//! file was replaced while the module runs.

use super::*;
use crate::config_gate::{
    capture::{capture_program_observed, file_object_id},
    settings_fingerprint::FileVersion,
    CapturedInput, InputKey,
};
use std::path::PathBuf;
use subc_control::config::ConfigWaitingProgram;

/// What the last look at a refused module's program files saw.
type Seen = Vec<(PathBuf, Option<FileVersion>)>;

/// What the last look saw, so that files are read again only after a change.
#[derive(Default)]
pub(super) struct RefusedProgramWatch {
    refused: BTreeMap<String, Seen>,
    /// The release lists on this computer, and the approved state they were
    /// compared with.
    lists: Option<(Vec<PathBuf>, u64)>,
}

impl RuntimeOwner {
    /// Read new release lists, and look again at each refused program after
    /// its file or the lists changed. When the reason is gone, the hold ends
    /// and the module starts.
    pub(crate) fn follow_program_files(&self) -> Result<()> {
        let (stamped, revision, refused) = {
            let view = self
                .published
                .read()
                .map_err(|_| GateError::new("config_unavailable", "publication is poisoned"))?;
            (
                view.projection.status.state == "stamped",
                view.projection.status.base_revision,
                view.refused_programs()
                    .map(|(module, _)| (module.clone(), look(&view.approved_programs(module))))
                    .collect::<BTreeMap<_, _>>(),
            )
        };
        let Ok(mut watch) = self.refused_program_watch.lock() else {
            return Ok(());
        };
        let lists = Some((release_rule::list_names(), revision));
        let new_lists = watch.lists != lists;
        if !stamped {
            // Without settings approval no module is refused, so there is
            // nothing to look up. The service still notes the newest list,
            // because that limits which release may replace the service.
            if new_lists {
                self.note_newest_list(&release_rule::kept_lists());
                watch.lists = lists;
            }
            return Ok(());
        }
        let changed: Vec<_> = refused
            .iter()
            .filter(|(module, seen)| new_lists || watch.refused.get(*module) != Some(*seen))
            .map(|(module, _)| module.clone())
            .collect();
        watch.refused = refused;
        if new_lists {
            self.note_releases()?;
            watch.lists = lists;
        }
        drop(watch);
        for module in changed {
            if let Err(error) = self.end_refusal_if_resolved(&module) {
                tracing::debug!(module_id = %module, %error, "the program is still refused");
            }
        }
        Ok(())
    }
}

fn look(programs: &BTreeMap<InputKey, CapturedInput>) -> Seen {
    programs
        .keys()
        .filter_map(|key| match key {
            InputKey::Program { path, .. } => Some(PathBuf::from(path)),
            _ => None,
        })
        .map(|path| {
            let version = std::fs::canonicalize(&path)
                .and_then(|path| FileVersion::at_path(&path))
                .ok()
                .flatten();
            (path, version)
        })
        .collect()
}

impl admission::AdmissionCache {
    /// Each module whose program file a start would refuse, with the reason.
    pub(super) fn waiting_programs(&self) -> Vec<ConfigWaitingProgram> {
        let refused: BTreeMap<_, _> = self.refused_programs().collect();
        let mut lists = None;
        self.gated_modules()
            .filter_map(|module| {
                if let Some(reason) = refused.get(module) {
                    return Some(ConfigWaitingProgram::new(module, (*reason).clone()));
                }
                let approved = self.approved_programs(module);
                let current = current_programs(&approved, self.has_proposed_program(module))?;
                let lists = lists.get_or_insert_with(release_rule::kept_lists);
                release_rule::judge(
                    lists,
                    self.releases(),
                    module,
                    &approved,
                    &current,
                    crate::program_place::Files::Installed,
                )
                .err()
                .map(|reason| ConfigWaitingProgram::new(module, reason))
            })
            .collect()
    }
}

/// The program files as they are now, or `None` when they are the approved
/// ones. Reads the bytes only when a file isn't the one that was approved, or
/// when an earlier full look found a change (`proposed`), and then only once
/// for each version of the file. A file that can't be read now isn't a waiting
/// change.
fn current_programs(
    approved: &release_rule::Programs,
    proposed: bool,
) -> Option<release_rule::Programs> {
    let mut current = approved.clone();
    for (key, input) in &mut current {
        if let Some(replaced) = replaced_program(key, input, proposed) {
            *input = replaced;
        }
    }
    (!release_rule::unchanged(approved, &current)).then_some(current)
}

fn replaced_program(
    key: &InputKey,
    approved: &CapturedInput,
    proposed: bool,
) -> Option<CapturedInput> {
    let InputKey::Program { path, .. } = key else {
        return None;
    };
    let subc_config::RecordedValue::Value { value } = &approved.value else {
        return None;
    };
    // Only a compiled program records where its file lies. A changed script is
    // found when its module starts, and the module list says so.
    let recorded = value.get(crate::config_gate::FILE_OBJECT)?;
    let path = std::path::Path::new(path);
    let resolved = std::fs::canonicalize(path).ok()?;
    let file = subc_os::open_regular_nofollow(&resolved).ok()?;
    let same_file = &serde_json::to_value(file_object_id(&file).ok()?).ok()? == recorded
        && value["length"] == file.metadata().ok()?.len();
    if same_file && !proposed {
        return None;
    }
    let (_, current, _, _) = capture_program_observed(path, &|| Ok(())).ok()?;
    Some(current)
}
