//! Opens the routes from a session to its providers, several at a time.

use super::*;
use tokio::{sync::Semaphore, task::JoinSet};

/// Most provider routes that one relay connection opens at a time, for all its
/// sessions together. The service accepts eight pending opens per connection
/// and refuses further ones. The other four stay free for the routes that a
/// single tool call or prompt opens for itself.
const MAX_PROVIDER_OPENS: usize = 4;

/// A provider's id with its open route or the service's refusal.
type ProviderRoute = (String, std::result::Result<RouteHandle, RouteOpenRefused>);

pub(super) fn provider_open_slots() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(MAX_PROVIDER_OPENS))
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
    let mut failed = false;
    let mut opens = JoinSet::new();
    for (index, module_id) in module_ids.iter().cloned().enumerate() {
        // Waiting here and not in the task keeps the opens in order.
        let slot = Arc::clone(&subc.connection().provider_opens)
            .acquire_owned()
            .await;
        while let Some(finished) = opens.try_join_next() {
            let (index, outcome) = finished.expect("opening a provider route panicked");
            failed |= is_failure(&outcome);
            outcomes.insert(index, outcome);
        }
        if failed {
            break;
        }
        let subc = subc.clone();
        let identity = identity.clone();
        let consumer_capabilities = consumer_capabilities.clone();
        let session = Arc::clone(session);
        let scope = scope.clone();
        opens.spawn(async move {
            let _slot = slot;
            let outcome = open_provider_route(
                &subc,
                &module_id,
                &identity,
                consumer_capabilities,
                session,
                scope,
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
}
