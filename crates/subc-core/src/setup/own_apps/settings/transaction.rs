//! Runs one ordinary settings-file plan. Its receipt, not the presence of the
//! staged files, decides whether rollback should leave the settings alone.

use std::{collections::BTreeSet, path::Path, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use subc_control::config::{ConfigControlRequest as Request, Digest};

use super::{Approved, FileEdit};
use crate::setup::own_apps::{machine::Failure, protocol::Refusal};

#[cfg(test)]
mod tests;

const CONTROL_BUDGET: Duration = Duration::from_secs(30);
const APPROVAL_BUDGET: Duration = Duration::from_secs(300);

pub(in crate::setup::own_apps) trait Control {
    async fn request(&mut self, request: Request, budget: Duration) -> Result<Value, Refusal>;
    async fn restart(&mut self, module: &str) -> Result<(), Refusal>;
    async fn wait_applied(&mut self, module: &str, generation: u64) -> Result<(), Refusal>;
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

fn plan_error() -> Refusal {
    Refusal::new(
        "settings_plan_unavailable",
        "CortexKit couldn't prepare a plan just for these settings.",
    )
}

fn unknown() -> Refusal {
    Refusal::new("settings_outcome_unknown", "CortexKit couldn't confirm whether the settings were approved. Run `ck connect` again to check.")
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
        if matches!(self.phase, Phase::Prepared) {
            let status = control.request(Request::Status {}, CONTROL_BUDGET).await?;
            let on = status["status"]["approval"]["on"]
                .as_bool()
                .ok_or_else(plan_error)?;
            // The caller must persist `Prepared` before any of these writes.
            for file in &self.files {
                file.edit.publish()?;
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
                    Err(error)
                        if matches!(
                            error.code.as_str(),
                            "approval_declined"
                                | "operator_declined"
                                | "plan_stale"
                                | "config_changed_since_review"
                        ) =>
                    {
                        self.phase = Phase::Declined;
                        persist(self).map_err(Failure::Uncertain)?;
                        return Err(error.into());
                    }
                    Err(error) => return Err(Failure::Uncertain(error)),
                }
            } else {
                self.phase = Phase::Approved {
                    receipt: self.receipt(0),
                    restart: false,
                };
            }
            persist(self).map_err(Failure::Uncertain)?;
        }
        if let Phase::Asking { digest } = &self.phase {
            // A power cut or Ctrl+C can lose the response to an approval that
            // did take effect. Don't ask again or undo a still-pending plan.
            let history = control
                .request(Request::History {}, CONTROL_BUDGET)
                .await
                .map_err(Failure::Uncertain)?;
            let digest = serde_json::to_value(digest).map_err(|_| Failure::Uncertain(unknown()))?;
            let generation = history["generations"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|generation| generation["plan_digest"] == digest)
                .and_then(|generation| generation["id"].as_u64())
                .ok_or_else(|| Failure::Uncertain(unknown()))?;
            self.phase = Phase::Approved {
                receipt: self.receipt(generation),
                restart: false,
            };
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
            .map(|row| (row.module.as_str(), row.edit.path.as_path()))
            .collect();
        view["nothing_to_approve"] != true
            && rows(&view["refusals"]).is_empty()
            && rows(&view["waiting_modules"]).is_empty()
            && rows(&view["program_changes"]).is_empty()
            && rows(&changes["policy_changes"]).is_empty()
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
        &self,
        control: &mut impl Control,
    ) -> Result<bool, Refusal> {
        match self.phase {
            Phase::Approved { .. } => return Ok(false),
            Phase::Asking { .. } => return Err(unknown()),
            _ => {}
        }
        for file in self.files.iter().rev() {
            if !file.edit.restore_unapproved()? {
                control.left_alone(&file.edit.path);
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
                "CortexKit's settings declaration is still waiting for approval.",
            ));
        }
        Ok(true)
    }
}
