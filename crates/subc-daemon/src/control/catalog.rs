//! Provider-owned discovery data and coalesced catalog notifications.
//!
//! Catalog reads join published registrations and installed modules from memory,
//! without taking the configuration owner's lock or doing disk I/O. Watchers
//! wait for outbound messages only in their own tasks.

use super::*;
use crate::registry::CatalogModule;
pub(crate) use crate::spawn_authority::declarations_digest;
use crate::spawn_authority::{
    requested_declarations_are_effective, ApprovedDeclarations, AuthorityCapture,
};
use std::io::{self, Write};

#[cfg(test)]
mod encoding_tests {
    use super::*;
    include!("catalog_encoding_tests.rs");
}
use subc_control::{CatalogOrigin, CatalogState, CatalogWatchRequest, CatalogWatchResponse};
use subc_protocol::provider_declarations::validate_hello_provider_declarations;

#[derive(Default)]
pub(super) struct CatalogCache {
    #[cfg(test)]
    pub(super) builds: u64,
    key: Option<(u64, u64, u64)>,
    full: Option<Vec<u8>>,
    filtered: Option<(String, Vec<u8>)>,
    /// By capability. Programs ask for the same few again and again.
    providing: BTreeMap<String, Vec<u8>>,
}

/// So many capabilities keep their reply. Others are answered without a copy.
const CACHED_CAPABILITIES: usize = 64;

/// Which modules a `catalog.list` asks for.
#[derive(Clone, Copy)]
pub(super) enum CatalogFilter<'a> {
    All,
    Module(&'a str),
    /// Those whose manifest says that they provide this capability.
    Provides(&'a str),
}

impl CatalogFilter<'_> {
    fn admits(self, entry: &CatalogEntry) -> bool {
        let Self::Provides(capability) = self else {
            return true;
        };
        entry
            .capabilities
            .as_ref()
            .is_some_and(|declared| declared.provides.iter().any(|claim| claim == capability))
    }
}

impl CatalogCache {
    fn body(&self, filter: CatalogFilter<'_>) -> Option<Vec<u8>> {
        match filter {
            CatalogFilter::All => self.full.clone(),
            CatalogFilter::Module(module_id) => self
                .filtered
                .as_ref()
                .filter(|(id, _)| id == module_id)
                .map(|(_, body)| body.clone()),
            CatalogFilter::Provides(capability) => self.providing.get(capability).cloned(),
        }
    }
}

struct CatalogBytes {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for CatalogBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            return Err(io::Error::other(
                "catalog reply exceeds the control frame size bound",
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The config canonicalizer is the single numeric rule for declarations and
/// their digests. Refuse at HELLO so every accepted entry can be digested later.
pub(super) fn validate_hello_declarations(hello: &serde_json::Value) -> Result<(), String> {
    validate_hello_provider_declarations(hello).map_err(|err| err.to_string())?;
    if let Some(entries) = hello["manifest"]["provider_declarations"].as_object() {
        for (provider, entry) in entries {
            subc_config::canonical_json(entry).map_err(|err| {
                format!("invalid provider_declarations key {provider:?}: a number is outside the exactly representable range or the entry cannot be canonicalized: {err}")
            })?;
        }
    }
    Ok(())
}

/// Where a catalog read stands, for tests that change the catalog during it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CatalogRead {
    /// The ids of a full reply are known, their entries not yet.
    Listed,
    Built,
}

impl ControlHandler {
    #[cfg(test)]
    pub(super) fn cached_catalog_body(
        &self,
        corr: u64,
        module_id: Option<&str>,
    ) -> Result<Vec<u8>, RouterError> {
        let filter = module_id.map_or(CatalogFilter::All, CatalogFilter::Module);
        self.cached_catalog_body_observed(corr, filter, |_| {})
    }

    fn cached_catalog_body_observed(
        &self,
        corr: u64,
        filter: CatalogFilter<'_>,
        mut observe: impl FnMut(CatalogRead),
    ) -> Result<Vec<u8>, RouterError> {
        let mut cache = self.catalog_cache.lock().unwrap_or_else(|p| p.into_inner());
        let revision = || -> Result<_, RouterError> {
            Ok((
                self.registry.catalog_generation().map_err(|err| {
                    RouterError::backend(0, corr, format!("registry error: {err}"))
                })?,
                self.catalog_readiness_revision
                    .load(std::sync::atomic::Ordering::Acquire),
                self.capability_evaluator.config_generation(),
            ))
        };
        // A full reply spans several reads, so a build that raced with a change
        // is repeated. If changes keep coming, as while many modules start, the
        // last one is returned uncached: each entry was read whole, at or after
        // the generation that the reply names, so a client that follows the
        // catalog reads it again. A filtered reply captures its entry,
        // generation and completeness together and needs no repeat.
        let mut raced = None;
        for _ in 0..3 {
            let key = revision()?;
            if cache.key != Some(key) {
                *cache = CatalogCache {
                    #[cfg(test)]
                    builds: cache.builds + 1,
                    key: Some(key),
                    ..CatalogCache::default()
                };
            }
            if let Some(body) = cache.body(filter) {
                return Ok(body);
            }
            let built = self.build_catalog_body(
                corr,
                key.0,
                filter,
                subc_protocol::MAX_FRAME_BODY_LEN as usize,
                || observe(CatalogRead::Listed),
            );
            observe(CatalogRead::Built);
            if revision()? != key {
                if matches!(filter, CatalogFilter::Module(_)) {
                    return built.map(|(body, _)| body);
                }
                raced = Some(built);
                continue;
            }
            let (body, has_entry) = built?;
            match filter {
                CatalogFilter::All => cache.full = Some(body.clone()),
                CatalogFilter::Module(id) if has_entry => {
                    cache.filtered = Some((id.to_owned(), body.clone()));
                }
                CatalogFilter::Provides(capability)
                    if has_entry && cache.providing.len() < CACHED_CAPABILITIES =>
                {
                    cache.providing.insert(capability.to_owned(), body.clone());
                }
                _ => {}
            }
            return Ok(body);
        }
        raced
            .expect("every attempt that didn't return was raced")
            .map(|(body, _)| body)
    }

    fn build_catalog_body(
        &self,
        corr: u64,
        generation: u64,
        filter: CatalogFilter<'_>,
        limit: usize,
        listed: impl FnOnce(),
    ) -> Result<(Vec<u8>, bool), RouterError> {
        let registry_error = |err: crate::registry::RegistryError| {
            RouterError::backend(0, corr, format!("registry error: {err}"))
        };
        let filtered = match filter {
            CatalogFilter::Module(id) => Some(self.registry.catalog_module_snapshot(id)),
            CatalogFilter::All | CatalogFilter::Provides(_) => None,
        }
        .transpose()
        .map_err(registry_error)?;
        let generation = filtered
            .as_ref()
            .map_or(generation, |filtered| filtered.generation);
        let mut body = CatalogBytes {
            bytes: Vec::new(),
            limit,
        };
        let encode_error = |err: &dyn std::fmt::Display| {
            RouterError::backend(0, corr, format!("failed to encode catalog: {err}"))
        };
        write!(
            &mut body,
            "{{\"op\":\"catalog.list\",\"generation\":{generation},\"modules\":["
        )
        .map_err(|err| encode_error(&err))?;
        let mut has_entry = false;
        let mut add = |entry: Option<CatalogEntry>| -> Result<(), RouterError> {
            if let Some(entry) = entry {
                if has_entry {
                    body.write_all(b",").map_err(|err| encode_error(&err))?;
                }
                serde_json::to_writer(&mut body, &entry).map_err(|err| encode_error(&err))?;
                has_entry = true;
            }
            Ok(())
        };
        let complete = if let Some(filtered) = filtered {
            add(self.project_catalog_entry(corr, filtered.module, true)?)?;
            filtered.complete
        } else {
            let read = self.registry.catalog_ids().map_err(registry_error)?;
            listed();
            for id in &read.ids {
                let entry = self.catalog_entry(corr, id, false)?;
                add(entry.filter(|entry| filter.admits(entry)))?;
            }
            // The entries were read one by one after their ids. If a module
            // came or went meanwhile, they are no complete list of any moment.
            // That change raised the generation, so a watcher reads again.
            read.complete
                && self.registry.catalog_membership().map_err(registry_error)? == read.membership
        };
        body.write_all(b"],\"subc_ops\":")
            .map_err(|err| encode_error(&err))?;
        serde_json::to_writer(&mut body, &self.client_ops()).map_err(|err| encode_error(&err))?;
        write!(&mut body, ",\"catalog_complete\":{complete}}}")
            .map_err(|err| encode_error(&err))?;
        Ok((body.bytes, has_entry))
    }

    /// The spawn authority record is the only source of approvals;
    /// requested bytes alone never grant approval.
    fn catalog_approved_declarations(
        &self,
        authority: Option<&AuthorityCapture>,
    ) -> ApprovedDeclarations {
        authority
            .map(|capture| capture.approved.clone())
            .unwrap_or_else(ApprovedDeclarations::none_approved)
    }

    pub(super) fn catalog_discovery_entry(
        &self,
        registration: &crate::registry::ModuleRegistration,
        nonce_verified: bool,
        filtered: bool,
    ) -> Result<CatalogEntry, String> {
        let requested = registration
            .manifest
            .provider_declarations
            .clone()
            .unwrap_or_default();
        // Release the forwarding read lock before capturing authority state.
        // Connection identity distinguishes registrations even when their
        // module ids match during a process replacement.
        let authority = self
            .forwarding
            .target_authority_for_connection(registration.connection_id)
            .map_err(|err| err.to_string())?
            .and_then(|record| record.capture());
        let approved = self.catalog_approved_declarations(authority.as_ref());
        let mut entry = CatalogEntry::new(&registration.manifest.module_id, vec![], vec![])
            .with_nonce_verified(nonce_verified);
        entry.hosts_third_party_code = registration.manifest.hosts_third_party_code;
        entry.incarnation = Some(authority.as_ref().map_or_else(
            || self.supervisor.spawn_snapshot().cursor.daemon_incarnation,
            |capture| capture.incarnation.clone(),
        ));
        entry.spawn = authority.as_ref().map(|capture| capture.key.spawn);
        // Discovery only: providers authorize on the bind's `caller`.
        entry.first_party = Some(
            authority
                .as_ref()
                .is_some_and(|capture| capture.first_party),
        );
        entry.origin = Some(match authority.as_ref().map(|capture| capture.origin) {
            Some(subc_protocol::peer::CallerOrigin::Development) => CatalogOrigin::Development,
            Some(subc_protocol::peer::CallerOrigin::Release) => CatalogOrigin::Release,
            _ => CatalogOrigin::Other,
        });
        let use_requested =
            requested_declarations_are_effective(nonce_verified, entry.hosts_third_party_code);
        let requested_digest = declarations_digest(&requested)?;
        entry.effective_declarations_digest = nonce_verified.then(|| {
            if use_requested {
                requested_digest.clone()
            } else {
                approved.digest.clone()
            }
        });
        entry.requested_declarations_digest = Some(requested_digest);
        entry.approved_declarations_digest = Some(approved.digest);
        if filtered {
            entry.effective_declarations = Some(if use_requested {
                requested.clone()
            } else {
                approved.entries.clone()
            });
            entry.requested_declarations = Some(requested);
            entry.approved_declarations = Some(approved.entries);
        }
        Ok(entry)
    }

    pub(super) fn handle_catalog_watch(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        if serde_json::from_slice::<CatalogWatchRequest>(&frame.body).is_err() {
            return Ok(vec![control_error_frame(
                &frame,
                "invalid_control_body",
                "malformed catalog.watch",
            )?]);
        }
        let mut receiver = self
            .registry
            .subscribe_catalog_changes()
            .map_err(|err| RouterError::backend(0, frame.header.corr, err.to_string()))?;
        let initial = *receiver.borrow_and_update();
        let key = (ctx.connection_id, frame.header.corr);
        let mut streams = self
            .catalog_streams
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        streams.retain(|_, task| !task.is_finished());
        if streams.contains_key(&key) {
            return Ok(vec![control_error_frame(
                &frame,
                "duplicate_subscription",
                "catalog.watch correlation id already in use",
            )?]);
        }
        let sink = ctx.egress.clone();
        let work = sink.detached_control_work(frame.header.corr);
        let task = tokio::spawn(async move {
            let _work = work;
            let push = |generation| -> Result<Frame, RouterError> {
                let body = serde_json::to_vec(&CatalogWatchResponse::new(generation))
                    .map_err(|err| RouterError::backend(0, frame.header.corr, err.to_string()))?;
                Frame::build_with_version(
                    response_version(&frame),
                    FrameType::StreamData,
                    control_flags(),
                    0,
                    0,
                    frame.header.corr,
                    body,
                )
                .map_err(|err| RouterError::backend(0, frame.header.corr, err.to_string()))
            };
            let Ok(first) = push(initial) else {
                return;
            };
            if sink.send(first).await.is_err() {
                return;
            }
            while receiver.changed().await.is_ok() {
                // Wait for space before reading the value, so a slow watcher
                // gets the latest generation, not a replay of missed advances.
                let Ok(permit) = sink.reserve_owned().await else {
                    return;
                };
                let generation = *receiver.borrow_and_update();
                let Ok(next) = push(generation) else {
                    return;
                };
                if permit.send(next) {
                    return;
                }
            }
        });
        streams.insert(key, task.abort_handle());
        Ok(Vec::new())
    }

    pub(super) fn cancel_catalog_subscription(&self, connection: ConnectionId, corr: u64) -> bool {
        if let Some(task) = self
            .catalog_streams
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&(connection, corr))
        {
            task.abort();
            true
        } else {
            false
        }
    }

    pub(super) fn close_catalog_subscriptions(&self, connection: ConnectionId) {
        self.catalog_streams
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|(owner, _), task| {
                if *owner == connection {
                    task.abort();
                    false
                } else {
                    true
                }
            });
    }
}

impl ControlHandler {
    pub(super) fn handle_catalog_update_role_declarations(
        &self,
        connection_id: ConnectionId,
        frame: Frame,
        role_declarations: serde_json::Value,
    ) -> Result<Vec<Frame>, RouterError> {
        if let Err(err) = validate_role_declarations_value(Some(&role_declarations)) {
            return Ok(vec![control_error_frame(
                &frame,
                "invalid_role_declarations",
                err.to_string(),
            )?]);
        }
        let declarations = serde_json::from_value(role_declarations)
            .map_err(|err| RouterError::backend(0, frame.header.corr, err.to_string()))?;
        if self
            .registry
            .replace_role_declarations_for_connection(connection_id, declarations)
            .map_err(|err| RouterError::backend(0, frame.header.corr, err.to_string()))?
            .is_none()
        {
            return Ok(vec![control_error_frame(
                &frame,
                "not_registered",
                "catalog.update_role_declarations requires an active module registration owned by this connection",
            )?]);
        }
        control_response_body_frame(
            &frame,
            &ModuleControlResponseToModule::CatalogUpdateRoleDeclarations {},
            "ModuleControlResponseToModule::CatalogUpdateRoleDeclarations",
        )
        .map(|frame| vec![frame])
    }

    pub(super) fn handle_catalog_update(
        &self,
        connection_id: ConnectionId,
        frame: Frame,
        provides: Vec<ProviderRole>,
        capabilities: Option<CapabilityDeclarations>,
        ready: Option<bool>,
    ) -> Result<Vec<Frame>, RouterError> {
        self.refresh_capability_requirements();
        let Some(registration) = self
            .registry
            .get_module_by_connection(connection_id)
            .map_err(|err| RouterError::backend(0, frame.header.corr, err.to_string()))?
        else {
            return Ok(vec![control_error_frame(
                &frame,
                "not_registered",
                "catalog.update requires an active module registration owned by this connection",
            )?]);
        };

        if let Some(message) =
            catalog_update_frozen_field_message(&registration.manifest, &provides)
        {
            return Ok(vec![control_error_frame(
                &frame,
                "catalog_update_frozen_field",
                message,
            )?]);
        }

        let mut candidate = registration.manifest.clone();
        candidate.provides = provides.clone();
        candidate.capabilities = capabilities
            .clone()
            .or_else(|| registration.manifest.capabilities.clone());
        if let Some(rich_ui) = &candidate.rich_ui {
            if let Err(err) = rich_ui.validate() {
                return Ok(vec![control_error_frame(
                    &frame,
                    "invalid_manifest",
                    err.to_string(),
                )?]);
            }
        }
        if let Err(err) = candidate.validate_capability_grammar() {
            return Ok(vec![control_error_frame(
                &frame,
                "invalid_capability_grammar",
                err.to_string(),
            )?]);
        }

        // Updates must honor the same reserved owner as initial registration;
        // otherwise an empty HELLO could acquire the claim after admission.
        let mut conflicts = self
            .capability_evaluator
            .reserved_hello_refusals(&candidate.module_id, candidate.capabilities.as_ref());
        if let Some(conflict) = conflicts.first() {
            let message = format!(
                "capability '{}' is reserved for module_id '{}'; claimant '{}' was refused",
                conflict.capability, conflict.claimants[0], candidate.module_id
            );
            for conflict in &mut conflicts {
                conflict.source = DuplicateClaimSource::CatalogUpdate;
            }
            log_duplicate_claim_events(conflicts);
            return Ok(vec![control_error_frame(
                &frame,
                "reserved_capability",
                message,
            )?]);
        }

        let updated = match self.registry.replace_catalog_for_connection(
            connection_id,
            provides,
            capabilities,
            ready,
        ) {
            Err(
                error @ (crate::registry::RegistryError::FederatedCapabilityChanged
                | crate::registry::RegistryError::PersonalCapabilityChanged),
            ) => {
                return Ok(vec![control_error_frame(
                    &frame,
                    error_codes::CATALOG_UPDATE_FROZEN_CAPABILITY,
                    error.to_string(),
                )?])
            }
            Err(crate::registry::RegistryError::CallerAttestationCapabilityChanged) => {
                return Ok(vec![control_error_frame(
                    &frame,
                    error_codes::CATALOG_UPDATE_FROZEN_CAPABILITY,
                    "caller-attestation/v1 is fixed at HELLO; restart the module to change it",
                )?])
            }
            Err(err @ crate::registry::RegistryError::OperationKindChanged { .. }) => {
                return Ok(vec![control_error_frame(
                    &frame,
                    "catalog_update_frozen_field",
                    err.to_string(),
                )?])
            }
            result => {
                result.map_err(|err| RouterError::backend(0, frame.header.corr, err.to_string()))?
            }
        };
        if updated.is_none() {
            return Ok(vec![control_error_frame(
                &frame,
                "not_registered",
                "catalog.update requires an active module registration owned by this connection",
            )?]);
        }
        if let Ok(registrations) = self.registered_capability_modules() {
            log_duplicate_claim_events(
                self.capability_evaluator
                    .duplicate_claims(DuplicateClaimSource::CatalogUpdate, &registrations),
            );
        }
        if capability_census_trigger(
            registration.manifest.capabilities.as_ref(),
            updated
                .as_ref()
                .and_then(|entry| entry.manifest.capabilities.as_ref()),
        ) {
            self.enforce_capability_denies();
        }
        self.refresh_capability_requirements();

        let response = ModuleControlResponseToModule::CatalogUpdate {};
        control_response_body_frame(
            &frame,
            &response,
            "ModuleControlResponseToModule::CatalogUpdate",
        )
        .map(|frame| vec![frame])
    }
}

impl ControlHandler {
    pub(super) fn handle_catalog_list(
        &self,
        frame: Frame,
        module_id: Option<String>,
    ) -> Result<Vec<Frame>, RouterError> {
        // An older client can't send it, and an older service answers with the whole
        // list, which the client narrows itself.
        let provides = serde_json::from_slice::<subc_control::CatalogListRequest>(&frame.body)
            .ok()
            .and_then(|request| request.provides);
        let filter = match (&module_id, &provides) {
            (Some(id), _) => CatalogFilter::Module(id),
            (None, Some(capability)) => CatalogFilter::Provides(capability),
            (None, None) => CatalogFilter::All,
        };
        let body = self.cached_catalog_body_observed(frame.header.corr, filter, |_| {})?;
        Ok(vec![Frame::build_with_version(
            response_version(&frame),
            FrameType::Response,
            control_flags(),
            0,
            0,
            frame.header.corr,
            body,
        )
        .map_err(RouterError::FrameBuild)?])
    }

    #[cfg(test)]
    pub(super) fn uncached_catalog_list(
        &self,
        corr: u64,
        module_id: Option<&str>,
    ) -> Result<subc_control::CatalogListReply, RouterError> {
        let generation = self.registry.catalog_generation().unwrap();
        let read = self.registry.catalog_ids().unwrap();
        let ids = match module_id {
            Some(id) => vec![id.to_owned()],
            None => read.ids,
        };
        let mut modules = Vec::new();
        for id in ids {
            modules.extend(self.catalog_entry(corr, &id, module_id.is_some())?);
        }
        Ok(
            subc_control::CatalogListReply::new(generation, modules, self.client_ops())
                .with_catalog_complete(Some(read.complete)),
        )
    }

    fn catalog_entry(
        &self,
        corr: u64,
        module_id: &str,
        include_declarations: bool,
    ) -> Result<Option<CatalogEntry>, RouterError> {
        let module = self
            .registry
            .catalog_module(module_id)
            .map_err(|err| RouterError::backend(0, corr, format!("registry error: {err}")))?;
        self.project_catalog_entry(corr, module, include_declarations)
    }

    fn project_catalog_entry(
        &self,
        corr: u64,
        module: Option<CatalogModule>,
        include_declarations: bool,
    ) -> Result<Option<CatalogEntry>, RouterError> {
        let Some(module) = module else {
            return Ok(None);
        };
        let module_id = match &module {
            CatalogModule::Live { registration, .. } => &registration.manifest.module_id,
            CatalogModule::Installed(id, ..) => id,
        };
        let configured_enabled = self.capability_evaluator.configured_enabled(module_id);
        let hold = self.supervisor.module_hold(module_id);
        let mut entry = match module {
            CatalogModule::Live {
                registration,
                nonce_verified,
                ready_for_binds,
            } => {
                let mut entry = self
                    .catalog_discovery_entry(&registration, nonce_verified, include_declarations)
                    .map_err(|err| RouterError::backend(0, corr, err))?;
                let not_ready = self.not_ready_reason(&registration);
                entry.state = Some(CatalogState::Running);
                catalog_manifest_fields(
                    entry
                        .with_ready(ready_for_binds && not_ready.is_none())
                        .with_not_ready(not_ready)
                        .with_configured_enabled(configured_enabled),
                    registration.manifest,
                    registration.control_ops,
                )
            }
            CatalogModule::Installed(id, state, declaration) => {
                let mut entry = CatalogEntry::new(id, vec![], vec![])
                    .with_ready(false)
                    .with_configured_enabled(configured_enabled);
                entry.state = Some(state);
                if let Some(declaration) = declaration {
                    if let Some(requested) = &declaration.manifest.provider_declarations {
                        entry.requested_declarations_digest = declarations_digest(requested).ok();
                        if include_declarations {
                            entry.requested_declarations = Some(requested.clone());
                        }
                    }
                    entry = catalog_manifest_fields(
                        entry,
                        declaration.manifest,
                        declaration.control_ops,
                    );
                }
                entry
            }
        };
        if let Some(hold) = hold {
            entry.state = Some(hold.catalog_state());
            entry = entry.with_ready(false);
        }
        Ok(Some(entry))
    }
}

fn catalog_manifest_fields(
    mut entry: CatalogEntry,
    manifest: subc_protocol::manifest::ModuleManifest,
    control_ops: Vec<String>,
) -> CatalogEntry {
    entry.roles = manifest.provides;
    entry.control_ops = control_ops;
    entry.hosts_third_party_code = manifest.hosts_third_party_code;
    let display_name = crate::cortexkit_modules::presented_name(
        &manifest.module_id,
        manifest.display_name.as_deref(),
    )
    .map(str::to_owned);
    entry
        .with_display_name(display_name)
        .with_module_name(manifest.module_name)
        .with_icon(manifest.icon)
        .with_module_version(Some(manifest.module_version))
        .with_provenance(manifest.provenance)
        .with_capabilities(manifest.capabilities)
        .with_self_signals(manifest.self_signals)
        .with_events(manifest.events)
        .with_operation_delivery(manifest.operation_delivery)
        .with_operation_titles(manifest.operation_titles)
        .with_operation_groups(manifest.operation_groups)
        .with_operation_requires(manifest.operation_requires)
        .with_operation_payload(manifest.operation_payload)
        .with_flow_operations(manifest.flow_operations)
        .with_operation_deferral(manifest.operation_deferral)
        .with_confirm_operations(manifest.confirm_operations)
        .with_routine_operations(manifest.routine_operations)
        .with_rich_ui(manifest.rich_ui)
        .with_role_declarations(manifest.role_declarations)
        .with_hooks(manifest.hooks)
        .with_tool_tags(manifest.tool_tags)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ProviderRoleKind {
    ToolProvider,
    PipelineStage,
    ManagementSurface,
    InternalService,
}

fn provider_role_kind(role: &ProviderRole) -> ProviderRoleKind {
    match role {
        ProviderRole::ToolProvider { .. } => ProviderRoleKind::ToolProvider,
        ProviderRole::PipelineStage { .. } => ProviderRoleKind::PipelineStage,
        ProviderRole::ManagementSurface { .. } => ProviderRoleKind::ManagementSurface,
        ProviderRole::InternalService { .. } => ProviderRoleKind::InternalService,
    }
}

fn provider_role_kind_set(roles: &[ProviderRole]) -> BTreeSet<ProviderRoleKind> {
    roles.iter().map(provider_role_kind).collect()
}

fn catalog_update_frozen_field_message(
    registered: &ModuleManifest,
    provides: &[ProviderRole],
) -> Option<String> {
    let old_has_provides = !registered.provides.is_empty();
    let new_has_provides = !provides.is_empty();
    if old_has_provides != new_has_provides {
        return Some(format!(
            "catalog.update cannot change module '{}' between supervision-only and routable; routability is fixed at HELLO",
            registered.module_id
        ));
    }

    if provider_role_kind_set(&registered.provides) != provider_role_kind_set(provides) {
        return Some(format!(
            "catalog.update cannot change provider role kinds for module '{}'; role kinds are fixed at HELLO",
            registered.module_id
        ));
    }

    let registered_concurrency = manifest_concurrency(registered);
    let mut candidate = registered.clone();
    candidate.provides = provides.to_vec();
    let candidate_concurrency = manifest_concurrency(&candidate);
    if candidate_concurrency != registered_concurrency {
        return Some(format!(
            "catalog.update cannot change module '{}' concurrency from {:?} to {:?}; concurrency is fixed at HELLO",
            registered.module_id, registered_concurrency, candidate_concurrency
        ));
    }

    // control_ops live beside the manifest in the HELLO body, not inside
    // ModuleManifest, so a provides-only catalog.update cannot change them.
    None
}
