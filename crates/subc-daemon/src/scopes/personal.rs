use super::{LiveScope, RecordRefusal, ScopeAdmissionRefusal, ScopeTable, INVALID_CONTROL_BODY};
use subc_protocol::{
    error_codes,
    manifest::CapabilityDeclarations,
    scope::{ScopeKind, ScopeRecord, ScopeStamp, SCOPE_PERSONAL_CAPABILITY},
};

impl ScopeTable {
    pub(crate) fn with_personal_scope_owners(mut self, owners: Vec<String>) -> Self {
        self.personal_scope_owners = owners.into_iter().collect();
        self
    }

    pub(super) fn personal_refusal(
        &self,
        owner: &str,
        record: &ScopeRecord,
        held: Option<&LiveScope>,
    ) -> Option<RecordRefusal> {
        let attributes = &record.attributes;
        if attributes.personal == Some(false) {
            return Some((
                INVALID_CONTROL_BODY,
                "attributes.personal must be true or absent".into(),
            ));
        }
        if marked(record) {
            if !self.personal_scope_owners.contains(owner) {
                return Some((
                    error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED,
                    "personal may be set only by an owner listed in personal_scope_owners".into(),
                ));
            }
            if Self::has_gated_attributes(record)
                || attributes.federated.is_some()
                || record.kind == ScopeKind::Federated
                || record.billed_to_parent
                || !record.child_owners.is_empty()
            {
                return Some((
                    error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED,
                    "personal scopes cannot carry managed identity, billing, child_owners or federated facts".into(),
                ));
            }
            if record
                .carriers
                .iter()
                .any(|carrier| carrier.targets.is_none())
            {
                return Some((
                    error_codes::SCOPE_CARRIER_TARGETS_INVALID,
                    "personal carrier entries require explicit targets".into(),
                ));
            }
        }
        if held.is_some_and(|held| {
            held.record.scope_epoch == record.scope_epoch && marked(&held.record) != marked(record)
        }) {
            return Some((
                error_codes::SCOPE_PERSONAL_CHANGED,
                "personal is fixed for the scope epoch; use a higher epoch to change it".into(),
            ));
        }
        None
    }
}

pub(super) fn marked(record: &ScopeRecord) -> bool {
    record.attributes.personal == Some(true)
}

pub(super) fn allows_parent(
    child_owner: &str,
    child: &ScopeRecord,
    parent_owner: &str,
    parent: &ScopeRecord,
) -> bool {
    if marked(child) {
        child_owner == parent_owner && marked(parent)
    } else {
        !marked(parent)
    }
}

pub(crate) fn check_target_support(
    stamp: &ScopeStamp,
    target_module: &str,
    capabilities: Option<&CapabilityDeclarations>,
) -> Result<(), ScopeAdmissionRefusal> {
    if !reader_permitted(stamp, capabilities) {
        return Err(ScopeAdmissionRefusal {
            code: error_codes::TARGET_PERSONAL_UNSUPPORTED,
            message: format!(
                "target module '{target_module}' does not provide {SCOPE_PERSONAL_CAPABILITY}"
            ),
        });
    }
    Ok(())
}

pub(crate) fn reader_permitted(
    stamp: &ScopeStamp,
    capabilities: Option<&CapabilityDeclarations>,
) -> bool {
    stamp.attributes.personal != Some(true)
        || capabilities.is_some_and(|caps| {
            caps.provides
                .iter()
                .any(|cap| cap == SCOPE_PERSONAL_CAPABILITY)
        })
}

#[cfg(test)]
mod tests;
