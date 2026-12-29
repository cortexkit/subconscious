use super::{ConnectionId, ControlHandler};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use subc_os::local_peer::{loopback_peer_confined, Confinement};
use subc_protocol::{
    manifest::CapabilityDeclarations,
    peer::{PeerConfinement, PEER_CONFINED_CAPABILITY},
    Principal,
};
use tokio::sync::{oneshot, watch, Semaphore};

const BUDGET: Duration = Duration::from_secs(2);

#[derive(Clone, Default)]
pub(super) struct ConfinementChecks(Arc<Mutex<HashMap<ConnectionId, Arc<ConfinementCheck>>>>);

impl ConfinementChecks {
    pub(super) fn record(&self, connection: ConnectionId) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(connection)
            .or_default();
    }

    pub(super) fn forget(&self, connection: ConnectionId) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&connection);
    }

    fn get(&self, connection: ConnectionId) -> Option<Arc<ConfinementCheck>> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&connection)
            .cloned()
    }
}

#[derive(Default)]
struct ConfinementCheck(OnceLock<watch::Receiver<Option<Confinement>>>);

impl ConfinementCheck {
    async fn observe(
        &self,
        deadline: Instant,
        wait: bool,
        inspect: impl FnOnce() -> Confinement + Send + 'static,
    ) -> Confinement {
        let mut reply = self
            .0
            .get_or_init(|| {
                let (send, receive) = watch::channel(None);
                // Canceling the first route must not start another native lookup on
                // the next one. This task publishes the same result to both.
                tokio::spawn(async move {
                    send.send_replace(Some(inspect_until(deadline, inspect).await));
                });
                receive
            })
            .clone();
        if !wait {
            return reply.borrow().unwrap_or_default();
        }
        let answer = reply.wait_for(Option::is_some).await;
        match answer {
            Ok(answer) => answer.unwrap_or_default(),
            Err(_) => Confinement::Unknown,
        }
    }
}

async fn inspect_until(
    deadline: Instant,
    inspect: impl FnOnce() -> Confinement + Send + 'static,
) -> Confinement {
    // At most two calls can be stuck in the OS. They must not occupy workers
    // used by other routes (for example to check an app's signature).
    static SLOTS: Semaphore = Semaphore::const_new(2);
    let Ok(slot) = SLOTS.try_acquire() else {
        return Confinement::Unknown;
    };
    let (send, receive) = oneshot::channel();
    if std::thread::Builder::new()
        .name("subc-peer-confinement".into())
        .spawn(move || {
            let _slot = slot;
            if subc_os::protect_current_thread().is_ok() && Instant::now() < deadline {
                let result = inspect();
                if Instant::now() < deadline {
                    let _ = send.send(result);
                }
            }
        })
        .is_err()
    {
        return Confinement::Unknown;
    }
    tokio::time::timeout_at(deadline.into(), receive)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
}

impl ControlHandler {
    pub(super) async fn route_peer_confinement(
        &self,
        connection: ConnectionId,
        principal: &Principal,
        capabilities: Option<&CapabilityDeclarations>,
        relay_deadline: tokio::time::Instant,
    ) -> Option<PeerConfinement> {
        if *principal != Principal::Direct
            || !capabilities.is_some_and(|caps| {
                caps.provides
                    .iter()
                    .any(|cap| cap == PEER_CONFINED_CAPABILITY)
            })
        {
            return None;
        }
        let Some(check) = self.route_confinement.get(connection) else {
            return Some(PeerConfinement::Unknown);
        };
        let peer = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&connection)
            .cloned();
        let endpoints = self
            .caller_endpoints
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&connection)
            .copied();
        // Leave a short relay budget for the bind itself. The check still runs
        // once and keeps its result for a later route on this connection.
        let wait = relay_deadline > tokio::time::Instant::now() + BUDGET;
        let check = check
            .observe(Instant::now() + BUDGET, wait, move || {
                if let Some(peer) = peer {
                    return peer.confined();
                }
                endpoints.map_or(Confinement::Unknown, |(local, remote)| {
                    loopback_peer_confined(local, remote)
                })
            })
            .await;
        Some(match check {
            Confinement::Yes => PeerConfinement::Yes,
            Confinement::No => PeerConfinement::No,
            Confinement::Unknown => PeerConfinement::Unknown,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn peer_confined_times_out_once_without_holding_up_another_connection() {
        let first = ConfinementCheck::default();
        let second = ConfinementCheck::default();
        let (started, wait_for_start) = tokio::sync::oneshot::channel();
        let (release, block) = std::sync::mpsc::channel();
        let first_deadline = Instant::now() + BUDGET;
        let lookup = first.observe(first_deadline, true, move || {
            let _ = started.send(());
            let _ = block.recv();
            Confinement::Yes
        });
        let other_calls = async {
            wait_for_start.await.unwrap();
            let unaffected = second
                .observe(first_deadline, true, || Confinement::No)
                .await;
            assert_eq!(unaffected, Confinement::No);
        };
        let (answer, ()) = tokio::join!(lookup, other_calls);
        release.send(()).unwrap();
        assert_eq!(answer, Confinement::Unknown);
        assert_eq!(
            first
                .observe(Instant::now() + BUDGET, true, || panic!(
                    "a timed out lookup must not restart"
                ))
                .await,
            Confinement::Unknown
        );
    }

    #[tokio::test]
    async fn peer_confined_does_not_spend_a_short_relay_budget() {
        use std::{future::Future, task::Poll};

        let handler = ControlHandler::default();
        let connection = ConnectionId::new(1);
        handler.route_confinement.record(connection);
        let (send, receive) = watch::channel(None);
        handler
            .route_confinement
            .get(connection)
            .unwrap()
            .0
            .set(receive)
            .unwrap();
        let capabilities = CapabilityDeclarations {
            provides: vec![PEER_CONFINED_CAPABILITY.into()],
            requires: vec![],
            must_never_reach: vec![],
        };
        let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
        let mut lookup = std::pin::pin!(handler.route_peer_confinement(
            connection,
            &Principal::Direct,
            Some(&capabilities),
            deadline,
        ));
        std::future::poll_fn(|cx| {
            assert_eq!(
                lookup.as_mut().poll(cx),
                Poll::Ready(Some(PeerConfinement::Unknown))
            );
            Poll::Ready(())
        })
        .await;

        send.send_replace(Some(Confinement::No));
        assert_eq!(
            handler
                .route_peer_confinement(
                    connection,
                    &Principal::Direct,
                    Some(&capabilities),
                    deadline,
                )
                .await,
            Some(PeerConfinement::No)
        );
    }
}
