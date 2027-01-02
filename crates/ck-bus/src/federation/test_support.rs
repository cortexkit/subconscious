//! Test doubles shared by the federation unit tests.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

use async_trait::async_trait;
use nkeys::KeyPair;
use tokio::sync::Notify;

use crate::credentials::{
    roots::RootCredential,
    vault::{Retry, VaultError, VaultSigning},
    wire::{key_id_for, VaultPublicKey, VaultSignature},
};

/// A vault holding throwaway Ed25519 keys by credential id.
#[derive(Default)]
pub struct KeyVault {
    keys: Mutex<HashMap<String, KeyPair>>,
    pub down: AtomicBool,
    /// The code of every refusal while the vault signs and replaces nothing, for example
    /// `vault_locked`. It still answers with public keys.
    pub refuses: Mutex<Option<&'static str>>,
    /// Whether the vault can replace the hub's TLS key, and how often it did.
    pub can_rotate: AtomicBool,
    pub rotations: AtomicUsize,
    pub next_tls: Mutex<Option<KeyPair>>,
    /// Pause one key read: tell the test it began, then wait for the test to release it.
    pub pause_public: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
    pub calls: Mutex<Vec<String>>,
}

impl KeyVault {
    /// Creates, or replaces, the key under `credential_id` and returns its nkey string.
    pub fn mint(&self, credential_id: &str, pair: KeyPair) -> String {
        let public = pair.public_key();
        self.keys
            .lock()
            .unwrap()
            .insert(credential_id.to_string(), pair);
        public
    }

    /// Refuses every key from now on, as after their grants are removed.
    #[allow(dead_code)] // The hub module rig mounts this file and removes no grant.
    pub fn forget(&self) {
        self.keys.lock().unwrap().clear();
    }

    pub fn raw_public(&self, credential_id: &str) -> [u8; 32] {
        let keys = self.keys.lock().unwrap();
        nkeys::from_public_key(&keys[credential_id].public_key())
            .unwrap()
            .1
    }

    fn unavailable(&self) -> Result<(), VaultError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(VaultError::Route {
                code: Some("target_unavailable".to_string()),
                retry: Retry::Retryable,
                message: "the test vault is down".to_string(),
            });
        }
        Ok(())
    }

    fn refused(&self) -> Result<(), VaultError> {
        if let Some(code) = *self.refuses.lock().unwrap() {
            return Err(VaultError::Refused {
                code: code.to_string(),
                class: Some("transient".to_string()),
            });
        }
        Ok(())
    }
}

#[async_trait]
impl VaultSigning for KeyVault {
    async fn sign(
        &self,
        credential_id: &str,
        payload: &[u8],
    ) -> Result<VaultSignature, VaultError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("sign {credential_id}"));
        self.unavailable()?;
        self.refused()?;
        let keys = self.keys.lock().unwrap();
        let pair = keys
            .get(credential_id)
            .ok_or_else(|| VaultError::RootKeyUnreachable {
                credential_id: credential_id.to_string(),
            })?;
        let signature: [u8; 64] = pair.sign(payload).unwrap().try_into().unwrap();
        let public = nkeys::from_public_key(&pair.public_key()).unwrap().1;
        Ok(VaultSignature {
            signature,
            key_id: key_id_for(&public),
        })
    }

    async fn public_key(&self, credential_id: &str) -> Result<VaultPublicKey, VaultError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("public_key {credential_id}"));
        let pause = self.pause_public.lock().unwrap().take();
        if let Some((began, release)) = pause {
            began.notify_one();
            release.notified().await;
        }
        self.unavailable()?;
        let keys = self.keys.lock().unwrap();
        let pair = keys
            .get(credential_id)
            .ok_or_else(|| VaultError::RootKeyUnreachable {
                credential_id: credential_id.to_string(),
            })?;
        let public = nkeys::from_public_key(&pair.public_key()).unwrap().1;
        Ok(VaultPublicKey {
            public,
            key_id: key_id_for(&public),
        })
    }

    async fn can_rotate_hub_tls(&self) -> Result<bool, VaultError> {
        self.unavailable()?;
        Ok(self.can_rotate.load(Ordering::SeqCst))
    }

    async fn rotate_hub_tls(&self, expected: &[u8; 32]) -> Result<VaultPublicKey, VaultError> {
        let id = RootCredential::BusHubTls.credential_id().unwrap();
        self.calls.lock().unwrap().push(format!("rotate {id}"));
        self.unavailable()?;
        self.refused()?;
        if self.raw_public(&id) == *expected {
            let pair = self
                .next_tls
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(KeyPair::new_user);
            self.mint(&id, pair);
            self.rotations.fetch_add(1, Ordering::SeqCst);
        }
        let public = self.raw_public(&id);
        Ok(VaultPublicKey {
            public,
            key_id: key_id_for(&public),
        })
    }
}
