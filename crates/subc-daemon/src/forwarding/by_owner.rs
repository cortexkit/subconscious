//! Maps of routes and slots, grouped by the connection or module endpoint that
//! owns them. Closing a connection and waiting for a module's drain concern one
//! owner, and must not look at the routes of all others under the forwarding
//! lock. An entry is in one place only, so there is no index that could be out
//! of step with it.

use std::{collections::HashMap, fmt, hash::Hash};

use super::{ClientRouteKey, ConnectionId, ModuleEndpointId, ModuleRouteKey};

pub(super) trait Owned: Copy + Eq + Hash {
    type Owner: Copy + Eq + Hash + fmt::Debug;

    fn owner(&self) -> Self::Owner;
}

impl Owned for ClientRouteKey {
    type Owner = ConnectionId;

    fn owner(&self) -> ConnectionId {
        self.connection_id
    }
}

/// A route of a client at one epoch.
impl Owned for (ClientRouteKey, u32) {
    type Owner = ConnectionId;

    fn owner(&self) -> ConnectionId {
        self.0.connection_id
    }
}

impl Owned for ModuleRouteKey {
    type Owner = ModuleEndpointId;

    fn owner(&self) -> ModuleEndpointId {
        self.endpoint
    }
}

/// A correlation number on a module's control channel.
impl Owned for (ModuleEndpointId, u64) {
    type Owner = ModuleEndpointId;

    fn owner(&self) -> ModuleEndpointId {
        self.0
    }
}

/// A `HashMap<K, V>` that finds all entries of one owner without looking at the
/// others. An owner without entries takes no space.
pub(super) struct ByOwner<K: Owned, V>(HashMap<K::Owner, HashMap<K, V>>);

impl<K: Owned, V> Default for ByOwner<K, V> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<K: Owned + fmt::Debug, V: fmt::Debug> fmt::Debug for ByOwner<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<K: Owned, V> ByOwner<K, V> {
    pub(super) fn get(&self, key: &K) -> Option<&V> {
        self.0.get(&key.owner())?.get(key)
    }

    pub(super) fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.0.get_mut(&key.owner())?.get_mut(key)
    }

    pub(super) fn contains_key(&self, key: &K) -> bool {
        self.get(key).is_some()
    }

    pub(super) fn insert(&mut self, key: K, value: V) -> Option<V> {
        self.0.entry(key.owner()).or_default().insert(key, value)
    }

    pub(super) fn remove(&mut self, key: &K) -> Option<V> {
        let owner = key.owner();
        let entries = self.0.get_mut(&owner)?;
        let removed = entries.remove(key);
        if entries.is_empty() {
            self.0.remove(&owner);
        }
        removed
    }

    pub(super) fn len(&self) -> usize {
        self.0.values().map(HashMap::len).sum()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        counted(self.0.values().flatten())
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = &K> {
        self.iter().map(|(key, _)| key)
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, value)| value)
    }

    /// The entries of `owner` alone.
    pub(super) fn of(&self, owner: K::Owner) -> impl Iterator<Item = (&K, &V)> {
        counted(self.0.get(&owner).into_iter().flatten())
    }

    pub(super) fn has_owner(&self, owner: K::Owner) -> bool {
        self.0.contains_key(&owner)
    }

    pub(super) fn remove_owner(&mut self, owner: K::Owner) {
        self.0.remove(&owner);
    }

    /// Keep those entries of `owner` that `keep` accepts.
    pub(super) fn retain_of(&mut self, owner: K::Owner, mut keep: impl FnMut(&K) -> bool) {
        if let Some(entries) = self.0.get_mut(&owner) {
            entries.retain(|key, _| keep(key));
            if entries.is_empty() {
                self.0.remove(&owner);
            }
        }
    }
}

#[cfg(not(test))]
fn counted<'a, K: 'a, V: 'a>(
    entries: impl Iterator<Item = (&'a K, &'a V)>,
) -> impl Iterator<Item = (&'a K, &'a V)> {
    entries
}

#[cfg(test)]
thread_local! {
    /// Entries that this thread looked at one after the other.
    static VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn counted<'a, K: 'a, V: 'a>(
    entries: impl Iterator<Item = (&'a K, &'a V)>,
) -> impl Iterator<Item = (&'a K, &'a V)> {
    entries.inspect(|_| VISITED.with(|visited| visited.set(visited.get() + 1)))
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::VISITED;
    use tokio::sync::mpsc;

    type Receiver = mpsc::Receiver<crate::router::OutboundFrame>;

    const CLIENT: ConnectionId = ConnectionId::new(200);
    const OTHER_CLIENT: ConnectionId = ConnectionId::new(201);

    fn sink() -> (FrameSink, Receiver) {
        let (sender, receiver) = mpsc::channel(256);
        (FrameSink::new(sender), receiver)
    }

    fn module(forwarding: &ForwardingTable, connection: u64, id: &str) -> ModuleEndpointId {
        let (sink, _receiver) = sink();
        forwarding
            .register_module_connection(
                ConnectionId::new(connection),
                id.to_owned(),
                2,
                Concurrency::ModuleManaged,
                sink,
            )
            .unwrap()
    }

    fn open(
        forwarding: &ForwardingTable,
        client: ConnectionId,
        sink: &FrameSink,
        id: &str,
    ) -> PendingRouteBindRelay {
        forwarding
            .begin_route_bind_relay_for_test(client, sink.clone(), 1, id)
            .unwrap()
    }

    fn accept(forwarding: &ForwardingTable, pending: &PendingRouteBindRelay) {
        let settled = forwarding
            .complete_pending_relay(
                pending.endpoint.connection_id,
                pending.corr,
                RouteBindRelayOutcome::Accepted,
            )
            .unwrap();
        assert!(settled.settled && settled.abandoned.is_none());
    }

    /// The next open of each side starts at these channels, as after a full
    /// round through all numbers.
    fn come_round(forwarding: &ForwardingTable, route: &PendingRouteBindRelay) {
        let mut inner = forwarding.write_inner().unwrap();
        inner
            .next_client_channel
            .insert(CLIENT, route.client_channel);
        inner
            .next_module_channel
            .insert(route.endpoint, route.module_channel);
    }

    fn client_state(forwarding: &ForwardingTable, channel: u16, epoch: u32) -> DataRouteState {
        match forwarding.lookup_data_route(CLIENT, channel, epoch) {
            Ok(DataRoute::Client(state)) => state,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_closing_connection_and_a_drain_look_only_at_their_own_routes() {
        let forwarding = ForwardingTable::default();
        module(&forwarding, 1, "busy");
        let draining = module(&forwarding, 2, "draining");
        let mut receivers = Vec::new();
        for client in 10..13 {
            let (sink, receiver) = sink();
            for _ in 0..50 {
                accept(
                    &forwarding,
                    &open(&forwarding, ConnectionId::new(client), &sink, "busy"),
                );
            }
            receivers.push(receiver);
        }
        let (sink, _receiver) = sink();
        accept(&forwarding, &open(&forwarding, CLIENT, &sink, "draining"));
        let _waits = open(&forwarding, OTHER_CLIENT, &sink, "busy");
        let visited = |what: &dyn Fn()| {
            VISITED.with(|visited| visited.set(0));
            what();
            VISITED.with(std::cell::Cell::get)
        };

        let poll = visited(&|| {
            assert_eq!(forwarding.endpoint_in_flight_count(draining).unwrap(), 0);
        });
        assert_eq!(poll, 1, "one poll of a drain");
        let without_routes = visited(&|| {
            let released = forwarding.cleanup_connection(ConnectionId::new(999));
            assert!(released.unwrap().is_empty());
        });
        assert_eq!(without_routes, 0, "a client that opened nothing");
        let with_routes = visited(&|| {
            let released = forwarding.cleanup_connection(ConnectionId::new(10));
            assert_eq!(released.unwrap().len(), 50);
        });
        assert_eq!(with_routes, 50);
        assert_eq!(forwarding.active_binding_count().unwrap(), 101);
        assert_eq!(forwarding.reserved_route_count().unwrap(), (1, 1));
    }

    /// The old route's close can arrive when its channel number already names a
    /// new route. It must not reach that one, at any stage of its opening.
    #[test]
    fn a_late_close_misses_the_route_that_has_its_channel_number_now() {
        let forwarding = ForwardingTable::default();
        let endpoint = module(&forwarding, 1, "m");
        let (sink, _receiver) = sink();
        let old = open(&forwarding, CLIENT, &sink, "m");
        accept(&forwarding, &old);

        // While the old route is there, a full round skips its number.
        come_round(&forwarding, &old);
        let beside = open(&forwarding, CLIENT, &sink, "m");
        accept(&forwarding, &beside);
        assert_ne!(beside.client_channel, old.client_channel);
        assert_ne!(beside.module_channel, old.module_channel);

        let status = |route: &PendingRouteBindRelay, text: &str| {
            forwarding
                .cache_status(
                    endpoint,
                    route.module_channel,
                    route.module_epoch,
                    text.to_owned(),
                )
                .unwrap()
        };
        assert!(status(&old, "old"));
        assert!(matches!(
            forwarding
                .release_client_route(CLIENT, old.client_channel, old.client_epoch)
                .unwrap(),
            RouteRelease::Removed(_)
        ));
        come_round(&forwarding, &old);
        let new = open(&forwarding, CLIENT, &sink, "m");
        assert_eq!(
            (new.client_channel, new.client_epoch),
            (old.client_channel, old.client_epoch + 1)
        );
        assert_eq!(
            (new.module_channel, new.module_epoch),
            (old.module_channel, old.module_epoch + 1)
        );

        let late_close = || {
            [
                forwarding.release_client_route(CLIENT, old.client_channel, old.client_epoch),
                forwarding.release_module_route(
                    endpoint.connection_id,
                    old.module_channel,
                    old.module_epoch,
                ),
            ]
            .map(Result::unwrap)
        };
        assert!(matches!(
            late_close(),
            [RouteRelease::Absent, RouteRelease::Absent]
        ));
        assert!(!status(&old, "late"));
        let at = |epoch| client_state(&forwarding, new.client_channel, epoch);
        assert!(matches!(
            at(old.client_epoch),
            DataRouteState::EpochMismatch
        ));
        assert!(matches!(at(new.client_epoch), DataRouteState::Reserved));

        accept(&forwarding, &new);
        assert!(matches!(
            late_close(),
            [RouteRelease::Stale, RouteRelease::Stale]
        ));
        assert!(matches!(
            at(old.client_epoch),
            DataRouteState::EpochMismatch
        ));
        assert!(matches!(at(new.client_epoch), DataRouteState::Bound(_)));
        match forwarding
            .route_poll_snapshot(CLIENT, new.client_channel, new.client_epoch)
            .unwrap()
        {
            RoutePollSnapshot::Bound { status, .. } => assert_eq!(status, None),
            RoutePollSnapshot::Absent => panic!("the new route is gone"),
        }

        let mut released: Vec<_> = forwarding
            .cleanup_connection(CLIENT)
            .unwrap()
            .into_iter()
            .map(|target| (target.channel, target.epoch))
            .collect();
        released.sort_unstable();
        let mut expected = vec![
            (new.module_channel, new.module_epoch),
            (beside.module_channel, beside.module_epoch),
        ];
        expected.sort_unstable();
        assert_eq!(released, expected);
        let inner = forwarding.read_inner().unwrap();
        assert!(!inner.client_to_module.has_owner(CLIENT));
        assert!(!inner.module_to_client.has_owner(endpoint));
        assert!(!inner.client_slot_epochs.has_owner(CLIENT));
        assert!(!inner.last_published_epoch.has_owner(CLIENT));
        assert!(!inner.status.has_owner(CLIENT));
        // The module is still connected, and must not see an epoch twice.
        let slot = ModuleRouteKey {
            endpoint,
            channel: new.module_channel,
        };
        assert_eq!(inner.module_slot_epochs.get(&slot), Some(&new.module_epoch));
    }

    /// A client goes while its channel number, used before, is being bound
    /// again. Only its own binding is given up.
    #[test]
    fn a_client_that_goes_during_a_reused_binding_takes_only_its_own_along() {
        let forwarding = ForwardingTable::default();
        let endpoint = module(&forwarding, 1, "m");
        let (sink, _receiver) = sink();
        let old = open(&forwarding, CLIENT, &sink, "m");
        accept(&forwarding, &old);
        forwarding
            .release_client_route(CLIENT, old.client_channel, old.client_epoch)
            .unwrap();
        come_round(&forwarding, &old);
        let reused = open(&forwarding, CLIENT, &sink, "m");
        let queued = open(&forwarding, CLIENT, &sink, "m");
        let other = open(&forwarding, OTHER_CLIENT, &sink, "m");
        assert_eq!(reused.client_channel, old.client_channel);
        let mark = |route: &PendingRouteBindRelay| {
            forwarding
                .mark_route_bind_relay_enqueued(endpoint, route.corr)
                .unwrap()
        };
        assert_eq!(mark(&queued), RouteBindRelayMark::Marked);

        // The module gets the GOODBYE only for the bind that it was sent.
        let released = forwarding.cleanup_connection(CLIENT).unwrap();
        let released: Vec<_> = released
            .iter()
            .map(|target| (target.channel, target.epoch))
            .collect();
        assert_eq!(released, [(queued.module_channel, queued.module_epoch)]);
        assert_eq!(mark(&reused), RouteBindRelayMark::ReleasedWithoutReply);
        assert_eq!(forwarding.reserved_route_count().unwrap(), (1, 1));
        accept(&forwarding, &other);
        assert_eq!(forwarding.active_binding_count().unwrap(), 1);
    }
}
