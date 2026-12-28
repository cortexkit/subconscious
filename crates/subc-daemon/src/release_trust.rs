//! Local trust for CortexKit release lists, shared by setup and the service.

use std::{
    io::ErrorKind,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use cortexkit_release_index::{
    kept::{self, KeptPairWithNext, ReadError, SettledError, VerifiedPair},
    verify_and_parse_with_key, ReleaseIndex, VerifyError,
};
use cortexkit_trust::{
    check_successor, verify, FileStore, KeyListStore, Loaded, Purpose, StoreError, TrustError,
    TrustRoot, VerifiedKeyList, VerifyingKey,
};

pub const LOCK_TIMEOUT: Duration = Duration::from_millis(250);

#[cfg(any(test, not(feature = "test-support")))]
fn fleet() -> (TrustRoot, &'static [u8]) {
    let root = TrustRoot {
        key_id: "fleet-root-1".into(),
        public_key: VerifyingKey::from_bytes(&hex_literal::hex!(
            "b55bb510e0e1b51dd5d28d1e0d9b2770d59b35daea641fb52e3cd90cb39742db"
        ))
        .expect("valid fleet root"),
    };
    (root, include_bytes!("release_trust/fleet-root-1.json"))
}

/// The pinned root and its signed list for a computer with no usable store.
pub fn bundled() -> (TrustRoot, &'static [u8]) {
    #[cfg(not(feature = "test-support"))]
    return fleet();
    #[cfg(feature = "test-support")]
    {
        let root = TrustRoot {
            key_id: "fleet-test-root-1".into(),
            public_key: VerifyingKey::from_bytes(&hex_literal::hex!(
                "b75f0987501925fdea108243c41869549772979c69bc2a37daf310a7f95d1899"
            ))
            .expect("valid fleet test root"),
        };
        let envelope = include_str!("release_trust/test-bundle.json");
        (root, envelope.trim_end_matches('\n').as_bytes())
    }
}

/// Read a store that already exists. The library takes its usual lock and can
/// finish an interrupted write, but looking for a list must not begin a store.
pub fn local(install: &Path, root: &TrustRoot) -> Result<Option<VerifiedKeyList>, TrustError> {
    if !install.is_absolute() {
        return Err(TrustError::LocalStateDamaged);
    }
    match install.join("trust").join(&root.key_id).symlink_metadata() {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(TrustError::LocalStateDamaged),
        Ok(_) => (),
    }
    let store_error = |error| match error {
        StoreError::Busy => TrustError::Busy,
        _ => TrustError::LocalStateDamaged,
    };
    let store = FileStore::new(install, root.clone(), LOCK_TIMEOUT).map_err(store_error)?;
    match store.load().map_err(store_error)? {
        Loaded::Empty => Ok(None),
        Loaded::Record(envelope) => verify(&envelope, root).map(Some),
    }
}

/// The newer verified list, without contacting the server or replacing files.
pub fn local_or_bundled(
    install: Option<&Path>,
    root: &TrustRoot,
    envelope: &[u8],
) -> VerifiedKeyList {
    let bundled = || verify(envelope, root).expect("valid bundled signing key list");
    if let Some(install) = install {
        match local(install, root) {
            Ok(Some(stored)) => {
                let fallback = bundled();
                if stored.seq() < fallback.seq() {
                    return fallback;
                }
                match check_successor(&fallback, &stored) {
                    Ok(_) => return stored,
                    Err(error) => note_unreadable(&error),
                }
                return fallback;
            }
            Ok(None) => (),
            Err(error) => note_unreadable(&error),
        }
    }
    bundled()
}

fn note_unreadable(error: &TrustError) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        tracing::warn!(%error, "could not read the stored CortexKit signing keys; using the built-in list");
    }
}

/// Tests that use their own release key predate the signed test key list. An
/// explicitly configured key-list test always uses the list instead.
#[cfg(feature = "test-support")]
pub fn fixture_key() -> Option<[u8; 32]> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    if std::env::var_os("CK_TEST_KEY_LIST_BASE_URL").is_some() {
        return None;
    }
    STANDARD
        .decode(std::env::var("CK_TEST_RELEASE_INDEX_PUBKEY").ok()?)
        .ok()?
        .try_into()
        .ok()
}

/// Try both signatures against the caller's eligible keys. A malformed
/// signature cannot authenticate anything; HTTP callers also validate headers
/// before calling this because a malformed header invalidates that response.
pub fn verify_release(
    bytes: &[u8],
    signature: &str,
    next_signature: Option<&str>,
    keys: &[[u8; 32]],
) -> Result<ReleaseIndex, VerifyError> {
    for key in keys {
        for signature in std::iter::once(signature).chain(next_signature) {
            match verify_and_parse_with_key(bytes, signature, key) {
                Err(VerifyError::SignatureInvalid) => (),
                result => return result,
            }
        }
    }
    Err(VerifyError::SignatureInvalid)
}

pub fn active_keys(list: &VerifiedKeyList) -> Vec<[u8; 32]> {
    let test = std::iter::once(cortexkit_release_index::RELEASE_INDEX_PUBKEY);
    test.chain(
        list.active(&Purpose::ReleaseIndex)
            .map(|(_, key)| key.to_bytes()),
    )
    .collect()
}

fn kept_keys(list: &VerifiedKeyList) -> Vec<[u8; 32]> {
    let test = std::iter::once(cortexkit_release_index::RELEASE_INDEX_PUBKEY);
    test.chain(
        list.release_index_for_kept()
            .map(|(_, key)| key.to_bytes()),
    )
    .collect()
}

#[cfg(all(test, feature = "test-support"))]
thread_local! {
    static TEST_BUNDLE: std::cell::OnceCell<(TrustRoot, Vec<u8>)> = const { std::cell::OnceCell::new() };
}

/// Let one test thread exercise real store reads without a production root override.
#[cfg(all(test, unix, feature = "test-support"))]
pub(crate) fn set_test_bundle(root: TrustRoot, envelope: Vec<u8>) {
    TEST_BUNDLE.with(|bundle| bundle.set((root, envelope)).unwrap());
}

/// Take one trust snapshot for a read of one or more kept generations.
pub fn keys_for_kept(release_dir: &Path) -> Vec<[u8; 32]> {
    #[cfg(all(test, feature = "test-support"))]
    if let Some(keys) = TEST_BUNDLE.with(|bundle| {
        let (root, envelope) = bundle.get()?;
        Some(kept_keys(&local_or_bundled(
            release_dir.parent(),
            root,
            envelope,
        )))
    }) {
        return keys;
    }
    #[cfg(feature = "test-support")]
    if let Some(key) = fixture_key() {
        return vec![key];
    }
    let (root, envelope) = bundled();
    kept_keys(&local_or_bundled(release_dir.parent(), &root, envelope))
}

pub fn verify_kept(
    pair: &KeptPairWithNext,
    keys: &[[u8; 32]],
) -> Result<ReleaseIndex, VerifyError> {
    verify_release(
        &pair.primary.bytes,
        &pair.primary.signature,
        pair.next_signature.as_deref(),
        keys,
    )
}

pub(crate) fn read_current(release_dir: &Path) -> Result<VerifiedPair, ReadError> {
    let (generation, pair) = kept::read_current_with_next(release_dir)?;
    let index =
        verify_kept(&pair, &keys_for_kept(release_dir)).map_err(SettledError::Verification)?;
    Ok(VerifiedPair {
        generation,
        bytes: pair.primary.bytes,
        signature: pair.primary.signature,
        index,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use cortexkit_test_support::ScratchDir;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn bundled_fleet_release_key_matches_the_previous_ck_key() {
        let (root, envelope) = fleet();
        let list = verify(envelope, &root).unwrap();
        assert_eq!(list.seq(), 1);
        assert_eq!(
            active_keys(&list),
            [cortexkit_release_index::RELEASE_INDEX_PUBKEY]
        );
        #[cfg(feature = "test-support")]
        assert!(verify(envelope, &bundled().0).is_err());
    }

    #[test]
    fn a_kept_sidecar_must_prove_the_exact_index_but_is_not_required() {
        let dir = ScratchDir::new("kept-release-signatures");
        let bytes = br#"{"schema":1,"channel":"alpha","generated_at_ms":12,"components":{}}"#;
        let older = br#"{"schema":1,"channel":"alpha","generated_at_ms":11,"components":{}}"#;
        let trusted = SigningKey::from_bytes(&[0x42; 32]);
        let other = SigningKey::from_bytes(&[0x43; 32]);
        let sign = |key: &SigningKey, bytes: &[u8]| STANDARD.encode(key.sign(bytes).to_bytes());
        let keys = [trusted.verifying_key().to_bytes()];
        let primary = sign(&trusted, bytes);
        let unknown = sign(&other, bytes);
        let stale = sign(&trusted, older);
        for (primary, sidecar, accepted) in [
            (&primary, Some(stale.as_str()), true),
            (&primary, Some("truncated"), true),
            (&unknown, Some(stale.as_str()), false),
            (&unknown, Some(unknown.as_str()), false),
            (&unknown, Some(sign(&trusted, bytes).as_str()), true),
        ] {
            let generation =
                kept::stage_generation_with_next(&dir, bytes, primary, sidecar).unwrap();
            let pair = kept::read_generation_with_next(&dir, &generation).unwrap();
            assert_eq!(verify_kept(&pair, &keys).is_ok(), accepted);
        }
    }
}
