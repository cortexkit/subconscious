use std::collections::BTreeSet;

use super::{
    components::needs_closure,
    model::{Component, SetupRequest},
};

pub const fn is_bare_setup(request: &SetupRequest) -> bool {
    !request.uninstall && request.convert.is_none() && request.optional_components.is_empty()
}

/// Whether a run gives an empty vault everything that setup had put into the old
/// one: every installed module's permissions, Model Runner's deployment key and
/// the message bus's keys. Only such a run also has the recovery key's step, so
/// only there may a person start again with an empty vault.
pub const fn renews_vault(request: &SetupRequest) -> bool {
    is_bare_setup(request) && !request.choose
}

pub(super) const REQUIRED_COMPONENTS: [Component; 3] =
    [Component::Core, Component::Claustrum, Component::Account];

/// Selects components through the ordinary component-add path. A confirmed
/// AFT conversion contributes AFT to this same set, so it cannot
/// acquire a separate installation or configuration path.
pub fn selected_components(request: &SetupRequest) -> BTreeSet<Component> {
    if request.uninstall {
        return BTreeSet::new();
    }
    if is_bare_setup(request) {
        let selected = |component: &Component| {
            request.first_install || request.with_app || *component != Component::AlfonsoDesktop
        };
        return match &request.installation_parts {
            Some(parts) => parts.components().filter(selected).collect(),
            None => Component::default_components().filter(selected).collect(),
        };
    }
    needs_closure(
        REQUIRED_COMPONENTS
            .into_iter()
            .chain(request.optional_components.iter().copied())
            .chain(
                request
                    .convert
                    .filter(|component| *component != Component::AlfonsoDesktop),
            ),
    )
}

/// An explicit conversion may be planned for review, but authorization remains
/// absent until the caller has supplied the confirmation flag.
pub const fn explicit_conversion_requires_confirmation(request: &SetupRequest) -> bool {
    request.convert.is_some() && !request.conversion_confirmed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_conversion_selects_the_same_component_as_component_addition() {
        let add = SetupRequest::install(vec![Component::Aft]);
        let mut convert = SetupRequest::install(Vec::new());
        convert.convert = Some(Component::Aft);
        convert.conversion_confirmed = true;

        assert_eq!(selected_components(&add), selected_components(&convert));
    }

    #[test]
    fn an_unconfirmed_explicit_conversion_is_not_authorized() {
        let mut request = SetupRequest::install(Vec::new());
        request.convert = Some(Component::Aft);
        assert!(explicit_conversion_requires_confirmation(&request));
        request.conversion_confirmed = true;
        assert!(!explicit_conversion_requires_confirmation(&request));
    }
}
