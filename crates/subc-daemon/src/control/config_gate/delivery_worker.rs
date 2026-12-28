//! Owned tasks isolate each module's outbound delivery and acknowledgment deadlines.

use super::*;
use crate::config_gate::runtime::{
    delivery::CONFIG_LIVE_ACK_TIMEOUT, AppliedDisposition, DeliveryObserver,
};
use crate::registry::ConfigReviewRegistration;
use std::collections::{HashMap, HashSet};
use tokio::sync::Notify;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{sleep_until, timeout_at, Instant};

const OVERDUE_RETRY_SPACING: Duration = Duration::from_millis(250);

#[derive(Default)]
struct AuthorityExitRetry {
    generation: Option<u64>,
    next: Option<Instant>,
    delay: Duration,
}

impl AuthorityExitRetry {
    fn observe_pending(&mut self, generation: Option<u64>, now: Instant) {
        if generation.is_none() {
            *self = Self::default();
        } else if self.generation != generation {
            self.generation = generation;
            self.delay = Duration::from_secs(1);
            self.next = Some(now + self.delay);
        } else if self.next.is_some_and(|deadline| deadline <= now) {
            self.delay = (self.delay * 2).min(Duration::from_secs(60));
            self.next = Some(now + self.delay);
        }
        // Configuration-state notifications can retry immediately, but do not
        // move an outstanding deadline or postpone timed retries.
    }
}

impl ControlHandler {
    #[cfg(all(test, unix))]
    pub(crate) fn with_delivery_wakes_for_test(
        mut self,
        wakes: tokio::sync::mpsc::UnboundedSender<(&'static str, Instant)>,
    ) -> Self {
        self.config_delivery_test_wakes = Some(wakes);
        self
    }
    /// Pause after the coordinator sends registration wakes. If no modules
    /// are registered, also wait for outstanding recovery tasks to finish.
    #[cfg(test)]
    pub(crate) fn with_delivery_idle_for_test(
        mut self,
        idle: tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>,
    ) -> Self {
        self.config_delivery_test_idle = Some(idle);
        self
    }
    /// Pause the independent settings poller after its integrity check releases the owner lock.
    #[cfg(all(test, unix))]
    pub(crate) fn with_settings_poll_idle_for_test(
        mut self,
        idle: tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>,
    ) -> Self {
        self.settings_poll_test_idle = Some(idle);
        self
    }
    #[cfg(all(test, unix))]
    pub(crate) async fn record_config_exit_for_test(
        self: &Arc<Self>,
        exited: crate::config_gate::runtime::delivery::ExitedDelivery,
    ) -> bool {
        record_exit(Arc::downgrade(self), exited).await
    }

    /// The bootstrap task owns this handle and aborts it at daemon teardown.
    /// The configuration delivery coordinator and its idle module tasks hold
    /// weak control-handler references, so they cannot retain the config store's
    /// writer lock held for the configuration store after the daemon is dropped.
    pub(crate) fn spawn_config_delivery_worker(self: &Arc<Self>) -> Option<JoinHandle<()>> {
        let owner = self.config_runtime.as_ref()?;
        let changed = owner.delivery_notifications();
        let handler = Arc::downgrade(self);
        let projects = owner.project_settings_enabled();
        let rechecks = owner.origin_rechecks.clone();
        let recheck_owner = Arc::downgrade(owner);
        Some(tokio::spawn(async move {
            let mut settings = JoinSet::new();
            settings.spawn(poll_settings(handler.clone(), projects));
            settings.spawn(rechecks.run(recheck_owner));
            let mut tasks = JoinSet::new();
            let mut wakes = HashMap::<ConnectionId, Arc<Notify>>::new();
            let recording = Arc::new(std::sync::Mutex::new(HashSet::<String>::new()));
            let mut restarting = HashSet::<(String, u64)>::new();
            let mut recovery_holds = HashSet::<String>::new();
            let mut exit_retry = AuthorityExitRetry::default();
            #[cfg(test)]
            let mut quiet_after_retry_pause = false;
            loop {
                let (next_anchor, listen_for_changes) = {
                    let Some(control) = handler.upgrade() else {
                        break;
                    };
                    let Some(owner) = &control.config_runtime else {
                        break;
                    };
                    let Ok((next, withdrawals, exits, pending, recoveries, holds, mut releases)) =
                        owner
                            .on_blocking(|owner| {
                                let _ = owner.check_recovery();
                                let next = owner.retry_anchor().ok().flatten();
                                let withdrawals = owner.take_phone_withdrawals();
                                let exits = owner.delivery_exits().unwrap_or_default();
                                let pending = owner
                                    .pending_config_restarts()
                                    .unwrap_or_default()
                                    .into_iter()
                                    .filter(|(module, _)| {
                                        owner.delivery_exit_fence(module).ok().flatten().is_none()
                                    })
                                    .collect::<Vec<_>>();
                                let recoveries =
                                    owner.delivery_take_recoveries().unwrap_or_default();
                                let (holds, releases) = owner.take_admission_transitions()?;
                                Ok((
                                    next,
                                    withdrawals,
                                    exits,
                                    pending,
                                    recoveries,
                                    holds,
                                    releases,
                                ))
                            })
                            .await
                    else {
                        break;
                    };
                    let (ready_exit, mut retained_exit) = owner
                        .on_blocking(|owner| {
                            Ok((
                                owner.pending_authority_exit()?,
                                owner.authority_exit_retry_generation()?,
                            ))
                        })
                        .await
                        .unwrap_or((None, exit_retry.generation));
                    if let Some(generation) = ready_exit {
                        #[cfg(test)]
                        if let Some(path) = control
                            .recovery_exit_test_retry_pause
                            .and_then(|pause| pause(generation))
                        {
                            quiet_after_retry_pause = true;
                            while path.exists() {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                        }
                        if let Err(error) = control
                            .reconcile_authority_exit(owner.clone(), generation)
                            .await
                        {
                            warn!(%error, "approved configuration exit could not be reconciled");
                        }
                        // A stale generation reconciles as a no-op. Only the
                        // current marker, not that return value, can disarm retries.
                        retained_exit = owner
                            .on_blocking(|owner| owner.authority_exit_retry_generation())
                            .await
                            .unwrap_or(retained_exit);
                    }
                    exit_retry.observe_pending(retained_exit, Instant::now());
                    if owner.is_recovering() {
                        for module in control.supervisor.list() {
                            if recovery_holds.insert(module.module_id().to_owned()) {
                                tasks.spawn(async move {
                                    let _ = module.config_exit_hold().await;
                                });
                            }
                        }
                    } else {
                        releases.extend(recovery_holds.drain());
                    }
                    for module in holds {
                        if let Some(supervised) = control
                            .supervisor
                            .get(&module)
                            .filter(|_| owner.check_module_hold(&module).is_err())
                        {
                            tasks.spawn(async move {
                                let _ = supervised.config_exit_hold().await;
                            });
                        }
                    }
                    for module in releases.into_iter().collect::<HashSet<_>>() {
                        if owner.check_module_hold(&module).is_err()
                            || control
                                .supervisor
                                .machine_copy
                                .as_ref()
                                .is_some_and(|copy| copy.module_hold(&module).is_some())
                        {
                            continue;
                        }
                        if let Some(supervised) =
                            control.supervisor.get(&module).filter(|supervised| {
                                supervised
                                    .status()
                                    .is_ok_and(|status| status.enabled && !status.process_alive)
                            })
                        {
                            tasks.spawn(async move {
                                let _ = supervised.release_config_hold().await;
                            });
                        }
                    }
                    for withdrawal in withdrawals {
                        let owner = Arc::downgrade(owner);
                        tasks.spawn(async move {
                            let _ = withdrawal.sink.send_flushed(withdrawal.frame).await;
                            if let Some(owner) = owner.upgrade() {
                                owner.phone_withdrawn(withdrawal.connection);
                            }
                        });
                    }
                    for exited in exits {
                        let module = exited.module.clone();
                        if recording
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(module.clone())
                        {
                            let handler = handler.clone();
                            let recording = recording.clone();
                            tasks.spawn(async move {
                                if record_exit(handler, exited).await {
                                    recording
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner())
                                        .remove(&module);
                                }
                            });
                        }
                    }
                    {
                        restarting.retain(|entry| pending.contains(entry));
                        for (module, generation) in pending {
                            if let Some(supervised) = control.supervisor.get(&module) {
                                if restarting.insert((module.clone(), generation)) {
                                    tasks.spawn(async move {
                                        if let Err(error) = supervised.config_apply_restart(generation).await {
                                            warn!(module_id=%module, %error, "approved configuration restart could not be queued");
                                        }
                                    });
                                }
                            }
                        }
                    }
                    let registrations = control
                        .registry
                        .config_review_registrations()
                        .unwrap_or_default();
                    wakes.retain(|connection, wake| {
                        let current = registrations
                            .iter()
                            .any(|registration| registration.connection_id == *connection);
                        if !current {
                            wake.notify_one();
                            owner.config_worker_stopped(*connection);
                        }
                        current
                    });
                    for registration in registrations {
                        let connection = registration.connection_id;
                        if let Some(wake) = wakes.get(&connection) {
                            wake.notify_one();
                        } else {
                            let wake = Arc::new(Notify::new());
                            wakes.insert(connection, wake.clone());
                            owner.config_worker_started(connection);
                            tasks.spawn(module_worker(handler.clone(), registration, wake));
                        }
                    }
                    for (connection, module, disposition) in recoveries {
                        if matches!(
                            disposition,
                            AppliedDisposition::Failed {
                                keep_running: true,
                                ..
                            }
                        ) {
                            continue;
                        }
                        if let Some(supervised) = control.supervisor.get(&module) {
                            let hold = matches!(
                                disposition,
                                AppliedDisposition::Failed { restore: None, .. }
                            ) && owner.check_module_hold(&module).is_err();
                            tasks.spawn(async move {
                                // Restarting after a rejected configuration
                                // spends one crash-budget entry: the module
                                // failed. An approved restart spends none.
                                if let Err(error) = supervised.config_delivery_failed(connection, hold).await {
                                    warn!(module_id=%module, %error, "configuration delivery recovery request failed");
                                }
                            });
                        }
                    }
                    while let Some(result) = tasks.try_join_next() {
                        if let Err(error) = result {
                            warn!(%error, "configuration delivery task stopped");
                        }
                    }
                    #[cfg(test)]
                    let listen_for_changes = !((retained_exit.is_some()
                        || quiet_after_retry_pause)
                        && control.recovery_exit_test_quiet_retry);
                    #[cfg(not(test))]
                    let listen_for_changes = true;
                    let next = next.into_iter().chain(exit_retry.next).min();
                    (next, listen_for_changes)
                };
                #[cfg(test)]
                if let Some(idle) = handler
                    .upgrade()
                    .and_then(|control| control.config_delivery_test_idle.clone())
                {
                    // The configuration workers themselves stay live until
                    // disconnect; they cannot be joined at a test boundary.
                    if wakes.is_empty() {
                        while let Some(result) = tasks.join_next().await {
                            if let Err(error) = result {
                                warn!(%error, "configuration delivery task stopped");
                            }
                        }
                    }
                    let (resume, released) = tokio::sync::oneshot::channel();
                    if idle.send(resume).is_ok() {
                        let _ = released.await;
                    }
                }
                // If I/O outlasted the retry schedule, don't run another pass
                // immediately on the same stale deadline. Notifications still
                // interrupt the wait for real delivery changes.
                let next_anchor = next_anchor.map(|at| {
                    let now = Instant::now();
                    if at <= now {
                        now + OVERDUE_RETRY_SPACING
                    } else {
                        at
                    }
                });
                tokio::select! {
                    result = settings.join_next(), if !settings.is_empty() => {
                        if let Some(Err(error)) = result {
                            warn!(%error, "settings poller stopped");
                        }
                    },
                    _ = changed.notified(), if listen_for_changes => {
                        #[cfg(test)]
                        report_delivery_wake(&handler, "notification");
                    },
                    _ = async { match next_anchor { Some(at) => sleep_until(at).await, None => std::future::pending().await } } => {
                        #[cfg(test)]
                        report_delivery_wake(&handler, "timer");
                    },
                }
            }
        }))
    }
}

#[cfg(test)]
fn report_delivery_wake(handler: &std::sync::Weak<ControlHandler>, cause: &'static str) {
    if let Some(control) = handler.upgrade() {
        if let Some(wakes) = &control.config_delivery_test_wakes {
            let _ = wakes.send((cause, Instant::now()));
        }
    }
}

#[cfg(all(test, unix))]
#[tokio::test(start_paused = true)]
async fn config_recovery_exit_failed_snapshot_read_wakes_only_for_timers_and_state_changes() {
    use std::future::Future;
    use std::task::Poll;

    let (_rig, owner, _supervisor, handler, _spec) =
        crate::config_gate::runtime::RuntimeOwner::unactivated_supervisor_fixture_for_test();
    assert_eq!(owner.pending_authority_exit().unwrap(), Some(1));
    assert!(handler.rescan.is_none());
    let error = handler
        .reconcile_authority_exit(owner.clone(), 1)
        .await
        .unwrap_err();
    assert_eq!(error.code, "supervisor_reconcile_unavailable");

    // Discard setup notifications so every observed wake belongs to the worker.
    let changed = owner.delivery_notifications();
    {
        let mut notification = std::pin::pin!(changed.notified());
        let _ = std::future::poll_fn(|cx| Poll::Ready(notification.as_mut().poll(cx))).await;
    }
    let (sender, mut wakes) = tokio::sync::mpsc::unbounded_channel();
    let mut handler = (*handler).clone();
    handler.config_delivery_test_wakes = Some(sender);
    let handler = Arc::new(handler);
    let worker = handler.spawn_config_delivery_worker().unwrap();
    let start = Instant::now();

    let first = wakes.recv().await.unwrap();
    assert_eq!(first.0, "timer");
    assert!(first.1 >= start + Duration::from_secs(1));
    owner.notify_delivery_changed();
    let second = wakes.recv().await.unwrap();
    assert_eq!(second, ("notification", first.1));
    let third = wakes.recv().await.unwrap();
    assert_eq!(third.0, "timer");
    assert!(third.1 >= first.1 + Duration::from_secs(2));
    assert!(
        wakes.try_recv().is_err(),
        "exactly three wakes were requested"
    );
    assert_eq!(owner.pending_authority_exit().unwrap(), Some(1));
    worker.abort();
    let _ = worker.await;
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn config_recovery_exit_retry_backoff_caps_and_does_not_postpone_on_owner_wakes() {
    let start = Instant::now();
    let mut retry = AuthorityExitRetry::default();
    retry.observe_pending(Some(7), start);
    for seconds in [1, 3, 7, 15, 31, 63, 123, 183] {
        let deadline = start + Duration::from_secs(seconds);
        assert_eq!(retry.next, Some(deadline));
        retry.observe_pending(Some(7), deadline - Duration::from_nanos(1));
        assert_eq!(
            retry.next,
            Some(deadline),
            "owner wakes must not defer a retry"
        );
        retry.observe_pending(Some(7), deadline);
    }
    assert_eq!(retry.next, Some(start + Duration::from_secs(243)));
    retry.observe_pending(None, start + Duration::from_secs(184));
    assert!(retry.next.is_none());
    retry.observe_pending(Some(8), start + Duration::from_secs(184));
    assert_eq!(retry.next, Some(start + Duration::from_secs(185)));
}

async fn poll_settings(handler: std::sync::Weak<ControlHandler>, projects: bool) {
    use crate::config_gate::runtime::{
        unstamped::USER_FILE_POLL_INTERVAL, unstamped_projects::UnstampedProjectHint,
    };

    let mut poll = tokio::time::interval(USER_FILE_POLL_INTERVAL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let (hints, mut ready) = tokio::sync::mpsc::unbounded_channel::<UnstampedProjectHint>();
    let mut tasks = JoinSet::new();
    let mut membership = JoinSet::new();
    loop {
        tokio::select! {
            _ = poll.tick() => {
                let Some(control) = handler.upgrade() else { break };
                let Some(owner) = &control.config_runtime else { break };
                owner.origin_rechecks.poll_settings_tick();
                let _ = owner.on_blocking(|owner| owner.poll_store_integrity()).await;
                let _ = owner.on_blocking(|owner| owner.follow_program_files()).await;
                let _ = owner.on_blocking(|owner| owner.adopt_standard_entries()).await;
                #[cfg(all(test, unix))]
                if let Some(idle) = &control.settings_poll_test_idle {
                    let (resume, released) = tokio::sync::oneshot::channel();
                    if idle.send(resume).is_err() || released.await.is_err() {
                        return;
                    }
                }
                if projects && membership.is_empty() {
                    let owner = owner.clone();
                    // A slow registry RPC must not postpone the next integrity tick.
                    membership.spawn(async move {
                        let _ = owner.refresh_project_membership().await;
                        owner
                    });
                }
            }
            Some(result) = membership.join_next(), if !membership.is_empty() => {
                let Ok(owner) = result else {
                    warn!("project membership task stopped");
                    continue;
                };
                let hints = hints.clone();
                // A root in a previous pass can still be running. The pool
                // keeps its reservation while later ticks observe other roots.
                tasks.spawn(async move {
                    let _ = owner.poll_unstamped_projects(hints).await;
                    let _ = owner.refresh_settings_projects(false).await;
                });
            }
            Some(hint) = ready.recv() => {
                let Some(control) = handler.upgrade() else { break };
                tasks.spawn(send_live_project_hint(control, hint));
            }
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                if let Err(error) = result {
                    warn!(%error, "live project configuration task stopped");
                }
            }
        }
    }
}

async fn send_live_project_hint(
    control: Arc<ControlHandler>,
    hint: crate::config_gate::runtime::unstamped_projects::UnstampedProjectHint,
) {
    let Some(owner) = &control.config_runtime else {
        return;
    };
    let Ok(Some(hint)) = owner
        .on_blocking(move |owner| Ok(owner.unstamped_project_hint_current(&hint)?.then_some(hint)))
        .await
    else {
        return;
    };
    if control
        .supervisor
        .machine_copy
        .as_ref()
        .is_some_and(|copy| copy.module_hold(&hint.module).is_some())
    {
        return;
    }
    let Ok(Some((sink, version))) = control
        .forwarding
        .live_project_hint_target(&hint.module, hint.connection)
    else {
        return;
    };
    let Some(frame) = serde_json::to_vec(&hint.hint).ok().and_then(|body| {
        Frame::build_with_version(version, FrameType::Push, control_flags(), 0, 0, 0, body).ok()
    }) else {
        return;
    };
    let _ = timeout_at(
        Instant::now() + CONFIG_LIVE_ACK_TIMEOUT,
        sink.send_flushed(frame),
    )
    .await;
}

async fn module_worker(
    handler: std::sync::Weak<ControlHandler>,
    registration: ConfigReviewRegistration,
    wake: Arc<Notify>,
) {
    use crate::config_gate::runtime::unstamped::{UserFilePoll, UserFileWatch};
    let mut user_file_watch = UserFileWatch::default();
    // Whether the pass about to run was started by the two-second user-file
    // timer, not by a notification or a delivery-window deadline.
    let mut poll_timer = false;
    loop {
        let poll_pass = std::mem::take(&mut poll_timer);
        let (next, next_is_poll) = {
            let Some(control) = handler.upgrade() else {
                break;
            };
            let Some(owner) = &control.config_runtime else {
                break;
            };
            let module = &registration.module_id;
            let connection = registration.connection_id;
            if control
                .supervisor
                .machine_copy
                .as_ref()
                .is_some_and(|copy| copy.module_hold(module).is_some())
            {
                // A computer decision can be published before the child drains.
                // Don't deliver settings to the child in that interval.
                drop(control);
                poll_timer = wait_for_next_pass(
                    &handler,
                    &registration,
                    &wake,
                    Some(
                        Instant::now()
                            + crate::config_gate::runtime::unstamped::USER_FILE_POLL_INTERVAL,
                    ),
                )
                .await;
                continue;
            }
            let watched_module = module.clone();
            let (watch, poll) = owner
                .on_blocking(move |owner| {
                    let mut watch = user_file_watch;
                    let poll = owner
                        .poll_user_file(connection, &watched_module, &mut watch)
                        .unwrap_or(UserFilePoll::Observed);
                    Ok((watch, poll))
                })
                .await
                .unwrap_or((UserFileWatch::default(), UserFilePoll::Stopped));
            user_file_watch = watch;
            if let Some(request) = user_file_watch.take_restart() {
                if let Some(supervised) = control.supervisor.get(module) {
                    if let Err(error) = supervised.config_unstamped_restart(request).await {
                        warn!(module_id=%module, %error, "settings restart could not be queued");
                    }
                }
            }
            let unstamped = poll != UserFilePoll::Stopped;
            let next_poll = unstamped.then(|| {
                Instant::now() + crate::config_gate::runtime::unstamped::USER_FILE_POLL_INTERVAL
            });
            if poll_pass && poll == UserFilePoll::Unchanged {
                // Only the timer woke this worker and the file is as last
                // seen. Every other input to the rest of the pass (hints,
                // fences, deliveries, registration changes) arrives with a
                // notification, which runs a full pass.
                drop(control);
                poll_timer = wait_for_next_pass(&handler, &registration, &wake, next_poll).await;
                continue;
            }
            let Ok(gate) = owner.module_gate(module) else {
                break;
            };
            let mut _guard = gate.lock().await;
            if module_work(owner, module, |owner, module| {
                owner.delivery_exit_fence(&module)
            })
            .await
            .ok()
            .flatten()
            .is_some()
            {
                drop(_guard);
                drop(control);
                wake.notified().await;
                continue;
            }
            let active = control
                .registry
                .get_module(module)
                .ok()
                .flatten()
                .is_some_and(|target| target.connection_id == registration.connection_id);
            let Some(sink) = control
                .forwarding
                .config_delivery_sink(module, registration.connection_id)
                .ok()
                .flatten()
                .filter(|_| active)
            else {
                break;
            };
            let (anchor_hint, unstamp_hint) = owner
                .on_blocking(move |owner| owner.take_config_hints(connection))
                .await
                .unwrap_or((None, false));
            if anchor_hint.is_some() || unstamp_hint {
                let hint =
                    subc_protocol::config::ConfigChanged::new(anchor_hint.unwrap_or(0), vec![]);
                if let Ok(frame) = serde_json::to_vec(&hint)
                    .ok()
                    .and_then(|body| {
                        Frame::build_with_version(
                            registration.negotiated_ver,
                            FrameType::Push,
                            control_flags(),
                            0,
                            0,
                            0,
                            body,
                        )
                        .ok()
                    })
                    .ok_or(())
                {
                    drop(_guard);
                    let _ = timeout_at(
                        Instant::now() + CONFIG_LIVE_ACK_TIMEOUT,
                        sink.send_flushed(frame),
                    )
                    .await;
                    _guard = gate.lock().await;
                }
            }
            let view = if unstamped {
                Ok(subc_protocol::config::ConfigGetReply::new(None, None))
            } else {
                module_work(owner, module, move |owner, module| {
                    owner.module_get(
                        connection,
                        &module,
                        subc_protocol::config::ConfigGetRequest::new(),
                    )
                })
                .await
            };
            if let Ok(view) = view {
                let declaration_fallback = view.declaration_pending.is_some();
                if let Some(pending) = view
                    .pending
                    .or(view.active.filter(|_| declaration_fallback))
                {
                    if let Some(attempt) = pending.attempt {
                        let generation = pending.generation;
                        if !declaration_fallback
                            && module_work(owner, module, move |owner, module| {
                                owner.route_policy_needed(&module, generation)
                            })
                            .await
                            .unwrap_or(true)
                        {
                            if let Err(error) = owner
                                .install_approved_route_policy(module, pending.generation)
                                .await
                            {
                                warn!(module_id=%module, %error, "approved route policy could not be installed");
                                drop(_guard);
                                drop(control);
                                wake.notified().await;
                                continue;
                            }
                        }
                        if let Ok(Some((generation, attempt))) = owner
                            .on_blocking(move |owner| owner.policy_probe_due(connection))
                            .await
                        {
                            let supervised = control.supervisor.get(module);
                            drop(_guard);
                            drop(control);
                            if let Some(supervised) = supervised {
                                if let Err(error) = supervised
                                    .config_policy_probe(
                                        registration.connection_id,
                                        generation,
                                        attempt,
                                    )
                                    .await
                                {
                                    warn!(%error, "post-policy configuration health probe could not be queued");
                                }
                            }
                            continue;
                        }
                        let window = owner
                            .on_blocking(move |owner| owner.delivery_window(connection))
                            .await
                            .ok()
                            .flatten();
                        if window.is_some_and(|window| !window.delivered) {
                            let hint = subc_protocol::config::ConfigChanged::new(
                                pending.generation,
                                vec![],
                            );
                            let frame = serde_json::to_vec(&hint).ok().and_then(|body| {
                                Frame::build_with_version(
                                    registration.negotiated_ver,
                                    FrameType::Push,
                                    control_flags(),
                                    0,
                                    0,
                                    0,
                                    body,
                                )
                                .ok()
                            });
                            if let Some(frame) = frame {
                                let _ = owner
                                    .on_blocking(move |owner| {
                                        owner.delivery_write_started(
                                            connection,
                                            generation,
                                            attempt,
                                            Instant::now(),
                                        )
                                    })
                                    .await;
                                let flush_deadline = window
                                    .and_then(|window| window.deadline)
                                    .map_or(Instant::now() + CONFIG_LIVE_ACK_TIMEOUT, |at| {
                                        at.min(Instant::now() + CONFIG_LIVE_ACK_TIMEOUT)
                                    });
                                drop(_guard);
                                let flushed =
                                    timeout_at(flush_deadline, sink.send_flushed(frame)).await;
                                let flushed_at = Instant::now();
                                _guard = gate.lock().await;
                                let current = control
                                    .config_delivery_target_current(
                                        module,
                                        registration.connection_id,
                                        true,
                                        0,
                                    )
                                    .unwrap_or(false)
                                    && owner
                                        .on_blocking(move |owner| owner.delivery_window(connection))
                                        .await
                                        .ok()
                                        .flatten()
                                        .is_some_and(|window| {
                                            (window.generation, window.attempt)
                                                == (pending.generation, attempt)
                                        });
                                if !current {
                                    continue;
                                }
                                match flushed {
                                    Ok(Ok(())) => {
                                        if owner
                                            .on_blocking(move |owner| {
                                                owner.delivery_written(
                                                    connection, generation, attempt, flushed_at,
                                                )
                                            })
                                            .await
                                            .is_err()
                                        {
                                            let _ =
                                                module_work(owner, module, move |owner, module| {
                                                    owner.delivery_timeout(
                                                        connection, &module, generation, attempt,
                                                    )
                                                })
                                                .await;
                                        }
                                    }
                                    _ => {
                                        let _ = module_work(owner, module, move |owner, module| {
                                            owner.delivery_timeout(
                                                connection, &module, generation, attempt,
                                            )
                                        })
                                        .await;
                                    }
                                }
                                owner.notify_delivery_changed();
                            }
                        }
                    }
                }
            }
            let mut project_deadline = None;
            if owner.project_settings_enabled() && !unstamped {
                let pass = module_work(owner, module, move |owner, module| {
                    owner.project_delivery_pass(connection, &module)
                })
                .await
                .unwrap_or_default();
                for (project, window) in pass.windows {
                    if let Some(deadline) = window.deadline {
                        if Instant::now() >= deadline {
                            let _ = module_work(owner, module, move |owner, module| {
                                owner.delivery_timeout_for(
                                    connection,
                                    &module,
                                    Some(project),
                                    window.generation,
                                    window.attempt,
                                )
                            })
                            .await;
                        } else {
                            project_deadline =
                                project_deadline.into_iter().chain(Some(deadline)).min();
                        }
                    }
                }
                for hint in pass.hints {
                    let generation = hint.generation;
                    let project = hint
                        .project_id
                        .as_ref()
                        .expect("project hint carries an id")
                        .clone();
                    if !module_work(owner, module, move |owner, module| {
                        owner.project_hint_current(connection, &module, &project, generation)
                    })
                    .await
                    .unwrap_or(false)
                    {
                        continue;
                    }
                    let Some(frame) = serde_json::to_vec(&hint).ok().and_then(|body| {
                        Frame::build_with_version(
                            registration.negotiated_ver,
                            FrameType::Push,
                            control_flags(),
                            0,
                            0,
                            0,
                            body,
                        )
                        .ok()
                    }) else {
                        continue;
                    };
                    // Project pushes are discovery notifications; only a
                    // flushed response to config.get starts the ACK window.
                    drop(_guard);
                    let sent = timeout_at(
                        Instant::now() + CONFIG_LIVE_ACK_TIMEOUT,
                        sink.send_flushed(frame),
                    )
                    .await;
                    _guard = gate.lock().await;
                    if !matches!(sent, Ok(Ok(())))
                        || !control
                            .config_delivery_target_current(module, connection, true, 0)
                            .unwrap_or(false)
                    {
                        break;
                    }
                    let project = hint.project_id.expect("project hint carries an id");
                    let _ = module_work(owner, module, move |owner, module| {
                        owner.project_hint_sent(connection, &module, project, generation)
                    })
                    .await;
                }
            }
            let window = owner
                .on_blocking(move |owner| owner.delivery_window(connection))
                .await
                .ok()
                .flatten();
            match window {
                Some(window) if window.deadline.is_some_and(|at| Instant::now() >= at) => {
                    let _ = module_work(owner, module, move |owner, module| {
                        owner.delivery_timeout(
                            connection,
                            &module,
                            window.generation,
                            window.attempt,
                        )
                    })
                    .await;
                    owner.notify_delivery_changed();
                    (None, false)
                }
                Some(window) => (
                    window.deadline.into_iter().chain(project_deadline).min(),
                    false,
                ),
                None if project_deadline.is_some() => (project_deadline, false),
                None => (next_poll, true),
            }
        };
        poll_timer = wait_for_next_pass(&handler, &registration, &wake, next).await && next_is_poll;
    }
}

/// Wait for this worker's next pass: a notification, or the deadline `next`.
/// Returns whether the deadline, rather than a notification, ended the wait.
async fn wait_for_next_pass(
    handler: &std::sync::Weak<ControlHandler>,
    registration: &ConfigReviewRegistration,
    wake: &Notify,
    next: Option<Instant>,
) -> bool {
    #[cfg(test)]
    {
        let idle = handler.upgrade().and_then(|control| {
            control
                .config_runtime
                .as_ref()
                .and_then(|owner| owner.user_file_test_idle.lock().unwrap().clone())
        });
        if let Some(idle) = idle {
            // Tests hold the worker at its timer boundary while editing files.
            let (resume, released) = tokio::sync::oneshot::channel();
            if idle.send((registration.connection_id, resume)).is_ok() {
                let _ = released.await;
            }
        }
    }
    #[cfg(not(test))]
    let _ = (handler, registration);
    tokio::select! {
        // A notification pass does everything a timer pass does, including
        // the file poll, so prefer it when both are ready.
        biased;
        _ = wake.notified() => false,
        _ = async { match next { Some(at) => sleep_until(at).await, None => std::future::pending().await } } => true,
    }
}

async fn record_exit(
    handler: std::sync::Weak<ControlHandler>,
    exited: crate::config_gate::runtime::delivery::ExitedDelivery,
) -> bool {
    let Some(control) = handler.upgrade() else {
        return true;
    };
    let Some(owner) = &control.config_runtime else {
        return true;
    };
    let mut failure = None;
    // Reconciliation is idempotent. Three attempts, with 50/100 ms backoff,
    // cover transient record/hold errors without an endless hidden retry loop.
    for delay in [
        Duration::ZERO,
        Duration::from_millis(50),
        Duration::from_millis(100),
    ] {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        match reconcile_exit(&control, owner, &exited).await {
            Ok(()) => return true,
            Err(reason) => {
                failure.get_or_insert(reason);
            }
        }
    }
    let reason = failure.expect("each unsuccessful attempt records a reason");
    if let Some(module) = control.supervisor.get(&exited.module) {
        // The exit fence still prevents respawn. Never wait for this command
        // under the module gate: an earlier restart may need that same gate.
        if reason.code != "config_exit_hold_failed" {
            let _ = hold_exited_module(&module).await;
        }
        let approval = owner
            .on_blocking(|owner| owner.terminal_exit_approval_identity())
            .await
            .ok()
            .flatten();
        if let Err(error) = module.config_exit_failed(reason.clone(), approval) {
            warn!(module_id=%exited.module, %error, "configuration exit stopped-state diagnostic could not be retained");
        }
    }
    if let Some(ledger) = &control.activity {
        ledger.config_exit_failed(&exited.module, &reason);
    }
    warn!(module_id=%exited.module, reason=%reason.code, error_kind=%reason.error_kind,
        "configuration exit reconciliation exhausted its retries; module remains stopped behind its exit fence");
    // Retain the coordinator's per-module entry. Future notifications must not
    // silently restart this bounded retry cycle while the terminal fence stays.
    false
}

async fn reconcile_exit(
    control: &ControlHandler,
    owner: &Arc<crate::config_gate::runtime::RuntimeOwner>,
    exited: &crate::config_gate::runtime::delivery::ExitedDelivery,
) -> Result<(), crate::supervise::ModuleStopReason> {
    let reason = |code: &str, error_kind: String| crate::supervise::ModuleStopReason {
        code: code.into(),
        error_kind,
    };
    let gate = owner
        .module_gate(&exited.module)
        .map_err(|error| reason("config_exit_record_failed", error.code))?;
    let hold = {
        let _guard = gate.lock().await;
        let exited = exited.clone();
        owner
            .on_blocking(move |owner| owner.delivery_record_exit(&exited))
            .await
            .map_err(|error| reason("config_exit_record_failed", error.code))?
    };
    if hold {
        if let Some(module) = control.supervisor.get(&exited.module) {
            hold_exited_module(&module)
                .await
                .map_err(|kind| reason("config_exit_hold_failed", kind.into()))?;
        }
    }
    let _guard = gate.lock().await;
    let exited = exited.clone();
    owner
        .on_blocking(move |owner| owner.delivery_release_exit(&exited))
        .await
        .map_err(|error| reason("config_exit_release_failed", error.code))
}

// A stuck supervisor cannot leave reconciliation parked forever. A timed-out
// hold may still finish later; it can only stop this already-exited child.
const CONFIG_EXIT_HOLD_TIMEOUT: Duration = Duration::from_secs(5);

async fn hold_exited_module(
    module: &crate::supervise::SupervisedModule,
) -> Result<(), &'static str> {
    match tokio::time::timeout(CONFIG_EXIT_HOLD_TIMEOUT, module.config_exit_hold()).await {
        Ok(Ok(())) => Ok(()),
        Err(_) => Err("supervisor_hold_timeout"),
        Ok(Err(crate::supervise::SuperviseError::CommandClosed { .. })) => {
            Err("supervisor_command_closed")
        }
        Ok(Err(crate::supervise::SuperviseError::StatePoisoned { .. })) => {
            Err("supervisor_state_poisoned")
        }
        Ok(Err(_)) => Err("supervisor_error"),
    }
}

async fn module_work<T: Send + 'static>(
    owner: &Arc<crate::config_gate::runtime::RuntimeOwner>,
    module: &str,
    work: impl FnOnce(Arc<crate::config_gate::runtime::RuntimeOwner>, String) -> Result<T, GateError>
        + Send
        + 'static,
) -> Result<T, GateError> {
    let module = module.to_owned();
    owner.on_blocking(move |owner| work(owner, module)).await
}
