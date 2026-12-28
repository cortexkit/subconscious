use std::time::Duration;

use cortexkit_trust::VerifiedKeyList;
use subc_daemon::release_trust;

use super::{system_fetcher, Fetcher};
use crate::setup::release_index::{verify_fresh_index, IndexRefusal, Signatures, SignedIndex};

pub(in crate::setup) fn verify_system(
    bytes: Vec<u8>,
    signatures: Signatures,
    url: &str,
    now_ms: u64,
    remaining: Duration,
) -> Result<SignedIndex, IndexRefusal> {
    let fetcher = system_fetcher().unwrap_or_else(|error| {
        tracing::warn!(%error, "could not locate the CortexKit signing key store");
        None
    });
    verify_with_fetcher(
        fetcher.as_deref(),
        bytes,
        signatures,
        url,
        now_ms,
        remaining,
    )
}

pub(super) fn verify_with_fetcher(
    fetcher: Option<&Fetcher>,
    bytes: Vec<u8>,
    signatures: Signatures,
    url: &str,
    now_ms: u64,
    remaining: Duration,
) -> Result<SignedIndex, IndexRefusal> {
    let result = |list: &VerifiedKeyList| {
        let keys = release_trust::active_keys(list);
        verify_fresh_index(&bytes, &signatures, url, &keys, now_ms)
    };
    let index = if let Some(fetcher) = fetcher {
        let list = || {
            let bundle = fetcher
                .bundle
                .as_deref()
                .expect("release key list has a bundle");
            release_trust::local_or_bundled(Some(&fetcher.data_dir), &fetcher.root, bundle)
        };
        match result(&list()) {
            Err(IndexRefusal::SignatureInvalid { .. }) if !remaining.is_zero() => {
                fetcher.refresh(remaining, true);
                result(&list())?
            }
            initial => initial?,
        }
    } else {
        let (root, envelope) = release_trust::bundled();
        result(&release_trust::local_or_bundled(None, &root, envelope))?
    };
    Ok(signatures.with_index(bytes, index))
}
