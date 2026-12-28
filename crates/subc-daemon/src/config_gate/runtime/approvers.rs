use super::RuntimeOwner;
use crate::config_store::{approvers::Refusal, Approvers, ConfigStore, StoreState};
use std::sync::Arc;
use subc_protocol::approver::STORE_UNAVAILABLE;

impl RuntimeOwner {
    pub(crate) fn update_approvers<T>(
        &self,
        edit: impl FnOnce(&mut ConfigStore) -> Result<T, Refusal>,
    ) -> Result<T, Refusal> {
        let mut state = self.lock().map_err(|_| STORE_UNAVAILABLE)?;
        if state.recovery_exit_hold {
            return Err(STORE_UNAVAILABLE);
        }
        // A key-list change publishes the store, not a settings generation.
        state.store_read(edit)
    }

    pub(crate) fn read_approvers(&self) -> Option<Arc<Approvers>> {
        self.polled_snapshot().ok()?.approvers.clone()
    }

    pub(crate) fn check_phone_proof(
        &self,
        list: Option<&Approvers>,
        request: &subc_protocol::consent::ConsentRequest,
        response: &subc_protocol::consent::ConsentResponse,
        first_sent_ms: u64,
        connected_devices_proves: bool,
    ) -> Result<(), crate::operator_confirm::proof::Judgement> {
        self.phone_proofs.check(
            list,
            request,
            response,
            first_sent_ms,
            connected_devices_proves,
        )
    }
}

pub(super) fn loaded(store: &ConfigStore, recovering: bool) -> Option<&Approvers> {
    let (state, body) = store.loaded_admission_state();
    if recovering
        || store.loaded_anchor_pending()
        || matches!(
            state,
            StoreState::StoreMissing | StoreState::StoreUnverified
        )
    {
        return None;
    }
    body.approvers.as_ref()
}
