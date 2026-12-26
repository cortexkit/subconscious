//! Which registry of reverse-request handlers a managed route belongs to.

use std::hash::{Hash, Hasher};

use super::*;

/// The registry whose handlers answer the module's questions on a route.
///
/// Compared by instance: two registries for the same method families can hold
/// different handlers. The key keeps the registry, so no other one can get its
/// address while the key is in use.
#[derive(Debug, Clone)]
pub(super) struct HandlersKey(ReverseRequestRegistry);

impl PartialEq for HandlersKey {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0.inner, &other.0.inner)
    }
}

impl Eq for HandlersKey {}

impl Hash for HandlersKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::ptr::hash(Arc::as_ptr(&self.0.inner), state);
    }
}

impl ReverseRequestRegistry {
    pub(super) fn mark_used_to_open(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .used_to_open = true;
    }

    fn was_used_to_open(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .used_to_open
    }
}

impl RouteKey {
    /// A registry without handlers answers nothing, so it doesn't set routes apart.
    pub(super) fn with_handlers(mut self, registry: &ReverseRequestRegistry) -> Self {
        self.handlers =
            (!registry.capabilities().is_empty()).then(|| HandlersKey(registry.clone()));
        self
    }

    fn differs_only_in_handlers(&self, other: &Self) -> bool {
        let Self {
            target,
            harness,
            session,
            consumer_identity,
            consumer_capabilities,
            role_versions,
            scope,
            expect_target,
            handlers: _,
        } = self;
        *target == other.target
            && *harness == other.harness
            && *session == other.session
            && *consumer_identity == other.consumer_identity
            && *consumer_capabilities == other.consumer_capabilities
            && *role_versions == other.role_versions
            && *scope == other.scope
            && *expect_target == other.expect_target
    }
}

impl Shared {
    /// The routes that closing `key` means. A caller may close with a registry
    /// made only for that, which then stands for every route opened with the
    /// same names. One that opened a route must not close another registry's,
    /// also when its own is closed already.
    pub(super) fn routes_to_close(
        &self,
        key: &RouteKey,
        registry: &ReverseRequestRegistry,
    ) -> Vec<RouteKey> {
        // Without a declared name, no route of this key has handlers.
        if key.consumer_capabilities.is_none() || registry.was_used_to_open() {
            return vec![key.clone()];
        }
        let inner = self.lock_inner();
        inner
            .routes
            .keys()
            .chain(inner.openings.keys())
            .filter(|open| open.differs_only_in_handlers(key))
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect()
    }
}
