//! Durable state for an explicit renewal. The listener and stream work is shared with the
//! automatic renewal in `HubArea::renewed`.

use cortexkit_lease::sync_dir;
use serde::{Deserialize, Serialize};
use subc_client_rs::ModuleHandle;

use super::{certificate_public_key, earlier, fs, io, json, log_event, record, unix_ms, Arc, Path};
use super::{HubArea, HubKeys, HubRecord, Inner, KeyFailure, Renewal, Retry, SetupState};
use crate::{
    bootstrap::store::{read_json, write_atomic},
    federation::{
        hub::seams::RestartBus,
        leaf::hub::{is_hex, HubView},
    },
};

const FILE: &str = "hub-renewal.json";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    Restored,
    RestoreUndone,
    /// This computer was unpaired from all others and goes on alone.
    Unpaired,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::federation::hub) struct Request {
    request_key: String,
    expected_hub_id: String,
    reason: Reason,
}

impl Request {
    pub(in crate::federation::hub) fn valid(&self) -> bool {
        !self.request_key.is_empty()
            && self.request_key.len() <= 128
            && self.request_key.bytes().all(|b| (b' '..=b'~').contains(&b))
            && is_hex(&self.expected_hub_id, 64)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::federation::hub) enum RenewReply {
    Renewing,
    Renewed(String),
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::federation::hub) enum RenewRefusal {
    NotReady,
    Renewing,
    Elsewhere,
    InUse,
    Changed(String),
    VaultTooOld,
}

impl RenewRefusal {
    pub(in crate::federation::hub) fn code(&self) -> &'static str {
        match self {
            Self::NotReady => "not_ready",
            Self::Renewing => "hub_renewing",
            Self::Elsewhere => "hub_elsewhere",
            Self::InUse => "hub_in_use",
            Self::Changed(_) => "hub_changed",
            Self::VaultTooOld => "vault_too_old",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredRequest {
    request: Request,
    record_key: [u8; 32],
    accepted_at_ms: u64,
    vault_key: Option<[u8; 32]>,
    // This is written before the first move. From then on the old identity cannot serve:
    // a crash can leave only some streams in this archive.
    pub(super) streams_at_ms: Option<u64>,
}

impl StoredRequest {
    pub(super) fn key(&self) -> &str {
        &self.request.request_key
    }

    pub(super) fn old_id(&self) -> &str {
        &self.request.expected_hub_id
    }

    fn write(&self, root: &Path) -> Result<(), String> {
        let path = root.join(FILE);
        write_atomic(&path, &json!(self)).map_err(|error| format!("{}: {error}", path.display()))
    }

    fn read(root: &Path) -> Result<Option<Self>, String> {
        let path = root.join(FILE);
        let read = || {
            let Some(value) = read_json(&path)? else {
                return Ok(None);
            };
            let state: Self = serde_json::from_value(value).map_err(|error| error.to_string())?;
            if !state.request.valid()
                || super::spki_sha256_hex(&state.record_key) != state.old_id()
                || (state.streams_at_ms.is_some() && state.vault_key.is_none())
            {
                return Err("invalid renewal state".to_string());
            }
            Ok(Some(state))
        };
        read().map_err(|error| format!("{}: {error}", path.display()))
    }
}

pub(super) struct Requested {
    pub(super) saved: StoredRequest,
    pub(super) progress: Renewal,
}

impl Requested {
    fn new(saved: StoredRequest) -> Self {
        Self {
            saved,
            progress: Renewal::default(),
        }
    }
}

impl Inner {
    pub(super) fn setup_deferred(&self) -> bool {
        !self.request_read
            || self.renew_admissions != 0
            || self.requested.is_some()
            || self.restart_due()
    }

    /// Old logins still work while the vault is locked. Stop issuing new ones as soon as the
    /// listener is withdrawn, so the final check and the move cannot race a login.
    pub(super) fn blocks_login(&self) -> bool {
        self.renewal.is_some()
            || self
                .requested
                .as_ref()
                .is_some_and(|request| request.saved.streams_at_ms.is_some() || !self.online)
    }

    pub(super) fn restart_due(&self) -> bool {
        self.record
            .as_ref()
            .and_then(|record| record.last_renewal.as_ref())
            .is_some_and(|finished| !finished.restart_attempted)
    }

    pub(super) fn renewal_progress(&mut self) -> Option<&mut Renewal> {
        self.requested
            .as_mut()
            .map(|pending| &mut pending.progress)
            .or(self.renewal.as_mut())
    }

    pub(super) fn self_row(&self) -> Result<&str, RenewRefusal> {
        if !self.view_known {
            return Err(RenewRefusal::NotReady);
        }
        match &self.view {
            // Callosum must still be able to link to the pinned id to finish a return.
            HubView::SelfHub {
                resume_hub_id: Some(_),
                ..
            } => Err(RenewRefusal::NotReady),
            HubView::SelfHub { fingerprint, .. } => Ok(fingerprint),
            _ => Err(RenewRefusal::Elsewhere),
        }
    }

    /// Issued logins count even if they have expired. Removed logins are stored separately.
    fn may_renew(&self, expected: &str) -> Result<&HubRecord, RenewRefusal> {
        let own = self.self_row()?;
        let record = self.record.as_ref().ok_or(RenewRefusal::NotReady)?;
        if record.issued.keys().any(|computer| computer != own) {
            return Err(RenewRefusal::InUse);
        }
        if record.spki_sha256 != expected {
            return Err(RenewRefusal::Changed(record.spki_sha256.clone()));
        }
        Ok(record)
    }

    fn existing_request(&self, request: &Request) -> Result<Option<RenewReply>, RenewRefusal> {
        if let Some(record) = &self.record {
            if let Some(last) = record
                .last_renewal
                .as_ref()
                .filter(|last| last.request_key == request.request_key)
            {
                return Ok(Some(RenewReply::Renewed(last.hub_id.clone())));
            }
        }
        if let Some(pending) = &self.requested {
            return if pending.saved.key() == request.request_key {
                Ok(Some(RenewReply::Renewing))
            } else {
                Err(RenewRefusal::Renewing)
            };
        }
        Ok(None)
    }

    fn admission(&self, request: &Request) -> Result<Option<RenewReply>, RenewRefusal> {
        let reply = self.existing_request(request)?;
        if reply.is_none() {
            self.may_renew(&request.expected_hub_id)?;
            if !self.record_read
                || !self.request_read
                || self.renewal.is_some()
                || self.restart_due()
            {
                return Err(RenewRefusal::NotReady);
            }
        }
        Ok(reply)
    }
}

struct Admission<'a>(&'a HubArea);

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        self.0.inner().renew_admissions -= 1;
    }
}

impl HubArea {
    pub(in crate::federation::hub) async fn request_renewal(
        &self,
        request: Request,
    ) -> Result<RenewReply, RenewRefusal> {
        {
            let mut inner = self.inner();
            if inner.record_read {
                if let Some(reply) = inner.existing_request(&request)? {
                    return Ok(reply);
                }
            }
            // Make setup defer its record commit even if it is reading the vault when this
            // request arrives, before we can acquire the record lock.
            inner.renew_admissions += 1;
        }
        let _admission = Admission(self);
        let _guard = self.record_lock.lock().await;
        if !self.ensure_request_read() {
            return Err(RenewRefusal::NotReady);
        }
        if !self.inner().record_read {
            // A former hub need not load the record to serve. A retry of the last finished
            // request still gets its answer, without repairing any of the former hub's files.
            if let record::RecordFile::Present(record) = record::read(&self.deps.files.store_root) {
                if let Some(last) = record
                    .last_renewal
                    .filter(|last| last.request_key == request.request_key)
                {
                    return Ok(RenewReply::Renewed(last.hub_id));
                }
            }
        }
        if let Some(reply) = self.inner().admission(&request)? {
            return Ok(reply);
        }
        let supported = self.deps.vault.can_rotate_hub_tls().await;
        let mut inner = self.inner();
        if let Some(reply) = inner.admission(&request)? {
            return Ok(reply);
        }
        let record = inner.may_renew(&request.expected_hub_id)?;
        if matches!(supported, Ok(false)) {
            return Err(RenewRefusal::VaultTooOld);
        }
        let record_key = certificate_public_key(&record.cert_der)
            .filter(|key| super::spki_sha256_hex(key) == record.spki_sha256)
            .ok_or(RenewRefusal::NotReady)?;
        let pending = StoredRequest {
            request,
            record_key,
            accepted_at_ms: unix_ms(),
            vault_key: None,
            streams_at_ms: None,
        };
        if let Err(error) = pending.write(&self.deps.files.store_root) {
            // A directory sync can fail after rename. Read the file again before setup or
            // another request assumes there is no renewal.
            inner.request_read = false;
            log_event(
                "ckbus.federation.hub_renew_request_unwritten",
                json!({ "level": "WARN", "reason": error }),
            );
            self.wake.notify_one();
            return Err(RenewRefusal::NotReady);
        }
        log_event(
            "ckbus.federation.hub_renew_requested",
            json!({
                "reason": pending.request.reason, "old_hub_id": pending.old_id()
            }),
        );
        inner.requested = Some(Requested::new(pending));
        inner.setup_retry = Retry::default();
        self.wake.notify_one();
        Ok(RenewReply::Renewing)
    }

    pub(super) fn ensure_request_read(&self) -> bool {
        let mut inner = self.inner();
        if inner.request_read {
            return true;
        }
        let root = &self.deps.files.store_root;
        let result = StoredRequest::read(root).and_then(|saved| {
            // A failed write may have renamed the file without flushing its directory.
            // Don't acknowledge that request until the rename is durable.
            if saved.is_some() {
                sync_dir(root).map_err(|error| format!("{}: {error}", root.display()))?;
            }
            Ok(saved)
        });
        match result {
            Ok(saved) => {
                inner.requested = saved.map(Requested::new);
                inner.request_read = true;
                true
            }
            Err(error) => {
                if inner.last_error.as_deref() != Some(&error) {
                    log_event(
                        "ckbus.federation.hub_setup_failed",
                        json!({ "reason": error }),
                    );
                }
                inner.setup = SetupState::Failed;
                inner.last_error = Some(error);
                false
            }
        }
    }

    pub(super) fn clear_request(&self, inner: &mut Inner) -> Result<(), KeyFailure> {
        let root = &self.deps.files.store_root;
        let path = root.join(FILE);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("{}: {error}", path.display()).into()),
        }
        sync_dir(root).map_err(|error| format!("{}: {error}", root.display()))?;
        inner.requested = None;
        Ok(())
    }

    pub(super) fn drop_request(
        &self,
        inner: &mut Inner,
        refusal: RenewRefusal,
    ) -> Result<(), KeyFailure> {
        self.clear_request(inner)?;
        inner.setup_retry.succeeded();
        inner.role_settled =
            matches!(inner.view, HubView::SelfHub { .. }) && !inner.is_another_hub();
        inner.last_error = None;
        if inner.online {
            inner.setup = SetupState::Ready;
        }
        log_event(
            "ckbus.federation.hub_renew_dropped",
            json!({ "code": refusal.code() }),
        );
        Ok(())
    }

    pub(super) fn remember_vault_key(&self, public: [u8; 32]) -> Result<(), KeyFailure> {
        let mut inner = self.inner();
        if let Some(pending) = &mut inner.requested {
            if pending.saved.vault_key.is_none() {
                let mut saved = pending.saved.clone();
                saved.vault_key = Some(public);
                saved.write(&self.deps.files.store_root)?;
                pending.saved = saved;
            }
        }
        Ok(())
    }

    /// Commits the last safety check under the same locks as the stream move. On recovery,
    /// finish an already committed move even if the row has changed since.
    pub(super) fn move_renewal_streams(
        &self,
        record: &HubRecord,
    ) -> Result<Option<(usize, Option<StoredRequest>)>, KeyFailure> {
        let mut inner = self.inner();
        let files = &self.deps.files;
        let now = unix_ms();
        let (at, requested) = if let Some(pending) = &inner.requested {
            if let Some(at) = pending.saved.streams_at_ms {
                (at, Some(pending.saved.clone()))
            } else {
                if let Err(refusal) = inner.may_renew(pending.saved.old_id()) {
                    self.drop_request(&mut inner, refusal)?;
                    return Ok(None);
                }
                let mut saved = pending.saved.clone();
                let at = earlier::unused_archive_time(&files.hub_dir, now)?;
                saved.streams_at_ms = Some(at);
                saved.write(&files.store_root)?;
                inner.requested.as_mut().expect("request was checked").saved = saved.clone();
                (at, Some(saved))
            }
        } else {
            (now, None)
        };
        let moved =
            earlier::set_aside_streams(&files.hub_dir, &files.js_dir(), &record.hub_account, at)
                .map_err(|error| {
                    format!(
                        "The message hub on this computer can't start again, because the messages \
                 of its earlier time can't be set aside: {error}"
                    )
                })?;
        Ok(Some((moved, requested)))
    }

    pub(super) async fn replace_requested_key(
        &self,
        request: &StoredRequest,
    ) -> Result<HubKeys, KeyFailure> {
        let vault_key = request
            .vault_key
            .ok_or("the renewal has not recorded the vault's old key")?;
        let keys = self.read_keys().await?;
        if keys.tls.public != request.record_key && keys.tls.public != vault_key {
            return Ok(keys);
        }
        self.deps
            .vault
            .rotate_hub_tls(&keys.tls.public)
            .await
            .map_err(|error| KeyFailure::for_key(&self.tls_key, &error))?;
        let keys = self.read_keys().await?;
        if keys.tls.public == request.record_key || keys.tls.public == vault_key {
            return Err("the vault still has a key from before the requested renewal".into());
        }
        Ok(keys)
    }

    pub fn set_restarter(&self, restarter: Arc<dyn RestartBus>) {
        *self
            .restarter
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(restarter);
        self.wake.notify_one();
    }

    pub(super) async fn restart_after_renewal(&self) {
        let Some(restarter) = self
            .restarter
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
        else {
            return;
        };
        {
            let _guard = self.record_lock.lock().await;
            let mut inner = self.inner();
            if !matches!(inner.view, HubView::SelfHub { .. })
                || !inner.online
                || !inner.restart_due()
            {
                return;
            }
            let mut record = inner
                .record
                .clone()
                .expect("a finished renewal has a record");
            // The service can act before a reply reaches us. Mark the attempt first, so
            // losing the connection or being restarted cannot cause another request.
            record
                .last_renewal
                .as_mut()
                .expect("restart is due")
                .restart_attempted = true;
            if let Err(error) = record::write(&self.deps.files.store_root, &record) {
                log_event(
                    "ckbus.federation.hub_record_unwritten",
                    json!({ "reason": error }),
                );
                return;
            }
            inner.record = Some(record);
        }
        if let Err(reason) = restarter.restart().await.and_then(|scheduled| {
            scheduled
                .then_some(())
                .ok_or_else(|| "the service doesn't support planned restarts".to_string())
        }) {
            log_event(
                "ckbus.federation.hub_renew_restart_unavailable",
                json!({ "level": "WARN", "reason": reason }),
            );
        }
    }
}

#[async_trait::async_trait]
impl RestartBus for ModuleHandle {
    async fn restart(&self) -> Result<bool, String> {
        self.restart_self("hub_renewed")
            .await
            .map_err(|error| error.to_string())
    }
}
