//! Reconciles the memory streams after the rest of the hub account is online.

use super::{HubArea, HubRecord, HubStream, HubView, Inner, Refusal};
use crate::{
    credentials::refusal::KeyFailure,
    federation::{hub::record, leaf::area::log_event},
};
use record::MemoryChange;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::federation::hub) enum MemoryStep {
    Read,
    ChangeOver,
    DeleteOld,
}

pub(in crate::federation::hub) const NOT_READY: &str = "not_ready";

fn not_ready() -> Refusal {
    Refusal::new(NOT_READY, "the hub server is not ready")
}

impl Inner {
    pub(super) fn active_memory_error(&self) -> Option<&String> {
        self.memory_error
            .as_ref()
            .filter(|_| matches!(self.view, HubView::SelfHub { .. }) && self.renewal.is_none())
    }
}

impl HubArea {
    /// `None` is a known non-hub, distinct from a hub whose server is not ready.
    fn memory_record(&self) -> Result<Option<HubRecord>, Refusal> {
        let inner = self.inner();
        if !inner.view_known {
            return Err(not_ready());
        }
        if !matches!(inner.view, HubView::SelfHub { .. }) {
            return Ok(None);
        }
        inner
            .record
            .clone()
            .filter(|_| inner.online && inner.renewal.is_none() && !inner.is_another_hub())
            .map(Some)
            .ok_or_else(not_ready)
    }

    pub(in crate::federation::hub) async fn hub_memory(
        &self,
        step: MemoryStep,
    ) -> Result<Value, Refusal> {
        let _guard = self.record_lock.lock().await;
        let Some(mut record) = self.memory_record()? else {
            return Ok(json!({"state": "not_hub"}));
        };
        let box_created = self
            .deps
            .server
            .memory_box_created(&record)
            .await
            .map_err(|error| Refusal::from_key(NOT_READY, error))?;
        if self.memory_record()?.is_none() {
            return Ok(json!({"state": "not_hub"}));
        }
        // A server can restart with a restored store while ck-bus stays up. Recheck
        // the streams if the saved progress and the mailbox no longer agree.
        if record.memory_change.is_some() != box_created.is_some() {
            self.inner().memory_ready = false;
            self.wake.notify_one();
        }

        match step {
            MemoryStep::Read => {}
            MemoryStep::ChangeOver => {
                if record.memory_change.is_none() && box_created.is_none() {
                    self.write_memory_change(&mut record, MemoryChange::Changing)
                        .map_err(|error| Refusal::from_key(NOT_READY, error))?;
                }
                self.try_memory(&mut record, Ok(box_created), Instant::now())
                    .await;
            }
            MemoryStep::DeleteOld => {
                if box_created.is_none() {
                    return Err(Refusal::new("not_changed", "change over before deleting"));
                }
                match record.memory_change {
                    Some(MemoryChange::OldDeleted { .. }) => {
                        return Ok(self.memory_json(&record, box_created));
                    }
                    Some(MemoryChange::Changed { changed_at_ms }) => self
                        .write_memory_change(&mut record, MemoryChange::Deleting { changed_at_ms })
                        .map_err(|error| Refusal::from_key(NOT_READY, error))?,
                    Some(MemoryChange::Deleting { .. }) => {}
                    _ => return Err(Refusal::new("not_changed", "change over before deleting")),
                }
                self.try_memory(&mut record, Ok(box_created), Instant::now())
                    .await;
            }
        }
        Ok(self.memory_json(&record, box_created))
    }

    fn memory_json(&self, record: &HubRecord, box_created: Option<u64>) -> Value {
        let inner = self.inner();
        let mut reply = match record.memory_change {
            None if box_created.is_none() => json!({"state": "old"}),
            Some(_) if box_created.is_none() && !inner.memory_ready => json!({"state": "changing"}),
            None | Some(MemoryChange::Changing) => json!({"state": "changing"}),
            Some(
                MemoryChange::Changed { changed_at_ms } | MemoryChange::Deleting { changed_at_ms },
            ) => {
                json!({"state": "changed", "changed_at_ms": changed_at_ms})
            }
            Some(MemoryChange::OldDeleted { changed_at_ms }) => {
                json!({"state": "old_deleted", "changed_at_ms": changed_at_ms})
            }
        };
        if let Some(error) = &inner.memory_error {
            reply["error"] = json!(error);
        }
        reply
    }

    pub(super) async fn ensure_memory(&self, now: Instant) {
        let _guard = self.record_lock.lock().await;
        {
            let inner = self.inner();
            if inner.memory_ready || !inner.memory_retry.due(now) {
                return;
            }
        }
        if let Ok(Some(mut record)) = self.memory_record() {
            let box_created = self.deps.server.memory_box_created(&record).await;
            self.try_memory(&mut record, box_created, now).await;
        }
    }

    fn write_memory_change(
        &self,
        record: &mut HubRecord,
        change: MemoryChange,
    ) -> Result<(), KeyFailure> {
        let mut inner = self.inner();
        if !matches!(inner.view, HubView::SelfHub { .. })
            || inner.renewal.is_some()
            || !inner.still_at(record)
        {
            return Err("the main computer changed while its shared memory was prepared".into());
        }
        if record.memory_change != Some(change) {
            let mut next = record.clone();
            next.memory_change = Some(change);
            record::write(&self.deps.files.store_root, &next)?;
            *record = next;
            inner.record = Some(record.clone());
            if matches!(
                change,
                MemoryChange::Changing | MemoryChange::Deleting { .. }
            ) {
                // The caller can go away after the marker is saved. The tick must
                // finish the work even if the request future never runs again.
                inner.memory_ready = false;
                inner.memory_retry = Default::default();
                self.wake.notify_one();
            }
        }
        Ok(())
    }

    async fn try_memory(
        &self,
        record: &mut HubRecord,
        box_created: Result<Option<u64>, KeyFailure>,
        now: Instant,
    ) {
        // A timed-out NATS request may still have taken effect. The saved progress and
        // stream info let the next tick resume without assuming it did or didn't.
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            self.reconcile_memory(record, box_created?).await
        })
        .await
        .unwrap_or_else(|_| Err("preparing the shared memory took too long".into()));
        let mut inner = self.inner();
        inner.memory_ready = result.is_ok();
        match result {
            Ok(()) => {
                inner.memory_retry.succeeded();
                inner.memory_error = None;
            }
            Err(error) => {
                if inner.memory_error.as_deref() != Some(&error.message) {
                    log_event(
                        "ckbus.federation.hub_memory_unavailable",
                        json!({"reason": error.message}),
                    );
                }
                inner.memory_retry.failed_key(now, &error);
                inner.memory_error = Some(error.message);
            }
        }
    }

    async fn reconcile_memory(
        &self,
        record: &mut HubRecord,
        box_created: Option<u64>,
    ) -> Result<(), KeyFailure> {
        let server = &self.deps.server;
        if record.memory_change.is_none() {
            if box_created.is_none() {
                server.ensure_streams(record, &[HubStream::Memory]).await?;
                return Ok(());
            }
            // An older ck-bus can drop the marker when it rewrites hub.json. The
            // mailbox is proof that the change-over was already requested.
            self.write_memory_change(record, MemoryChange::Changing)?;
            log_event("ckbus.federation.hub_memory_marker_restored", json!({}));
        }
        let old_present = server.seal_old_memory(record).await?;
        // The mailbox is the signal to readers. Don't create it until the old
        // stream is closed and the file stream can accept new snapshots.
        server
            .ensure_streams(record, &[HubStream::MemoryFile, HubStream::MemoryBox])
            .await?;
        let changed_at_ms = match box_created {
            Some(created) => created,
            None => server
                .memory_box_created(record)
                .await?
                .ok_or("HUB_MEMORY_BOX creation was not confirmed")?,
        };
        let change = match record.memory_change {
            Some(MemoryChange::Deleting { .. }) => {
                if old_present {
                    server.delete_old_memory(record).await?;
                }
                MemoryChange::OldDeleted { changed_at_ms }
            }
            Some(MemoryChange::OldDeleted { .. }) if !old_present => {
                MemoryChange::OldDeleted { changed_at_ms }
            }
            _ => MemoryChange::Changed { changed_at_ms },
        };
        self.write_memory_change(record, change)
    }
}
