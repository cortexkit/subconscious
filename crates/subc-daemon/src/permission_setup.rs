//! In-memory state for permission setup; transport and authorization are external.

use std::{collections::HashMap, time::Duration};

use subc_control::{
    PermissionSetupFeature, PermissionSetupModule, PermissionSetupPendingRequest,
    PermissionSetupPermission, PermissionSetupRequestId, PermissionSetupShowReply,
    PermissionSetupShowRequest, PermissionSetupTarget, PermissionSetupWatchSnapshot,
    PERMISSION_SETUP_MACOS_ROWS,
};
use tokio::sync::watch;

use crate::ConnectionId;

const MAX_REQUESTS: usize = 16;
const MAX_WATCHES: usize = 16;
const REQUEST_TTL: Duration = Duration::from_secs(5 * 60);

/// A reconnected registration can keep its spawn pin, but not its requests.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SetupIssuer {
    pub(crate) connection: ConnectionId,
    pub(crate) module: PermissionSetupModule,
    pub(crate) target: PermissionSetupTarget,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct SetupWatchKey {
    connection: ConnectionId,
    serial: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SetupWatchEnd {
    Closed,
    Revoked,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WatchSignal {
    Idle,
    Pending,
    Ended(SetupWatchEnd),
}

pub(crate) struct SetupWatch {
    pub(crate) key: SetupWatchKey,
    signal: watch::Receiver<WatchSignal>,
}

impl SetupWatch {
    pub(crate) async fn wait_for_snapshot(&mut self) -> Result<(), SetupWatchEnd> {
        match self
            .signal
            .wait_for(|signal| *signal != WatchSignal::Idle)
            .await
            .map(|signal| *signal)
        {
            Ok(WatchSignal::Pending) if self.signal.has_changed().is_ok() => Ok(()),
            Ok(WatchSignal::Ended(reason)) => Err(reason),
            _ => Err(self.end_reason()),
        }
    }

    /// Cancel an outstanding reservation or revalidation when the watch ends.
    pub(crate) async fn wait_for_end(&mut self) -> SetupWatchEnd {
        match self
            .signal
            .wait_for(|signal| matches!(signal, WatchSignal::Ended(_)))
            .await
            .map(|signal| *signal)
        {
            Ok(WatchSignal::Ended(reason)) => reason,
            _ => self.end_reason(),
        }
    }

    fn end_reason(&self) -> SetupWatchEnd {
        match *self.signal.borrow() {
            WatchSignal::Ended(reason) => reason,
            _ => SetupWatchEnd::Closed,
        }
    }
}

struct ActiveWatch {
    key: SetupWatchKey,
    signal: watch::Sender<WatchSignal>,
}

struct PendingRequest {
    issuer: SetupIssuer,
    feature: PermissionSetupFeature,
    permissions: Vec<PermissionSetupPermission>,
    id: PermissionSetupRequestId,
    deadline: Duration,
}

impl PendingRequest {
    fn remaining_ms(&self, now: Duration) -> u64 {
        self.deadline.saturating_sub(now).as_millis() as u64
    }

    fn reply(&self, now: Duration) -> PermissionSetupShowReply {
        PermissionSetupShowReply::new(self.id.clone(), self.remaining_ms(now))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SetupStateError {
    Busy,
    DesktopUnavailable,
    InvalidParams,
}

impl SetupStateError {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::DesktopUnavailable => "desktop_unavailable",
            Self::InvalidParams => "invalid_params",
        }
    }
}

/// Use from a single service critical section. Callers authorize the current
/// registration or Desktop first and supply a suspend-inclusive monotonic time.
pub(crate) struct PermissionSetupState {
    epoch_nonce: u128,
    request_serial: u64,
    watch_serial: u64,
    requests: Vec<PendingRequest>,
    watches: HashMap<ConnectionId, ActiveWatch>,
}

impl PermissionSetupState {
    /// Supply an opaque per-service nonce generated before entering the lock.
    pub(crate) fn new(epoch_nonce: u128) -> Self {
        Self {
            epoch_nonce,
            request_serial: 0,
            watch_serial: 0,
            requests: Vec::with_capacity(MAX_REQUESTS),
            watches: HashMap::with_capacity(MAX_WATCHES),
        }
    }

    pub(crate) fn show(
        &mut self,
        issuer: &SetupIssuer,
        provides: &[String],
        request: PermissionSetupShowRequest,
        now: Duration,
    ) -> Result<PermissionSetupShowReply, SetupStateError> {
        let feature = request.feature;
        let capability = format!("permission-feature-{}/v1", feature.as_str());
        if !provides.contains(&capability) || request.permissions.is_empty() {
            return Err(SetupStateError::InvalidParams);
        }
        let permissions: Vec<_> = PERMISSION_SETUP_MACOS_ROWS
            .iter()
            .filter(|row| {
                row.module_id == issuer.module
                    && row.feature == feature
                    && request.permissions.contains(&row.permission)
            })
            .map(|row| row.permission)
            .collect();
        // Filtering through the table drops both duplicates and nonmembers.
        if permissions.len() != request.permissions.len() {
            return Err(SetupStateError::InvalidParams);
        }
        if self.watches.is_empty() {
            return Err(SetupStateError::DesktopUnavailable);
        }

        self.expire(now);
        let previous = self
            .requests
            .iter()
            .position(|entry| entry.issuer == *issuer && entry.feature == feature);
        if let Some(index) = previous {
            let entry = &self.requests[index];
            if entry.permissions == permissions {
                return Ok(entry.reply(now));
            }
        } else if self.requests.len() == MAX_REQUESTS {
            return Err(SetupStateError::Busy);
        }

        let serial = next_serial(&mut self.request_serial)?;
        let id = PermissionSetupRequestId::new(format!("r{:032x}{serial:016x}", self.epoch_nonce))
            .expect("hex serial is a valid opaque setup ID");
        let pending = PendingRequest {
            issuer: issuer.clone(),
            feature,
            permissions,
            id,
            deadline: now + REQUEST_TTL,
        };
        let reply = pending.reply(now);
        if let Some(index) = previous {
            self.requests.remove(index);
        }
        self.requests.push(pending);
        self.mark_pending();
        Ok(reply)
    }

    pub(crate) fn withdraw(
        &mut self,
        issuer: &SetupIssuer,
        id: &PermissionSetupRequestId,
        now: Duration,
    ) {
        self.remove_requests(|entry| {
            entry.issuer == *issuer && entry.id == *id && now < entry.deadline
        });
    }

    /// Call on either registration retirement or loss of the module mark.
    #[cfg(test)]
    pub(crate) fn invalidate_issuer(&mut self, issuer: &SetupIssuer) {
        self.remove_requests(|entry| entry.issuer == *issuer);
    }

    pub(crate) fn retain_issuers(&mut self, is_current: impl Fn(&SetupIssuer) -> bool) {
        self.remove_requests(|entry| !is_current(&entry.issuer));
    }

    pub(crate) fn next_deadline(&self) -> Option<Duration> {
        self.requests.iter().map(|entry| entry.deadline).min()
    }

    pub(crate) fn expire(&mut self, now: Duration) {
        self.remove_requests(|entry| entry.deadline <= now);
    }

    /// Only call after Desktop authorization and admission-time revalidation.
    pub(crate) fn open_watch(
        &mut self,
        connection: ConnectionId,
    ) -> Result<SetupWatch, SetupStateError> {
        if self.watches.len() == MAX_WATCHES || self.watches.contains_key(&connection) {
            return Err(SetupStateError::Busy);
        }
        let key = SetupWatchKey {
            connection,
            serial: next_serial(&mut self.watch_serial)?,
        };
        let (sender, signal) = watch::channel(WatchSignal::Pending);
        self.watches.insert(
            connection,
            ActiveWatch {
                key,
                signal: sender,
            },
        );
        Ok(SetupWatch { key, signal })
    }

    /// The key fences a delayed cancellation or revocation from a newer watch.
    pub(crate) fn close_watch(&mut self, key: SetupWatchKey, reason: SetupWatchEnd) -> bool {
        if self.current_watch(key).is_none() {
            return false;
        }
        self.remove_watch(key.connection, reason);
        true
    }

    #[cfg(test)]
    pub(crate) fn disconnect_watch(&mut self, connection: ConnectionId) {
        self.remove_watch(connection, SetupWatchEnd::Closed);
    }

    fn current_watch(&self, key: SetupWatchKey) -> Option<&ActiveWatch> {
        self.watches
            .get(&key.connection)
            .filter(|watch| watch.key == key)
    }

    fn remove_watch(&mut self, connection: ConnectionId, reason: SetupWatchEnd) {
        if let Some(watch) = self.watches.remove(&connection) {
            watch.signal.send_replace(WatchSignal::Ended(reason));
        }
    }

    /// After reserving egress and revalidating the Desktop outside the lock,
    /// check that the authorization is still current under the service lock
    /// before calling this. The callback may only enqueue on reserved egress,
    /// never await or do I/O. Sampling `now` here avoids aging in a send queue.
    pub(crate) fn publish_snapshot<T>(
        &mut self,
        key: SetupWatchKey,
        now: Duration,
        enqueue: impl FnOnce(PermissionSetupWatchSnapshot) -> T,
    ) -> Option<T> {
        self.expire(now);
        let watch = self.current_watch(key)?;
        if !watch.signal.send_if_modified(|signal| {
            if *signal != WatchSignal::Pending {
                return false;
            }
            *signal = WatchSignal::Idle;
            true
        }) {
            return None;
        }
        let snapshot = PermissionSetupWatchSnapshot::new(
            self.requests
                .iter()
                .map(|entry| {
                    PermissionSetupPendingRequest::new(
                        entry.id.clone(),
                        entry.issuer.module,
                        entry.issuer.target.clone(),
                        entry.feature,
                        entry.permissions.clone(),
                        entry.remaining_ms(now),
                    )
                })
                .collect(),
        );
        Some(enqueue(snapshot))
    }

    fn mark_pending(&self) {
        for watch in self.watches.values() {
            // A blocked watch remembers only that the state changed. Do not
            // fan out another wakeup until it has published that state.
            watch.signal.send_if_modified(|signal| {
                if *signal != WatchSignal::Idle {
                    return false;
                }
                *signal = WatchSignal::Pending;
                true
            });
        }
    }

    fn remove_requests(&mut self, remove: impl Fn(&PendingRequest) -> bool) {
        let before = self.requests.len();
        self.requests.retain(|entry| !remove(entry));
        if self.requests.len() != before {
            self.mark_pending();
        }
    }
}

fn next_serial(last: &mut u64) -> Result<u64, SetupStateError> {
    *last = last.checked_add(1).ok_or(SetupStateError::Busy)?;
    Ok(*last)
}

#[cfg(test)]
mod tests;
