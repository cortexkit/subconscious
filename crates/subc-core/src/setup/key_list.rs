use std::{
    io::ErrorKind,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

use cortexkit_trust::{
    Accepted, FileStore, KeyListState, Purpose, RefusalKind, StoreError, TrustError, TrustRoot,
    VerifiedKeyList, VerifyingKey, MAX_ENVELOPE_BYTES,
};
use sha2::{Digest, Sha256};
use subc_daemon::bootstrap::{KeyListReadError, KeyListSource};
use subc_protocol::session::TrustKeysRefresh;

use super::release_index::{
    key_list_http, verify_fresh_index_with_refusal, IndexRefusal, SignedIndex,
    INSTALL_INDEX_DEADLINE, SIGNATURE_HEADER,
};

pub(super) const INSTALL_REFUSAL: &str =
    "Could not refresh the CortexKit signing keys; nothing was installed. Retry when online.";
pub const REFRESH_WARNING: &str = "Could not refresh the CortexKit signing keys.";
const KEY_LIST_PATH: &str = "/.well-known/cortexkit-keys.json";
const LOCK_TIMEOUT: Duration = Duration::from_millis(250);
const REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const ROOT_ID: &str = "fleet-test-root-1";
const KEY_ID_HEADER: &str = "X-CortexKit-Signature-Key-Id";
const NEXT_SIGNATURE_HEADER: &str = "X-CortexKit-Next-Signature-Ed25519";
const NEXT_KEY_ID_HEADER: &str = "X-CortexKit-Next-Signature-Key-Id";

#[derive(Debug)]
struct Fetcher {
    data_dir: PathBuf,
    root: TrustRoot,
    bundle: Option<Vec<u8>>,
    url: String,
    coordinator: Mutex<Coordinator>,
}

// The daemon runs `ck upgrade --check --report` in a child process. The daemon
// and its child can each fetch, but FileStore rechecks the committed list under lock.
#[derive(Debug, Default)]
struct Coordinator {
    in_flight: Option<Arc<Flight>>,
    last_limited: Option<(Instant, TrustKeysRefresh)>,
}

#[derive(Debug, Default)]
struct Flight {
    limited: AtomicBool,
    result: Mutex<Option<TrustKeysRefresh>>,
    complete: Condvar,
}

impl Fetcher {
    fn new(data_dir: PathBuf, root: TrustRoot, bundle: Option<Vec<u8>>, base_url: &str) -> Self {
        Self {
            data_dir,
            root,
            bundle,
            url: format!("{}{KEY_LIST_PATH}", base_url.trim_end_matches('/')),
            coordinator: Mutex::default(),
        }
    }

    fn open(&self, bootstrap: bool) -> Result<KeyListState<FileStore>, TrustError> {
        if !self.data_dir.is_absolute() {
            return Err(TrustError::LocalStateDamaged);
        }
        if bootstrap && !self.data_dir.exists() {
            super::file_modes::create_private_directory(&self.data_dir)
                .map_err(|_| TrustError::LocalStateDamaged)?;
        }
        let bundle = self.bundle.as_deref().filter(|_| bootstrap);
        let store =
            FileStore::new(&self.data_dir, self.root.clone(), LOCK_TIMEOUT).map_err(|error| {
                match error {
                    StoreError::Busy => TrustError::Busy,
                    _ => TrustError::LocalStateDamaged,
                }
            })?;
        KeyListState::open(self.root.clone(), store, bundle.as_slice())
    }

    fn current(&self) -> Result<Option<VerifiedKeyList>, TrustError> {
        if !self.data_dir.is_absolute() {
            return Err(TrustError::LocalStateDamaged);
        }
        match self.data_dir.symlink_metadata() {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(TrustError::LocalStateDamaged),
            Ok(_) => (),
        }
        self.open(false)?
            .current()
            .map(|list| list.cloned())
            .map_err(|_| TrustError::LocalStateDamaged)
    }

    fn refresh(&self, deadline: Duration, limited: bool) -> TrustKeysRefresh {
        let mut coordinator = self.coordinator.lock().unwrap();
        if let Some(flight) = coordinator.in_flight.clone() {
            if limited {
                flight.limited.store(true, Ordering::Relaxed);
            }
            drop(coordinator);
            let (result, _) = flight
                .complete
                .wait_timeout_while(flight.result.lock().unwrap(), deadline, |result| {
                    result.is_none()
                })
                .unwrap();
            return result.unwrap_or(TrustKeysRefresh::Failed);
        }
        if limited {
            if let Some((at, outcome)) = coordinator.last_limited {
                if at.elapsed() < REFRESH_INTERVAL {
                    return match outcome {
                        TrustKeysRefresh::Failed => TrustKeysRefresh::Failed,
                        _ => TrustKeysRefresh::Unchanged,
                    };
                }
            }
        }
        let flight = Arc::new(Flight {
            limited: AtomicBool::new(limited),
            ..Flight::default()
        });
        coordinator.in_flight = Some(flight.clone());
        drop(coordinator);

        let result = match self.refresh_once(deadline) {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(%error, "could not refresh the CortexKit signing keys");
                TrustKeysRefresh::Failed
            }
        };
        let mut coordinator = self.coordinator.lock().unwrap();
        if flight.limited.load(Ordering::Relaxed) {
            coordinator.last_limited = Some((Instant::now(), result));
        }
        *flight.result.lock().unwrap() = Some(result);
        flight.complete.notify_all();
        coordinator.in_flight = None;
        result
    }

    fn refresh_once(&self, deadline: Duration) -> Result<TrustKeysRefresh, String> {
        let mut state = self.open(true).map_err(|error| error.to_string())?;
        let tag_sent = state
            .current()
            .map_err(|error| error.to_string())?
            .map(envelope_tag);
        let response = key_list_http::get(
            &self.url,
            deadline,
            tag_sent.as_deref(),
            Some(MAX_ENVELOPE_BYTES),
        )?;
        match response.status {
            200 => match state
                .accept(&response.body)
                .map_err(|error| error.to_string())?
            {
                Accepted::Advanced { .. } => Ok(TrustKeysRefresh::Advanced),
                Accepted::Unchanged => Ok(TrustKeysRefresh::Unchanged),
            },
            304 => match (tag_sent, self.current().map_err(|error| error.to_string())?) {
                (Some(tag), Some(current)) if envelope_tag(&current) == tag => {
                    Ok(TrustKeysRefresh::Unchanged)
                }
                _ => Err("HTTP 304 does not match a verified stored key list".into()),
            },
            status => Err(format!("unexpected key list HTTP status {status}")),
        }
    }
}

fn envelope_tag(list: &VerifiedKeyList) -> String {
    format!("\"{:x}\"", Sha256::digest(list.envelope_bytes()))
}

impl KeyListSource for Fetcher {
    fn local(&self) -> Result<Option<String>, KeyListReadError> {
        let list = self.current().map_err(|error| match error {
            TrustError::Busy => KeyListReadError::Busy,
            _ => KeyListReadError::LocalStateDamaged,
        })?;
        list.map(|list| {
            String::from_utf8(list.envelope_bytes().to_vec())
                .map_err(|_| KeyListReadError::LocalStateDamaged)
        })
        .transpose()
    }

    fn refresh(&self) -> (Option<String>, TrustKeysRefresh) {
        let result = self.refresh(INSTALL_INDEX_DEADLINE, true);
        match self.local() {
            Ok(Some(envelope)) => (Some(envelope), result),
            Ok(None) | Err(_) => (None, TrustKeysRefresh::Failed),
        }
    }
}

fn system_fetcher() -> Result<Arc<Fetcher>, String> {
    static FETCHER: OnceLock<Result<Arc<Fetcher>, String>> = OnceLock::new();
    FETCHER
        .get_or_init(|| {
            let base = std::env::var("CK_TEST_KEY_LIST_BASE_URL")
                .unwrap_or_else(|_| "https://cortexkit.io".into());
            Ok(Arc::new(Fetcher::new(
                super::data_directory()?,
                test_root(),
                Some(test_bundle().to_vec()),
                &base,
            )))
        })
        .clone()
}

fn test_root() -> TrustRoot {
    TrustRoot {
        key_id: ROOT_ID.into(),
        public_key: VerifyingKey::from_bytes(&hex_literal::hex!(
            "b75f0987501925fdea108243c41869549772979c69bc2a37daf310a7f95d1899"
        ))
        .expect("valid fleet test root"),
    }
}

fn test_bundle() -> &'static [u8] {
    // `envelopes.roles` from the test vectors in the cortexkit-trust crate
    // (tests/vectors/fleet-keys-v1/vectors.json).
    include_str!("key_list/test-bundle.json")
        .trim_end_matches('\n')
        .as_bytes()
}

pub fn initialize_key_list() -> Result<(), String> {
    system_fetcher()?
        .open(true)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

pub fn daemon_key_list_source() -> Result<Arc<dyn KeyListSource>, String> {
    let fetcher = system_fetcher()?;
    // Keep serving the operation on a damaged store, so a failed refresh
    // still reaches modules as an explicit refusal to install.
    if let Err(error) = fetcher.open(true) {
        tracing::warn!(%error, "could not open the CortexKit signing key list");
    }
    Ok(fetcher)
}

pub(super) fn system_index(
    url: &str,
    deadline: Duration,
    now_ms: u64,
    report: bool,
) -> Result<(SignedIndex, bool), IndexRefusal> {
    let fetcher = system_fetcher().map_err(|error| {
        tracing::warn!(%error, "could not open the CortexKit signing key list");
        IndexRefusal::KeyListRefreshFailed
    })?;
    fetcher.index(url, deadline, now_ms, report)
}

impl Fetcher {
    fn index(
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

#[cfg(test)]
mod tests;
