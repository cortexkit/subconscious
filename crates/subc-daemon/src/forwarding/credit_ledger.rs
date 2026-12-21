use std::collections::HashMap;

use subc_protocol::FrameType;
use tokio::time::Instant;

use crate::supervise::observed_health::WaitingCredits;

use super::{
    stalled_cancels::{CancelObservation, StalledCancels},
    ChannelFlow, ChannelFlowState, ForwardingTable, ModuleEndpointId, RouteBinding, Traffic,
};

pub(crate) fn is_terminal_frame(frame_type: FrameType) -> bool {
    matches!(
        frame_type,
        FrameType::Response | FrameType::Error | FrameType::StreamEnd
    )
}

#[derive(Debug)]
pub(super) struct RequestCredit {
    subscription: bool,
    pub(super) watch_credit: bool,
    admitted_at: Option<Instant>,
    excluded_from_drain: bool,
    cancel: Option<CancelObservation>,
}

/// Held credits by correlation, with exact totals kept beside them so a busy
/// refusal can report the occupancy without walking every held credit.
#[derive(Debug, Default)]
pub(super) struct CreditLedger {
    by_corr: HashMap<u64, Vec<RequestCredit>>,
    total: usize,
    pub(super) subscriptions: usize,
    cancel_tracking_closed: bool,
}

impl CreditLedger {
    fn acquire(
        &mut self,
        corr: u64,
        subscription: bool,
        watch_credit: bool,
        admitted_at: Option<Instant>,
    ) {
        self.total += 1;
        self.subscriptions += usize::from(subscription);
        self.by_corr.entry(corr).or_default().push(RequestCredit {
            subscription,
            watch_credit,
            admitted_at,
            excluded_from_drain: false,
            cancel: None,
        });
    }

    pub(super) fn release(&mut self, corr: u64) -> Option<RequestCredit> {
        let credits = self.by_corr.get_mut(&corr)?;
        let released = credits.pop();
        if credits.is_empty() {
            self.by_corr.remove(&corr);
        }
        if let Some(credit) = &released {
            self.total -= 1;
            self.subscriptions -= usize::from(credit.subscription);
        }
        released
    }

    pub(super) fn record_cancel(
        &mut self,
        route: &RouteBinding,
        corr: u64,
        monitor: &StalledCancels,
    ) {
        if self.cancel_tracking_closed {
            return;
        }
        // Match the terminal's lookup. A repeated CANCEL must not restart the
        // grace period or rearm the warning for the same request.
        if let Some(credit) = self
            .by_corr
            .get_mut(&corr)
            .and_then(|credits| credits.last_mut())
        {
            credit
                .cancel
                .get_or_insert_with(|| monitor.record(route, corr, credit.subscription));
        }
    }

    pub(super) fn close_cancel_tracking(&mut self) {
        self.cancel_tracking_closed = true;
        for credit in self.by_corr.values_mut().flatten() {
            credit.cancel = None;
        }
    }

    pub(super) fn capture_subscription_exclusions(&mut self) -> u32 {
        let mut excluded = 0u32;
        for credit in self.by_corr.values_mut().flatten() {
            if credit.subscription && !credit.excluded_from_drain {
                credit.excluded_from_drain = true;
                excluded = excluded.saturating_add(1);
            }
        }
        excluded
    }

    pub(super) fn in_flight(&self) -> usize {
        self.total
    }

    pub(super) fn drain_in_flight(&self) -> usize {
        self.by_corr
            .values()
            .flatten()
            .filter(|credit| !credit.excluded_from_drain)
            .count()
    }

    /// The correlation ids of the requests a drain still waits on, one entry
    /// per held credit, in ascending order.
    pub(super) fn drain_held_corrs(&self) -> Vec<u64> {
        let mut corrs = self
            .by_corr
            .iter()
            .flat_map(|(corr, credits)| {
                credits
                    .iter()
                    .filter(|credit| !credit.excluded_from_drain)
                    .map(move |_| *corr)
            })
            .collect::<Vec<_>>();
        corrs.sort_unstable();
        corrs
    }
}

impl ChannelFlow {
    pub(crate) fn new(window: usize) -> Self {
        Self::with_admission(window, false, None)
    }

    pub(super) fn observed_route(
        window: usize,
        busy_refusals: bool,
        watch_window: Option<usize>,
        signal: std::sync::Arc<super::RouteSignal>,
    ) -> Self {
        let flow = if busy_refusals {
            Self::with_admission(window, true, watch_window)
        } else {
            Self::new(window)
        };
        flow.with_observations(signal)
    }

    pub(crate) fn with_observations(mut self, signal: std::sync::Arc<super::RouteSignal>) -> Self {
        self.observed = Some(signal);
        self
    }

    pub(super) fn record_credit(
        &self,
        ledger: &mut CreditLedger,
        corr: u64,
        subscription: bool,
        watch_credit: bool,
    ) {
        let admitted_at = self
            .observed
            .as_ref()
            .filter(|_| !subscription)
            .map(|signal| signal.admit_ordinary());
        ledger.acquire(corr, subscription, watch_credit, admitted_at);
    }

    pub(crate) fn observe_module_frame(&self, frame_type: FrameType) {
        if let Some(signal) = &self.observed {
            signal.module_frame(frame_type);
        }
    }

    pub(crate) fn begin_drain(&self) -> u32 {
        self.drain_credits(false)
    }

    pub(super) fn begin_authority_drain(&self) -> u32 {
        self.drain_credits(true)
    }

    pub(crate) fn draining_for_authority(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .authority_drain
    }

    fn drain_credits(&self, authority_change: bool) -> u32 {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        // The provider stays live when only this caller needs to rebind.
        // Publish the reason before waking waiters, and retain it across teardown.
        state.authority_drain |= authority_change;
        self.mark_closed(&mut state);
        self.sem.close();
        if let Some(sem) = &self.watch_sem {
            sem.close();
        }
        state.credits.capture_subscription_exclusions()
    }

    pub(super) fn mark_closed(&self, state: &mut ChannelFlowState) {
        if !state.closed {
            if let Some(signal) = &self.observed {
                signal.close();
            }
            state.closed = true;
        }
    }

    pub(crate) fn observed_in_flight(&self, last_terminal: Option<Instant>) -> WaitingCredits {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.closed {
            return WaitingCredits::default();
        }
        let credits = &state.credits;
        let mut waiting = WaitingCredits {
            in_flight: credits.total - credits.subscriptions,
            ..WaitingCredits::default()
        };
        for at in credits
            .by_corr
            .values()
            .flatten()
            .filter_map(|credit| credit.admitted_at)
        {
            if last_terminal.is_none_or(|last| at > last) {
                waiting.after_terminal += 1;
                waiting.oldest_after_terminal = Some(
                    waiting
                        .oldest_after_terminal
                        .map_or(at, |oldest| oldest.min(at)),
                );
            }
        }
        waiting
    }
}

impl ForwardingTable {
    pub(crate) fn observed_traffic(&self) -> Option<std::sync::Arc<Traffic>> {
        Some(self.read_inner().ok()?.observed_traffic.clone())
    }

    pub(crate) fn observed_endpoints(&self) -> Option<HashMap<String, ModuleEndpointId>> {
        Some(
            self.read_inner()
                .ok()?
                .modules_by_id
                .iter()
                .map(|(id, module)| (id.clone(), module.endpoint))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_long_running_request_is_not_excluded_from_drain() {
        let mut ledger = CreditLedger::default();
        ledger.acquire(1, false, false, None);
        assert_eq!(ledger.capture_subscription_exclusions(), 0);
        assert_eq!(ledger.drain_in_flight(), 1);
    }

    #[test]
    fn bit_set_subscription_is_excluded_and_counted() {
        let mut ledger = CreditLedger::default();
        ledger.acquire(1, true, false, None);
        assert_eq!(ledger.capture_subscription_exclusions(), 1);
        assert_eq!(ledger.drain_in_flight(), 0);
    }

    #[test]
    fn subscription_opened_after_drain_snapshot_is_not_excluded() {
        let mut ledger = CreditLedger::default();
        ledger.acquire(1, true, false, None);
        assert_eq!(ledger.capture_subscription_exclusions(), 1);
        ledger.acquire(2, true, false, None);
        assert_eq!(ledger.drain_in_flight(), 1);
    }

    #[test]
    fn drain_with_no_subscriptions_reports_zero_excluded() {
        let mut ledger = CreditLedger::default();
        assert_eq!(ledger.capture_subscription_exclusions(), 0);
    }
}
