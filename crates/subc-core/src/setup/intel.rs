//! Check the Intel downloads before Setup creates a log, lock or journal.

use std::path::Path;

use cortexkit_release_index::ReleaseIndex;

use super::{
    bootstrap_error::{BootstrapError, BootstrapErrorClass as Class},
    components,
    conversion::selected_components,
    inventory::Inventory,
    local_mcp,
    model::ReleaseAvailability,
    AlphaTarget, Component, PlanOutcome, PlatformObservation, SetupObserved, SetupRequest,
    SignedIndex,
};

const INTEL: AlphaTarget = AlphaTarget::DarwinX64;
pub(super) const ENGINE_NOT_AVAILABLE: &str =
    "The Local AI Engine needs a Mac with Apple silicon. Search finds words here, and speech goes to a provider.";

pub(super) fn pending_sentence(parts: &str) -> String {
    format!(
        "CortexKit for Intel Macs is coming, but these parts don't have downloads yet: {parts}."
    )
}

/// Keep the signed list for the plan, so a separate lookup can't authorize a
/// partial install after this check.
#[doc(hidden)]
pub fn preflight(request: &SetupRequest) -> Result<Option<SignedIndex>, BootstrapError> {
    preflight_for(request, false)
}

pub(super) fn check_terminal_bootstrap() -> Result<(), BootstrapError> {
    preflight_for(&SetupRequest::install(Vec::new()), true).map(drop)
}

fn preflight_for(
    request: &SetupRequest,
    bootstrap_ck: bool,
) -> Result<Option<SignedIndex>, BootstrapError> {
    if request.uninstall
        || request.choose
        || PlatformObservation::current() != PlatformObservation::Supported(INTEL)
    {
        return Ok(None);
    }
    let index = super::release_index::fetch_index(
        &super::release_index::index_url(),
        super::release_index::INSTALL_INDEX_DEADLINE,
    )
    .map_err(|error| BootstrapError::new(Class::ListUnusable, error.to_string()))?;
    let root = super::data_directory().map_err(BootstrapError::unavailable)?;
    check_at(
        &index,
        request,
        &root,
        &subc_daemon::daemon_config::default_config_path(),
        bootstrap_ck,
    )?;
    Ok(Some(index))
}

pub(super) fn check_bootstrap(
    index: &SignedIndex,
    target: AlphaTarget,
    with_app: bool,
) -> Result<(), BootstrapError> {
    if target != INTEL {
        return Ok(());
    }
    let root = super::data_directory().map_err(BootstrapError::unavailable)?;
    let request = SetupRequest {
        first_install: with_app,
        ..SetupRequest::install(Vec::new())
    };
    check_at(
        index,
        &request,
        &root,
        &subc_daemon::daemon_config::default_config_path(),
        true,
    )
}

fn check_at(
    index: &ReleaseIndex,
    request: &SetupRequest,
    root: &Path,
    config_path: &Path,
    bootstrap_ck: bool,
) -> Result<(), BootstrapError> {
    let snapshot = Inventory::load_snapshot(root.join("installer-manifest.json"), INTEL.label())
        .map_err(BootstrapError::unavailable)?;
    let mut request = request.clone();
    if request.yes && super::is_bare_setup(&request) && !request.first_install && !request.with_app
    {
        request.with_app =
            super::apply::app_offer::would_offer(&snapshot).map_err(BootstrapError::unavailable)?;
    }
    let bin = root.join("bin");
    let needs_part = |part| !components::is_setup_installed(part, &bin, &snapshot);
    let needs_mcp = local_mcp::programs(INTEL)
        .iter()
        .any(|program| !components::desired_binary_is_owned(&bin, program, &snapshot))
        && !local_mcp::has_own_entry(config_path, &bin).unwrap_or(false);
    check_packages(index, &request, bootstrap_ck, needs_part, needs_mcp)
}

fn check_packages(
    index: &ReleaseIndex,
    request: &SetupRequest,
    bootstrap_ck: bool,
    needs_part: impl Fn(Component) -> bool,
    needs_mcp: bool,
) -> Result<(), BootstrapError> {
    let listed = |part: Component, name| {
        index
            .components
            .get(part.label())
            .and_then(|component| component.assets.get(INTEL.label()))
            .is_some_and(|assets| assets.contains_key(name))
    };
    let has_part =
        |part| components::required_setup_assets(part, INTEL).all(|name| listed(part, name));
    if request.optional_components.contains(&Component::Synapse) && !has_part(Component::Synapse) {
        return Err(BootstrapError::new(
            Class::IntelLocalAiUnavailable,
            ENGINE_NOT_AVAILABLE,
        ));
    }
    let selected = selected_components(request);
    let mut missing: Vec<_> = selected
        .iter()
        .copied()
        .filter(|&part| part != Component::Synapse && needs_part(part) && !has_part(part))
        .map(Component::person_name)
        .collect();
    if bootstrap_ck
        && !listed(Component::Core, "ck")
        && !missing.contains(&Component::Core.person_name())
    {
        missing.push(Component::Core.person_name());
    }
    if needs_mcp
        && selected.contains(&Component::Plexus)
        && local_mcp::programs(INTEL)
            .iter()
            .any(|name| !listed(Component::Core, name))
    {
        missing.push(local_mcp::DISPLAY_NAME);
    }
    pending(missing)
}

fn pending(mut parts: Vec<&'static str>) -> Result<(), BootstrapError> {
    if parts.is_empty() {
        return Ok(());
    }
    parts.sort_unstable();
    Err(BootstrapError::intel_pending(parts))
}

fn missing_release(availability: ReleaseAvailability) -> bool {
    matches!(
        availability,
        ReleaseAvailability::NotYetPublished { .. }
            | ReleaseAvailability::DeclaredUnavailable { .. }
            | ReleaseAvailability::Incomplete { .. }
            | ReleaseAvailability::NotRequired
    )
}

pub(super) fn engine_omitted(observed: &SetupObserved) -> bool {
    observed.platform == PlatformObservation::Supported(INTEL)
        && !observed.is_installed_for_selection(Component::Synapse)
        && missing_release(observed.release(Component::Synapse))
}

#[doc(hidden)]
pub fn report_engine_omission(observed: &SetupObserved, request: &SetupRequest) {
    if super::is_bare_setup(request) && !request.choose && engine_omitted(observed) {
        super::presentation::emit_with_causes(
            super::presentation::SetupEvent::SummaryNote {
                line: ENGINE_NOT_AVAILABLE.into(),
            },
            crate::causes::one(crate::causes::new(
                crate::causes::setup::INTEL_LOCAL_AI_UNAVAILABLE,
            )),
        );
    }
}

/// The checklist can select a different set after preflight. It may add only
/// parts that are already installed or have Intel downloads.
pub(super) fn plan_refusal(
    observed: &SetupObserved,
    request: &SetupRequest,
    needs_part: impl Fn(Component) -> bool,
) -> Option<PlanOutcome> {
    if observed.platform != PlatformObservation::Supported(INTEL) {
        return None;
    }
    if request.optional_components.contains(&Component::Synapse)
        && missing_release(observed.release(Component::Synapse))
    {
        return Some(PlanOutcome::Refusal {
            reason: ENGINE_NOT_AVAILABLE.into(),
        });
    }
    pending(
        selected_components(request)
            .into_iter()
            .filter(|&part| {
                part != Component::Synapse
                    && needs_part(part)
                    && missing_release(observed.release(part))
            })
            .map(Component::person_name)
            .collect(),
    )
    .err()
    .map(|error| PlanOutcome::Refusal {
        reason: error.sentence().into_owned(),
    })
}

#[cfg(test)]
mod tests;
