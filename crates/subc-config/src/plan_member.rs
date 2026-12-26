/// How an approval card must treat a top-level member of `apply_plan`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlanMember {
    /// Nothing a person needs to see: a card need not show it to offer approval.
    Bookkeeping,
    /// A card must show it, or allow only declining.
    Shown,
    /// The plan cannot be applied, so a card must never offer approval.
    Refusal,
}

/// Classify one top-level member name of `Changeset::apply_plan` for an approval card.
///
/// This answers only for top-level members of `apply_plan`: `review` as a whole is
/// [`PlanMember::Shown`], and its own members are described where they are documented
/// today (`docs/control-plane.md`). An unknown name returns `None`, and a card must
/// offer only declining when `apply_plan` has a member that returns `None`.
pub fn plan_member(name: &str) -> Option<PlanMember> {
    let member = match name {
        // Stored input snapshot of the approved configuration before the plan.
        "previous" => PlanMember::Bookkeeping,
        // Stored input snapshot of the candidate configuration the plan would approve.
        "snapshot" => PlanMember::Bookkeeping,
        // Map of module id to the program identity whose review this generation records.
        "reviewed_programs" => PlanMember::Bookkeeping,
        // User-file write-back record: `unstamped` flag and `write_back` file intents with expected state and candidate digest.
        "edit_plan" => PlanMember::Bookkeeping,
        // Set of `(module, project)` tuples (project `null` for user tuples) this plan approves.
        "tuple_targets" => PlanMember::Bookkeeping,
        // Map of module id and project id to the digest of the reviewed project view, cutoffs, declaration and reviewed build.
        "project_approval_digests" => PlanMember::Bookkeeping,
        // List of fleet settings bindings (module, pointer, held fleet record ids, generation, digest and whether it applied).
        "fleet_records" => PlanMember::Bookkeeping,
        // The safety level before a level plan: `matches` and `nearest`, as `config.safety_levels` names them.
        "level_before" => PlanMember::Bookkeeping,
        // Policy-root ledger checkpoint `{digest, row_count}` that older daemons wrote into stored `apply_plan` after commit. New plans never write it. Keep classifying it as bookkeeping so cards and readers of stored history still read those generations without treating an old member as unknown.
        "policy_root_ledger" => PlanMember::Bookkeeping,
        // What a module's update means for its settings, as `notes` of `config.show`. Only generations that the service
        // recorded itself for a release have it; a card never sees it, but a reader of stored history does.
        "setting_notes" => PlanMember::Bookkeeping,

        // Operation string: `"change"`, `"stamp"`, `"unstamp"` or `"rollback"`. The person who approves on another
        // device didn't send the request, so only the card can tell them that settings approval is being switched off.
        "operation" => PlanMember::Shown,
        // Generation number a rollback returns to, or `null` for other operations.
        "rollback_to" => PlanMember::Shown,
        // Map of module id to its bound activation table (`transition`, `waits_for_next_start`, `explanation` and related flags).
        "module_transitions" => PlanMember::Shown,
        // The reviewer's own `apply_plan` from before the daemon wrapped it, holding raw review details.
        "review" => PlanMember::Shown,
        // Programs whose on-disk identity at rollback planning differs from the target generation's approved program.
        "rollback_programs" => PlanMember::Shown,
        // List of workspace or project files the plan approves writing or adopting, each with its target and expected file state.
        "project_file_approvals" => PlanMember::Shown,
        // Safety level string (such as `"locked"`) that a level plan moves settings to.
        "level_plan" => PlanMember::Shown,
        // `module_id` and plain `file_error` sentence for an invalid daemon settings layer that this plan replaces.
        "replaces_invalid_layer" => PlanMember::Shown,

        // Settings edits refused during review (also listed in `view.refusals`), bound into the digest so apply rejects them.
        "edit_refusals" => PlanMember::Refusal,
        // Project edits refused before module review; the view is never stored and apply cannot apply it.
        "project_refusals" => PlanMember::Refusal,
        // Daemon settings refusals found while planning a stamp (also in `view.refusals`), which block applying the stamp.
        "stamp_refusals" => PlanMember::Refusal,
        // Refusals because the rollback target holds daemon settings this daemon can't read (also in `view.refusals`), blocking apply.
        "rollback_refusals" => PlanMember::Refusal,
        _ => return None,
    };
    Some(member)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_members_map_to_their_group_and_unknown_names_return_none() {
        let expected = [
            ("previous", PlanMember::Bookkeeping),
            ("snapshot", PlanMember::Bookkeeping),
            ("reviewed_programs", PlanMember::Bookkeeping),
            ("edit_plan", PlanMember::Bookkeeping),
            ("tuple_targets", PlanMember::Bookkeeping),
            ("project_approval_digests", PlanMember::Bookkeeping),
            ("fleet_records", PlanMember::Bookkeeping),
            ("level_before", PlanMember::Bookkeeping),
            ("operation", PlanMember::Shown),
            ("rollback_to", PlanMember::Shown),
            ("policy_root_ledger", PlanMember::Bookkeeping),
            ("module_transitions", PlanMember::Shown),
            ("review", PlanMember::Shown),
            ("rollback_programs", PlanMember::Shown),
            ("project_file_approvals", PlanMember::Shown),
            ("level_plan", PlanMember::Shown),
            ("replaces_invalid_layer", PlanMember::Shown),
            ("setting_notes", PlanMember::Bookkeeping),
            ("edit_refusals", PlanMember::Refusal),
            ("project_refusals", PlanMember::Refusal),
            ("stamp_refusals", PlanMember::Refusal),
            ("rollback_refusals", PlanMember::Refusal),
        ];
        for (name, group) in expected {
            assert_eq!(plan_member(name), Some(group), "{name}");
        }
        for unknown in [
            "",
            "unknown_member",
            "Review",
            "level_plans",
            "supervisor_reconcile",
            "daemon_effects",
            "development_widening",
        ] {
            assert_eq!(plan_member(unknown), None, "{unknown}");
        }
    }
}
