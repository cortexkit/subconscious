//! The list of releases, checked with the key that the list of signing keys
//! names. No released `ck` does that yet: it has the one release key built in.

use std::time::{Duration, Instant};

use cortexkit_trust::{Purpose, RefusalKind};
use subc_protocol::session::TrustKeysRefresh;

use super::{system_fetcher, Fetcher};
use crate::setup::release_index::{
    key_list_http, verify_fresh_index_with_refusal, IndexRefusal, SignedIndex, SIGNATURE_HEADER,
};

pub(crate) const INSTALL_REFUSAL: &str =
    "Could not refresh the CortexKit signing keys; nothing was installed. Retry when online.";
pub const REFRESH_WARNING: &str = "Could not refresh the CortexKit signing keys.";
pub(super) const KEY_ID_HEADER: &str = "X-CortexKit-Signature-Key-Id";
pub(super) const NEXT_SIGNATURE_HEADER: &str = "X-CortexKit-Next-Signature-Ed25519";
pub(super) const NEXT_KEY_ID_HEADER: &str = "X-CortexKit-Next-Signature-Key-Id";

pub fn initialize_key_list() -> Result<(), String> {
    match system_fetcher()? {
        Some(fetcher) => fetcher.bootstrap().map_err(|error| error.to_string()),
        None => Ok(()),
    }
}

pub(in crate::setup) fn system_index(
    url: &str,
    deadline: Duration,
    now_ms: u64,
    report: bool,
) -> Result<(SignedIndex, bool), IndexRefusal> {
    let fetcher = system_fetcher().map_err(|error| {
        tracing::warn!(%error, "could not open the CortexKit signing key list");
        IndexRefusal::KeyListRefreshFailed
    })?;
    let fetcher = fetcher.ok_or(IndexRefusal::KeyListRefreshFailed)?;
    fetcher.index(url, deadline, now_ms, report)
}

impl Fetcher {
    pub(super) fn index(
        &self,
        url: &str,
        deadline: Duration,
        now_ms: u64,
        report: bool,
    ) -> Result<(SignedIndex, bool), IndexRefusal> {
        let started = Instant::now();
        // On Windows the transport timeout starts inside PowerShell, not
        // while the process launches. Keep that per-request network budget.
        let remaining = || {
            if cfg!(windows) {
                deadline
            } else {
                deadline.saturating_sub(started.elapsed())
            }
        };
        let mut refresh_failed = self.refresh(remaining(), false) == TrustKeysRefresh::Failed;
        if refresh_failed && !report {
            return Err(IndexRefusal::KeyListRefreshFailed);
        }
        if remaining().is_zero() {
            if refresh_failed {
                return Err(IndexRefusal::KeyListRefreshFailed);
            }
            return Err(IndexRefusal::Unreachable {
                url: url.into(),
                reason: "index deadline expired after refreshing signing keys".into(),
            });
        }
        let response = key_list_http::get(url, remaining(), None, None).map_err(|reason| {
            IndexRefusal::Unreachable {
                url: url.into(),
                reason,
            }
        })?;
        if response.status != 200 {
            return Err(IndexRefusal::Unreachable {
                url: url.into(),
                reason: format!("unexpected index HTTP status {}", response.status),
            });
        }
        let invalid = || IndexRefusal::ListSignatureInvalid { url: url.into() };
        let (key_id, signature) = signature_pair(&response.headers).ok_or_else(invalid)?;
        let mut list = self
            .current()
            .ok()
            .flatten()
            .ok_or(IndexRefusal::KeyListRefreshFailed)?;
        let mut key = list.for_new(&Purpose::ReleaseIndex, key_id);
        if key
            .as_ref()
            .is_err_and(|error| error.kind == RefusalKind::UnknownKey)
            && !remaining().is_zero()
        {
            refresh_failed |= self.refresh(remaining(), true) == TrustKeysRefresh::Failed;
            list = self
                .current()
                .ok()
                .flatten()
                .ok_or(IndexRefusal::KeyListRefreshFailed)?;
            key = list.for_new(&Purpose::ReleaseIndex, key_id);
        }
        let key = key.map_err(|error| match error.kind {
            RefusalKind::UnknownKey => IndexRefusal::SigningKeyUnrecognized,
            _ => invalid(),
        })?;
        if refresh_failed && !report {
            return Err(IndexRefusal::KeyListRefreshFailed);
        }
        let index = verify_fresh_index_with_refusal(
            &response.body,
            signature,
            url,
            key.as_bytes(),
            now_ms,
            invalid,
        )?;
        Ok((
            SignedIndex {
                bytes: response.body,
                signature: signature.to_owned(),
                index,
            },
            refresh_failed,
        ))
    }
}

fn signature_pair(headers: &[(String, String)]) -> Option<(&str, &str)> {
    let names = [
        KEY_ID_HEADER,
        SIGNATURE_HEADER,
        NEXT_KEY_ID_HEADER,
        NEXT_SIGNATURE_HEADER,
    ];
    let mut values = [None; 4];
    for (name, value) in headers {
        if let Some(position) = names
            .iter()
            .position(|expected| name.eq_ignore_ascii_case(expected))
        {
            // Some header APIs combine repeated lines as one comma-separated value.
            if values[position].replace(value.as_str()).is_some()
                || value.is_empty()
                || value.contains(',')
            {
                return None;
            }
        }
    }
    match values {
        [Some(id), Some(sig), None, None] => Some((id, sig)),
        [Some(id), Some(_), Some(next_id), Some(next_sig)] if id != next_id => {
            Some((next_id, next_sig))
        }
        _ => None,
    }
}
