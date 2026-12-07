//! Publish supervisor lifecycle changes to the catalog, not to route admission.

use std::{
    ops::{Deref, DerefMut},
    sync::{Arc, MutexGuard, Weak},
};

use super::{ModuleSpec, SupervisorSnapshot};
use crate::registry::{CatalogLifecycle, Registry};

#[derive(Debug, Clone)]
pub(super) struct LifecycleObserver {
    module: String,
    pub(super) token: u64,
    registry: Weak<Registry>,
}

impl PartialEq for LifecycleObserver {
    fn eq(&self, other: &Self) -> bool {
        self.token == other.token
            && self.module == other.module
            && self.registry.ptr_eq(&other.registry)
    }
}

impl LifecycleObserver {
    pub(super) fn install(
        registry: &Arc<Registry>,
        spec: &ModuleSpec,
        snapshot: &SupervisorSnapshot,
    ) -> Option<Self> {
        let token = registry
            .catalog_install(&spec.module_id, spec.protocol, lifecycle(snapshot))
            .ok()?;
        Some(Self {
            module: spec.module_id.clone(),
            token,
            registry: Arc::downgrade(registry),
        })
    }
}

fn lifecycle(snapshot: &SupervisorSnapshot) -> CatalogLifecycle {
    CatalogLifecycle {
        state: snapshot.state,
        enabled: snapshot.enabled,
        draining_to_replace: snapshot.draining_to_replace,
    }
}

/// A lifecycle edit is published when the snapshot is complete. In particular,
/// a drain's replacement flag and its state become visible together. The
/// registry's catalog projection never takes a supervisor snapshot lock.
pub(super) struct SnapshotGuard<'a> {
    guard: MutexGuard<'a, SupervisorSnapshot>,
    before: CatalogLifecycle,
}

impl<'a> SnapshotGuard<'a> {
    pub(super) fn new(guard: MutexGuard<'a, SupervisorSnapshot>) -> Self {
        Self {
            before: lifecycle(&guard),
            guard,
        }
    }
}

impl Deref for SnapshotGuard<'_> {
    type Target = SupervisorSnapshot;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl DerefMut for SnapshotGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl Drop for SnapshotGuard<'_> {
    fn drop(&mut self) {
        let after = lifecycle(&self.guard);
        if self.before != after {
            if let Some(observer) = &self.guard.catalog {
                if let Some(registry) = observer.registry.upgrade() {
                    registry.catalog_lifecycle_changed(&observer.module, observer.token, after);
                }
            }
        }
    }
}
