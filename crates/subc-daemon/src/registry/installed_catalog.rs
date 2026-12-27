//! Catalog-only state joined with published registrations under the registry lock.

use super::*;
use crate::catalog_manifest_store::{Declaration, Record, Records, Writer};
use crate::supervise::ModuleState;
use std::collections::BTreeSet;
use subc_control::{CatalogState, ModuleProtocol};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CatalogLifecycle {
    pub(crate) state: ModuleState,
    pub(crate) enabled: bool,
    pub(crate) draining_to_replace: bool,
}

impl CatalogLifecycle {
    fn replacing(self) -> bool {
        self.state == ModuleState::Restarting
            || (self.state == ModuleState::Draining && self.draining_to_replace)
    }

    fn state(self, registered: bool, replacing: bool) -> CatalogState {
        // Supervisor state              Catalog state
        // Starting / Running            Running once published; else Starting or Restarting
        // Unresponsive                  Running while published (health is separate)
        // Restarting / replacement drain Restarting until the replacement publishes
        // Stop / disable / shutdown drain Running while published; else Stopped or Disabled
        // Stopped / Disabled / Failed   Running if published; else Stopped / Disabled / Failed
        use ModuleState as S;
        match self.state {
            S::Restarting => CatalogState::Restarting,
            S::Draining if self.draining_to_replace => CatalogState::Restarting,
            _ if registered => CatalogState::Running,
            S::Stopped => CatalogState::Stopped,
            S::Disabled => CatalogState::Disabled,
            S::Failed => CatalogState::Failed,
            S::Draining if !self.enabled => CatalogState::Disabled,
            S::Draining => CatalogState::Stopped,
            S::Starting | S::Running | S::Unresponsive if replacing => CatalogState::Restarting,
            S::Starting | S::Running | S::Unresponsive => CatalogState::Starting,
        }
    }
}

#[derive(Debug)]
struct Installed {
    token: u64,
    protocol: ModuleProtocol,
    lifecycle: CatalogLifecycle,
    replacing: bool,
    /// A fast child can publish before the supervisor marks its process running.
    published_replacement: bool,
    swapping: bool,
    probe_current: bool,
    /// The daemon refused to supervise this configured module. No supervisor
    /// owns the row, so a change of configuration takes it away.
    refused: bool,
}

impl Installed {
    fn new(token: u64, protocol: ModuleProtocol, lifecycle: CatalogLifecycle) -> Self {
        Self {
            token,
            protocol,
            lifecycle,
            replacing: false,
            published_replacement: false,
            swapping: false,
            probe_current: false,
            refused: false,
        }
    }

    fn ready_for_binds(&self) -> bool {
        !matches!(
            self.lifecycle.state,
            ModuleState::Draining | ModuleState::Unresponsive
        )
    }

    fn state(&self, registered: bool) -> CatalogState {
        if self.published_replacement && registered {
            CatalogState::Running
        } else if self.swapping {
            CatalogState::Restarting
        } else {
            self.lifecycle.state(registered, self.replacing)
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct InstalledCatalog {
    /// The `protocol: "subc"` modules that the configuration in force names, and
    /// whether it enables each. `None` until the daemon knows that configuration.
    configured: Option<BTreeMap<String, bool>>,
    /// Counts changes of the listed ids and of completeness. A reader that
    /// takes several locks compares it to learn whether its ids belong together.
    /// It rises only with the generation: a reply that such a change made
    /// incomplete must neither stay in the cache nor leave a watcher waiting.
    membership: u64,
    next_token: u64,
    installed: BTreeMap<String, Installed>,
    records: Records,
    record_sequence: u64,
    writer: Option<Writer>,
}

/// The ids of a full catalog read, with the facts that belong to them.
pub(crate) struct CatalogIds {
    pub(crate) ids: Vec<String>,
    pub(crate) complete: bool,
    pub(crate) membership: u64,
}

/// One module's entry with the catalog facts from the same moment.
pub(crate) struct CatalogModuleSnapshot {
    pub(crate) generation: u64,
    pub(crate) complete: bool,
    pub(crate) module: Option<CatalogModule>,
}

pub(crate) enum CatalogModule {
    Live {
        registration: Box<ModuleRegistration>,
        nonce_verified: bool,
        ready_for_binds: bool,
    },
    Installed(String, CatalogState, Option<Box<Declaration>>),
}

impl RegistryInner {
    fn published(&self, id: &str) -> Option<&RegisteredModule> {
        self.modules
            .get(id)
            .filter(|entry| !self.unpublished.contains(&entry.connection_id))
    }

    pub(super) fn record_catalog_registration(
        &mut self,
        registration: &ModuleRegistration,
        published: bool,
    ) {
        let id = &registration.manifest.module_id;
        let Some(installed) = self.installed_catalog.installed.get_mut(id) else {
            return;
        };
        if installed.protocol == ModuleProtocol::None {
            return;
        }
        if published {
            installed.swapping = false;
            installed.published_replacement |= installed.lifecycle.replacing();
            installed.replacing = false;
        }
        let sequence = self.installed_catalog.next_record_sequence();
        self.installed_catalog.records.insert(
            id.clone(),
            Arc::new(Record::Registration {
                sequence,
                declaration: Box::new(Declaration {
                    manifest: registration.manifest.clone(),
                    control_ops: registration.control_ops.clone(),
                }),
            }),
        );
        self.installed_catalog.persist();
    }
}

impl InstalledCatalog {
    /// Whether the list holds every configured module and no other installed
    /// one. A module that is being removed keeps its row until it has ended,
    /// so comparing both ways also covers a removal that hasn't finished or
    /// that failed.
    fn complete(&self) -> bool {
        self.configured.as_ref().is_some_and(|configured| {
            configured.keys().eq(self
                .installed
                .iter()
                .filter(|(_, module)| module.protocol == ModuleProtocol::Subc)
                .map(|(id, _)| id))
        })
    }

    /// What the module said about itself last: in its registration, or in a
    /// probe of the program that is installed now.
    fn last_declaration(&self, id: &str) -> Option<&Declaration> {
        match self.records.get(id)?.as_ref() {
            Record::Registration { declaration, .. } => Some(declaration),
            Record::Probe { declaration, .. } => declaration
                .as_deref()
                .filter(|_| self.installed.get(id).is_some_and(|m| m.probe_current)),
        }
    }

    fn next_record_sequence(&mut self) -> u64 {
        self.record_sequence = self.record_sequence.saturating_add(1);
        self.record_sequence
    }

    fn persist(&self) {
        if let Some(writer) = &self.writer {
            writer.publish(&self.records);
        }
    }
}

impl Registry {
    pub(crate) fn set_catalog_store(
        &self,
        mut records: Records,
        writer: Writer,
        configured: impl Iterator<Item = (String, ModuleProtocol)>,
    ) -> Result<(), RegistryError> {
        let module_ids: HashSet<_> = configured
            .filter_map(|(id, protocol)| (protocol == ModuleProtocol::Subc).then_some(id))
            .collect();
        let old_len = records.len();
        records.retain(|id, _| module_ids.contains(id));
        let mut inner = self.lock_inner()?;
        let catalog = &mut inner.installed_catalog;
        catalog.record_sequence = records
            .values()
            .map(|record| record.sequence())
            .max()
            .unwrap_or_default();
        catalog.records = records;
        catalog.writer = Some(writer);
        if old_len != catalog.records.len() {
            catalog.persist();
        }
        Ok(())
    }

    pub(crate) async fn catalog_flush(&self) {
        let writer = self
            .lock_inner()
            .ok()
            .and_then(|inner| inner.installed_catalog.writer.clone());
        if let Some(writer) = writer {
            writer.flush().await;
        }
    }

    /// Name the modules of the configuration in force. Call it before the first
    /// of them is added or removed: until the list matches, `catalog.list` says
    /// that it is incomplete. The flag says whether the module is enabled.
    pub(crate) fn catalog_configured(
        &self,
        modules: impl IntoIterator<Item = (String, ModuleProtocol, bool)>,
    ) {
        let configured: BTreeMap<_, _> = modules
            .into_iter()
            .filter(|(_, protocol, _)| *protocol == ModuleProtocol::Subc)
            .map(|(id, _, enabled)| (id, enabled))
            .collect();
        let Ok(mut inner) = self.lock_inner() else {
            return;
        };
        let catalog = &mut inner.installed_catalog;
        let before = (catalog.complete(), catalog.installed.len());
        catalog
            .installed
            .retain(|id, module| !module.refused || configured.contains_key(id));
        catalog.configured = Some(configured);
        if (catalog.complete(), catalog.installed.len()) != before {
            inner.catalog_members_changed();
        }
    }

    /// Whether an enabled module of the configuration in force offers the
    /// control operation `op`, going by what each module declared last, also
    /// when it isn't running now. `None` while that can't be told: the
    /// configuration isn't known, or an enabled module has never declared
    /// itself. A registered module counts even if the configuration disables it.
    pub(crate) fn configured_module_offers(&self, op: &str) -> Option<bool> {
        self.configured_module_has(
            |module| module.control_ops.iter().any(|offered| offered == op),
            |declaration| declaration.control_ops.iter().any(|offered| offered == op),
        )
    }

    /// The same question about a capability that a module provides.
    pub(crate) fn configured_module_provides(&self, capability: &str) -> Option<bool> {
        let provides = |declared: Option<&CapabilityDeclarations>| {
            declared.is_some_and(|all| all.provides.iter().any(|provided| provided == capability))
        };
        self.configured_module_has(
            |module| provides(module.manifest.capabilities.as_ref()),
            |declaration| provides(declaration.manifest.capabilities.as_ref()),
        )
    }

    fn configured_module_has(
        &self,
        registered: impl Fn(&RegisteredModule) -> bool,
        declared: impl Fn(&Declaration) -> bool,
    ) -> Option<bool> {
        let inner = self.lock_inner().ok()?;
        if inner.modules.values().any(registered) {
            return Some(true);
        }
        let mut all_known = true;
        for (id, _) in inner
            .installed_catalog
            .configured
            .as_ref()?
            .iter()
            .filter(|(id, enabled)| **enabled && !inner.modules.contains_key(*id))
        {
            match inner.installed_catalog.last_declaration(id) {
                Some(declaration) if declared(declaration) => return Some(true),
                Some(_) => {}
                None => all_known = false,
            }
        }
        all_known.then_some(false)
    }

    /// List a configured module that the daemon refuses to supervise. Without
    /// a row, a reader would take the module for one that isn't set up here.
    pub(crate) fn catalog_install_refused(&self, id: &str, protocol: ModuleProtocol) {
        let Ok(mut inner) = self.lock_inner() else {
            return;
        };
        let catalog = &mut inner.installed_catalog;
        if protocol != ModuleProtocol::Subc || catalog.installed.contains_key(id) {
            return;
        }
        catalog.next_token = catalog.next_token.wrapping_add(1);
        let lifecycle = CatalogLifecycle {
            state: ModuleState::Failed,
            enabled: true,
            draining_to_replace: false,
        };
        let mut module = Installed::new(catalog.next_token, protocol, lifecycle);
        module.refused = true;
        catalog.installed.insert(id.to_owned(), module);
        inner.catalog_members_changed();
    }

    pub(crate) fn catalog_install(
        &self,
        id: &str,
        protocol: ModuleProtocol,
        lifecycle: CatalogLifecycle,
    ) -> Result<u64, RegistryError> {
        let mut inner = self.lock_inner()?;
        let catalog = &mut inner.installed_catalog;
        let complete = catalog.complete();
        catalog.next_token = catalog.next_token.wrapping_add(1);
        let token = catalog.next_token;
        catalog
            .installed
            .insert(id.to_string(), Installed::new(token, protocol, lifecycle));
        if protocol == ModuleProtocol::Subc
            || catalog.complete() != complete
            || inner.published(id).is_some()
        {
            inner.catalog_members_changed();
        }
        Ok(token)
    }

    pub(crate) fn catalog_reconfigure(
        &self,
        id: &str,
        protocol: ModuleProtocol,
        program_changed: bool,
    ) {
        let Ok(mut inner) = self.lock_inner() else {
            return;
        };
        let catalog = &mut inner.installed_catalog;
        let Some(installed) = catalog.installed.get_mut(id) else {
            return;
        };
        let protocol_changed = installed.protocol != protocol;
        installed.protocol = protocol;
        if protocol == ModuleProtocol::None {
            if catalog.records.remove(id).is_some() {
                catalog.persist();
            }
        } else if program_changed {
            installed.probe_current = false;
        }
        if protocol_changed {
            inner.catalog_members_changed();
        } else if program_changed {
            inner.bump_catalog_generation();
        }
    }

    pub(crate) fn catalog_remove(&self, id: &str) {
        let Ok(mut inner) = self.lock_inner() else {
            return;
        };
        let catalog = &mut inner.installed_catalog;
        let removed = catalog.installed.remove(id);
        if catalog.records.remove(id).is_some() {
            catalog.persist();
        }
        if removed.is_some_and(|module| module.protocol == ModuleProtocol::Subc)
            || inner.published(id).is_some()
        {
            inner.catalog_members_changed();
        }
    }

    pub(crate) fn catalog_lifecycle_changed(
        &self,
        id: &str,
        token: u64,
        lifecycle: CatalogLifecycle,
    ) {
        let Ok(mut inner) = self.lock_inner() else {
            return;
        };
        let registered = inner.published(id).is_some();
        let Some(installed) = inner.installed_catalog.installed.get_mut(id) else {
            return;
        };
        if installed.token != token {
            return;
        }
        let before = (
            installed.state(registered),
            registered && installed.ready_for_binds(),
        );
        if lifecycle.replacing() && !installed.lifecycle.replacing() {
            installed.replacing = true;
            installed.published_replacement = false;
        } else if !lifecycle.replacing() {
            installed.published_replacement = false;
            if registered
                || matches!(
                    lifecycle.state,
                    ModuleState::Stopped | ModuleState::Disabled | ModuleState::Failed
                )
            {
                installed.replacing = false;
            }
        }
        installed.lifecycle = lifecycle;
        if installed.protocol == ModuleProtocol::Subc
            && (
                installed.state(registered),
                registered && installed.ready_for_binds(),
            ) != before
        {
            inner.bump_catalog_generation();
        }
    }

    pub(crate) fn catalog_generation(&self) -> Result<u64, RegistryError> {
        Ok(self.lock_inner()?.catalog_generation)
    }

    pub(crate) fn catalog_swapping(&self, id: &str, swapping: bool) {
        let Ok(mut inner) = self.lock_inner() else {
            return;
        };
        if let Some(installed) = inner.installed_catalog.installed.get_mut(id) {
            if installed.protocol == ModuleProtocol::Subc && installed.swapping != swapping {
                installed.swapping = swapping;
                inner.bump_catalog_generation();
            }
        }
    }

    pub(crate) fn catalog_needs_probe(&self, id: &str) -> bool {
        self.lock_inner().is_ok_and(|inner| {
            let catalog = &inner.installed_catalog;
            catalog
                .installed
                .get(id)
                .is_some_and(|module| module.protocol == ModuleProtocol::Subc)
                && !catalog
                    .records
                    .get(id)
                    .is_some_and(|record| matches!(record.as_ref(), Record::Registration { .. }))
        })
    }

    pub(crate) fn catalog_reuse_probe(&self, id: &str, token: u64, identity: &str) -> bool {
        let Ok(mut inner) = self.lock_inner() else {
            return true;
        };
        let catalog = &mut inner.installed_catalog;
        let Some(installed) = catalog.installed.get_mut(id) else {
            return true;
        };
        if installed.token != token || installed.protocol != ModuleProtocol::Subc {
            return true;
        }
        match catalog.records.get(id).map(Arc::as_ref) {
            Some(Record::Registration { .. }) => true,
            Some(Record::Probe {
                identity: saved,
                declaration,
                ..
            }) if saved == identity => {
                let changed = !installed.probe_current && declaration.is_some();
                installed.probe_current = true;
                if changed {
                    inner.bump_catalog_generation();
                }
                true
            }
            _ => false,
        }
    }

    pub(crate) fn catalog_record_probe(
        &self,
        id: &str,
        token: u64,
        identity: String,
        declaration: Option<Declaration>,
    ) {
        let Ok(mut inner) = self.lock_inner() else {
            return;
        };
        let catalog = &mut inner.installed_catalog;
        let Some(installed) = catalog.installed.get_mut(id) else {
            return;
        };
        if installed.token != token
            || installed.protocol != ModuleProtocol::Subc
            || matches!(
                catalog.records.get(id).map(Arc::as_ref),
                Some(Record::Registration { .. })
            )
        {
            return;
        }
        let changed = declaration.is_some() || installed.probe_current;
        installed.probe_current = true;
        let sequence = catalog.next_record_sequence();
        catalog.records.insert(
            id.to_owned(),
            Arc::new(Record::Probe {
                sequence,
                identity,
                declaration: declaration.map(Box::new),
            }),
        );
        catalog.persist();
        if changed {
            inner.bump_catalog_generation();
        }
    }

    pub(crate) fn catalog_ids(&self) -> Result<CatalogIds, RegistryError> {
        let inner = self.lock_inner()?;
        Ok(CatalogIds {
            ids: inner
                .modules
                .keys()
                .chain(inner.installed_catalog.installed.keys())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .cloned()
                .collect(),
            complete: inner.installed_catalog.complete(),
            membership: inner.installed_catalog.membership,
        })
    }

    /// Changes with every module that enters or leaves the installed catalog.
    pub(crate) fn catalog_membership(&self) -> Result<u64, RegistryError> {
        Ok(self.lock_inner()?.installed_catalog.membership)
    }

    pub(crate) fn catalog_module(&self, id: &str) -> Result<Option<CatalogModule>, RegistryError> {
        self.catalog_module_snapshot(id)
            .map(|snapshot| snapshot.module)
    }

    pub(crate) fn catalog_module_snapshot(
        &self,
        id: &str,
    ) -> Result<CatalogModuleSnapshot, RegistryError> {
        let inner = self.lock_inner()?;
        Ok(CatalogModuleSnapshot {
            generation: inner.catalog_generation,
            complete: inner.installed_catalog.complete(),
            module: inner.catalog_module(id),
        })
    }
}

impl RegistryInner {
    fn catalog_members_changed(&mut self) {
        let catalog = &mut self.installed_catalog;
        catalog.membership = catalog.membership.wrapping_add(1);
        self.bump_catalog_generation();
    }

    fn catalog_module(&self, id: &str) -> Option<CatalogModule> {
        let catalog = &self.installed_catalog;
        let registration = self.published(id);
        let installed = catalog.installed.get(id);
        if installed.is_some_and(|module| module.protocol == ModuleProtocol::None) {
            return None;
        }
        let state = installed.map_or(CatalogState::Running, |module| {
            module.state(registration.is_some())
        });
        if let Some(registration) = registration.filter(|_| state == CatalogState::Running) {
            return Some(CatalogModule::Live {
                registration: Box::new(registration.registration.clone()),
                nonce_verified: self.nonce_verified.contains(&registration.connection_id),
                ready_for_binds: installed.is_none_or(Installed::ready_for_binds),
            });
        }
        installed.map(|_| {
            let declaration = catalog.last_declaration(id).cloned().map(Box::new);
            CatalogModule::Installed(id.to_owned(), state, declaration)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::catalog_manifest_store::open_with_delay;
    use std::path::Path;

    /// Never over during a test. Only a flush writes the file before that.
    const NEVER: std::time::Duration = std::time::Duration::MAX;

    async fn service(path: &Path, delay: std::time::Duration, ids: &[&str]) -> Registry {
        let registry = Registry::default();
        let (records, writer) = open_with_delay(path.to_path_buf(), delay).await;
        registry
            .set_catalog_store(
                records,
                writer,
                ids.iter().map(|id| ((*id).into(), ModuleProtocol::Subc)),
            )
            .unwrap();
        for id in ids {
            registry
                .catalog_install(
                    id,
                    ModuleProtocol::Subc,
                    CatalogLifecycle {
                        state: ModuleState::Starting,
                        enabled: true,
                        draining_to_replace: false,
                    },
                )
                .unwrap();
        }
        registry
    }

    /// Registers the module anew, first as not ready and then as ready.
    fn start(registry: &Registry, id: &str, version: &str, connection: u64) {
        let connection = ConnectionId::new(connection);
        registry.deregister_connection(connection).unwrap();
        let mut manifest = ModuleManifest::builder(id, version)
            .display_name(Some(format!("Module {id}")))
            .unwrap()
            .build();
        manifest.ready = Some(false);
        let provides = manifest.provides.clone();
        registry
            .register_with_control_ops(
                manifest,
                subc_protocol::PROTOCOL_VERSION,
                connection,
                vec!["health.check".into()],
            )
            .unwrap();
        registry
            .replace_catalog_for_connection(connection, provides, None, Some(true))
            .unwrap();
    }

    /// A module that waits for a capability is only starting while one that can
    /// still bring it is installed and on.
    #[tokio::test]
    async fn catalog_knows_who_can_provide_a_capability() {
        let dir = cortexkit_test_support::ScratchDir::new("catalog-provides");
        let registry = service(&dir.path().join("catalog.json"), NEVER, &["vault", "new"]).await;
        let configured = |vault, new| {
            registry.catalog_configured(
                [("vault", vault), ("new", new)]
                    .map(|(id, on)| (id.to_owned(), ModuleProtocol::Subc, on)),
            );
        };
        let provides = |capability: &str| registry.configured_module_provides(capability);
        assert_eq!(provides("sample/v1"), None, "no configuration yet");
        configured(true, true);

        let connection = ConnectionId::new(1);
        let mut manifest = ModuleManifest::builder("vault", "1.0.0").build();
        manifest.capabilities = Some(CapabilityDeclarations {
            provides: vec!["sample/v1".into()],
            requires: Vec::new(),
            must_never_reach: Vec::new(),
        });
        registry
            .register_with_control_ops(
                manifest,
                subc_protocol::PROTOCOL_VERSION,
                connection,
                Vec::new(),
            )
            .unwrap();
        assert_eq!(provides("sample/v1"), Some(true));
        assert_eq!(provides("other/v1"), None, "`new` never declared itself");
        configured(true, false);
        assert_eq!(provides("other/v1"), Some(false));

        registry.deregister_connection(connection).unwrap();
        assert_eq!(provides("sample/v1"), Some(true), "it comes back");
        configured(false, false);
        assert_eq!(provides("sample/v1"), Some(false), "it's switched off");
    }

    /// The version of each stored module.
    fn stored(path: &Path) -> BTreeMap<String, String> {
        let file: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        file["modules"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(id, record)| {
                let version = &record["declaration"]["manifest"]["module_version"];
                (id.clone(), version.as_str().unwrap().to_owned())
            })
            .collect()
    }

    fn versions<const N: usize>(modules: [(&str, &str); N]) -> BTreeMap<String, String> {
        modules
            .map(|(id, version)| (id.to_owned(), version.to_owned()))
            .into()
    }

    #[tokio::test]
    async fn catalog_unchanged_modules_are_not_written_again() {
        let root = cortexkit_test_support::ScratchDir::new("catalog-unchanged");
        let path = root.join("catalog-manifests.json");
        let registry = service(&path, NEVER, &["git", "mail"]).await;
        start(&registry, "git", "0.1.0", 1);
        start(&registry, "mail", "0.1.0", 2);
        registry.catalog_flush().await;
        assert_eq!(
            stored(&path),
            versions([("git", "0.1.0"), ("mail", "0.1.0")])
        );

        // Any write would create the file again.
        let aside = root.join("aside");
        std::fs::rename(&path, &aside).unwrap();
        start(&registry, "git", "0.1.0", 1);
        registry.catalog_flush().await;
        assert!(!path.exists(), "a module restarted without a change");

        std::fs::rename(&aside, &path).unwrap();
        let registry = service(&path, NEVER, &["git", "mail"]).await;
        std::fs::remove_file(&path).unwrap();
        start(&registry, "git", "0.1.0", 1);
        start(&registry, "mail", "0.1.0", 2);
        registry.catalog_flush().await;
        assert!(!path.exists(), "the service restarted without a change");

        start(&registry, "mail", "0.2.0", 2);
        registry.catalog_flush().await;
        assert_eq!(
            stored(&path),
            versions([("git", "0.1.0"), ("mail", "0.2.0")])
        );
    }

    #[tokio::test]
    async fn catalog_changes_are_written_together_and_at_the_latest_on_a_stop() {
        let root = cortexkit_test_support::ScratchDir::new("catalog-together");
        let path = root.join("catalog-manifests.json");
        let registry = service(&path, NEVER, &["git", "mail"]).await;
        for (connection, id) in [(1, "git"), (2, "mail")] {
            start(&registry, id, "0.1.0", connection);
            // Enough for a write that doesn't wait.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert!(!path.exists(), "{id} must wait for further changes");
        }
        registry.catalog_flush().await;
        assert_eq!(
            stored(&path),
            versions([("git", "0.1.0"), ("mail", "0.1.0")])
        );
        // Without a stop, the wait ends by itself.
        let path = root.join("other-manifests.json");
        let registry = service(&path, std::time::Duration::from_millis(1), &["git"]).await;
        start(&registry, "git", "0.1.0", 1);
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while !path.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the change is written without a flush");
    }

    #[test]
    fn catalog_file_is_whole_after_a_crash() {
        let root = cortexkit_test_support::ScratchDir::new("catalog-crash");
        let path = root.join("catalog-manifests.json");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let registry = runtime.block_on(async {
            let registry = service(&path, NEVER, &["git"]).await;
            start(&registry, "git", "0.1.0", 1);
            registry.catalog_flush().await;
            start(&registry, "git", "0.2.0", 1);
            registry
        });
        // The crash comes before the change is written.
        drop(runtime);
        drop(registry);
        assert_eq!(stored(&path), versions([("git", "0.1.0")]));

        // Another crash came in the middle of a write and left half of the new
        // file under its temporary name.
        std::fs::write(
            root.join(".catalog-manifests-0.tmp"),
            r#"{"version":1,"modules":{"git":"#,
        )
        .unwrap();
        let old = root.join("still-the-old-file");
        std::fs::hard_link(&path, &old).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let registry = service(&path, NEVER, &["git"]).await;
            assert!(!registry.catalog_needs_probe("git"), "0.1.0 is still known");
            start(&registry, "git", "0.2.0", 1);
            registry.catalog_flush().await;
        });
        assert_eq!(stored(&path), versions([("git", "0.2.0")]));
        // The link shows that the old file was replaced as a whole. A write
        // into it could leave half of it after a crash.
        assert_eq!(stored(&old), versions([("git", "0.1.0")]));
    }

    #[test]
    fn catalog_probe_cache_keeps_only_the_latest_identity_until_registration() {
        let registry = Registry::default();
        let id = "sample-probe";
        let token = registry
            .catalog_install(
                id,
                ModuleProtocol::Subc,
                CatalogLifecycle {
                    state: ModuleState::Disabled,
                    enabled: false,
                    draining_to_replace: false,
                },
            )
            .unwrap();
        let declaration = Declaration {
            manifest: ModuleManifest::builder(id, "0.1.0").build(),
            control_ops: vec![],
        };
        registry.catalog_record_probe(id, token, "old-content".into(), Some(declaration));
        registry.catalog_record_probe(id, token, "new-content".into(), None);
        assert!(!registry.catalog_reuse_probe(id, token, "old-content"));
        assert!(registry.catalog_reuse_probe(id, token, "new-content"));
        assert!(matches!(
            registry.catalog_module(id).unwrap(),
            Some(CatalogModule::Installed(_, CatalogState::Disabled, None))
        ));

        registry
            .register_with_control_ops(
                ModuleManifest::builder(id, "0.2.0").build(),
                subc_protocol::PROTOCOL_VERSION,
                ConnectionId::new(1),
                vec![],
            )
            .unwrap();
        assert!(!registry.catalog_needs_probe(id));
        assert!(registry.catalog_reuse_probe(id, token, "old-content"));
        assert!(matches!(registry.catalog_module(id).unwrap(),
            Some(CatalogModule::Live { registration, .. })
                if registration.manifest.module_version == "0.2.0"));
    }

    #[test]
    fn catalog_state_maps_supervisor_state_and_publication() {
        use CatalogState as C;
        use ModuleState as S;
        for (state, enabled, draining_to_replace, registered, replacing, expected) in [
            (S::Starting, true, false, false, false, C::Starting),
            (S::Starting, true, false, false, true, C::Restarting),
            (S::Starting, true, false, true, false, C::Running),
            (S::Running, true, false, false, false, C::Starting),
            (S::Running, true, false, false, true, C::Restarting),
            (S::Running, true, false, true, false, C::Running),
            (S::Unresponsive, true, false, true, false, C::Running),
            (S::Unresponsive, true, false, false, false, C::Starting),
            (S::Restarting, true, false, false, true, C::Restarting),
            (S::Draining, true, true, true, true, C::Restarting),
            (S::Draining, true, false, true, false, C::Running),
            (S::Draining, false, false, true, false, C::Running),
            (S::Draining, true, false, false, false, C::Stopped),
            (S::Draining, false, false, false, false, C::Disabled),
            (S::Stopped, true, false, false, false, C::Stopped),
            (S::Stopped, true, false, true, false, C::Running),
            (S::Disabled, false, false, false, false, C::Disabled),
            (S::Disabled, false, false, true, false, C::Running),
            (S::Failed, true, false, false, false, C::Failed),
            (S::Failed, true, false, true, false, C::Running),
        ] {
            let lifecycle = CatalogLifecycle {
                state,
                enabled,
                draining_to_replace,
            };
            assert_eq!(
                lifecycle.state(registered, replacing),
                expected,
                "{lifecycle:?}"
            );
        }
    }
}
