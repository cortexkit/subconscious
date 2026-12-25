//! When the hand-off tries again after it couldn't start, on a paused clock.

use std::{
    future::ready,
    sync::{Arc, Mutex},
    time::Duration,
};

use cortexkit_bus_naming::federation::HubName;
use tokio::{
    sync::{watch, Notify},
    task::JoinHandle,
    time::{sleep, Instant},
};

use super::{mover::wait_or_link, production::start_when_possible, Health};
use crate::{
    bootstrap::federation_account::SHARING_NOT_SET_UP,
    credentials::{refusal::KeyFailure, vault::VaultError},
    federation::leaf::area::InboxRoute,
};

const HUB_KEY: &str = "abababababababababababababababababababababababababababababababab";

fn refused() -> Result<(), KeyFailure> {
    Err(VaultError::RootKeyUnreachable {
        credential_id: "signing:bus-federation-account:1".into(),
    }
    .into())
}

fn unreachable() -> Result<(), KeyFailure> {
    Err("connect: connection refused".into())
}

fn route() -> InboxRoute {
    InboxRoute {
        hub: HubName::from_key_pin(HUB_KEY).unwrap(),
        purge_streams: Vec::new(),
    }
}

/// The start loop, with `answer` deciding each attempt, and the second each one ran at.
struct Starting {
    began: Instant,
    seconds: Arc<Mutex<Vec<u64>>>,
    route: watch::Sender<Option<InboxRoute>>,
    allowed: Arc<Notify>,
    health: Arc<Health>,
    task: JoinHandle<Option<()>>,
}

impl Starting {
    fn new(
        answer: impl Fn(usize, Option<InboxRoute>) -> Result<(), KeyFailure> + Send + Sync + 'static,
    ) -> Self {
        let began = Instant::now();
        let seconds = Arc::new(Mutex::new(Vec::new()));
        let (route, mut routes) = watch::channel(None);
        let allowed = Arc::new(Notify::new());
        let health = Arc::new(Health::default());
        let task = tokio::spawn({
            let (seconds, allowed, health) = (seconds.clone(), allowed.clone(), health.clone());
            async move {
                start_when_possible(&mut routes, &allowed, &health, |pinned| {
                    let mut seconds = seconds.lock().unwrap();
                    seconds.push(began.elapsed().as_secs());
                    ready(answer(seconds.len(), pinned))
                })
                .await
            }
        });
        Self {
            began,
            seconds,
            route,
            allowed,
            health,
            task,
        }
    }

    /// The attempts made by second `at`.
    async fn by(&self, at: u64) -> Vec<u64> {
        let until = Duration::from_secs(at) + Duration::from_millis(500);
        sleep(until.saturating_sub(self.began.elapsed())).await;
        self.seconds.lock().unwrap().clone()
    }

    fn waiting(&self) -> Option<String> {
        self.health
            .metrics()
            .get("fed.mover_waiting")
            .map(|text| text.as_str().unwrap().to_owned())
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_key_is_asked_for_less_often_up_to_every_ten_minutes() {
    let starting = Starting::new(|_, _| refused());
    assert_eq!(
        starting.by(1_900).await,
        [0, 5, 15, 35, 75, 155, 315, 635, 1_235, 1_835]
    );
    assert_eq!(starting.waiting().as_deref(), Some(SHARING_NOT_SET_UP));
}

#[tokio::test(start_paused = true)]
async fn any_other_failure_is_tried_again_every_five_seconds() {
    let starting = Starting::new(|_, _| unreachable());
    let expected: Vec<u64> = (0..=1_900).step_by(5).collect();
    assert_eq!(starting.by(1_900).await, expected);
    assert_eq!(
        starting.waiting().as_deref(),
        Some("connect: connection refused")
    );
}

#[tokio::test(start_paused = true)]
async fn a_new_route_starts_at_once_and_resets_the_wait() {
    let starting = Starting::new(|_, _| refused());
    assert_eq!(starting.by(100).await, [0, 5, 15, 35, 75]);
    starting.route.send_replace(Some(route()));
    assert_eq!(
        starting.by(136).await,
        [0, 5, 15, 35, 75, 100, 105, 115, 135]
    );
}

#[tokio::test(start_paused = true)]
async fn a_hub_linked_after_the_permission_is_given_starts_the_hand_off_at_once() {
    let starting = Starting::new(|_, pinned| pinned.map_or_else(refused, |_| Ok(())));
    assert_eq!(starting.by(400).await.len(), 7);
    starting.route.send_replace(Some(route()));
    assert_eq!(starting.by(401).await.last(), Some(&400));
    assert_eq!(starting.waiting(), None);
    assert_eq!(starting.task.await.unwrap(), Some(()));
}

#[tokio::test(start_paused = true)]
async fn another_request_that_got_the_key_starts_at_once_and_resets_the_wait() {
    let starting = Starting::new(|_, _| refused());
    assert_eq!(starting.by(100).await, [0, 5, 15, 35, 75]);
    starting.allowed.notify_waiters();
    assert_eq!(starting.by(116).await, [0, 5, 15, 35, 75, 100, 105, 115]);
}

#[tokio::test(start_paused = true)]
async fn a_start_that_succeeds_resets_the_wait() {
    // The loop runs once per started hand-off, so each run is refused twice first.
    for _ in 0..2 {
        let starting = Starting::new(|attempt, _| if attempt < 4 { refused() } else { Ok(()) });
        assert_eq!(starting.by(60).await, [0, 5, 15, 35]);
        assert_eq!(starting.waiting(), None);
        assert_eq!(starting.task.await.unwrap(), Some(()));
    }
}

/// A message for another computer waits for the hub: at most 30 seconds, and no longer than
/// until the link is up.
#[tokio::test(start_paused = true)]
async fn a_message_for_the_hub_goes_on_as_soon_as_the_link_is_up() {
    let (link, mut linked) = watch::channel(true);
    let began = Instant::now();
    let changes = async {
        sleep(Duration::from_secs(2)).await;
        link.send_replace(false);
        sleep(Duration::from_secs(1)).await;
        link.send_replace(true);
    };
    let wait = Duration::from_secs(30);
    let (came_up, ()) = tokio::join!(wait_or_link(wait, &mut linked, true), changes);
    assert!(came_up);
    assert_eq!(began.elapsed(), Duration::from_secs(3));

    // Messages that don't go to the hub keep their own waits, and so do all of them once
    // nobody reports the link any more.
    link.send_replace(false);
    link.send_replace(true);
    assert!(!wait_or_link(wait, &mut linked, false).await);
    drop(link);
    linked.borrow_and_update();
    assert!(!wait_or_link(wait, &mut linked, true).await);
    assert_eq!(began.elapsed(), Duration::from_secs(63));
}
