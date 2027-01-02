use std::sync::Arc;

use tokio::time::{interval_at, Instant, MissedTickBehavior};

use super::ControlHandler;
use crate::supervise::observed_health::PERIOD;

impl ControlHandler {
    pub(crate) fn spawn_observed_health_monitor(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        self.updates
            .follow_supervised_health(self.supervisor.clone());
        let control = self.clone();
        tokio::spawn(async move {
            let Some(traffic) = control.forwarding.observed_traffic() else {
                return;
            };
            let mut ticks = interval_at(Instant::now() + PERIOD, PERIOD);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                ticks.tick().await;
                control.supervisor.check_observed_health(
                    &traffic,
                    &control.forwarding,
                    &control.registry,
                );
                control.updates.refresh_followed_health().await;
            }
        })
    }
}
