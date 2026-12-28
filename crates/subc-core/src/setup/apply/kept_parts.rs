use std::path::Path;

use super::SetupBackend;
use crate::setup::{
    is_bare_setup,
    presentation::{self, part_plain_name},
    Component, PlanOutcome, SetupObserved, SetupPlan, SetupRequest,
};

impl SetupBackend {
    #[doc(hidden)]
    pub fn show_kept_part_notices(
        &self,
        request: &SetupRequest,
        observed: &SetupObserved,
        plan: &SetupPlan,
    ) {
        for line in notices(&self.paths.data_dir, request, observed, plan) {
            presentation::important(line);
        }
    }
}

fn notices(
    data: &Path,
    request: &SetupRequest,
    observed: &SetupObserved,
    plan: &SetupPlan,
) -> Vec<String> {
    if !is_bare_setup(request) || request.choose || !plan.is_authorized() {
        return Vec::new();
    }
    Component::ALL
        .into_iter()
        .filter(|part| !plan.validation.contains(part) && has_data(data, *part))
        .map(|part| {
            let reason = omission_reason(part, request, observed, plan).replace(char::is_control, " ");
            let reason = reason.trim().trim_end_matches('.');
            format!(
                "Data for {} is still on this computer. Run `ck setup {}` to install it. Setup left it out: {reason}.",
                part_plain_name(part),
                part.label(),
            )
        })
        .collect()
}

fn has_data(data: &Path, part: Component) -> bool {
    std::iter::once(part.label())
        .chain(part.module_id().filter(|id| *id != part.label()))
        .any(|name| subc_os::open_directory_nofollow_all(&data.join(name)).is_ok())
}

fn omission_reason<'a>(
    part: Component,
    request: &SetupRequest,
    observed: &SetupObserved,
    plan: &'a SetupPlan,
) -> &'a str {
    if let Some(reason) = plan.outcomes.iter().find_map(|outcome| match outcome {
        PlanOutcome::LeftOut { component, reason } if *component == part => Some(reason.as_str()),
        _ => None,
    }) {
        return reason.strip_prefix("refusal: ").unwrap_or(reason);
    }
    match part {
        Component::Synapse if observed.listed_synapse_is_known_unsupported => {
            "Local AI Engine cannot run on this computer"
        }
        Component::AlfonsoDesktop if !request.with_app && !request.first_install => {
            "the app was not selected"
        }
        _ => "this part was not selected",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    #[test]
    fn bare_setup_names_only_omitted_parts_with_kept_data_and_says_how_to_add_them() {
        let scratch = ScratchDir::new("kept-parts");
        let root = scratch.path().canonicalize().unwrap();
        for name in ["plexus", "thalamus-harness", "synapse"] {
            std::fs::create_dir(root.join(name)).unwrap();
        }
        let plan = SetupPlan {
            operations: Vec::new(),
            outcomes: vec![
                PlanOutcome::LeftOut {
                    component: Component::Plexus,
                    reason: "refusal: its settings need review".into(),
                },
                PlanOutcome::LeftOut {
                    component: Component::Thalamus,
                    reason: "no published release".into(),
                },
                PlanOutcome::LeftOut {
                    component: Component::Basal,
                    reason: "no published release".into(),
                },
            ],
            validation: vec![Component::Synapse],
            permission_repair: false,
        };
        let observed = SetupObserved::unconfigured_current_host();
        let bare = SetupRequest::install(Vec::new());
        let lines = notices(&root, &bare, &observed, &plan);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "Data for Service Connections is still on this computer. Run `ck setup plexus` to install it. Setup left it out: its settings need review.");
        assert!(lines[1].contains("`ck setup thalamus`"));
        assert!(lines[1].ends_with("no published release."));
        let named = SetupRequest::install(vec![Component::Plexus]);
        assert!(notices(&root, &named, &observed, &plan).is_empty());
    }
}
