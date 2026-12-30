use super::*;
use crate::router::RouterError;
use subc_control::SupervisorDrain;
use subc_protocol::session::ModuleDrainWaiting;
use tokio::sync::watch;

#[derive(Debug)]
pub(super) struct AcceptingDrain {
    reason: RouteCloseReason,
    phase_ended: watch::Sender<bool>,
    started: Instant,
    deadline: Instant,
    report: Option<(Instant, ModuleDrainWaiting)>,
    // Close admission before acknowledging an early end; the supervisor alone
    // uses this target to send notices and tear down routes.
    target: Option<(ModuleDrainTarget, AcceptingDrainEnd)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum AcceptingDrainEnd {
    DrainReady,
    RestartNow,
    Limit,
}

pub(crate) enum AcceptingDrainFinish {
    Ready {
        target: ModuleDrainTarget,
        cause: AcceptingDrainEnd,
    },
    Disconnected,
    DaemonShutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReportDrainWaiting {
    Recorded,
    NotAccepting,
    TooSoon,
}

fn accepting_drain_locked(
    inner: &ForwardingInner,
    endpoint: ModuleEndpointId,
    now: Instant,
) -> Option<&AcceptingDrain> {
    if inner.daemon_draining
        || inner.upgrade_fenced
        || inner.draining_endpoints.contains_key(&endpoint)
    {
        return None;
    }
    inner
        .accepting_drains
        .get(&endpoint)
        .filter(|drain| now < drain.deadline && !*drain.phase_ended.borrow())
}

fn end_accepting_drain_locked(
    inner: &mut ForwardingInner,
    endpoint: ModuleEndpointId,
    module: ModuleConnection,
    cause: AcceptingDrainEnd,
) {
    let module_id = inner.module_id_by_endpoint[&endpoint].clone();
    let reason = inner.accepting_drains[&endpoint].reason;
    let target = begin_drain_locked(inner, &module_id, module, reason);
    let drain = inner
        .accepting_drains
        .get_mut(&endpoint)
        .expect("the drain remains registered under the forwarding lock");
    drain.report = None;
    drain.target = Some((target, cause));
    drain.phase_ended.send_replace(true);
}

pub(super) fn wake_accepting_drains_for_shutdown_locked(inner: &ForwardingInner) {
    for drain in inner.accepting_drains.values() {
        drain.phase_ended.send_replace(true);
    }
}

impl ForwardingTable {
    /// Track readiness without closing route admission. A primary already in
    /// another drain owns that drain's `module.drain_ready` context.
    pub(crate) fn begin_daemon_shutdown_wait(
        &self,
        endpoint: ModuleEndpointId,
    ) -> Result<Option<tokio::sync::oneshot::Receiver<()>>, ForwardingError> {
        let mut inner = self.write_inner()?;
        if inner.daemon_draining
            || inner.accepting_drains.contains_key(&endpoint)
            || inner.draining_endpoints.contains_key(&endpoint)
            || inner.daemon_shutdown_waits.contains_key(&endpoint)
            || inner.endpoint_by_connection.get(&endpoint.connection_id) != Some(&endpoint)
        {
            return Ok(None);
        }
        let (ready, wait) = tokio::sync::oneshot::channel();
        inner.daemon_shutdown_waits.insert(endpoint, ready);
        Ok(Some(wait))
    }

    pub(crate) fn end_daemon_shutdown_waits(&self) -> Result<(), ForwardingError> {
        self.write_inner()?.daemon_shutdown_waits.clear();
        Ok(())
    }

    pub(crate) fn begin_accepting_drain(
        &self,
        module_id: &str,
        connection_id: ConnectionId,
        reason: RouteCloseReason,
        started: Instant,
        limit: Duration,
    ) -> Result<Option<(ModuleDrainTarget, watch::Receiver<bool>)>, ForwardingError> {
        let mut inner = self.write_inner()?;
        let Some(module) = inner.modules_by_id.get(module_id).cloned() else {
            return Ok(None);
        };
        let endpoint = module.endpoint;
        if inner.daemon_draining
            || inner.upgrade_fenced
            || endpoint.connection_id != connection_id
            || inner.draining_endpoints.contains_key(&endpoint)
            || inner.accepting_drains.contains_key(&endpoint)
        {
            return Ok(None);
        }
        if inner.daemon_shutdown_waits.contains_key(&endpoint) {
            return Ok(None);
        }
        let (phase_ended, receiver) = watch::channel(false);
        inner.accepting_drains.insert(
            endpoint,
            AcceptingDrain {
                reason,
                phase_ended,
                started,
                deadline: started + limit,
                report: None,
                target: None,
            },
        );
        Ok(Some((
            ModuleDrainTarget {
                endpoint,
                sink: module.sink,
                negotiated_ver: module.negotiated_ver,
                abandoned_bindings: Vec::new(),
                excluded_subscriptions: 0,
            },
            receiver,
        )))
    }

    /// Enqueue the acknowledgement before waking teardown, which can close the
    /// module's connection as soon as there is no in-flight work.
    pub(crate) fn mark_accepting_drain_ready(
        &self,
        connection_id: ConnectionId,
        ack: Frame,
    ) -> Result<bool, RouterError> {
        let mut inner = self.write_inner().map_err(RouterError::Forwarding)?;
        let Some(&endpoint) = inner.endpoint_by_connection.get(&connection_id) else {
            return Ok(false);
        };
        if inner.daemon_shutdown_waits.contains_key(&endpoint) {
            let module = module_connection_for_endpoint_locked(&inner, endpoint)
                .expect("a shutdown wait belongs to a registered endpoint");
            module.sink.try_send(ack)?;
            if let Some(ready) = inner.daemon_shutdown_waits.remove(&endpoint) {
                let _ = ready.send(());
            }
            // Only the daemon's second phase closes route admission.
            return Ok(true);
        }
        if !inner.accepting_drains.contains_key(&endpoint) {
            return Ok(false);
        }
        let module = module_connection_for_endpoint_locked(&inner, endpoint)
            .expect("an accepting drain belongs to a registered endpoint")
            .clone();
        module.sink.try_send(ack)?;
        if accepting_drain_locked(&inner, endpoint, Instant::now()).is_some() {
            end_accepting_drain_locked(&mut inner, endpoint, module, AcceptingDrainEnd::DrainReady);
        }
        Ok(true)
    }

    pub(crate) fn report_drain_waiting(
        &self,
        connection: ConnectionId,
        report: ModuleDrainWaiting,
    ) -> Result<ReportDrainWaiting, ForwardingError> {
        let mut inner = self.write_inner()?;
        let now = Instant::now();
        let Some(&endpoint) = inner.endpoint_by_connection.get(&connection) else {
            return Ok(ReportDrainWaiting::NotAccepting);
        };
        let active = inner
            .module_id_by_endpoint
            .get(&endpoint)
            .and_then(|id| inner.modules_by_id.get(id));
        if !active.is_some_and(|module| module.endpoint == endpoint) {
            return Ok(ReportDrainWaiting::NotAccepting);
        }
        let Some(drain) = accepting_drain_locked(&inner, endpoint, now) else {
            return Ok(ReportDrainWaiting::NotAccepting);
        };
        if drain
            .report
            .as_ref()
            .is_some_and(|(previous, _)| now - *previous < Duration::from_secs(1))
        {
            return Ok(ReportDrainWaiting::TooSoon);
        }
        inner
            .accepting_drains
            .get_mut(&endpoint)
            .expect("drain under the same lock")
            .report = Some((now, report));
        Ok(ReportDrainWaiting::Recorded)
    }

    pub(crate) fn end_accepting_drain_now(&self, module_id: &str) -> Result<bool, ForwardingError> {
        let mut inner = self.write_inner()?;
        let Some(module) = inner.modules_by_id.get(module_id).cloned() else {
            return Ok(false);
        };
        let endpoint = module.endpoint;
        if accepting_drain_locked(&inner, endpoint, Instant::now()).is_none() {
            return Ok(false);
        }
        end_accepting_drain_locked(&mut inner, endpoint, module, AcceptingDrainEnd::RestartNow);
        Ok(true)
    }

    /// Reuse the admission closure triggered by the module's readiness request,
    /// or close admission when the budget expires.
    /// A disconnect removes the whole entry, including the wake sender.
    pub(crate) fn finish_accepting_drain(
        &self,
        endpoint: ModuleEndpointId,
    ) -> Result<AcceptingDrainFinish, ForwardingError> {
        let mut inner = self.write_inner()?;
        // Shutdown gates every endpoint under this same lock. After that, its
        // own notice and graceful-exit sequence are the only ones that run.
        if inner.daemon_draining {
            return Ok(AcceptingDrainFinish::DaemonShutdown);
        }
        let Some(drain) = inner.accepting_drains.get_mut(&endpoint) else {
            return Ok(AcceptingDrainFinish::Disconnected);
        };
        // Keep acknowledging duplicate readiness until the connection closes,
        // but do not keep the work report past the accepting phase.
        drain.report = None;
        if let Some((target, cause)) = drain.target.take() {
            return Ok(AcceptingDrainFinish::Ready { target, cause });
        }
        if *drain.phase_ended.borrow() {
            return Ok(AcceptingDrainFinish::Disconnected);
        }
        drain.phase_ended.send_replace(true);
        let reason = drain.reason;
        let module = module_connection_for_endpoint_locked(&inner, endpoint)
            .expect("an accepting drain belongs to a registered endpoint")
            .clone();
        let module_id = inner.module_id_by_endpoint[&endpoint].clone();
        Ok(AcceptingDrainFinish::Ready {
            target: begin_drain_locked(&mut inner, &module_id, module, reason),
            cause: AcceptingDrainEnd::Limit,
        })
    }

    pub(crate) fn module_is_accepting_drain(
        &self,
        module_id: &str,
    ) -> Result<bool, ForwardingError> {
        let inner = self.read_inner()?;
        Ok(inner.modules_by_id.get(module_id).is_some_and(|module| {
            accepting_drain_locked(&inner, module.endpoint, Instant::now()).is_some()
        }))
    }

    pub(crate) fn accepting_drain_status(
        &self,
        module_id: &str,
    ) -> Result<Option<SupervisorDrain>, ForwardingError> {
        let inner = self.read_inner()?;
        let now = Instant::now();
        let Some(drain) = inner
            .modules_by_id
            .get(module_id)
            .and_then(|module| accepting_drain_locked(&inner, module.endpoint, now))
        else {
            return Ok(None);
        };
        let millis = |duration: Duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        let status =
            SupervisorDrain::new(millis(now - drain.started), millis(drain.deadline - now));
        Ok(Some(match &drain.report {
            Some((reported_at, report)) => {
                let elapsed = millis(now - *reported_at);
                let mut waiting = report.waiting.clone();
                for work in &mut waiting {
                    work.since_ms = work.since_ms.saturating_add(elapsed);
                }
                status.with_report(waiting, report.more)
            }
            None => status,
        }))
    }
}
