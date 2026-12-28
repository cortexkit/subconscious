//! The signed list of CortexKit's signing keys on this computer.
//!
//! The service keeps the newest list that `cortexkit.io` has served, in the
//! data folder where programs that check signatures read it, and gives it to
//! those that ask. Nobody trusts the service for it: every reader checks the
//! root's signature itself.
//!
//! `ck` doesn't use the list for the list of releases yet; see [`index`].

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

use cortexkit_trust::{
    verify, Accepted, FileStore, KeyListState, StoreError, TrustError, TrustRoot, VerifiedKeyList,
    VerifyingKey, MAX_ENVELOPE_BYTES,
};
use sha2::{Digest, Sha256};
use subc_daemon::bootstrap::{KeyListReadError, KeyListSource};
use subc_protocol::session::TrustKeysRefresh;

use super::{
    inventory::Inventory,
    release_index::{key_list_http, INSTALL_INDEX_DEADLINE},
};

#[cfg(all(feature = "key-list", feature = "test-support"))]
pub(super) mod index;

const KEY_LIST_PATH: &str = "/.well-known/cortexkit-keys.json";
const LOCK_TIMEOUT: Duration = Duration::from_millis(250);
const REFRESH_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug)]
struct Fetcher {
    data_dir: PathBuf,
    root: TrustRoot,
    bundle: Option<Vec<u8>>,
    url: String,
    coordinator: Mutex<Coordinator>,
}

#[derive(Debug, Default)]
struct Coordinator {
    in_flight: Option<Arc<Flight>>,
    last_limited: Option<(Instant, TrustKeysRefresh)>,
    /// Each check for updates refreshes the list, so a computer without internet
    /// would write the same line every ten minutes.
    failed_before: bool,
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
        KeyListState::open(self.root.clone(), self.store()?, bundle.as_slice())
    }

    fn store(&self) -> Result<FileStore, TrustError> {
        FileStore::new(&self.data_dir, self.root.clone(), LOCK_TIMEOUT).map_err(|error| match error
        {
            StoreError::Busy => TrustError::Busy,
            _ => TrustError::LocalStateDamaged,
        })
    }

    /// Replaces a damaged list with the server's. Without it, no program on this
    /// computer would accept any key ever again. The library refuses a list that
    /// is older than what the damaged files still say.
    fn repair(&self, deadline: Duration) -> Result<TrustKeysRefresh, String> {
        let mut state = KeyListState::open_for_repair(
            self.root.clone(),
            self.store().map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        let oldest = self
            .bundle
            .as_deref()
            .map_or(Ok(1), |bundle| {
                verify(bundle, &self.root).map(|list| list.seq())
            })
            .map_err(|error| error.to_string())?;
        let response = key_list_http::get(&self.url, deadline, None, Some(MAX_ENVELOPE_BYTES))?;
        if response.status != 200 {
            return Err(format!(
                "unexpected key list HTTP status {}",
                response.status
            ));
        }
        state
            .repair(&response.body, oldest)
            .map_err(|error| error.to_string())?;
        tracing::warn!("replaced the damaged list of CortexKit signing keys with the server's");
        Ok(TrustKeysRefresh::Advanced)
    }

    /// Where the list and its lock are.
    fn folder(&self) -> PathBuf {
        self.data_dir.join("trust").join(&self.root.key_id)
    }

    /// Whether this computer may get its first list now.
    fn may_begin(&self) -> bool {
        self.folder().exists() || !a_list_would_stop_harness_updates(&self.data_dir)
    }

    /// Stores the list that came with this program, unless a newer one is there.
    fn bootstrap(&self) -> Result<(), TrustError> {
        if self.may_begin() {
            self.open(true)?;
        }
        Ok(())
    }

    fn current(&self) -> Result<Option<VerifiedKeyList>, TrustError> {
        if !self.data_dir.is_absolute() {
            return Err(TrustError::LocalStateDamaged);
        }
        // Opening the store creates its folder, and a folder without a list
        // means that no key counts.
        match self.folder().symlink_metadata() {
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

        let outcome = self.refresh_once(deadline);
        let mut coordinator = self.coordinator.lock().unwrap();
        let failed_before = std::mem::replace(&mut coordinator.failed_before, outcome.is_err());
        let result = match outcome {
            Ok(result) => result,
            Err(error) => {
                if failed_before {
                    tracing::debug!(%error, "still no newer CortexKit signing keys");
                } else {
                    tracing::warn!(%error, "could not refresh the CortexKit signing keys");
                }
                TrustKeysRefresh::Failed
            }
        };
        if flight.limited.load(Ordering::Relaxed) {
            coordinator.last_limited = Some((Instant::now(), result));
        }
        *flight.result.lock().unwrap() = Some(result);
        flight.complete.notify_all();
        coordinator.in_flight = None;
        result
    }

    fn refresh_once(&self, deadline: Duration) -> Result<TrustKeysRefresh, String> {
        if !self.may_begin() {
            return Err("Third-Party Harnesses has to be updated first".into());
        }
        let mut state = match self.open(true) {
            Err(TrustError::LocalStateDamaged) => return self.repair(deadline),
            opened => opened.map_err(|error| error.to_string())?,
        };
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

/// This computer's list. A build for tests has one only when the test names the
/// server: it knows neither CortexKit's root key nor its server.
#[cfg(feature = "test-support")]
fn system_fetcher() -> Result<Option<Arc<Fetcher>>, String> {
    std::env::var("CK_TEST_KEY_LIST_BASE_URL").map_or(Ok(None), |base| {
        static FETCHER: OnceLock<Result<Arc<Fetcher>, String>> = OnceLock::new();
        FETCHER
            .get_or_init(|| {
                let (root, bundle) = (test_root(), test_bundle().to_vec());
                let data_dir = super::data_directory()?;
                Ok(Arc::new(Fetcher::new(data_dir, root, Some(bundle), &base)))
            })
            .clone()
            .map(Some)
    })
}

#[cfg(not(feature = "test-support"))]
fn system_fetcher() -> Result<Option<Arc<Fetcher>>, String> {
    static FETCHER: OnceLock<Result<Arc<Fetcher>, String>> = OnceLock::new();
    FETCHER
        .get_or_init(|| {
            let (root, bundle) = (fleet_root(), fleet_bundle().to_vec());
            let (data_dir, base) = (super::data_directory()?, "https://cortexkit.io");
            Ok(Arc::new(Fetcher::new(data_dir, root, Some(bundle), base)))
        })
        .clone()
        .map(Some)
}

/// The key that signs CortexKit's lists of signing keys. Its private half is
/// kept offline.
#[cfg(any(test, not(feature = "test-support")))]
fn fleet_root() -> TrustRoot {
    TrustRoot {
        key_id: "fleet-root-1".into(),
        public_key: VerifyingKey::from_bytes(&hex_literal::hex!(
            "b55bb510e0e1b51dd5d28d1e0d9b2770d59b35daea641fb52e3cd90cb39742db"
        ))
        .expect("valid fleet root"),
    }
}

/// The first list, exactly as `cortexkit.io` serves it, for a computer that
/// can't ask the server yet. A list from the server replaces it.
#[cfg(any(test, not(feature = "test-support")))]
fn fleet_bundle() -> &'static [u8] {
    include_bytes!("key_list/fleet-root-1.json")
}

#[cfg(any(test, feature = "test-support"))]
fn test_root() -> TrustRoot {
    TrustRoot {
        key_id: "fleet-test-root-1".into(),
        public_key: VerifyingKey::from_bytes(&hex_literal::hex!(
            "b75f0987501925fdea108243c41869549772979c69bc2a37daf310a7f95d1899"
        ))
        .expect("valid fleet test root"),
    }
}

#[cfg(any(test, feature = "test-support"))]
fn test_bundle() -> &'static [u8] {
    // `envelopes.roles` from the test vectors in the cortexkit-trust crate
    // (tests/vectors/fleet-keys-v1/vectors.json).
    include_str!("key_list/test-bundle.json")
        .trim_end_matches('\n')
        .as_bytes()
}

/// Whether Third-Party Harnesses 0.1.0 is installed, or nobody can tell.
///
/// From the moment the list's folder exists, that version accepts no list of
/// harness versions any more, because it can't read this list. Then nobody can
/// set up or update Claude Code, OpenCode or Antigravity. So a first list
/// waits until the module is updated or gone. A folder that exists stays: it is
/// what keeps a withdrawn key withdrawn.
fn a_list_would_stop_harness_updates(data_dir: &Path) -> bool {
    let manifest = data_dir.join("installer-manifest.json");
    let platform = super::model::PlatformObservation::current().to_string();
    let Ok(inventory) = Inventory::load_snapshot(manifest, &platform) else {
        return true;
    };
    let program =
        super::components::desired_binary_path(&data_dir.join("bin"), "ck-thalamus-harness");
    super::upgrade::inventory_string(&inventory, &program, "version").is_some_and(|version| {
        semver::Version::parse(version.trim_start_matches('v'))
            .map_or(true, |version| version < semver::Version::new(0, 1, 1))
    })
}

pub fn daemon_key_list_source() -> Result<Option<Arc<dyn KeyListSource>>, String> {
    let Some(fetcher) = system_fetcher()? else {
        return Ok(None);
    };
    // Keep serving the operation on a damaged store, so a failed refresh
    // still reaches modules as an explicit refusal to install.
    if let Err(error) = fetcher.bootstrap() {
        tracing::warn!(%error, "could not open the CortexKit signing key list");
    }
    Ok(Some(fetcher))
}

#[cfg(test)]
mod tests;
