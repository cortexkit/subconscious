use super::{
    components, Component, ComponentState, ReleaseArtifactSource, ReleaseAvailability,
    SetupBackend, SetupObserved, SetupOperation, SetupPlan,
};
use crate::setup::{release_index::SignedIndex, AlphaTarget};
use semver::Version;
use std::collections::BTreeMap;

impl SetupBackend {
    /// Capture what this run placed, so checking the public release list does
    /// not hold the install lock or publish a different list to the service.
    #[doc(hidden)]
    pub fn release_recheck(
        &self,
        plan: &SetupPlan,
        before: &SetupObserved,
    ) -> Option<impl FnOnce() -> usize + Send + 'static> {
        let index = self.artifacts.observed_index()?;
        let target = self.artifacts.target();
        let versions: BTreeMap<_, _> = plan
            .operations
            .iter()
            .filter_map(|operation| {
                let &SetupOperation::InstallComponent { component } = operation else {
                    return None;
                };
                if before.component_state(component) != ComponentState::Missing {
                    return None;
                }
                let entry = index.components.get(component.label())?;
                let (program, path) = if component == Component::AlfonsoDesktop {
                    let place = crate::setup::desktop::Place::installed(&self.inventory).ok()?;
                    (component.label(), place.app)
                } else {
                    let program = *components::component_release_binaries_for_target(
                        component, target, index,
                    )
                    .first()?;
                    let path = components::installed_binary_path(&self.paths.binary_home, program);
                    (program, path)
                };
                let asset = entry.assets.get(target.label())?.get(program)?;
                let installed = path.exists()
                    && components::OWNED_BINARY_KINDS.iter().any(|kind| {
                        self.inventory
                            .entry_for_path(kind, &path)
                            .and_then(|row| row["archive_sha256"].as_str())
                            .is_some_and(|archive| archive.eq_ignore_ascii_case(&asset.sha256))
                    });
                if !installed {
                    return None;
                }
                let version = entry.version.as_deref()?;
                Some((component, Version::parse(version).ok()?))
            })
            .collect();
        if versions.is_empty() {
            return None;
        }
        let refresh = self.artifacts.release_recheck()?;
        Some(move || refresh().map_or(0, |fresh| newer_placed_parts(versions, fresh, target)))
    }
}

fn newer_placed_parts(
    versions: BTreeMap<Component, Version>,
    fresh: SignedIndex,
    target: AlphaTarget,
) -> usize {
    let newer: Vec<_> = versions
        .iter()
        .filter_map(|(component, version)| {
            let listed = fresh
                .components
                .get(component.label())?
                .version
                .as_deref()?;
            Version::parse(listed)
                .ok()?
                .cmp_precedence(version)
                .is_gt()
                .then_some(*component)
        })
        .collect();
    let mut source = ReleaseArtifactSource::from_signed_index(fresh, target);
    newer
        .into_iter()
        .filter(|component| {
            matches!(
                source.release_availability(*component),
                Ok(ReleaseAvailability::Available)
            )
        })
        .count()
}
