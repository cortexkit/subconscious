use subc_core::setup::{left_over::LeftOver, Component, SetupRequest};

pub(super) struct FollowUps {
    pub(super) computers: bool,
    pub(super) recovery_key: bool,
    pub(super) models: bool,
    pub(super) speech: bool,
    pub(super) pending_search_models: bool,
}

impl FollowUps {
    /// Once this computer is set up, an explicit part owns its own questions.
    /// A dependency in the plan is not a request to answer its questions again.
    /// Questions for unfinished work still belong to the run.
    pub(super) fn for_request(request: &SetupRequest, installed: bool, left: &[LeftOver]) -> Self {
        let all = !installed || request.optional_components.is_empty();
        let named = |part| request.optional_components.contains(&part);
        let models = all || named(Component::Synapse);
        Self {
            computers: all
                || named(Component::Callosum)
                || named(Component::Account)
                || left
                    .iter()
                    .any(|item| matches!(item, LeftOver::ComputerAdded { .. })),
            recovery_key: all
                || named(Component::Claustrum)
                || left
                    .iter()
                    .any(|item| matches!(item, LeftOver::NoVault | LeftOver::RecoveryKey(_))),
            models,
            speech: models && !super::installation_use::small(request),
            pending_search_models: left
                .iter()
                .any(|item| matches!(item, LeftOver::SearchModels | LeftOver::RankingModel)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use subc_core::setup::left_over::RecoveryKey;

    #[test]
    fn another_part_does_not_repeat_finished_setup_questions() {
        use Component::*;
        for (part, expected) in [
            (Plexus, (false, false, false)),
            (Callosum, (true, false, false)),
            (Account, (true, false, false)),
            (Claustrum, (false, true, false)),
            (Synapse, (false, false, true)),
        ] {
            let request = SetupRequest::install(vec![part]);
            let scope = FollowUps::for_request(&request, true, &[]);
            assert_eq!(
                (scope.computers, scope.recovery_key, scope.models),
                expected,
                "{part:?}"
            );
        }
    }

    #[test]
    fn a_first_install_and_unfinished_steps_keep_their_questions() {
        let request = SetupRequest::install(vec![Component::Plexus]);
        let first = FollowUps::for_request(&request, false, &[]);
        assert!(first.computers && first.recovery_key && first.models);

        let left = [
            LeftOver::RecoveryKey(RecoveryKey::Nowhere),
            LeftOver::SearchModels,
        ];
        let pending = FollowUps::for_request(&request, true, &left);
        assert!(!pending.computers && pending.recovery_key && pending.pending_search_models);
    }
}
