//! Opens the routes from a session to its providers, several at a time.

use super::*;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
};

/// Most provider routes that one relay connection opens at a time, for all its
/// sessions together. The service accepts eight pending opens per connection
/// and refuses further ones. The other four stay free for the routes that a
/// single tool call or prompt opens for itself.
const MAX_PROVIDER_OPENS: usize = 4;

/// Longest wait for one of these places. The service answers an open after 12
/// seconds at the latest, unless it is configured otherwise, so this passes only
/// if many slow modules are waited for or the service lost an open.
const PROVIDER_SLOT_WAIT: Duration = Duration::from_secs(30);

/// A provider's id with its open route or the service's refusal.
type ProviderRoute = (String, std::result::Result<RouteHandle, RouteOpenRefused>);

pub(super) fn provider_open_slots() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(MAX_PROVIDER_OPENS))
}

/// A place among the provider opens of one connection, and that connection. The
/// open goes out there: another connection has places of its own.
pub(super) struct ProviderSlot {
    pub(super) connection: Arc<SubcConnection>,
    pub(super) permit: OwnedSemaphorePermit,
}

/// What a route.open keeps until the service has answered it. The gateway may
/// have stopped waiting by then, but the service still counts it as pending.
#[derive(Clone)]
pub(super) struct RouteOpening {
    /// The session that the route is for.
    pub(super) session: Arc<RelaySession>,
    /// The place it occupies among the provider opens, if it is one.
    pub(super) _permit: Option<Arc<OwnedSemaphorePermit>>,
}

impl SubcClient {
    /// Sends route.open on the live connection. Returns the answer with the
    /// token of the connection that carried it: the route it opens exists
    /// only on that connection.
    /// `frame` makes the request for the connection that carries it, because
    /// how the gateway proves who it is depends on the connection. With a
    /// `slot`, the request goes out on the slot's connection.
    pub(super) async fn request_route_open(
        &self,
        frame: impl FnOnce(DaemonLink) -> Result<SubcFrame>,
        wait: Duration,
        session: Arc<RelaySession>,
        slot: Option<ProviderSlot>,
    ) -> Result<(SubcFrame, u64)> {
        let (connection, permit) = match slot {
            Some(slot) => (slot.connection, Some(Arc::new(slot.permit))),
            None => (self.live_connection().await?, None),
        };
        let frame = frame(connection.link)?;
        let opening = RouteOpening {
            session,
            _permit: permit,
        };
        let response = await_terminal(&connection, frame, wait, Some(opening)).await?;
        Ok((response, connection.connection_token))
    }
}

async fn provider_slot(subc: &SubcClient) -> Result<ProviderSlot> {
    let deadline = time::Instant::now() + PROVIDER_SLOT_WAIT;
    loop {
        let connection = subc.live_connection().await?;
        let slots = Arc::clone(&connection.provider_opens);
        match time::timeout_at(deadline, slots.acquire_owned()).await {
            // The end of a connection frees its places, but there is nothing to
            // open on it any more.
            Ok(_) if connection.is_closed() => {}
            Ok(permit) => {
                return Ok(ProviderSlot {
                    connection,
                    permit: permit?,
                })
            }
            Err(_elapsed) => {
                return Err(Box::new(RelayNotSent::Transient(format!(
                    "other modules took more than {PROVIDER_SLOT_WAIT:?} to connect"
                ))))
            }
        }
    }
}

/// Opens a route to each of `module_ids` and returns the outcomes in the same
/// order. A refusal concerns one provider only. Any other failure is likely to
/// meet the others as well: it ends the whole attempt, no further route is
/// opened, and the ones already opened are closed again.
pub(super) async fn open_provider_routes(
    subc: &SubcClient,
    module_ids: Vec<String>,
    identity: &BindIdentity,
    consumer_capabilities: Option<Vec<String>>,
    session: &Arc<RelaySession>,
    scope: Option<ScopeSelector>,
) -> Result<Vec<ProviderRoute>> {
    let mut outcomes = BTreeMap::new();
    let mut opens = JoinSet::new();
    for (index, module_id) in module_ids.iter().cloned().enumerate() {
        // Waiting here and not in the task keeps the opens in order.
        let mut slot = std::pin::pin!(provider_slot(subc));
        let slot = loop {
            tokio::select! {
                biased;
                Some(finished) = opens.join_next() => {
                    let (index, outcome) = finished.expect("opening a provider route panicked");
                    let failed = is_failure(&outcome);
                    outcomes.insert(index, outcome);
                    if failed {
                        break None;
                    }
                }
                slot = &mut slot => break Some(slot),
            }
        };
        let slot = match slot {
            Some(Ok(slot)) => slot,
            Some(Err(error)) => {
                outcomes.insert(index, Err(error));
                break;
            }
            None => break,
        };
        let subc = subc.clone();
        let identity = identity.clone();
        let consumer_capabilities = consumer_capabilities.clone();
        let session = Arc::clone(session);
        let scope = scope.clone();
        opens.spawn(async move {
            let target = RouteTarget::ToolProvider {
                module_id: module_id.clone(),
            };
            let outcome = open_scoped_route(
                &subc,
                target,
                &module_id,
                &identity,
                consumer_capabilities,
                session,
                scope,
                Some(slot),
            )
            .await;
            (index, outcome)
        });
    }
    // Also after a failure: a route that opens meanwhile has to be closed.
    while let Some(finished) = opens.join_next().await {
        let (index, outcome) = finished.expect("opening a provider route panicked");
        outcomes.insert(index, outcome);
    }

    let mut results = Vec::new();
    let mut failure: Option<BoxError> = None;
    for (index, outcome) in outcomes {
        let result = match outcome {
            Ok(route) => Ok(route),
            Err(error) => match error.downcast::<RouteOpenRefused>() {
                Ok(refused) => Err(*refused),
                Err(error) => {
                    failure = failure.or(Some(error));
                    continue;
                }
            },
        };
        results.push((module_ids[index].clone(), result));
    }
    let Some(error) = failure else {
        return Ok(results);
    };
    let opened = results
        .into_iter()
        .filter_map(|(_, result)| result.ok())
        .collect::<Vec<_>>();
    let relay = subc.relay();
    for route in &opened {
        relay.drop_route(*route).await;
    }
    let _ = send_route_goodbyes(subc, opened).await;
    Err(error)
}

fn is_failure(outcome: &Result<RouteHandle>) -> bool {
    matches!(outcome, Err(error) if !error.is::<RouteOpenRefused>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use tokio::io::DuplexStream;

    #[derive(Default)]
    struct Seen {
        most_pending: usize,
        opened: Vec<u16>,
        refused: usize,
        goodbyes: Vec<u16>,
    }

    /// Plays the service. It answers an open only once no further one arrives,
    /// so it sees how many the gateway has pending at most.
    async fn serve(mut service: DuplexStream, seen: Arc<StdMutex<Seen>>) {
        let mut pending = std::collections::VecDeque::new();
        loop {
            let quiet = Duration::from_millis(20);
            match time::timeout(quiet, read_frame(&mut service)).await {
                Ok(Ok(Some(frame))) if frame.header.ty == FrameType::Goodbye => {
                    seen.lock().unwrap().goodbyes.push(frame.header.channel);
                }
                Ok(Ok(Some(frame))) => {
                    pending.push_back(frame);
                    let mut seen = seen.lock().unwrap();
                    seen.most_pending = seen.most_pending.max(pending.len());
                }
                Ok(_) => return,
                Err(_quiet) => {
                    let Some(frame) = pending.pop_front() else {
                        continue;
                    };
                    let answer = answer(&frame, &mut seen.lock().unwrap());
                    write_frame(&mut service, &answer).await.unwrap();
                }
            }
        }
    }

    fn answer(open: &SubcFrame, seen: &mut Seen) -> SubcFrame {
        let request: serde_json::Value = serde_json::from_slice(&open.body).unwrap();
        let module_id = request["target"]["module_id"].as_str().unwrap();
        let (ty, body) = match module_id {
            "refused" => {
                seen.refused += 1;
                let refusal = ErrorBody {
                    code: "principal_denied".to_owned(),
                    message: "no".to_owned(),
                    detail: None,
                };
                (FrameType::Error, serde_json::to_vec(&refusal).unwrap())
            }
            "broken" => (FrameType::Error, b"not json".to_vec()),
            _ => {
                let route_channel = 10 + u16::try_from(seen.opened.len()).unwrap();
                seen.opened.push(route_channel);
                let opened = ClientControlResponse::RouteOpen {
                    request_window: None,
                    watch_window: None,
                    route_channel,
                    route_epoch: 1,
                };
                (FrameType::Response, serde_json::to_vec(&opened).unwrap())
            }
        };
        build_frame(ty, control_flags(), 0, 0, open.header.corr, body).unwrap()
    }

    async fn open(subc: &SubcClient, module_ids: &[&str]) -> Result<Vec<ProviderRoute>> {
        open_provider_routes(
            subc,
            module_ids.iter().map(|id| (*id).to_owned()).collect(),
            &BindIdentity::new(DEFAULT_HARNESS.to_owned(), "session".to_owned()),
            None,
            &Arc::new(RelaySession::new("session".to_owned())),
            None,
        )
        .await
    }

    #[tokio::test(start_paused = true)]
    async fn sessions_of_a_connection_open_four_providers_at_a_time_together() {
        let (subc, service) = test_support::connect();
        let seen = Arc::new(StdMutex::new(Seen::default()));
        let service = tokio::spawn(serve(service, Arc::clone(&seen)));

        let first = ["a", "b", "refused", "c", "d", "e"];
        let second = ["f", "g", "h", "i"];
        let (first_routes, second_routes) = tokio::join!(open(&subc, &first), open(&subc, &second));

        for (module_ids, routes) in [
            (&first[..], first_routes.unwrap()),
            (&second[..], second_routes.unwrap()),
        ] {
            let order = routes.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>();
            assert_eq!(order, module_ids);
            for (module_id, route) in &routes {
                assert_eq!(route.is_err(), module_id == "refused", "{module_id}");
            }
        }
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.most_pending, MAX_PROVIDER_OPENS);
            assert_eq!((seen.opened.len(), seen.refused), (9, 1));
            assert!(seen.goodbyes.is_empty());
        }
        service.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_stops_further_opens_and_closes_the_opened_routes() {
        let (subc, service) = test_support::connect();
        let seen = Arc::new(StdMutex::new(Seen::default()));
        let service = tokio::spawn(serve(service, Arc::clone(&seen)));

        let module_ids = ["a", "broken", "b", "c", "d", "e", "f", "g", "h", "i"];
        assert!(open(&subc, &module_ids).await.is_err());
        time::sleep(Duration::from_secs(1)).await;

        {
            let mut seen = seen.lock().unwrap();
            assert!(seen.opened.len() < module_ids.len() - 1);
            seen.goodbyes.sort_unstable();
            assert_eq!(seen.goodbyes, seen.opened);
        }
        assert!(subc.relay().routes.lock().await.is_empty());
        service.abort();
    }

    /// Reads the next frame that isn't a Ping, which it answers.
    async fn next_frame(service: &mut DuplexStream) -> SubcFrame {
        loop {
            let frame = read_frame(service).await.unwrap().unwrap();
            if frame.header.ty != FrameType::Ping {
                return frame;
            }
            let corr = frame.header.corr;
            let pong = build_frame(FrameType::Pong, control_flags(), 0, 0, corr, Vec::new());
            write_frame(service, &pong.unwrap()).await.unwrap();
        }
    }

    /// The gateway gives an open up after ten seconds. The service goes on with
    /// it, and it takes one of the service's places until then.
    #[tokio::test(start_paused = true)]
    async fn an_open_keeps_its_place_until_the_service_has_answered_it() {
        let (subc, mut service) = test_support::connect();
        let seen = Arc::new(StdMutex::new(Seen::default()));
        let slow = tokio::spawn({
            let subc = subc.clone();
            async move { open(&subc, &["a", "b", "c", "d", "e"]).await }
        });
        let mut pending = Vec::new();
        for _ in 0..MAX_PROVIDER_OPENS {
            pending.push(next_frame(&mut service).await);
        }
        let next = tokio::spawn({
            let subc = subc.clone();
            async move { open(&subc, &["f"]).await }
        });

        let extra = time::timeout(Duration::from_secs(11), next_frame(&mut service)).await;
        assert!(extra.is_err(), "a fifth open while four are pending");
        assert!(slow.is_finished(), "it gave up after ten seconds");
        assert!(!next.is_finished());
        assert!(!subc.connection().is_closed());

        let late = answer(&pending.remove(0), &mut seen.lock().unwrap());
        write_frame(&mut service, &late).await.unwrap();
        let mut seen_types = Vec::new();
        for _ in 0..2 {
            let frame = next_frame(&mut service).await;
            seen_types.push(frame.header.ty);
            if frame.header.ty == FrameType::Request {
                let opened = answer(&frame, &mut seen.lock().unwrap());
                write_frame(&mut service, &opened).await.unwrap();
            }
        }
        seen_types.sort_by_key(|ty| *ty == FrameType::Goodbye);
        assert_eq!(seen_types, [FrameType::Request, FrameType::Goodbye]);
        assert!(next.await.unwrap().is_ok());
        assert!(slow.await.unwrap().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn an_open_that_waited_for_a_place_goes_out_on_the_new_connection() {
        let (subc, mut old_service) = test_support::connect();
        let old = subc.connection();
        let waiting = |module_ids: &'static [&'static str]| {
            let subc = subc.clone();
            tokio::spawn(async move { open(&subc, module_ids).await })
        };
        let lost = waiting(&["a", "b", "c", "d"]);
        for _ in 0..MAX_PROVIDER_OPENS {
            next_frame(&mut old_service).await;
        }
        let first = waiting(&["e", "f", "g"]);
        let second = waiting(&["h", "i", "j"]);
        time::sleep(Duration::from_millis(1)).await;
        drop(old_service);
        time::sleep(Duration::from_millis(1)).await;
        assert!(old.is_closed());
        let lost = lost.await.unwrap().unwrap();
        assert!(lost.iter().all(|(_, route)| route.is_err()));

        let (gateway, service) = tokio_io::duplex(1 << 16);
        let seen = Arc::new(StdMutex::new(Seen::default()));
        let service = tokio::spawn(serve(service, Arc::clone(&seen)));
        let replacement = test_support::start_connection(gateway, subc.events.clone());
        subc.current.send_replace(replacement);
        for opened in [first, second] {
            let routes = opened.await.unwrap().unwrap();
            assert!(routes.iter().all(|(_, route)| route.is_ok()));
        }
        assert_eq!(seen.lock().unwrap().most_pending, MAX_PROVIDER_OPENS);
        service.abort();
    }
}
