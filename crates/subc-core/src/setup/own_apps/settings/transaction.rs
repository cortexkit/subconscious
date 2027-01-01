//! Runs one ordinary settings-file plan. Its receipt, not the presence of the
//! staged files, decides whether rollback should leave the settings alone.

use std::{collections::BTreeSet, path::Path, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use subc_control::config::{ConfigControlRequest as Request, Digest};

use super::{Approved, FileEdit};
use crate::setup::{
    install_lock::InstallHold,
    own_apps::{machine::Failure, protocol::Refusal},
    presentation::alfonso_is_installed,
    settings_protection::decided_policy,
};

#[cfg(test)]
mod tests;

const CONTROL_BUDGET: Duration = Duration::from_secs(30);
const APPROVAL_BUDGET: Duration = Duration::from_secs(300);
const APPROVAL_POLL: Duration = Duration::from_secs(2);

fn open_question(alfonso: bool) -> &'static str {
    if alfonso {
        "The question about these settings is still open. Answer it in Alfonso, on your phone, or in the window on this computer."
    } else {
        "The question about these settings is still open. Answer it on your phone, or in the window on this computer."
    }
}

pub(in crate::setup::own_apps) trait Control {
    fn hold_files(&self) -> Result<Option<InstallHold>, Refusal> {
        Ok(None)
    }
    async fn request(&mut self, request: Request, budget: Duration) -> Result<Value, Refusal>;
    async fn restart(&mut self, module: &str) -> Result<(), Refusal>;
    async fn wait_applied(&mut self, module: &str, generation: u64) -> Result<(), Refusal>;
    fn approval_waiting(&mut self, message: &str);
    fn left_alone(&mut self, path: &Path);
}

#[derive(Deserialize, Serialize)]
pub(in crate::setup::own_apps) struct ModuleEdit {
    pub(in crate::setup::own_apps) module: String,
    pub(in crate::setup::own_apps) alternate: bool,
    pub(in crate::setup::own_apps) edit: FileEdit,
}

#[derive(Deserialize, Serialize)]
pub(in crate::setup::own_apps) struct Staged {
    pub(in crate::setup::own_apps) files: Vec<ModuleEdit>,
    pub(in crate::setup::own_apps) created_keys: Vec<String>,
    phase: Phase,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Prepared,
    Asking { digest: Digest },
    Approved { receipt: Approved, restart: bool },
    Declined,
}

#[derive(Debug, PartialEq, Eq)]
enum Review {
    Approved(u64),
    Open,
    Ended,
}

fn plan_error() -> Refusal {
    Refusal::new(
        "settings_plan_unavailable",
        "CortexKit couldn't prepare a plan just for these settings.",
    )
}

fn unknown() -> Refusal {
    Refusal::new("settings_outcome_unknown", "CortexKit couldn't confirm whether the settings were approved. Run `ck connect` again to check.")
}

async fn history(control: &mut impl Control, digest: &Value) -> Result<Option<u64>, Refusal> {
    let reply = control.request(Request::History {}, CONTROL_BUDGET).await?;
    for (field, generation) in [("generations", "id"), ("pruned", "generation")] {
        let rows = reply[field].as_array().ok_or_else(unknown)?;
        if let Some(row) = rows.iter().find(|row| &row["plan_digest"] == digest) {
            return row[generation].as_u64().map(Some).ok_or_else(unknown);
        }
    }
    Ok(None)
}

async fn recover_review(control: &mut impl Control, digest: &Digest) -> Result<Review, Refusal> {
    let key = serde_json::to_value(digest).map_err(|_| unknown())?;
    if let Some(generation) = history(control, &key).await? {
        return Ok(Review::Approved(generation));
    }
    // Discard and approval are serialized by the service. Checking a plan's
    // status and then restoring files would let a late yes approve those files.
    match control
        .request(
            Request::PlanDiscard {
                digest: digest.clone(),
            },
            CONTROL_BUDGET,
        )
        .await
    {
        Ok(reply) if reply["op"] == "config.plan_discard" => Ok(Review::Ended),
        Err(error) if error.code == "plan_in_review" => Ok(Review::Open),
        Err(error) if error.code == "unknown_plan" => {
            // Approval can remove a plan after the first history read.
            Ok(history(control, &key)
                .await?
                .map_or(Review::Ended, Review::Approved))
        }
        _ => Err(unknown()),
    }
}

impl Staged {
    pub(in crate::setup::own_apps) fn new(
        files: Vec<ModuleEdit>,
        created_keys: Vec<String>,
    ) -> Self {
        Self {
            files,
            created_keys,
            phase: Phase::Prepared,
        }
    }

    pub(in crate::setup::own_apps) fn is_prepared(&self) -> bool {
        matches!(self.phase, Phase::Prepared)
    }

    pub(in crate::setup::own_apps) fn is_approved(&self) -> bool {
        matches!(self.phase, Phase::Approved { .. })
    }

    fn modules(&self) -> BTreeSet<&str> {
        self.files.iter().map(|edit| edit.module.as_str()).collect()
    }

    fn alternate_modules(&self) -> BTreeSet<&str> {
        self.files
            .iter()
            .filter(|edit| edit.alternate)
            .map(|edit| edit.module.as_str())
            .collect()
    }

    fn receipt(&self, generation: u64) -> Approved {
        Approved {
            generation,
            files: self
                .files
                .iter()
                .map(|file| file.edit.approved_file())
                .collect(),
        }
    }

    pub(in crate::setup::own_apps) async fn apply(
        &mut self,
        control: &mut impl Control,
        mut persist: impl FnMut(&Self) -> Result<(), Refusal>,
    ) -> Result<Approved, Failure> {
        if let Phase::Asking { digest } = &self.phase {
            let recovered = tokio::time::timeout(APPROVAL_BUDGET, async {
                let mut announced = false;
                loop {
                    match recover_review(control, digest).await? {
                        Review::Open => {
                            if !announced {
                                control.approval_waiting(open_question(alfonso_is_installed()));
                                announced = true;
                            }
                            tokio::time::sleep(APPROVAL_POLL).await;
                        }
                        decision => return Ok::<_, Refusal>(decision),
                    }
                }
            })
            .await
            .map_err(|_| Failure::Uncertain(unknown()))?
            .map_err(Failure::Uncertain)?;
            self.phase = match recovered {
                Review::Approved(generation) => Phase::Approved {
                    receipt: self.receipt(generation),
                    restart: false,
                },
                Review::Ended => Phase::Declined,
                Review::Open => unreachable!(),
            };
            persist(self).map_err(Failure::Uncertain)?;
        }
        if matches!(self.phase, Phase::Declined) {
            self.phase = Phase::Prepared;
            persist(self).map_err(Failure::Uncertain)?;
        }
        if matches!(self.phase, Phase::Prepared) {
            let status = control.request(Request::Status {}, CONTROL_BUDGET).await?;
            let on = status["status"]["approval"]["on"]
                .as_bool()
                .ok_or_else(plan_error)?;
            // The caller must persist `Prepared` before any of these writes.
            {
                let _hold = control.hold_files()?;
                for file in &self.files {
                    file.edit.publish()?;
                }
            }
            for module in self.alternate_modules() {
                if status["status"]["declaration_pending"]
                    .get(module)
                    .is_none()
                {
                    control.restart(module).await?;
                }
            }
            if on {
                let alternate = self.alternate_modules();
                if !alternate.is_empty() {
                    tokio::time::timeout(CONTROL_BUDGET, async {
                        loop {
                            let status =
                                control.request(Request::Status {}, CONTROL_BUDGET).await?;
                            if alternate.iter().all(|module| {
                                status["status"]["declaration_pending"]
                                    .get(*module)
                                    .is_some()
                            }) {
                                return Ok::<(), Refusal>(());
                            }
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                    })
                    .await
                    .map_err(|_| plan_error())??;
                }
                let plan = control
                    .request(
                        Request::Plan {
                            base_generations: None,
                            edits: None,
                        },
                        CONTROL_BUDGET,
                    )
                    .await?;
                let view = &plan["view"];
                let digest: Digest =
                    serde_json::from_value(view["digest"].clone()).map_err(|_| plan_error())?;
                if !self.matches_plan(view) || !self.receipt(0).matches_files()? {
                    control
                        .request(Request::PlanDiscard { digest }, CONTROL_BUDGET)
                        .await?;
                    return Err(plan_error().into());
                }
                self.phase = Phase::Asking {
                    digest: digest.clone(),
                };
                persist(self).map_err(Failure::Uncertain)?;
                match control
                    .request(Request::Apply { digest }, APPROVAL_BUDGET)
                    .await
                {
                    Ok(reply) => {
                        let generation = reply["generation"]
                            .as_u64()
                            .ok_or_else(|| Failure::Uncertain(unknown()))?;
                        self.phase = Phase::Approved {
                            receipt: self.receipt(generation),
                            restart: reply["restart_required"] == true,
                        };
                    }
                    Err(error) => {
                        // The service may retain the plan even after a refusal.
                        // Rollback must still check that it cannot be approved.
                        return Err(error.into());
                    }
                }
            } else {
                self.phase = Phase::Approved {
                    receipt: self.receipt(0),
                    restart: false,
                };
            }
            persist(self).map_err(Failure::Uncertain)?;
        }
        match &self.phase {
            Phase::Approved { receipt, restart } => {
                for module in self.modules() {
                    if *restart {
                        control.restart(module).await?;
                    }
                    control.wait_applied(module, receipt.generation).await?;
                }
                Ok(receipt.clone())
            }
            _ => Err(plan_error().into()),
        }
    }

    fn matches_plan(&self, view: &Value) -> bool {
        let rows = |value: &Value| value.as_array().cloned().unwrap_or_default();
        let changes = &view["plan"]["changeset"];
        let allowed = self.modules();
        let recorded = rows(&view["settings_file_change"]["files"]);
        let recorded: Option<BTreeSet<_>> = recorded
            .iter()
            .map(|row| {
                if row["layer"] != "user" {
                    return None;
                }
                Some((row["module_id"].as_str()?, Path::new(row["path"].as_str()?)))
            })
            .collect();
        let expected: BTreeSet<_> = self
            .files
            .iter()
            // A module declaring its ordinary filename again reports that
            // path, not the alternate path it no longer reads.
            .filter(|row| {
                !(row.alternate && row.edit.after.is_none() && row.edit.after_backup.is_none())
            })
            .map(|row| (row.module.as_str(), row.edit.path.as_path()))
            .collect();
        let alternate_removals: BTreeSet<_> = self
            .files
            .iter()
            .filter(|row| {
                row.alternate && row.edit.after.is_none() && row.edit.after_backup.is_none()
            })
            .map(|row| {
                (
                    row.module.as_str(),
                    row.edit
                        .path
                        .with_file_name(format!("{}.jsonc", row.module)),
                )
            })
            .collect();
        let expected: BTreeSet<_> = expected
            .into_iter()
            .chain(
                alternate_removals
                    .iter()
                    .map(|(module, path)| (*module, path.as_path())),
            )
            .collect();
        view["nothing_to_approve"] != true
            && rows(&view["refusals"]).is_empty()
            && rows(&view["waiting_modules"]).is_empty()
            && rows(&view["program_changes"]).is_empty()
            && decided_policy(changes).next().is_none()
            && recorded.as_ref() == Some(&expected)
            && rows(&changes["fields"]).iter().all(|field| {
                field["module_id"]
                    .as_str()
                    .is_some_and(|module| allowed.contains(module))
            })
            && changes["launch_manifests"]
                .as_object()
                .is_none_or(|rows| rows.keys().all(|module| allowed.contains(module.as_str())))
    }

    /// Once the files were approved they are not Setup's to take back, even
    /// if proving the app failed. A lost approval reply must be resolved first.
    pub(in crate::setup::own_apps) async fn undo_unapproved(
        &mut self,
        control: &mut impl Control,
        persist: impl FnOnce(&Self) -> Result<(), Refusal>,
    ) -> Result<bool, Refusal> {
        match &self.phase {
            Phase::Approved { .. } => return Ok(false),
            Phase::Asking { digest } => {
                self.phase = match recover_review(control, digest).await? {
                    Review::Approved(generation) => Phase::Approved {
                        receipt: self.receipt(generation),
                        restart: false,
                    },
                    Review::Ended => Phase::Declined,
                    Review::Open => {
                        control.approval_waiting(open_question(alfonso_is_installed()));
                        return Err(unknown());
                    }
                };
                persist(self)?;
                if matches!(self.phase, Phase::Approved { .. }) {
                    return Ok(false);
                }
            }
            Phase::Prepared | Phase::Declined => {}
        }
        {
            let _hold = control.hold_files()?;
            for file in self.files.iter().rev() {
                if !file.edit.restore_unapproved()? {
                    control.left_alone(&file.edit.path);
                }
            }
        }
        for module in self.alternate_modules() {
            control.restart(module).await?;
        }
        let status = control.request(Request::Status {}, CONTROL_BUDGET).await?;
        if self.modules().iter().any(|module| {
            status["status"]["declaration_pending"]
                .get(*module)
                .is_some()
        }) {
            return Err(Refusal::new(
                "settings_still_pending",
                "A change to CortexKit's settings still waits for your approval. Run `ck config status`.",
            ));
        }
        Ok(true)
    }
}
