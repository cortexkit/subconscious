use super::*;

impl ForwardingTable {
    /// Publish a spawn's new authority epoch and release every live route
    /// whose recorded caller or target is that spawn at an older epoch, in one
    /// critical section.
    ///
    /// The caller holds the spawn's authority record state (record, then this
    /// table, always; see `SpawnAuthorityRecord::change_authority`). A bind
    /// that commits before this is selected here like any other route; one
    /// that commits after it sees the new epoch and is refused as stale.
    ///
    /// Unlike [`Self::publish_scope_changes`], every client route is scanned,
    /// scoped or not. Once a spawn is dead (`alive` false), its own mark and
    /// approved set are dropped and its epoch stays as a tombstone, so a bind
    /// still naming it is refused as stale. Another spawn of the same module
    /// is never touched: a blue/green swap candidate takes a higher spawn
    /// number than the incumbent that keeps serving beside it, so spawn order
    /// says nothing about which of them is still alive. `first_party` is the
    /// spawn's mark after the change; a lowering withdraws it here, in the
    /// same critical section as the epoch.
    pub(crate) fn publish_authority_change(
        &self,
        key: &SpawnKey,
        epoch: u64,
        alive: bool,
        first_party: bool,
    ) -> Result<Vec<AuthorityClosedRoute>, ForwardingError> {
        self.publish_approved_authority_change(key, epoch, alive, Some(first_party), None)
    }

    /// Publish changed mark or approval facts with the new epoch. `None`
    /// leaves that fact unchanged; a dead spawn always loses its mark.
    pub(crate) fn publish_approved_authority_change(
        &self,
        key: &SpawnKey,
        epoch: u64,
        alive: bool,
        first_party: Option<bool>,
        approved: Option<&ApprovedDeclarations>,
    ) -> Result<Vec<AuthorityClosedRoute>, ForwardingError> {
        let mut inner = self.write_inner()?;
        if !alive {
            inner.spawn_approved.remove(key);
            inner.dead_spawns.insert(key.clone());
            prune_dead_spawn_tombstones_locked(&mut inner, key);
        } else if let Some(approved) = approved {
            inner.spawn_approved.insert(key.clone(), approved.clone());
        }
        // A record's epoch only rises; taking the larger keeps a published
        // epoch from ever moving backwards, whatever order publications land.
        let published = inner.spawn_epochs.entry(key.clone()).or_insert(epoch);
        *published = (*published).max(epoch);
        if !alive || first_party == Some(false) {
            inner.spawn_marks.remove(key);
        } else if first_party == Some(true) {
            inner.spawn_marks.insert(key.clone());
        }
        let older = |pair: &Option<AuthorityPair>| {
            pair.as_ref()
                .is_some_and(|pair| pair.key == *key && pair.epoch < epoch)
        };
        let selected = select_authority_routes_locked(&inner, |route| {
            older(&route.caller_authority) || older(&route.target_authority)
        });
        Ok(self.release_authority_routes_locked(&mut inner, selected))
    }

    /// Publish the mark before gating new requests on the own routes that
    /// need to rebind for their declaration. Both steps are atomic with bind
    /// settlement. The caller holds the spawn's record state; the epoch is
    /// unchanged.
    pub(crate) fn publish_spawn_mark(
        &self,
        key: &SpawnKey,
        approved: &ApprovedDeclarations,
    ) -> Result<Vec<MarkDrainingRoute>, ForwardingError> {
        let mut inner = self.write_inner()?;
        inner.spawn_approved.insert(key.clone(), approved.clone());
        inner.spawn_marks.insert(key.clone());
        Ok(select_authority_routes_locked(&inner, |route| {
            route.unmarked_own_caller
                && route
                    .caller_authority
                    .as_ref()
                    .is_some_and(|caller| caller.key == *key)
                && approved.entries.contains_key(&route.module_id)
        })
        .into_iter()
        .map(|route| MarkDrainingRoute {
            excluded_subscriptions: route.flow.begin_authority_drain(),
            route,
        })
        .collect())
    }

    pub(crate) fn release_authority_routes(
        &self,
        routes: impl IntoIterator<Item = Arc<RouteBinding>>,
    ) -> Result<Vec<AuthorityClosedRoute>, ForwardingError> {
        let mut inner = self.write_inner()?;
        Ok(self.release_authority_routes_locked(&mut inner, routes))
    }

    fn release_authority_routes_locked(
        &self,
        inner: &mut ForwardingInner,
        routes: impl IntoIterator<Item = Arc<RouteBinding>>,
    ) -> Vec<AuthorityClosedRoute> {
        routes
            .into_iter()
            .filter_map(|route| {
                let key = ClientRouteKey {
                    connection_id: route.client_connection_id,
                    channel: route.client_channel,
                };
                let release = release_client_route_locked(inner, key, route.client_epoch);
                self.record_route_release(&release);
                match release {
                    RouteRelease::Removed(module) => Some(AuthorityClosedRoute {
                        client: route.client_goodbye_target(),
                        module,
                        route,
                    }),
                    _ => None,
                }
            })
            .collect()
    }

    /// The epoch published for a spawn, for tests of the commit re-check.
    #[cfg(all(test, unix, feature = "test-support"))]
    pub(crate) fn published_spawn_epoch(&self, key: &SpawnKey) -> u64 {
        published_epoch_locked(&self.read_inner().unwrap(), key)
    }
}

/// What serves `module`'s endpoint: a prefix child, a supervised spawn's own
/// registration at its published epoch, or an unsupervised registration.
pub(super) fn target_authority_locked(
    inner: &ForwardingInner,
    module: &ModuleConnection,
) -> TargetAuthority {
    if module.verified_prefix_owner.is_some() {
        return TargetAuthority::Prefix;
    }
    match inner
        .target_authority_by_connection
        .get(&module.endpoint.connection_id)
    {
        Some(target) => {
            let key = target.record.key();
            let approved_digest = inner
                .spawn_approved
                .get(&key)
                .map(|approved| approved.digest.clone())
                .unwrap_or_else(|| ApprovedDeclarations::none_approved().digest);
            let effective_digest = target.effective.as_ref().map(|effective| match effective {
                EffectiveDeclarationsDigest::Approved => approved_digest.clone(),
                EffectiveDeclarationsDigest::Requested(digest) => digest.clone(),
            });
            TargetAuthority::Spawn {
                incarnation: target.record.incarnation().to_owned(),
                pair: AuthorityPair {
                    epoch: published_epoch_locked(inner, &key),
                    key: key.clone(),
                },
                approved_digest,
                effective_digest,
                first_party: inner.spawn_marks.contains(&key),
            }
        }
        None => TargetAuthority::Unsupervised,
    }
}

fn published_epoch_locked(inner: &ForwardingInner, key: &SpawnKey) -> u64 {
    inner
        .spawn_epochs
        .get(key)
        .copied()
        .unwrap_or(crate::spawn_authority::INITIAL_AUTHORITY_EPOCH)
}

/// Drop the epoch tombstones of `newest`'s module's earlier dead spawns that
/// no pending bind names any more. A tombstone a pending bind still names is
/// kept, so that bind is refused as stale at commit rather than compared with
/// the initial epoch an absent entry reads as. Live spawns are never in
/// `dead_spawns`, so their entries are never touched here.
fn prune_dead_spawn_tombstones_locked(inner: &mut ForwardingInner, newest: &SpawnKey) {
    let named = inner
        .pending_relays
        .values()
        .flat_map(|pending| {
            [
                pending.caller_authority.as_ref(),
                pending.target_authority.pair(),
            ]
        })
        .flatten()
        .map(|pair| pair.key.clone())
        .collect::<HashSet<_>>();
    let expired = inner
        .dead_spawns
        .iter()
        .filter(|dead| {
            dead.module_id == newest.module_id && *dead != newest && !named.contains(*dead)
        })
        .cloned()
        .collect::<Vec<_>>();
    for dead in expired {
        inner.dead_spawns.remove(&dead);
        inner.spawn_epochs.remove(&dead);
    }
}

pub(super) fn authority_stale_locked(
    inner: &ForwardingInner,
    pair: Option<&AuthorityPair>,
) -> bool {
    pair.is_some_and(|pair| published_epoch_locked(inner, &pair.key) > pair.epoch)
}

pub(super) fn bind_predates_caller_mark(
    inner: &ForwardingInner,
    pending: &PendingRouteBindRelayEntry,
) -> bool {
    if !pending.unmarked_own_caller {
        return false;
    }
    let Some(caller) = &pending.caller_authority else {
        return false;
    };
    inner.spawn_marks.contains(&caller.key)
        && inner
            .spawn_approved
            .get(&caller.key)
            .is_some_and(|approved| {
                inner
                    .module_id_by_endpoint
                    .get(&pending.reservation.module_key.endpoint)
                    .is_some_and(|target| approved.entries.contains_key(target))
            })
}

fn select_authority_routes_locked(
    inner: &ForwardingInner,
    select: impl Fn(&RouteBinding) -> bool,
) -> Vec<Arc<RouteBinding>> {
    inner
        .client_to_module
        .values()
        .filter(|route| select(route))
        .cloned()
        .collect()
}

pub(super) fn spawn_connection_dead(inner: &ForwardingInner, connection: ConnectionId) -> bool {
    inner
        .spawn_connections
        .get(&connection)
        .is_some_and(|spawn| spawn.upgrade().is_none_or(|spawn| !spawn.launch_ready()))
}
