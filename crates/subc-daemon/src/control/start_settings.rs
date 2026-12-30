//! The settings of the service that it takes only at its start.
//!
//! A change of one of them waits for the next start, because running modules
//! and open routes rely on the value they began with. A service that started in
//! recovery couldn't read any of them. No module runs then, so it takes them
//! all when it leaves recovery, before it starts the first one.

use std::sync::atomic::{AtomicBool, Ordering::AcqRel};

use super::*;
use crate::daemon_config::{DaemonConfig, StorageConfig};

#[derive(Clone, Debug)]
pub(super) struct StartSettings {
    /// Central storage policy. When set, each registering module receives its
    /// resolved storage descriptor in HELLO_ACK; `None` leaves the field absent.
    pub(super) storage_config: Option<StorageConfig>,
    pub(super) admission_facts_carrier_module_id: Option<String>,
    pub(super) admission_facts_targets: Option<Vec<String>>,
    /// Kept beside the scope table so a rescan can report a changed value.
    pub(super) scope_authority_owners: Vec<String>,
    pub(super) flow_scope_authority_owners: Vec<String>,
    pub(super) personal_scope_owners: Vec<String>,
    pub(super) federated_scope_owner: String,
    /// Rescan never changes the policy that guards rescan itself.
    pub(super) privileged_operator_prompt: PrivilegedOperatorPrompt,
    /// Daemon-wide route.bind relay budget, for a target module without an
    /// override of its own in `route_bind_relay_timeouts`.
    pub(super) route_bind_relay_timeout: Duration,
    pub(super) route_bind_relay_timeouts: BTreeMap<String, Duration>,
}

impl Default for StartSettings {
    fn default() -> Self {
        Self {
            storage_config: None,
            admission_facts_carrier_module_id: None,
            admission_facts_targets: None,
            scope_authority_owners: crate::daemon_config::default_scope_authority_owners(),
            flow_scope_authority_owners: crate::daemon_config::default_flow_scope_authority_owners(
            ),
            federated_scope_owner: crate::daemon_config::default_federated_scope_owner(),
            personal_scope_owners: crate::daemon_config::default_personal_scope_owners(),
            privileged_operator_prompt: PrivilegedOperatorPrompt::default(),
            route_bind_relay_timeout: DEFAULT_ROUTE_BIND_RELAY_TIMEOUT,
            route_bind_relay_timeouts: BTreeMap::new(),
        }
    }
}

impl StartSettings {
    /// What a start with `config` would have.
    fn of(config: &DaemonConfig) -> Self {
        Self {
            storage_config: config.storage.clone(),
            admission_facts_carrier_module_id: config.admission_facts_carrier_module_id.clone(),
            admission_facts_targets: config.admission_facts_targets.clone(),
            scope_authority_owners: config.scope_authority_owners.clone(),
            flow_scope_authority_owners: config.flow_scope_authority_owners.clone(),
            personal_scope_owners: config.personal_scope_owners.clone(),
            federated_scope_owner: config.federated_scope_owner.clone(),
            privileged_operator_prompt: config.privileged_operator_prompt,
            route_bind_relay_timeout: config
                .route_bind_relay_timeout_ms
                .map_or(DEFAULT_ROUTE_BIND_RELAY_TIMEOUT, Duration::from_millis),
            route_bind_relay_timeouts: config
                .modules
                .iter()
                .filter_map(|module| {
                    module
                        .route_bind_relay_timeout_ms
                        .map(|ms| (module.module_id.clone(), Duration::from_millis(ms)))
                })
                .collect(),
        }
    }

    pub(super) fn scope_table(&self) -> ScopeTable {
        ScopeTable::new(self.scope_authority_owners.iter().cloned())
            .with_flow_scope_authority_owners(self.flow_scope_authority_owners.iter().cloned())
            .with_personal_scope_owners(self.personal_scope_owners.clone())
            .with_federated_owner(self.federated_scope_owner.clone())
    }
}

/// Shared by the clones of a handler and by its rescan.
#[derive(Clone, Debug, Default)]
pub(super) struct StartSettingsCell(Arc<Cell>);

#[derive(Debug, Default)]
struct Cell {
    current: RwLock<Arc<StartSettings>>,
    /// The service started in recovery and hasn't had any settings yet.
    missing: AtomicBool,
}

impl StartSettingsCell {
    pub(super) fn get(&self) -> Arc<StartSettings> {
        self.0
            .current
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Another value for a handler that is still being built. Its clones keep
    /// theirs.
    fn with(&self, change: impl FnOnce(&mut StartSettings)) -> Self {
        let mut settings = (*self.get()).clone();
        change(&mut settings);
        Self(Arc::new(Cell {
            current: RwLock::new(Arc::new(settings)),
            missing: AtomicBool::new(self.0.missing.load(std::sync::atomic::Ordering::Acquire)),
        }))
    }
}

impl ControlHandler {
    pub(super) fn change_start_settings(mut self, change: impl FnOnce(&mut StartSettings)) -> Self {
        self.start_settings = self.start_settings.with(change);
        self
    }

    /// The service starts in recovery, without its settings.
    pub(crate) fn with_start_in_recovery(self) -> Self {
        self.start_settings
            .0
            .missing
            .store(true, std::sync::atomic::Ordering::Release);
        self
    }

    /// Take the settings that a start in recovery couldn't read. Called before
    /// any module can start. Does nothing if the service had its settings.
    pub(super) fn take_missing_start_settings(&self, config: &DaemonConfig) {
        if !self.start_settings.0.missing.swap(false, AcqRel) {
            return;
        }
        let settings = StartSettings::of(config);
        // No module has registered, so nobody has a scope yet.
        *self
            .scopes
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = settings.scope_table();
        #[cfg(windows)]
        if let Some(launches) = &self.pending_app_launches {
            launches.protect_module_data(settings.storage_config.as_ref());
        }
        *self
            .start_settings
            .0
            .current
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::new(settings);
        info!("the service left recovery and has taken its own settings");
    }
}
