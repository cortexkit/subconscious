use super::*;
use std::{collections::BTreeMap, fs, io, io::Read as _};

// ck keeps five run journals. Reserve space for their receipts even when the
// signing devices have since been removed. A device's usable approval doesn't
// give way to a newly enrolled device's approval.
const MAX_DEVICES: usize = subc_protocol::approver::KEYS_MAX + 5;
const MAX_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    /// Do not admit earlier statements even if the damaged record had accepted them.
    not_before_ms: u64,
    pub(super) devices: BTreeMap<String, Device>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub(super) struct Device {
    pub(super) highest_issued_at_ms: Option<u64>,
    pub(super) kept: Option<Kept>,
    pub(super) pending: Option<Started>,
    pub(super) last_started: Option<Started>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Kept {
    pub(super) request: AcceptRequest,
    pub(super) signer: Signer,
    pub(super) accepted_at_ms: u64,
    pub(super) previous_run: Option<String>,
    pub(super) run_id: Option<String>,
    pub(super) stale: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Signer {
    pub(super) key: String,
    pub(super) since_ms: u64,
    pub(super) enrollment: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Started {
    pub(super) run_id: String,
    pub(super) approval: Kept,
}

impl Kept {
    pub(super) fn good_until_ms(&self, issued: u64) -> u64 {
        issued.min(self.accepted_at_ms).saturating_add(KEEP_MS)
    }

    pub(super) fn expired(&self, now: u64, issued: u64) -> bool {
        now > self.good_until_ms(issued) || now.saturating_add(SKEW_MS) < self.accepted_at_ms
    }

    pub(super) fn verify(&self, list: &Approvers) -> Result<Issued, ErrorBody> {
        let (signer, issued) = signed(&self.request, list)?;
        if signer != self.signer {
            return Err(refusal(NOT_ACCEPTED));
        }
        if issued.ms > self.accepted_at_ms.saturating_add(SKEW_MS)
            || issued.ms < self.accepted_at_ms.saturating_sub(FRESH_MS + SKEW_MS)
        {
            return Err(refusal(BAD_APPROVAL));
        }
        Ok(issued)
    }
}

impl Started {
    pub(super) fn matches(&self, run: &Value, device: &str) -> bool {
        self.approval.request.device == device
            && run["run_id"].as_str() == Some(&self.run_id)
            && run["plan_digest"].as_str() == Some(&self.approval.request.plan_digest)
            && run["by"].as_str() == Some(device)
            && self.matches_time(run["issued_at_ms"].as_str())
    }

    pub(super) fn matches_seen(&self, seen: &update_runs::Seen) -> bool {
        seen.run.run_id == self.run_id
            && seen.run.plan_digest.as_deref() == Some(&self.approval.request.plan_digest)
            && seen.run.extra.get("by").and_then(Value::as_str)
                == Some(&self.approval.request.device)
            && self.matches_time(seen.run.extra.get("issued_at_ms").and_then(Value::as_str))
    }

    fn matches_time(&self, time: Option<&str>) -> bool {
        issued_from(&self.approval.request).is_ok_and(|issued| time == Some(issued.text.as_str()))
    }
}

impl Record {
    fn read(path: &Path) -> Result<Option<Self>, disk::ReadError> {
        use disk::ReadError::{Io, Refused};
        // Check metadata before opening so, for example, an unreadable file
        // with the wrong owner is quarantined rather than mistaken for an I/O failure.
        let metadata = match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => meta,
            Ok(_) => return Err(Refused("not a regular approval record".into())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Io(error)),
        };
        #[cfg(unix)]
        check_private(&metadata)?;
        if metadata.len() > MAX_BYTES {
            return Err(Refused("approval record too large".into()));
        }
        let file = match subc_os::open_regular_nofollow(path) {
            Ok(file) => file,
            Err(subc_os::OpenRegularError::Io(error))
                if error.kind() == io::ErrorKind::NotFound =>
            {
                return Ok(None)
            }
            Err(subc_os::OpenRegularError::Io(error))
                if error.kind() == io::ErrorKind::PermissionDenied =>
            {
                return Err(Refused(error.to_string()));
            }
            Err(subc_os::OpenRegularError::Io(error)) => return Err(Io(error)),
            Err(error) => return Err(Refused(error.to_string())),
        };
        #[cfg(unix)]
        check_private(&file.metadata()?)?;
        #[cfg(windows)]
        {
            if subc_os::retained_file_information(&file)?.link_count() != 1 {
                return Err(Refused("approval record has another link".into()));
            }
            subc_os::windows_acl::verify_owner_only(&file).map_err(|error| {
                if error.kind() == io::ErrorKind::PermissionDenied {
                    Refused(error.to_string())
                } else {
                    Io(error)
                }
            })?;
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(Refused("approval record too large".into()));
        }
        let record: Self =
            serde_json::from_slice(&bytes).map_err(|error| Refused(error.to_string()))?;
        if record.devices.len() > MAX_DEVICES {
            return Err(Refused("too many approval records".into()));
        }
        Ok(Some(record))
    }

    pub(super) fn read_only(path: &Path) -> Option<Self> {
        Self::read(path).ok().flatten()
    }

    pub(super) fn load(path: &Path, now: u64) -> Result<Self, ErrorBody> {
        let old = path.with_extension("json.old");
        match Self::read(path) {
            Ok(Some(record)) => return Ok(record),
            Ok(None) => match fs::symlink_metadata(&old) {
                // If the replacement wasn't saved after the rename, earlier
                // signed statements are still not safe to accept again.
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
                Err(error) => return Err(unavailable(&error)),
            },
            Err(disk::ReadError::Io(error)) => return Err(unavailable(&error)),
            Err(disk::ReadError::Refused(reason)) => {
                tracing::warn!(%reason, "moving an unusable update approval record aside");
                fs::rename(path, &old).map_err(|error| unavailable(&error))?;
            }
        }
        let record = Self {
            not_before_ms: now,
            ..Self::default()
        };
        record.save(path)?;
        Ok(record)
    }

    pub(super) fn save(&self, path: &Path) -> Result<(), ErrorBody> {
        let bytes = serde_json::to_vec(self).map_err(|error| unavailable(&error))?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(refusal(UNAVAILABLE));
        }
        disk::publish(path, &bytes, |_| Ok(())).map_err(|error| unavailable(&error))
    }

    pub(super) fn retire_plans(&mut self, plan: Option<&str>) -> bool {
        let mut changed = false;
        for kept in self
            .devices
            .values_mut()
            .filter_map(|device| device.kept.as_mut())
        {
            if !kept.stale && plan != Some(&kept.request.plan_digest) {
                kept.stale = true;
                changed = true;
            }
        }
        changed
    }

    pub(super) fn end_for_run(&mut self, id: &str, has_first_line: bool) -> bool {
        let mut changed = false;
        for device in self.devices.values_mut() {
            if device.kept.as_ref().is_some_and(|kept| {
                kept.previous_run
                    .as_deref()
                    .is_none_or(|previous| previous < id)
                    && (has_first_line || kept.run_id.as_deref() != Some(id))
            }) {
                device.kept = None;
                changed = true;
            }
        }
        changed
    }

    pub(super) fn observe_run(&mut self, run: &Value) -> bool {
        let mut changed = false;
        for (id, entry) in &mut self.devices {
            if entry
                .pending
                .as_ref()
                .is_some_and(|pending| pending.matches(run, id))
            {
                entry.last_started = entry.pending.take();
                changed = true;
            }
        }
        changed
    }

    pub(super) fn end_launch(&mut self, id: &str, run_id: &str, started: bool) -> bool {
        let Some(entry) = self.devices.get_mut(id).filter(|entry| {
            entry
                .pending
                .as_ref()
                .is_some_and(|pending| pending.run_id == run_id)
        }) else {
            return false;
        };
        let pending = entry.pending.take();
        if started {
            entry.last_started = pending;
        } else if let Some(kept) = &mut entry.kept {
            kept.run_id = None;
        }
        true
    }

    pub(super) fn prune(&mut self, now: u64, runs: Option<&[String]>) -> bool {
        let oldest = now.saturating_sub(FRESH_MS + SKEW_MS);
        let mut changed = false;
        self.devices.retain(|_, device| {
            if device.kept.as_ref().is_some_and(|kept| {
                issued_from(&kept.request).is_ok_and(|issued| {
                    now > kept.good_until_ms(issued.ms) || (kept.stale && issued.ms < oldest)
                })
            }) {
                device.kept = None;
                changed = true;
            }
            if device.last_started.as_ref().is_some_and(|started| {
                runs.is_some_and(|runs| !runs.contains(&started.run_id))
                    && now > started.approval.accepted_at_ms.saturating_add(KEEP_MS)
            }) {
                device.last_started = None;
                changed = true;
            }
            if device.pending.as_ref().is_some_and(|pending| {
                runs.is_some_and(|runs| !runs.contains(&pending.run_id))
                    && now > pending.approval.accepted_at_ms.saturating_add(KEEP_MS)
            }) {
                device.pending = None;
                changed = true;
            }
            let retain = device
                .highest_issued_at_ms
                .is_some_and(|issued| issued >= oldest)
                || device.kept.is_some()
                || device.pending.is_some()
                || device.last_started.is_some();
            changed |= !retain;
            retain
        });
        changed
    }

    pub(super) fn device_mut(&mut self, id: &str) -> Result<&mut Device, ErrorBody> {
        self.make_room_for(id)?;
        Ok(self.devices.entry(id.to_owned()).or_default())
    }

    pub(super) fn make_room_for(&mut self, id: &str) -> Result<(), ErrorBody> {
        if self.devices.len() >= MAX_DEVICES && !self.devices.contains_key(id) {
            let oldest = self
                .devices
                .iter()
                .filter(|(_, entry)| entry.kept.as_ref().is_none_or(|kept| kept.stale))
                .min_by_key(|(_, entry)| {
                    // Prefer to keep journal receipts over entries that only track a signed time.
                    (
                        entry
                            .last_started
                            .as_ref()
                            .or(entry.pending.as_ref())
                            .map(|started| started.run_id.as_str()),
                        entry.highest_issued_at_ms,
                    )
                })
                .map(|(id, _)| id.clone())
                .ok_or_else(|| refusal(UNAVAILABLE))?;
            let retired = self
                .devices
                .remove(&oldest)
                .expect("selected device is present");
            if let Some(time) = retired.highest_issued_at_ms {
                self.not_before_ms = self.not_before_ms.max(time.saturating_add(1));
            }
        }
        Ok(())
    }

    pub(super) fn retire_unlisted(&mut self, list: &Approvers) {
        for entry in self.devices.values_mut() {
            if entry.kept.as_ref().is_some_and(|kept| {
                !approver_keys(
                    list,
                    &kept.request.device,
                    &kept.request.pairing_id,
                    ListedState::Taken,
                )
                .any(|(id, key)| {
                    let (since, enrollment) = key.approval_epoch();
                    *id == kept.signer.key
                        && since == kept.signer.since_ms
                        && enrollment == kept.signer.enrollment.as_deref()
                })
            }) {
                entry.kept = None;
            }
        }
    }

    pub(super) fn predates_record(&self, issued: u64) -> bool {
        issued < self.not_before_ms
    }
}

#[cfg(unix)]
fn check_private(meta: &fs::Metadata) -> Result<(), disk::ReadError> {
    use std::os::unix::fs::MetadataExt;
    if meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o477 != 0o400
        || meta.nlink() != 1
    {
        return Err(disk::ReadError::Refused(
            "not a private approval record".into(),
        ));
    }
    Ok(())
}

pub(crate) fn remove_approvals(path: &Path, computer_changed: bool, removed: &[&str]) {
    let result =
        (|| {
            let Some(mut record) = Record::read(path).map_err(|error| unavailable(&error))? else {
                return Ok(());
            };
            let mut changed = false;
            for device in record.devices.values_mut() {
                if device.kept.as_ref().is_some_and(|kept| {
                    computer_changed || removed.contains(&kept.signer.key.as_str())
                }) {
                    device.kept = None;
                    changed = true;
                }
            }
            if changed {
                record.save(path)?;
            }
            Ok::<(), ErrorBody>(())
        })();
    if let Err(error) = result {
        tracing::warn!(?error, "could not retire update approvals for removed keys");
    }
}

/// A journal can be written by a CLI invocation that wasn't started by the service.
pub(crate) fn attribute_run(path: Option<&Path>, run: &mut Value) {
    let attributed = path.and_then(Record::read_only).is_some_and(|record| {
        record.devices.iter().any(|(device, entry)| {
            [entry.pending.as_ref(), entry.last_started.as_ref()]
                .into_iter()
                .flatten()
                .any(|started| started.matches(run, device))
        })
    });
    if !attributed {
        if let Some(fields) = run.as_object_mut() {
            fields.remove("by");
            fields.remove("issued_at_ms");
        }
    }
}
