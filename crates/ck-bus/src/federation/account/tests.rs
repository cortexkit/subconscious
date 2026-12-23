use std::{collections::BTreeMap, sync::Mutex};

use async_trait::async_trait;
use nkeys::KeyPair;
use serde_json::json;
use tokio::sync::mpsc;

use crate::bootstrap::federation_account::*;
use crate::{
    bootstrap::{
        account_jwt::{decode_claims, verify_self_named_issuer},
        plane::{ConnectionEvent, PlaneError, SystemPlane},
        store::{AccountFile, AccountRecord, Store},
    },
    credentials::{roots::RootCredential, Credentials},
    federation::test_support::KeyVault,
};

const MACHINE: &str = "0123456789abcdef0123456789abcdef";

/// A directory resolver: stores every pushed account JWT by its subject.
#[derive(Default)]
struct Resolver {
    accounts: Mutex<BTreeMap<String, String>>,
    updates: Mutex<usize>,
}

#[async_trait]
impl SystemPlane for Resolver {
    async fn list_accounts(&self) -> Result<Vec<String>, PlaneError> {
        Ok(self.accounts.lock().unwrap().keys().cloned().collect())
    }

    async fn lookup(&self, account_public: &str) -> Result<Option<String>, PlaneError> {
        Ok(self.accounts.lock().unwrap().get(account_public).cloned())
    }

    async fn update(&self, jwt: &str) -> Result<(), PlaneError> {
        let claims = decode_claims(jwt).unwrap();
        *self.updates.lock().unwrap() += 1;
        self.accounts
            .lock()
            .unwrap()
            .insert(claims["sub"].as_str().unwrap().to_string(), jwt.to_string());
        Ok(())
    }

    async fn kick(&self, _server_id: &str, _client_id: u64) -> Result<(), PlaneError> {
        unreachable!("the federation account never kicks")
    }

    async fn watch_connections(
        &self,
        _account_public: &str,
    ) -> Result<mpsc::UnboundedReceiver<ConnectionEvent>, PlaneError> {
        unreachable!("the federation account never watches connections")
    }
}

fn credentials() -> (Credentials, KeyPair) {
    let vault = KeyVault::default();
    let signer = KeyPair::new_operator();
    let signer_public = signer.public_key();
    vault.mint(
        &RootCredential::OperatorSigner.credential_id().unwrap(),
        KeyPair::from_seed(&signer.seed().unwrap()).unwrap(),
    );
    (
        Credentials::new(std::sync::Arc::new(vault)),
        KeyPair::from_public_key(&signer_public).unwrap(),
    )
}

#[tokio::test]
async fn creates_the_account_once_with_jetstream_and_no_signing_key() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().to_path_buf());
    let resolver = Resolver::default();
    let (credentials, signer) = credentials();

    let account = ensure_federation_account(&resolver, &credentials, &store, MACHINE)
        .await
        .unwrap();
    assert!(account.starts_with('A'));
    assert_eq!(
        store.read_federation_account(),
        AccountFile::Present(AccountRecord {
            machine_id: MACHINE.to_string(),
            acct: format!("fed_{MACHINE}"),
            account_public: account.clone(),
        })
    );
    let jwt = resolver.lookup(&account).await.unwrap().unwrap();
    let claims = verify_self_named_issuer(&jwt).unwrap();
    assert_eq!(
        claims["iss"],
        signer.public_key(),
        "signed by the operator signer"
    );
    assert_eq!(claims["name"], format!("fed_{MACHINE}"));
    assert_eq!(claims["nats"]["signing_keys"], json!([]));
    for limit in ["mem_storage", "disk_storage", "streams", "consumer", "leaf"] {
        assert_eq!(claims["nats"]["limits"][limit], -1, "{limit}");
    }

    // A later process re-signs the same account and never re-keys it.
    let again = ensure_federation_account(&resolver, &credentials, &store, MACHINE)
        .await
        .unwrap();
    assert_eq!(again, account);
    assert_eq!(resolver.accounts.lock().unwrap().len(), 1);
    assert_eq!(*resolver.updates.lock().unwrap(), 2);
}

#[tokio::test]
async fn a_lost_record_adopts_the_servers_account_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().to_path_buf());
    let resolver = Resolver::default();
    let (credentials, _) = credentials();
    let first = ensure_federation_account(&resolver, &credentials, &store, MACHINE)
        .await
        .unwrap();
    std::fs::remove_file(store.federation_account_path()).unwrap();

    let adopted = ensure_federation_account(&resolver, &credentials, &store, MACHINE)
        .await
        .unwrap();
    assert_eq!(adopted, first);
    assert_eq!(resolver.accounts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_damaged_record_is_named_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().to_path_buf());
    std::fs::write(store.federation_account_path(), b"{not json").unwrap();
    let (credentials, _) = credentials();
    let refusal = ensure_federation_account(&Resolver::default(), &credentials, &store, MACHINE)
        .await
        .unwrap_err();
    assert!(
        refusal.message.contains("fed_account.json is damaged"),
        "{refusal}"
    );
    assert_eq!(
        std::fs::read(store.federation_account_path()).unwrap(),
        b"{not json"
    );
}

#[test]
fn the_rebuilt_claims_keep_the_servers_name_keys_and_import_and_date_after_it() {
    use crate::bootstrap::account_jwt::{AccountClaims, HandoffService};
    use crate::credentials::lifetime::JwtLifetime;

    let now = 1_800_000_000;
    let lifetime = JwtLifetime::default();
    let account_public = KeyPair::new_account().public_key();
    let box_account = KeyPair::new_account().public_key();
    let box_name = format!("box_{MACHINE}");
    let keys = vec![
        KeyPair::new_account().public_key(),
        KeyPair::new_account().public_key(),
    ];
    let fresh_user = KeyPair::new_user().public_key();
    let expired_user = KeyPair::new_user().public_key();
    let server = AccountClaims {
        account_public: account_public.clone(),
        name: format!("fed_{MACHINE}"),
        signing_keys: keys.clone(),
        revocations: BTreeMap::from([
            (fresh_user.clone(), now - 60),
            (expired_user.clone(), now - 30 * 24 * 3600),
            ("*".to_string(), now - 30 * 24 * 3600),
        ]),
        // Dated in the same second as the rebuild, so the rebuild must date itself later.
        issued_at: now,
        handoff: Some(HandoffService::Import {
            box_name: format!("box_{MACHINE}"),
            box_account: box_account.clone(),
        }),
    }
    .claims("OISSUER");

    let rebuilt = federation_claims_from_server(
        Some(&server),
        &account_public,
        "unused default",
        Some((box_name.as_str(), box_account.as_str())),
        crate::bootstrap::account_jwt::revocations(&server),
        now,
        lifetime,
    );
    assert_eq!(rebuilt.account_public, account_public);
    assert_eq!(rebuilt.name, format!("fed_{MACHINE}"));
    assert_eq!(rebuilt.signing_keys, keys, "both signing keys are kept");
    assert_eq!(
        rebuilt.handoff,
        Some(HandoffService::Import {
            box_name: format!("box_{MACHINE}"),
            box_account: box_account.clone(),
        })
    );
    assert_eq!(rebuilt.issued_at, now + 1);
    assert_eq!(
        rebuilt.revocations,
        BTreeMap::from([
            (fresh_user, now - 60),
            ("*".to_string(), now - 30 * 24 * 3600),
        ]),
        "only the expired user key is pruned"
    );
    // The rebuilt claims sign back to the server's own nats claims, revocations aside.
    let mut again = rebuilt.claims("OISSUER");
    let mut before = server.clone();
    again["nats"].as_object_mut().unwrap().remove("revocations");
    before["nats"]
        .as_object_mut()
        .unwrap()
        .remove("revocations");
    assert_eq!(again["nats"], before["nats"]);

    // A server JWT without the import gets none, and with no server JWT the default name
    // and no signing keys are used.
    let mut without_import = server.clone();
    without_import["nats"]
        .as_object_mut()
        .unwrap()
        .remove("imports");
    let rebuilt = federation_claims_from_server(
        Some(&without_import),
        &account_public,
        "unused default",
        Some((box_name.as_str(), box_account.as_str())),
        BTreeMap::new(),
        now,
        lifetime,
    );
    assert_eq!(rebuilt.handoff, None);
    let rebuilt = federation_claims_from_server(
        None,
        &account_public,
        "fed_default",
        Some((box_name.as_str(), box_account.as_str())),
        BTreeMap::new(),
        now,
        lifetime,
    );
    assert_eq!(rebuilt.name, "fed_default");
    assert!(rebuilt.signing_keys.is_empty());
    assert_eq!(rebuilt.handoff, None);
    assert_eq!(rebuilt.issued_at, now);
}

/// Whether the vault refused the key decides how soon the hand-off asks again.
#[tokio::test]
async fn a_refused_federation_key_is_told_apart_from_a_vault_that_is_not_ready() {
    for down in [false, true] {
        let vault = KeyVault::default();
        vault.down.store(down, std::sync::atomic::Ordering::SeqCst);
        let credentials = std::sync::Arc::new(Credentials::new(std::sync::Arc::new(vault)));
        let broker = crate::bootstrap::plane::NatsBroker::new(String::new(), credentials.clone());
        let dir = tempfile::tempdir().unwrap();
        let outcome = provision_fedout(
            &Resolver::default(),
            &broker,
            &credentials,
            &Store::new(dir.path().to_path_buf()),
            MACHINE,
        )
        .await;
        let Ok(Fedout::Waiting(error)) = outcome else {
            panic!("the account needs its signing key");
        };
        assert_eq!(error.refused, !down, "{error}");
    }
}
