use super::*;

fn recovery_allows_request(op: Option<&str>, running_module: bool) -> bool {
    matches!(
        op,
        Some(
            "server.describe"
                | "supervisor.list"
                | "supervisor.health"
                | "daemon.shutdown_intent"
                | "config.status"
                | "config.program_check"
                | "config.unstamp"
                | "config.stamp"
                | "config.apply"
                | "app.open"
                | "activity.query"
                | "activity.subscribe"
                | "connection.describe"
        )
    ) || op.is_some_and(crate::control::machine::is_op)
        || (running_module && matches!(op, Some("activity.record" | "config.get")))
}

fn recovery_refusal_frame(frame: &Frame) -> Result<Frame, RouterError> {
    control_error_frame(
        frame,
        "config_gated",
        subc_control::StoppedReason::store_unreadable().message,
    )
}

impl ControlHandler {
    #[cfg(all(test, feature = "test-support", unix))]
    pub(crate) fn with_recovery_exit_completed_hook_for_test(mut self, hook: fn(u64)) -> Self {
        self.recovery_exit_test_completed = Some(hook);
        self
    }
    #[cfg(all(test, unix))]
    pub(crate) async fn reconcile_exit_for_test(
        &self,
        owner: Arc<crate::config_gate::runtime::RuntimeOwner>,
        generation: u64,
    ) -> std::result::Result<(), GateError> {
        self.reconcile_authority_exit(owner, generation).await
    }
    #[cfg(all(test, unix, feature = "test-support", feature = "dev-desktop-approval"))]
    pub(crate) fn pause_apply_reconcile_for_test(
        &self,
        reached: tokio::sync::oneshot::Sender<()>,
        release: tokio::sync::oneshot::Receiver<()>,
    ) {
        *self.apply_reconcile_pause.lock().unwrap() = Some((reached, release));
    }

    #[cfg(test)]
    pub(in crate::control) async fn pause_before_apply_reconcile_for_test(&self) {
        let pause = self.apply_reconcile_pause.lock().unwrap().take();
        if let Some((reached, release)) = pause {
            let _ = reached.send(());
            let _ = release.await;
        }
    }
    #[cfg(all(test, unix))]
    pub(crate) async fn reconcile_cutover_for_test(
        &self,
        owner: Arc<crate::config_gate::runtime::RuntimeOwner>,
        generation: u64,
    ) -> std::result::Result<(), GateError> {
        self.reconcile_authority_exit(owner, generation).await
    }
    #[cfg(all(test, feature = "test-support", unix))]
    pub(crate) fn with_recovery_exit_retry_pause_for_test(
        mut self,
        pause: fn(u64) -> Option<std::path::PathBuf>,
    ) -> Self {
        self.recovery_exit_test_retry_pause = Some(pause);
        self
    }
    #[cfg(all(test, feature = "test-support", unix))]
    pub(crate) fn with_recovery_exit_test_hook(
        mut self,
        hook: fn(usize) -> std::result::Result<(), GateError>,
        quiet_retry: bool,
    ) -> Self {
        self.recovery_exit_test_after_step = Some(hook);
        self.recovery_exit_test_quiet_retry = quiet_retry;
        self
    }
    pub(in crate::control) fn recovery_request_refusal(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        op: Option<&str>,
    ) -> Result<Option<Frame>, RouterError> {
        // List is allowed even in recovery and is polled continuously. Its
        // cached view must not wait for authority verification or publication.
        if matches!(op, Some("supervisor.list" | "config.status")) {
            return Ok(None);
        }
        // The computer decision does not use approved settings. While it
        // holds the installation, show the hold to route callers and keep
        // the daemon's own update information reachable.
        let show_computer_hold =
            self.supervisor
                .machine_copy
                .as_ref()
                .is_some_and(|copy| match op {
                    Some(ops::CATALOG_LIST | ops::UPDATES_STATUS | ops::UPDATES_WATCH) => {
                        copy.hold().is_some()
                    }
                    Some(ops::ROUTE_OPEN) => {
                        use crate::control::route_open::target_module_id;
                        matches!(parse_client_control_request(&frame.body),
                        Ok(ClientControlRequest::RouteOpen { target, .. })
                            if copy.module_hold(target_module_id(&target)).is_some())
                    }
                    _ => false,
                });
        if show_computer_hold {
            return Ok(None);
        }
        let Some(owner) = self.config_runtime.as_ref() else {
            return Ok(None);
        };
        let recovering = if op == Some("catalog.list") {
            owner.is_recovering()
        } else {
            owner.refuses_control_in_recovery()
        };
        if !recovering {
            return Ok(None);
        }
        let running_module = self
            .registry
            .get_module_by_connection(ctx.connection_id)
            .map_err(|error| RouterError::backend(0, frame.header.corr, error.to_string()))?
            .is_some();
        if recovery_allows_request(op, running_module) {
            return Ok(None);
        }
        if !running_module && op == Some(ops::ROUTE_OPEN) {
            if let Ok(ClientControlRequest::RouteOpen { target, .. }) =
                parse_client_control_request(&frame.body)
            {
                use crate::control::route_open::{part_refusal_frame, target_module_id};
                return part_refusal_frame(
                    frame,
                    target_module_id(&target),
                    ErrorBody::new(
                        "config_gated",
                        subc_control::StoppedReason::store_unreadable().message,
                    ),
                    Some(crate::causes::PART_SETTINGS_UNREADABLE),
                )
                .map(Some);
            }
        }
        recovery_refusal_frame(frame).map(Some)
    }

    pub(super) fn config_request_error_frame(
        &self,
        frame: &Frame,
        op: &str,
        running_module: bool,
        error: GateError,
    ) -> Result<Frame, RouterError> {
        if !recovery_allows_request(Some(op), running_module) {
            let store_unusable = match error.code.as_str() {
                "store_tampered" | "store_missing" => true,
                // A write can fail to obtain a key and return store_unverified
                // without invalidating authority. Only translate this error if
                // the owner actually published recovery before releasing the lock.
                "store_unverified" => self
                    .config_runtime
                    .as_ref()
                    .is_some_and(|owner| owner.refuses_control_in_recovery()),
                _ => false,
            };
            if store_unusable {
                warn!(op, %error, "configuration request found the store in recovery");
                return recovery_refusal_frame(frame);
            }
        }
        config_error_frame(frame, error)
    }

    pub(in crate::control) async fn reconcile_authority_exit(
        &self,
        owner: Arc<crate::config_gate::runtime::RuntimeOwner>,
        generation: u64,
    ) -> std::result::Result<(), GateError> {
        let _operation = self.supervisor.operation_lock().lock_owned().await;
        // This snapshot read must not notify the delivery worker. A failed
        // reconciliation would consume its own wakeup and retry without backoff,
        // contending with module spawns for the configuration owner lock.
        let Some((config, activity, stamped, approved)) = owner
            .on_blocking(move |owner| owner.authority_exit_configuration(generation))
            .await?
        else {
            let identity = owner
                .on_blocking(move |owner| owner.current_approval_identity(generation))
                .await?;
            if let Some(identity) = identity {
                let failures = self
                    .supervisor
                    .list()
                    .into_iter()
                    .filter_map(|module| {
                        module
                            .check_approved_start_failure(&identity)
                            .err()
                            .map(|error| format!("{}: {error}", module.module_id()))
                    })
                    .collect::<Vec<_>>();
                if !failures.is_empty() {
                    return Err(GateError::new("rescan_failed", failures.join("; ")));
                }
            }
            return Ok(());
        };
        let context = self.rescan.as_ref().ok_or_else(|| {
            GateError::new(
                "supervisor_reconcile_unavailable",
                "configuration exit requires the supervisor owner",
            )
        })?;
        self.take_missing_start_settings(&config);
        // Every reserved id and prefix must be closed before the recovery hold
        // can be released, including disabled modules that have never spawned.
        for module in &config.modules {
            self.supervisor
                .apply_identity_configuration(&module.module_spec());
        }
        self.registry.catalog_configured(
            config
                .modules
                .iter()
                .map(|module| (module.module_id.clone(), module.protocol, module.enabled)),
        );
        let configured = config
            .modules
            .iter()
            .map(|module| (module.module_id.clone(), module.enabled))
            .collect::<Vec<_>>();
        self.capability_evaluator
            .configure(configured, config.reserved_capabilities);
        self.configure_activity(activity)
            .await
            .map_err(|error| GateError::new("activity_config_failed", error))?;
        let mut failed_modules = Vec::new();
        let mut all_failures_latched = true;
        if stamped {
            // Daemon entries and module-layer activation have separate state.
            // Only the former is reconciled here; listeners wait for startup.
            for module in self.supervisor.list() {
                if config
                    .modules
                    .iter()
                    .any(|next| next.module_id == module.module_id())
                {
                    continue;
                }
                let id = module.module_id().to_owned();
                module
                    .retire_requested(Some(Principal::Direct))
                    .await
                    .map_err(|error| GateError::new("rescan_failed", error.to_string()))?;
                self.supervisor.record_rescan_removal(&id);
                self.supervisor.retire(&id);
                self.route_outages.forget(&id);
                let witness = approved.clone();
                owner
                    .on_blocking(move |owner| owner.daemon_entry_reconciled(&witness, &id))
                    .await?;
            }
            for (index, module) in config.modules.into_iter().enumerate() {
                let module_id = module.module_id.clone();
                let result = async {
                    if let Some(existing) = self.supervisor.get(&module.module_id) {
                        let retry_approved_failure = existing
                            .check_approved_start_failure(&approved.identity())
                            .map_err(|error| GateError::new("rescan_failed", error.to_string()))?;
                        if approved.changes_entry(&module.module_id)
                            || retry_approved_failure
                            || existing.needs_approved_gate_restart(&approved.identity())
                        {
                            existing
                                .reconcile_approved_configuration(approved.clone())
                                .await
                                .map_err(|error| {
                                    GateError::new("rescan_failed", error.to_string())
                                })?;
                        }
                    } else {
                        let registered = context
                            .supervisor
                            .register_configured_with_health(
                                module.module_spec(),
                                module.enabled,
                                module.health.clone(),
                                module.drain_timeout_ms,
                                module.restart,
                                module.register_timeout,
                            )
                            .map_err(|error| GateError::new("rescan_failed", error.to_string()))?;
                        context
                            .supervisor
                            .start_registered_approved_async(
                                registered,
                                Principal::Direct,
                                approved.identity(),
                            )
                            .await
                            .map_err(|error| GateError::new("rescan_failed", error.to_string()))?;
                    }
                    let witness = approved.clone();
                    owner
                        .on_blocking(move |owner| {
                            owner.daemon_entry_reconciled(&witness, &module.module_id)
                        })
                        .await?;
                    Ok::<(), GateError>(())
                }
                .await;
                if let Err(error) = result {
                    if error.code != "rescan_failed" {
                        return Err(error);
                    }
                    failed_modules.push(format!("{module_id}: {}", error.detail));
                    all_failures_latched &= self.supervisor.get(&module_id).is_some_and(|actor| {
                        actor.has_approved_start_failure(&approved.identity())
                    });
                    continue;
                }
                #[cfg(test)]
                if let Some(hook) = self.recovery_exit_test_after_step {
                    hook(index + 1)?;
                }
                #[cfg(not(test))]
                let _ = index;
            }
            if !all_failures_latched {
                return Err(GateError::new("rescan_failed", failed_modules.join("; ")));
            }
        } else {
            self.reconcile_supervised_modules(
                &context.supervisor,
                config.modules,
                false,
                Principal::Direct,
            )
            .await
            .map_err(|error| GateError::new("rescan_failed", error))?;
        }
        self.refresh_capability_requirements();
        #[cfg(test)]
        if let Some(hook) = self.recovery_exit_test_after_step {
            hook(0)?;
        }
        if stamped && owner.stamp_channel_cutover_pending() {
            for module in self.supervisor.list() {
                let status = module
                    .status()
                    .map_err(|error| GateError::new("config_unavailable", error.to_string()))?;
                // The cutover is over when no process runs any more that was
                // started without the approval. Every start from now on is made
                // under it, so a module that can't start yet, or keeps failing,
                // doesn't hold up the others.
                if status.process_alive && status.legacy_registration_spawn {
                    // Cutover may finish asynchronously, but a known launch
                    // failure must still reach the approval caller now.
                    if !failed_modules.is_empty() {
                        return Err(GateError::new("rescan_failed", failed_modules.join("; ")));
                    }
                    return Ok(());
                }
            }
        }
        // A current-approval start failure belongs to that actor alone. Once all
        // other entries are effective, release the global exit hold; Failed actors
        // are not parked and cannot be revived by that release. Unlatched errors
        // above retain the exit for a later reconciliation attempt.
        config_work(owner, ConfigWake::Delivery, move |owner| {
            owner.complete_authority_exit(&approved)
        })
        .await?;
        #[cfg(test)]
        if let Some(completed) = self.recovery_exit_test_completed {
            completed(generation);
        }
        if !failed_modules.is_empty() {
            return Err(GateError::new("rescan_failed", failed_modules.join("; ")));
        }
        Ok(())
    }
}
