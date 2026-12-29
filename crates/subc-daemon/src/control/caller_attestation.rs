//! What `route.open` attests about its opener and its target, read from the
//! spawn authority records (`crate::spawn_authority`).
//!
//! The opener is resolved from its connection: a claim-bound connection from
//! its claim binding, an older SDK's consumer connection from its launch
//! nonce. Either names a launch, and its authority record is captured once per
//! open and carried into the pending relay, never read again.

use super::*;
use crate::forwarding::{AuthorityClosedRoute, MarkDrainingRoute};
use crate::spawn_authority::{CallerCapture, SpawnAuthorityRecord};
use subc_control::ClaimPurpose;
use subc_protocol::peer::{CallerAttestation, CallerClaim, CALLER_ATTESTATION_CAPABILITY};

pub(super) fn target_receives_caller(capabilities: Option<&CapabilityDeclarations>) -> bool {
    capabilities.is_some_and(|caps| {
        caps.provides
            .iter()
            .any(|cap| cap == CALLER_ATTESTATION_CAPABILITY)
    })
}

/// What a `route.open`'s connection and `consumer_identity` attest about the
/// opener.
#[derive(Debug, Clone)]
pub(super) struct ConsumerAttestation {
    /// The principal the route is opened as.
    pub(super) principal: Principal,
    /// The launch behind the opener and the kind of connection it used.
    /// `None` for a `direct` caller (the CLI, an app, an unsupervised client),
    /// and for a launch-nonce caller whose launch keeps no record.
    pub(super) spawn: Option<(Arc<SpawnAuthorityRecord>, CallerClaim)>,
}

impl ConsumerAttestation {
    fn direct() -> Self {
        Self {
            principal: Principal::Direct,
            spawn: None,
        }
    }

    /// Read the opener's authority once. `Err` when its record has died since
    /// the connection was attested: a dead spawn attests nothing.
    pub(super) fn capture(&self) -> Result<Option<CallerCapture>, ()> {
        match &self.spawn {
            None => Ok(None),
            Some((record, claim)) => record
                .capture()
                .map(|authority| {
                    Some(CallerCapture {
                        authority,
                        claim: claim.clone(),
                    })
                })
                .ok_or(()),
        }
    }
}

impl ControlHandler {
    /// Wait before capturing authority or reserving a bind. A carried nonce can
    /// identify a launch to wait for, but only an accepted resume HELLO can
    /// authorize the nonce as an opener in this daemon.
    pub(super) async fn settle_route_open_caller(
        &self,
        connection: ConnectionId,
        identity: Option<&ConsumerIdentity>,
        attested: &mut Option<ConsumerAttestation>,
        target: &str,
        budget: Duration,
    ) -> bool {
        let deadline = Instant::now() + budget;
        let mut waited = false;
        if let Some(identity) =
            identity.filter(|_| attested.is_none() && self.claims.binding(connection).is_none())
        {
            let module = &identity.module_id;
            let nonce = &identity.launch_nonce;
            let adoptions = &self.supervisor.pending_adoptions;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some(mut prepared) = adoptions.nonce_consumer_preparation(module, nonce) {
                waited = true;
                if timeout_at(deadline, prepared.changed()).await.is_err() {
                    log_caller_mark_wait_limit(module, target);
                    return true;
                }
            }
            if let Some(record) = adoptions.pending_nonce_consumer(module, nonce) {
                wait_for_caller_mark(&record, deadline, target).await;
                *attested = self.attest_route_open_consumer(connection, Some(identity));
                return true;
            }
            // Resume can commit between the initial identity check and the
            // pending lookup. Check the published carried nonce in that case.
            if self
                .supervisor
                .resumed_nonce_consumer(module, nonce)
                .is_some()
            {
                *attested = self.attest_route_open_consumer(connection, Some(identity));
                waited = true;
            }
        }
        if let Some((record, _)) = attested
            .as_ref()
            .and_then(|attested| attested.spawn.as_ref())
        {
            waited |= wait_for_caller_mark(record, deadline, target).await;
        }
        waited
    }

    /// Attest the opener's captured daemon launch only to targets that declare
    /// `caller-attestation/v1`.
    pub(super) fn caller_for_target(
        &self,
        caller: Option<&CallerCapture>,
        capabilities: Option<&CapabilityDeclarations>,
        target_module: &str,
        principal: &Principal,
        project: Option<&str>,
    ) -> Option<CallerAttestation> {
        let mut caller = caller
            .filter(|_| target_receives_caller(capabilities))?
            .attestation(target_module)?;
        if target_module == "claustrum" {
            if let (Principal::Reserved { module_id }, Some(runtime)) =
                (principal, &self.config_runtime)
            {
                if let Some(credentials) = runtime.settings_credentials(module_id, project) {
                    caller = caller.with_settings_credentials(credentials);
                }
            }
        }
        Some(caller)
    }
}

async fn wait_for_caller_mark(
    record: &SpawnAuthorityRecord,
    deadline: Instant,
    target: &str,
) -> bool {
    if !record.attestation_pending() {
        return false;
    }
    if timeout_at(deadline, record.wait_for_attestation())
        .await
        .is_err()
    {
        log_caller_mark_wait_limit(record.module_id(), target);
    }
    true
}

fn log_caller_mark_wait_limit(module_id: &str, target_module: &str) {
    info!(
        module_id,
        target_module, "route.open wait ended before the caller's first-party mark was decided"
    );
}

/// Whether a route admitted under `stamp` acts for someone other than the
/// module that carries it: a federated scope (another computer or a phone) or
/// a flow scope (the flow's code). Read from the admitted stamp, before any
/// field is stripped for an older target.
pub(super) fn scope_acts_for_another(stamp: &subc_protocol::scope::ScopeStamp) -> bool {
    stamp.kind == subc_protocol::scope::ScopeKind::Federated || stamp.attributes.flow_id.is_some()
}

/// Publishes first-party mark changes the configuration gate decides. It runs
/// while the gate holds its delivery state, takes the spawn's record state and
/// then the forwarding write lock, and leaves the catalog notice and route
/// closes to a task that runs once every one of those locks is released.
pub(super) struct ControlMarkPublisher(pub(super) ControlHandler);

impl ControlMarkPublisher {
    fn after_locks(&self, work: impl std::future::Future<Output = ()> + Send + 'static) {
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(work);
            }
            // Never run it inline: the caller still holds the gate's state.
            Err(_) => {
                std::thread::spawn(move || {
                    subc_os::protect_current_thread().expect("protect caller attestation thread");
                    tokio::runtime::Builder::new_current_thread()
                        .enable_time()
                        .build()
                        .expect("build caller attestation runtime")
                        .block_on(work);
                });
            }
        }
    }
}

impl crate::config_gate::runtime::mark::MarkPublisher for ControlMarkPublisher {
    fn activate(&self, record: &Arc<SpawnAuthorityRecord>) -> bool {
        let key = record.key();
        let mut routes = Vec::new();
        match record.activate(|approved| {
            routes = self.0.forwarding.publish_spawn_mark(&key, approved)?;
            Ok::<_, ForwardingError>(())
        }) {
            Ok(true) => {
                let handler = self.0.clone();
                let record = record.clone();
                self.after_locks(async move {
                    handler.refresh_authority_catalog(&record);
                    handler.drain_mark_routes(&record, routes).await;
                });
                true
            }
            Ok(false) => false,
            Err(err) => {
                warn!(module_id = record.module_id(), spawn = record.spawn_number(), error = %err,
                    "failed to publish a first-party mark activation");
                false
            }
        }
    }

    fn lower(&self, record: &Arc<SpawnAuthorityRecord>) {
        let key = record.key();
        let origin_was_visible = record.launch_origin_is_visible();
        let Some(published) = record.lower(|change, approved| {
            self.0
                .forwarding
                .publish_approved_authority_change(
                    &key,
                    change.epoch,
                    change.alive,
                    Some(change.first_party),
                    Some(approved),
                )
                .map(|closed| (closed, change.alive))
        }) else {
            if origin_was_visible {
                self.origin_changed(record);
            }
            return;
        };
        #[cfg(any(test, target_os = "macos"))]
        self.0.refresh_setup_issuer();
        match published {
            Ok((closed, alive)) => {
                let handler = self.0.clone();
                let record = record.clone();
                self.after_locks(async move {
                    handler.after_spawn_authority_published(&record, closed, alive, false);
                });
            }
            Err(err) => {
                warn!(module_id = record.module_id(), spawn = record.spawn_number(), error = %err,
                    "failed to publish a first-party mark lowering");
            }
        }
    }

    fn origin_changed(&self, record: &Arc<SpawnAuthorityRecord>) {
        let handler = self.0.clone();
        let record = record.clone();
        self.after_locks(async move {
            handler.refresh_authority_catalog(&record);
        });
    }
}

impl ControlHandler {
    /// Attest a `route.open`'s opener. `None` when it claims an identity it
    /// cannot prove: a launch nonce that does not verify, a claim binding
    /// whose launch has ended, or any `consumer_identity` supplied alongside
    /// a binding. A claim-bound connection is attested by its binding
    /// alone; its principal is always `reserved:<the binding's module>`.
    pub(super) fn attest_route_open_consumer(
        &self,
        connection: ConnectionId,
        consumer_identity: Option<&ConsumerIdentity>,
    ) -> Option<ConsumerAttestation> {
        if let Some(binding) = self.claims.binding(connection) {
            let registration = &binding.registration;
            let claim = match &binding.purpose {
                ClaimPurpose::SelfConnection => CallerClaim::Own,
                ClaimPurpose::Helper => CallerClaim::Brokered,
                ClaimPurpose::Relay => CallerClaim::Relay,
                // A prefix child's connection never opens routes; any purpose
                // added later attests nothing until a rule for it exists.
                _ => return None,
            };
            if consumer_identity.is_some()
                || !binding.consumer_live(connection)
                || !registration.authority.alive()
            {
                return None;
            }
            return Some(ConsumerAttestation {
                principal: Principal::Reserved {
                    module_id: registration.module_id.clone(),
                },
                spawn: Some((registration.authority.clone(), claim)),
            });
        }
        let Some(consumer_identity) = consumer_identity else {
            return Some(ConsumerAttestation::direct());
        };
        // One step resolves the nonce's principal and its launch's record, so
        // a launch ending or a swap nonce withdrawn mid-open can never leave
        // a `reserved` principal with no record, no caller key and no epoch
        // fence. Only a nonce no launch was ever recorded for attests the
        // module with no record.
        let attested = self.supervisor.attest_spawned_consumer(
            &consumer_identity.module_id,
            &consumer_identity.launch_nonce,
        );
        #[cfg(test)]
        self.pause_after_nonce_attestation_for_test();
        let spawn = match attested {
            crate::supervise::NonceAttestation::Refused => return None,
            crate::supervise::NonceAttestation::Unrecorded => None,
            crate::supervise::NonceAttestation::Spawn(record) => {
                Some((record, CallerClaim::Legacy))
            }
        };
        Some(ConsumerAttestation {
            principal: Principal::Reserved {
                module_id: consumer_identity.module_id.clone(),
            },
            spawn,
        })
    }

    /// The registration whose manifest the caller-side `route.open` checks
    /// read: the opening spawn's own registration (a warming candidate's or a
    /// draining incumbent's included) when the opener has a spawn record, and
    /// the module's active registration otherwise.
    pub(super) fn caller_registration(
        &self,
        attested: &ConsumerAttestation,
        admission_registry: &crate::registry::RouteAdmissionSnapshot,
    ) -> Option<Arc<crate::registry::RouteRegistration>> {
        let Principal::Reserved { module_id } = &attested.principal else {
            return None;
        };
        if let Some((record, _)) = &attested.spawn {
            let own = self
                .forwarding
                .connection_for_spawn(&record.key())
                .ok()
                .flatten()
                .and_then(|connection| {
                    self.registry
                        .route_registration_by_connection(connection)
                        .ok()
                })
                .flatten();
            if own.is_some() {
                return own;
            }
        }
        admission_registry
            .iter()
            .find(|registration| registration.module_id == *module_id)
            .cloned()
    }

    /// Start a spawn authority change: bump the spawn's epoch, publish it and
    /// close every route that recorded the spawn at an older epoch, as caller
    /// or target. The record's state is taken first, then the forwarding
    /// table. Exit intent affects only the log; the existing wire reason is
    /// determined by whether the spawn's authority is still live.
    pub(super) fn change_spawn_authority(&self, record: &SpawnAuthorityRecord, planned_exit: bool) {
        let key = record.key();
        let published = record.change_authority(|change| {
            self.forwarding
                .publish_authority_change(&key, change.epoch, change.alive, change.first_party)
                .map(|closed| (closed, change.alive))
        });
        self.finish_spawn_authority_change(record, published, planned_exit);
    }

    pub(super) fn approve_spawn_declarations(
        &self,
        record: &SpawnAuthorityRecord,
        entries: &subc_protocol::provider_declarations::ProviderDeclarations,
    ) {
        let key = record.key();
        let published = record.approve_declarations(entries, |epoch, alive, approved| {
            self.forwarding
                .publish_approved_authority_change(&key, epoch, alive, None, Some(approved))
                .map(|closed| (closed, alive))
        });
        if let Some(published) = published {
            self.finish_spawn_authority_change(record, published, false);
        }
    }

    fn finish_spawn_authority_change(
        &self,
        record: &SpawnAuthorityRecord,
        published: Result<(Vec<crate::forwarding::AuthorityClosedRoute>, bool), ForwardingError>,
        planned_exit: bool,
    ) {
        let (closed, alive) = match published {
            Ok(published) => published,
            Err(err) => {
                warn!(module_id = record.module_id(), spawn = record.spawn_number(), error = %err,
                    "failed to publish a spawn authority change");
                return;
            }
        };
        // Authority and forwarding locks have been released. Separate watch
        // tasks send the notifications, so a slow client cannot hold up fencing.
        self.after_spawn_authority_published(record, closed, alive, planned_exit);
    }

    /// The work that follows a published authority change once every
    /// authority and forwarding lock is released: advance the catalog, then
    /// close each selected route with its recipient's reason. A live spawn's
    /// routes close with `authority_changed` where the opener declared it; a
    /// dead spawn's retain `crash` on the wire even for a planned exit.
    fn after_spawn_authority_published(
        &self,
        record: &SpawnAuthorityRecord,
        closed: Vec<AuthorityClosedRoute>,
        alive: bool,
        planned_exit: bool,
    ) {
        #[cfg(any(test, target_os = "macos"))]
        self.refresh_setup_issuer();
        self.refresh_authority_catalog(record);
        let reason = if alive {
            RouteCloseReason::AuthorityChanged
        } else {
            RouteCloseReason::Crash
        };
        for closed in &closed {
            if planned_exit {
                info!(spawn_module_id = record.module_id(), spawn = record.spawn_number(),
                    target_module_id = %closed.route.module_id, exit_kind = "planned",
                    client_connection_id = closed.client.connection_id.get(),
                    route_channel = closed.client.channel,
                    "closing route because a spawn is stopping");
            } else {
                warn!(spawn_module_id = record.module_id(), spawn = record.spawn_number(),
                    target_module_id = %closed.route.module_id, exit_kind = (!alive).then_some("unplanned"),
                    client_connection_id = closed.client.connection_id.get(),
                    route_channel = closed.client.channel,
                    "closing route because a spawn's authority changed");
            }
        }
        self.finish_authority_route_closes(closed, reason, false, &BTreeMap::new());
    }

    fn refresh_authority_catalog(&self, record: &SpawnAuthorityRecord) {
        if let Err(err) = self.registry.catalog_authority_changed() {
            warn!(module_id = record.module_id(), spawn = record.spawn_number(), error = %err,
                "failed to advance the catalog after a spawn authority change");
        }
    }

    async fn drain_mark_routes(
        &self,
        record: &SpawnAuthorityRecord,
        routes: Vec<MarkDrainingRoute>,
    ) {
        if routes.is_empty() {
            return;
        }
        let mut pushes: BTreeMap<String, Vec<EndpointRoute>> = BTreeMap::new();
        let mut excluded = BTreeMap::<String, u32>::new();
        for draining in &routes {
            let module_id = &draining.route.module_id;
            pushes
                .entry(module_id.clone())
                .or_default()
                .push(draining.route.client_endpoint_route());
            *excluded.entry(module_id.clone()).or_default() += draining.excluded_subscriptions;
        }
        let reason = RouteCloseReason::AuthorityChanged;
        let budget = self
            .rescan
            .as_ref()
            .map_or(crate::supervise::DrainLimit::NotSet, |context| {
                context.supervisor.default_drain_limit()
            })
            .resolve(false);
        let deadline = tokio::time::Instant::now() + budget;
        for (module_id, routes) in pushes {
            send_route_control_pushes(
                &self.forwarding,
                routes,
                ClientControlPush::RouteClosing {
                    module_id,
                    channels: Vec::new(),
                    reason,
                },
            );
        }

        // The routes still carry replies and cancellations while new requests
        // are gated. Long-lived subscriptions do not hold up the reopen.
        let drained = loop {
            if routes
                .iter()
                .all(|route| route.route.flow.drain_in_flight() == 0)
            {
                break true;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break false;
            }
            tokio::time::sleep(remaining.min(Duration::from_millis(10))).await;
        };

        let closed = match self
            .forwarding
            .release_authority_routes(routes.into_iter().map(|route| route.route))
        {
            Ok(closed) => closed,
            Err(error) => {
                warn!(module_id = record.module_id(), spawn = record.spawn_number(), %error,
                    "failed to release the routes drained after first-party mark activation");
                return;
            }
        };
        let count = closed.len();
        let targets = closed
            .iter()
            .map(|closed| closed.route.module_id.clone())
            .collect::<std::collections::BTreeSet<_>>();
        self.finish_authority_route_closes(closed, reason, drained, &excluded);
        if count != 0 {
            info!(
                module_id = record.module_id(),
                spawn = record.spawn_number(),
                routes_closed = count,
                ?targets,
                "first-party mark activated; closed routes bound before it so they rebind marked"
            );
        }
    }

    fn finish_authority_route_closes(
        &self,
        closed: Vec<AuthorityClosedRoute>,
        reason: RouteCloseReason,
        drained: bool,
        excluded: &BTreeMap<String, u32>,
    ) {
        let mut pushes: BTreeMap<String, Vec<EndpointRoute>> = BTreeMap::new();
        let mut goodbyes = Vec::with_capacity(closed.len() * 2);
        for closed in closed {
            pushes
                .entry(closed.route.module_id.clone())
                .or_default()
                .push(closed.route.client_endpoint_route());
            goodbyes.push(closed.module);
            goodbyes.push(closed.client);
        }
        for (module_id, routes) in pushes {
            let excluded_subscriptions = excluded.get(&module_id).copied().unwrap_or_default();
            send_route_control_pushes(
                &self.forwarding,
                routes,
                ClientControlPush::RouteClosed {
                    module_id,
                    channels: Vec::new(),
                    reason,
                    drained,
                    abandoned: 0,
                    excluded_subscriptions,
                    terminal: Some(false),
                },
            );
        }
        self.emit_route_goodbyes(goodbyes);
    }
}
