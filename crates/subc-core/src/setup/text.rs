//! Text shared by setup and upgrade views. Rendering here never
//! writes to stdout, so each caller controls where the same words appear.

use std::collections::BTreeSet;

use super::{presentation::part_name, Component, ManagedUpgradeTarget, PlanOutcome, UpgradePlan};

pub(super) fn checklist_part_names(components: &BTreeSet<Component>) -> String {
    const LIMIT: usize = 5;
    let mut names = Component::ALL
        .into_iter()
        .filter(|component| components.contains(component))
        .take(LIMIT)
        .map(part_name)
        .collect::<Vec<_>>();
    if components.len() > LIMIT {
        names.push(format!("and {} more", components.len() - LIMIT));
    }
    names.join(", ")
}

pub(super) const MC_UNPUBLISHED_NOTE: &str = concat!(
    "Magic Context's module (ck-mc) isn't published for public installs yet. Magic Context runs fully inside its OpenCode and Pi plugin, so you don't need the module. Install the plugin with:\n",
    "  OpenCode:    npx @cortexkit/magic-context@latest setup\n",
    "  Pi:          npx @cortexkit/magic-context@latest setup --harness pi\n",
    "  Oh My Pi:    npx @cortexkit/magic-context@latest setup --harness omp\n",
    "The module will install through `ck setup mc` once a release is published.",
);

pub(super) const MC_UNPUBLISHED_APP_NOTE: &str = "The Magic Context module isn't available for public installs yet. You can use Magic Context by installing its plugin for OpenCode, Pi, or Oh My Pi.";

/// Setup leaves unfamiliar programs in place and names the safe next step.
pub fn unowned_binary_refusal(path: &std::path::Path) -> String {
    unowned_binary_refusal_with_text(path, false)
}

pub(super) fn unowned_binary_refusal_with_text(path: &std::path::Path, stream: bool) -> String {
    let path = super::components::display_home_path(path);
    if stream {
        format!("Setup did not install {path}, so it won't replace it. Move it aside, then try again. Nothing was changed.")
    } else {
        format!("ck setup did not install {path}, so it won't replace it. Move it aside and run ck setup again. Nothing was changed.")
    }
}

pub(super) fn removal_binary_refusal(path: &std::path::Path, detail: &str) -> String {
    format!(
        "Setup can't remove {}: {detail}. Move the file aside, then try again.",
        super::components::display_home_path(path)
    )
}

pub(super) const PENDING_MODULE_CHANGES: &str =
    "Other module changes are waiting for the CortexKit service. Run ck setup first, then try again.";

pub(super) const UPGRADE_BEFORE_SETUP_ENDED: &str =
    "Setup isn't finished on this computer. Run ck setup first, then ck upgrade. Nothing was changed.";

/// The command from the help pages that puts `ck` in its place.
pub const INSTALL_COMMAND: &str = if cfg!(windows) {
    "irm https://cortexkit.io/install/win | iex"
} else {
    "curl -fsSL https://cortexkit.io/install | bash"
};

pub(super) fn upgrade_without_an_installed_ck(copy: &std::path::Path) -> String {
    format!(
        "You started a copy of ck: {}. The ck command itself isn't installed on this computer. Install it with:\n  {INSTALL_COMMAND}\nNothing was changed.",
        super::components::display_home_path(copy)
    )
}

/// Group paths so the explanation and next step appear only once.
pub fn upgrade_unowned_binaries_refusal(paths: &[std::path::PathBuf]) -> String {
    let paths = paths
        .iter()
        .map(|path| format!("  {}", super::components::display_home_path(path)))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "ck upgrade manages only what ck setup installed. ck setup did not install these, so ck upgrade won't replace them:\n{paths}\nMove them aside and run ck setup again. Nothing was changed."
    )
}

/// `ck upgrade` was started from a copy, and the installed `ck` is there.
pub(super) fn upgrade_from_a_copy_refusal(
    copy: &std::path::Path,
    installed: &std::path::Path,
) -> String {
    let installed = super::components::display_home_path(installed);
    format!(
        "You started a copy of ck: {}. Update with the installed one:\n  {installed} upgrade\nNothing was changed.",
        super::components::display_home_path(copy)
    )
}

pub fn upgrade_nothing_managed_refusal() -> String {
    "No CortexKit programs installed by ck setup were found. ck upgrade manages only what ck setup installed. Run ck setup to install them or take over the ones already here. Nothing was changed.".to_string()
}

/// Refusals already contain their actionable wording; do not prefix it again.
pub fn human_blocking_outcome(outcome: &PlanOutcome) -> String {
    match outcome {
        PlanOutcome::Refusal { reason } | PlanOutcome::TargetRefused { reason, .. } => {
            reason.clone()
        }
        _ => outcome.to_string(),
    }
}

/// What `ck upgrade` prints, and the terminal app's update wizard shows,
/// when ownership stops an upgrade before anything is checked: each refusal
/// on its own line. `None` when nothing refuses.
pub fn upgrade_ownership_refusal(outcomes: &[PlanOutcome]) -> Option<String> {
    let refusals = outcomes
        .iter()
        .filter(|outcome| outcome.blocks_execution())
        .map(human_blocking_outcome)
        .collect::<Vec<_>>();
    (!refusals.is_empty()).then(|| refusals.join("\n"))
}

/// What `ck upgrade` prints, and the update wizard shows, when the plan
/// itself is refused: its first blocking outcome. `None` for a plan that may
/// run.
pub fn upgrade_plan_refusal(plan: &UpgradePlan) -> Option<String> {
    (!plan.is_authorized()).then(|| {
        plan.outcomes
            .iter()
            .find(|outcome| outcome.blocks_execution())
            .map(human_blocking_outcome)
            .unwrap_or_else(|| "upgrade could not continue; nothing was changed".to_string())
    })
}

/// Keep diagnostic lines, including their newlines, separate from the summary.
pub fn print_verbose_outcomes(outcomes: &[PlanOutcome], verbose: bool) -> String {
    if !verbose {
        return String::new();
    }
    outcomes
        .iter()
        .map(|outcome| format!("  outcome: {outcome}\n"))
        .collect()
}

/// Put the CLI first; the gateway's label has no comparable release version.
pub fn upgrade_current_summary(discovered: &[ManagedUpgradeTarget]) -> String {
    let mut components = Vec::new();
    let ordered = discovered
        .iter()
        .filter(|item| item.target.is_self_replacing())
        .chain(
            discovered
                .iter()
                .filter(|item| !item.target.is_self_replacing()),
        );
    for item in ordered {
        if item.is_first_placement() {
            continue;
        }
        let target = item.target;
        if target.is_local_mcp() && item.installed_version.is_empty() {
            continue;
        }
        if target.label() == "ck-subc-mcp" || target.is_plexus_catalog() {
            components.push(target.to_string());
        } else {
            components.push(format!("{target} {}", item.installed_version));
        }
    }
    if discovered
        .iter()
        .any(ManagedUpgradeTarget::version_is_unknown)
    {
        "No updates found for the programs that could be checked.".into()
    } else if components.is_empty() {
        upgrade_nothing_managed_refusal()
    } else {
        format!("Everything is up to date ({}).", components.join(" · "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_checklist_refusal_caps_the_list_of_part_names() {
        let names = checklist_part_names(&BTreeSet::from([
            Component::Cingulate,
            Component::Core,
            Component::Broca,
            Component::Insula,
            Component::Aft,
            Component::Claustrum,
            Component::Mc,
        ]));
        assert_eq!(
            names,
            format!(
                "{}, {}, {}, {}, {}, and 2 more",
                part_name(Component::Core),
                part_name(Component::Aft),
                part_name(Component::Mc),
                part_name(Component::Insula),
                part_name(Component::Claustrum)
            )
        );
    }

    #[test]
    fn upgrade_ownership_refusal_ignores_setup_notes() {
        let note = PlanOutcome::SetupNote {
            message: "run ck setup to add a companion program".into(),
        };
        assert_eq!(upgrade_ownership_refusal(std::slice::from_ref(&note)), None);

        let reason = "Move the unowned binary aside and run ck setup again.";
        assert_eq!(
            upgrade_ownership_refusal(&[
                note,
                PlanOutcome::Refusal {
                    reason: reason.into()
                }
            ]),
            Some(reason.to_string())
        );
    }

    #[test]
    fn an_empty_upgrade_summary_does_not_claim_currency() {
        assert_eq!(upgrade_current_summary(&[]), "No CortexKit programs installed by ck setup were found. ck upgrade manages only what ck setup installed. Run ck setup to install them or take over the ones already here. Nothing was changed.");
    }

    #[test]
    fn blocking_outcome_keeps_the_same_refusal_for_every_view() {
        let reason = "Move the binary aside and run ck setup again.";
        assert_eq!(
            human_blocking_outcome(&PlanOutcome::Refusal {
                reason: reason.into()
            }),
            reason
        );
        assert_eq!(
            human_blocking_outcome(&PlanOutcome::TargetRefused {
                component: super::super::Component::Core,
                reason: reason.into(),
            }),
            reason
        );
        assert_eq!(
            print_verbose_outcomes(
                &[PlanOutcome::Refusal {
                    reason: reason.into()
                }],
                true
            ),
            format!("  outcome: refusal: {reason}\n")
        );
        assert_eq!(print_verbose_outcomes(&[], false), "");
    }
}
