//! Hub area tests: setup, the four ops and removal, against fakes for callosum, the hub
//! instance and the vault.

use std::{
    cell::RefCell,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use async_trait::async_trait;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use cortexkit_bus_naming::federation::{BoxId, HubName};
use nkeys::KeyPair;
use serde_json::{json, Value};
use subc_client_rs::HandlerOutcome;
use subc_protocol::{manifest::ModuleManifest, Principal};
use tokio::{
    sync::{mpsc, Notify},
    time::Instant,
};

use super::{
    area::{issued, HubArea, HubDeps, HubFiles, HubTiming},
    cert::{certificate_public_key, spki_sha256_hex},
    conf::{admin_port, port_is_free, with_admin_port, HubPorts, HUB_ADMIN_PORT, HUB_LEAF_PORT},
    devices::Devices,
    grant::leaf_permissions,
    handler::{advertise, forwarded_computer, query, Caller},
    hub_share, issue_code,
    record::{self, HubRecord, RecordFile},
    seams::{HubServer, HubStream, OwnMachine, PairedDevices, ReleaseConnection},
    tls_code,
};
use crate::{
    bootstrap::account_jwt::{decode_claims, verify_self_named_issuer},
    credentials::{
        nkey::{encode_public, NkeyRole},
        refusal::KeyFailure,
        roots::RootCredential,
        vault::VaultError,
    },
    federation::{
        leaf::{
            hub::HubView,
            seams::{BridgeRefusal, Callosum, LocalHub},
        },
        test_support::KeyVault,
    },
};

mod memory;
/// A computer that becomes the hub again.
mod renewal;

const HUB_FP: &str = "11111111111111111111111111111111";
const PEER_FP: &str = "648aa5c579fb30f38af744d97d6ec840";
const PEER_BOX: &str = "fedcba9876543210fedcba9876543210";
const PHONE_FP: &str = "72cd6e8422c407fb6d098690f1130b7d";
const OWN_BOX: &str = "0123456789abcdef0123456789abcdef";

struct NoCallosum;

#[async_trait]
impl Callosum for NoCallosum {
    async fn hub_watch(&self) -> Result<mpsc::Receiver<Vec<u8>>, String> {
        Err("no watch in these tests".into())
    }
    async fn hub_read(&self) -> Result<Vec<u8>, String> {
        Err("no read in these tests".into())
    }
    async fn leaf_bridge_open(&self, _fingerprint: &str) -> Result<u16, BridgeRefusal> {
        Err("no bridge".to_string().into())
    }
}

struct FakeDevices {
    devices: Mutex<Value>,
    peers: Mutex<Value>,
}

impl FakeDevices {
    fn new() -> Self {
        Self {
            devices: Mutex::new(json!({
                "devices": [
                    {"class": "computer", "fingerprint": PEER_FP},
                    {"class": "phone", "fingerprint": PHONE_FP},
                ],
                "self": {"static_public_key_hex": "00"},
                "tombstones": [],
            })),
            peers: Mutex::new(json!({
                "peers": [
                    {"fingerprint": PEER_FP, "machine_id": PEER_BOX},
                    {"fingerprint": PHONE_FP, "machine_id": "fedcba9876543210fedcba9876543210"},
                ],
            })),
        }
    }

    fn snapshot(&self) -> Devices {
        super::devices::parse_devices(&serde_json::to_vec(&*self.devices.lock().unwrap()).unwrap())
            .unwrap()
    }
}

#[async_trait]
impl PairedDevices for FakeDevices {
    async fn watch(&self) -> Result<mpsc::Receiver<Vec<u8>>, String> {
        Err("no watch in these tests".into())
    }
    async fn read(&self) -> Result<Vec<u8>, String> {
        Ok(serde_json::to_vec(&*self.devices.lock().unwrap()).unwrap())
    }
    async fn peer_keys(&self) -> Result<Vec<u8>, String> {
        Ok(serde_json::to_vec(&*self.peers.lock().unwrap()).unwrap())
    }
}

#[derive(Default)]
struct FakeServer {
    down: AtomicBool,
    /// Something answers at the hub's admin port.
    listening: AtomicBool,
    applied: Mutex<Vec<(String, String)>>,
    streams: Mutex<Vec<HubStream>>,
    memory: Mutex<FakeMemory>,
    leafs: AtomicUsize,
    /// The vault refuses the key a connection to the instance is signed with.
    key_refused: AtomicBool,
    leaf_reads: AtomicUsize,
    /// The admin port of every request, and how often the kept connections were let go.
    asked_at: Mutex<Vec<u16>>,
    disconnects: AtomicUsize,
    /// The next connection or leaf count answers only after this.
    answers_after: Mutex<Option<Arc<Notify>>>,
    /// Every connection that was opened for release requests, and whether each is usable.
    releases: Mutex<Vec<Arc<AtomicBool>>>,
}

const BOX_CREATED_MS: u64 = 1_800_000_000_123;

#[derive(Default)]
struct FakeMemory {
    sealed: bool,
    fault: Option<&'static str>,
    actions: Vec<&'static str>,
}

struct FakeReleases(Arc<AtomicBool>);

impl ReleaseConnection for FakeReleases {
    fn usable(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

impl FakeServer {
    /// How many release connections were opened, and how many of them still live.
    fn release_connections(&self) -> (usize, usize) {
        let opened = self.releases.lock().unwrap();
        let live = opened.iter().filter(|open| Arc::strong_count(open) > 1);
        (opened.len(), live.count())
    }

    fn asked(&self, record: &HubRecord) {
        self.asked_at.lock().unwrap().push(record.ports().admin);
    }

    async fn wait(&self) {
        let answers_after = self.answers_after.lock().unwrap().take();
        if let Some(answers_after) = answers_after {
            answers_after.notified().await;
        }
    }
}

#[async_trait]
impl HubServer for FakeServer {
    async fn apply_account(
        &self,
        record: &HubRecord,
        account_public: &str,
        jwt: &str,
    ) -> Result<(), KeyFailure> {
        self.asked(record);
        if self.down.load(Ordering::SeqCst) {
            return Err("the hub instance is not up".into());
        }
        self.applied
            .lock()
            .unwrap()
            .push((account_public.to_string(), jwt.to_string()));
        Ok(())
    }

    async fn ensure_streams(
        &self,
        record: &HubRecord,
        streams: &[HubStream],
    ) -> Result<std::collections::BTreeMap<String, Vec<HubName>>, KeyFailure> {
        self.asked(record);
        if self.down.load(Ordering::SeqCst) {
            return Err("the hub instance is not up".into());
        }
        let mut known = self.streams.lock().unwrap();
        let mut memory = self.memory.lock().unwrap();
        for stream in streams {
            match stream {
                HubStream::Memory => memory.actions.push("old"),
                HubStream::MemoryFile => {
                    memory.actions.push("file");
                    if memory.fault == Some("file") {
                        return Err("create HUB_MEMORY_FILE: insufficient storage resources".into());
                    }
                }
                HubStream::MemoryBox => memory.actions.push("box"),
                _ => {}
            }
            if !known.contains(stream) {
                known.push(stream.clone());
            }
        }
        Ok(Default::default())
    }

    async fn memory_box_created(&self, _: &HubRecord) -> Result<Option<u64>, KeyFailure> {
        if self.down.load(Ordering::SeqCst) || self.memory.lock().unwrap().fault == Some("info") {
            return Err("the hub instance is not up".into());
        }
        Ok(self
            .streams
            .lock()
            .unwrap()
            .contains(&HubStream::MemoryBox)
            .then_some(BOX_CREATED_MS))
    }

    async fn seal_old_memory(&self, record: &HubRecord) -> Result<bool, KeyFailure> {
        assert!(record.memory_change.is_some());
        let present = self.streams.lock().unwrap().contains(&HubStream::Memory);
        let wait = self.memory.lock().unwrap().fault == Some("wait");
        if wait {
            std::future::pending::<()>().await;
        }
        let mut memory = self.memory.lock().unwrap();
        memory.actions.push("seal");
        if memory.fault == Some("seal") {
            return Err("seal HUB_MEMORY: request timed out".into());
        }
        memory.sealed = present;
        Ok(present)
    }

    async fn delete_old_memory(&self, _: &HubRecord) -> Result<(), KeyFailure> {
        self.streams
            .lock()
            .unwrap()
            .retain(|stream| stream != &HubStream::Memory);
        let mut memory = self.memory.lock().unwrap();
        memory.actions.push("delete");
        if memory.fault == Some("delete") {
            return Err("delete HUB_MEMORY: request timed out".into());
        }
        Ok(())
    }

    async fn serve_releases(
        &self,
        record: &HubRecord,
    ) -> Result<Box<dyn ReleaseConnection>, KeyFailure> {
        self.asked(record);
        self.wait().await;
        let usable = Arc::new(AtomicBool::new(true));
        self.releases.lock().unwrap().push(usable.clone());
        Ok(Box::new(FakeReleases(usable)))
    }

    async fn leaf_count(&self, record: &HubRecord) -> Result<usize, KeyFailure> {
        self.asked(record);
        self.wait().await;
        self.leaf_reads.fetch_add(1, Ordering::SeqCst);
        if self.key_refused.load(Ordering::SeqCst) {
            return Err(refusal());
        }
        Ok(self.leafs.load(Ordering::SeqCst))
    }

    async fn disconnect(&self) {
        self.disconnects.fetch_add(1, Ordering::SeqCst);
    }

    async fn answers(&self, admin_port: u16) -> bool {
        self.asked_at.lock().unwrap().push(admin_port);
        self.listening.load(Ordering::SeqCst)
    }
}

fn refusal() -> KeyFailure {
    VaultError::RootKeyUnreachable {
        credential_id: key(RootCredential::BusHubOperator),
    }
    .into()
}

struct FakeOwn;

#[async_trait]
impl OwnMachine for FakeOwn {
    async fn machine_id(&self) -> Result<String, String> {
        Ok(OWN_BOX.to_string())
    }
}

struct Fixture {
    area: Arc<HubArea>,
    vault: Arc<KeyVault>,
    server: Arc<FakeServer>,
    devices: Arc<FakeDevices>,
    files: HubFiles,
    _dir: tempfile::TempDir,
}

fn key(root: RootCredential) -> String {
    root.credential_id().unwrap()
}

fn mint_hub_keys(vault: &KeyVault) {
    vault.mint(
        &key(RootCredential::BusHubOperator),
        KeyPair::new_operator(),
    );
    vault.mint(&key(RootCredential::BusHubAccount), KeyPair::new_account());
    vault.mint(&key(RootCredential::BusHubTls), KeyPair::new_user());
}

impl Fixture {
    fn new() -> Self {
        Self::with(HubTiming::default(), None)
    }

    fn with(timing: HubTiming, local_server_url: Option<&str>) -> Self {
        let vault = KeyVault::default();
        mint_hub_keys(&vault);
        Self::with_vault(timing, local_server_url, vault)
    }

    fn with_vault(timing: HubTiming, local_server_url: Option<&str>, vault: KeyVault) -> Self {
        Self::with_ports(
            timing,
            local_server_url,
            vault,
            subc_os::FIRST_ACCOUNT,
            |_| true,
        )
    }

    fn with_ports(
        timing: HubTiming,
        local_server_url: Option<&str>,
        vault: KeyVault,
        account: u32,
        port_is_free: fn(u16) -> bool,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(vault);
        let server = Arc::new(FakeServer::default());
        let devices = Arc::new(FakeDevices::new());
        let files = HubFiles {
            store_root: dir.path().join("ckbus"),
            hub_dir: dir.path().join("nats-hub"),
        };
        let area = HubArea::new(
            HubDeps {
                callosum: Arc::new(NoCallosum),
                devices: devices.clone(),
                vault: vault.clone(),
                server: server.clone(),
                own: Arc::new(FakeOwn),
                files: files.clone(),
                local_server_url: local_server_url.map(str::to_string),
                account,
                port_is_free,
            },
            timing,
        );
        Self {
            area,
            vault,
            server,
            devices,
            files,
            _dir: dir,
        }
    }

    async fn become_hub(&self) {
        self.area.apply_hub(HubView::SelfHub {
            fingerprint: HUB_FP.to_string(),
            generation: None,
            resume_hub_id: None,
        });
        self.area.step(Instant::now()).await;
    }

    fn record(&self) -> HubRecord {
        match record::read(&self.files.store_root) {
            RecordFile::Present(record) => *record,
            _ => panic!("no hub record"),
        }
    }

    /// This hub's ck-bus after a restart, on a computer where every port is free.
    async fn restart(&self, local_server_url: Option<&str>) -> Arc<HubArea> {
        self.restart_with(local_server_url, |_| true).await
    }

    async fn restart_with(
        &self,
        local_server_url: Option<&str>,
        port_is_free: fn(u16) -> bool,
    ) -> Arc<HubArea> {
        let area = HubArea::new(
            HubDeps {
                callosum: Arc::new(NoCallosum),
                devices: self.devices.clone(),
                vault: self.vault.clone(),
                server: self.server.clone(),
                own: Arc::new(FakeOwn),
                files: self.files.clone(),
                local_server_url: local_server_url.map(str::to_string),
                account: subc_os::FIRST_ACCOUNT,
                port_is_free,
            },
            HubTiming::default(),
        );
        area.apply_hub(HubView::SelfHub {
            fingerprint: HUB_FP.to_string(),
            generation: None,
            resume_hub_id: None,
        });
        area.step(Instant::now()).await;
        area
    }

    /// The ports the area tells the engine and other computers, and `server.conf`'s listener.
    async fn assert_ports(&self, area: &HubArea, leaf: u16, admin: u16) {
        assert_eq!(
            area.current().to_json()["hub_listener"]["port"],
            json!(leaf)
        );
        assert_eq!(area.identity_json().unwrap()["leaf_port"], json!(leaf));
        let local: &dyn LocalHub = area;
        assert_eq!(local.identity().await.unwrap().leaf_port, leaf);
        assert_eq!(local.leaf_port(), Some(leaf));
        assert_eq!(self.record().ports(), HubPorts { leaf, admin });
        let conf = std::fs::read_to_string(self.files.server_conf()).unwrap();
        assert!(
            conf.contains(&format!("listen: \"127.0.0.1:{admin}\"\n")),
            "{conf}"
        );
    }

    fn metric(&self, name: &str) -> Value {
        self.area.health_metrics()[name].clone()
    }
}

fn leaf_nkey() -> String {
    KeyPair::new_user().public_key()
}

fn certificate_verify(hash_len: usize) -> Vec<u8> {
    let mut message = vec![b' '; 64];
    message.extend_from_slice(b"TLS 1.3, server CertificateVerify\0");
    message.extend(std::iter::repeat_n(7, hash_len));
    message
}

/// Callosum reads `{hub: null}` as a withdrawal of its pin, so ck-bus must not say it
/// before it knows: not before the first hub view, and not on the hub before its record
/// is read after a start.
#[tokio::test]
async fn the_identity_read_is_not_ready_until_the_view_and_record_are_known() {
    let fixture = Fixture::new();
    let (leaf, _store_dir) = crate::federation::leaf::tests::test_area();
    let identity = json!({ "method": "ckbus.hub_identity_read", "params": {} });
    let callosum = caller(reserved("callosum"), "callosum");
    assert_eq!(fixture.area.identity_json(), None);
    assert_eq!(
        outcome_code(query(&fixture.area, &leaf, Some(&callosum), &identity).await),
        r#"not_ready {"retry_after_ms":1000}"#
    );

    // The hub view alone is not enough: the record has not been read yet.
    fixture.area.apply_hub(HubView::SelfHub {
        fingerprint: HUB_FP.to_string(),
        generation: None,
        resume_hub_id: None,
    });
    assert_eq!(fixture.area.identity_json(), None);

    fixture.area.step(Instant::now()).await;
    let record = fixture.record();
    assert_eq!(
        fixture.area.identity_json(),
        Some(json!({ "spki_sha256": record.spki_sha256, "leaf_port": HUB_LEAF_PORT }))
    );

    // A real withdrawal still answers null.
    fixture.area.apply_hub(HubView::None);
    assert_eq!(fixture.area.identity_json(), Some(json!({ "hub": null })));
}

#[tokio::test]
async fn only_a_hub_answers_file_releases_and_always_on_one_usable_connection() {
    let fixture = Fixture::new();
    fixture.area.apply_hub(HubView::None);
    fixture.area.step(Instant::now()).await;
    assert_eq!(fixture.server.release_connections(), (0, 0));

    // Nobody can answer before the instance and its streams are there.
    fixture.server.down.store(true, Ordering::SeqCst);
    fixture.become_hub().await;
    assert_eq!(fixture.server.release_connections(), (0, 0));

    fixture.server.down.store(false, Ordering::SeqCst);
    let later = Instant::now() + Duration::from_secs(600);
    fixture.area.step(later).await;
    fixture.area.step(later).await;
    assert_eq!(fixture.server.release_connections(), (1, 1));

    // A lost or expiring connection is replaced, and the old one goes.
    fixture.server.releases.lock().unwrap()[0].store(false, Ordering::SeqCst);
    fixture.area.step(later).await;
    fixture.area.step(later).await;
    assert_eq!(fixture.server.release_connections(), (2, 1));

    // A computer that is no longer the hub stops when its last leaves have moved away.
    fixture.area.apply_hub(HubView::None);
    fixture.area.step(Instant::now()).await;
    assert_eq!(fixture.server.release_connections(), (2, 1));
    fixture
        .area
        .step(Instant::now() + Duration::from_secs(601))
        .await;
    assert_eq!(fixture.server.release_connections(), (2, 0));
}

#[tokio::test]
async fn a_computer_that_is_not_the_hub_sends_no_listener_and_answers_no_hub() {
    let fixture = Fixture::new();
    fixture.area.apply_hub(HubView::None);
    fixture.area.step(Instant::now()).await;
    assert_eq!(fixture.area.current().listener, None);
    let state = fixture.area.current().to_json();
    assert!(state["generation"].as_u64().unwrap() > 0);
    assert_eq!(state.get("hub_listener"), None);
    assert_eq!(fixture.area.identity_json(), Some(json!({ "hub": null })));
    assert_eq!(fixture.metric("fed.hub_setup"), json!("not_hub"));
    assert_eq!(
        fixture
            .area
            .leaf_issue(PEER_FP, &leaf_nkey())
            .await
            .unwrap_err()
            .code,
        issue_code::NOT_HUB
    );
    assert!(!fixture.files.server_conf().exists());
    assert!(
        fixture.vault.calls.lock().unwrap().is_empty(),
        "no key is read"
    );
}

#[tokio::test]
async fn setup_writes_the_conf_and_record_then_listens_and_brings_the_instance_up() {
    let fixture = Fixture::new();
    fixture.become_hub().await;

    let record = fixture.record();
    let tls_public = fixture.vault.raw_public(&key(RootCredential::BusHubTls));
    assert_eq!(certificate_public_key(&record.cert_der), Some(tls_public));
    assert_eq!(record.spki_sha256, spki_sha256_hex(&tls_public));

    // The operator JWT is self-signed by the vault's hub operator key and names the
    // system account; server.conf preloads the system and hub accounts.
    let operator = std::fs::read_to_string(fixture.files.operator_jwt()).unwrap();
    let claims = verify_self_named_issuer(&operator).unwrap();
    assert_eq!(claims["sub"], json!(record.operator_public));
    assert_eq!(
        nkeys::from_public_key(&record.operator_public).unwrap().1,
        fixture
            .vault
            .raw_public(&key(RootCredential::BusHubOperator))
    );
    assert_eq!(
        claims["nats"]["system_account"],
        json!(record.system_account)
    );
    let conf = std::fs::read_to_string(fixture.files.server_conf()).unwrap();
    assert!(conf.contains(&format!("system_account: {}", record.system_account)));
    assert!(conf.contains(&format!("  {}: \"", record.hub_account)));
    assert!(conf.contains("domain: hub"));

    // The listener is published with the stored certificate.
    let state = fixture.area.current().to_json();
    assert_eq!(state["hub_listener"]["port"], json!(HUB_LEAF_PORT));
    assert_eq!(
        URL_SAFE_NO_PAD
            .decode(state["hub_listener"]["cert_der_b64"].as_str().unwrap())
            .unwrap(),
        record.cert_der
    );
    assert_eq!(
        fixture.area.identity_json(),
        Some(json!({ "spki_sha256": record.spki_sha256, "leaf_port": 7422 }))
    );

    // The hub account JWT, signed by the operator, lists the hub account key.
    let applied = fixture.server.applied.lock().unwrap().clone();
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0].0, record.hub_account);
    let account = verify_self_named_issuer(&applied[0].1).unwrap();
    assert_eq!(account["iss"], json!(record.operator_public));
    assert_eq!(account["sub"], json!(record.hub_account));
    assert_eq!(
        nkeys::from_public_key(account["nats"]["signing_keys"][0].as_str().unwrap())
            .unwrap()
            .1,
        fixture
            .vault
            .raw_public(&key(RootCredential::BusHubAccount))
    );
    assert_eq!(
        *fixture.server.streams.lock().unwrap(),
        [
            HubStream::IdLog,
            HubStream::Residence,
            HubStream::Cuts,
            HubStream::Rooms,
            HubStream::VaultSharedLogins,
            HubStream::VaultManifestActive,
            HubStream::VaultRecoveryKey,
            HubStream::SpendTotals,
            HubStream::VaultSyncedItems,
            HubStream::FleetRecords,
            HubStream::FleetRecordResults,
            HubStream::PlexusEvents,
            HubStream::PlexusWatches,
            HubStream::EngramDeletions,
            HubStream::Memory,
        ]
    );
    assert_eq!(fixture.metric("fed.hub_setup"), json!("ready"));
    assert_eq!(fixture.metric("fed.hub_setup_error"), Value::Null);

    // A restart reuses the record: no second setup, the same certificate bytes.
    let generation = fixture.area.current().generation;
    let restarted = HubArea::new(
        HubDeps {
            callosum: Arc::new(NoCallosum),
            devices: fixture.devices.clone(),
            vault: fixture.vault.clone(),
            server: fixture.server.clone(),
            own: Arc::new(FakeOwn),
            files: fixture.files.clone(),
            local_server_url: None,
            account: subc_os::FIRST_ACCOUNT,
            port_is_free: |_| true,
        },
        HubTiming::default(),
    );
    restarted.apply_hub(HubView::SelfHub {
        fingerprint: HUB_FP.to_string(),
        generation: None,
        resume_hub_id: None,
    });
    restarted.step(Instant::now()).await;
    assert_eq!(restarted.current().listener, Some((&record).into()));
    assert!(restarted.current().generation >= generation);
    assert_eq!(fixture.record().operator_public, record.operator_public);
    assert_eq!(fixture.record().hub_account, record.hub_account);
}

#[tokio::test]
async fn moved_hub_repairs_only_config_paths_before_publishing_its_listener() {
    use std::fs;

    let fixture = Fixture::new();
    fixture.become_hub().await;
    let record = fixture.record();
    let operator = fs::read(fixture.files.operator_jwt()).unwrap();
    let conf = fs::read_to_string(fixture.files.server_conf()).unwrap();
    fs::write(
        fixture.files.jwt_dir().join("account.jwt"),
        b"resolver data",
    )
    .unwrap();
    fs::write(fixture.files.js_dir().join("stream.dat"), b"stream data").unwrap();

    let destination = tempfile::tempdir().unwrap();
    let files = HubFiles {
        store_root: destination.path().join("ckbus"),
        hub_dir: destination.path().join("nats-hub"),
    };
    let quoted = |path: &std::path::Path| path.display().to_string().replace('\\', "\\\\");
    let old = quoted(&fixture.files.hub_dir);
    let new = quoted(&files.hub_dir);
    let comment = format!("# Previously installed at {old}\n");
    fs::write(fixture.files.server_conf(), format!("{conf}{comment}")).unwrap();
    fs::rename(&fixture.files.store_root, &files.store_root).unwrap();
    fs::rename(&fixture.files.hub_dir, &files.hub_dir).unwrap();

    let restarted = HubArea::new(
        HubDeps {
            callosum: Arc::new(NoCallosum),
            devices: fixture.devices.clone(),
            vault: fixture.vault.clone(),
            server: fixture.server.clone(),
            own: Arc::new(FakeOwn),
            files: files.clone(),
            local_server_url: None,
            account: subc_os::FIRST_ACCOUNT,
            port_is_free: |_| true,
        },
        HubTiming::default(),
    );
    restarted.apply_hub(HubView::SelfHub {
        fingerprint: HUB_FP.to_string(),
        generation: None,
        resume_hub_id: None,
    });
    restarted.step(Instant::now()).await;

    assert_eq!(
        fs::read_to_string(files.server_conf()).unwrap(),
        format!("{}{comment}", conf.replace(&old, &new)),
    );
    assert_eq!(fs::read(files.operator_jwt()).unwrap(), operator);
    assert_eq!(
        fs::read(files.jwt_dir().join("account.jwt")).unwrap(),
        b"resolver data"
    );
    assert_eq!(
        fs::read(files.js_dir().join("stream.dat")).unwrap(),
        b"stream data"
    );
    assert_eq!(restarted.current().listener, Some((&record).into()));
}

#[tokio::test]
async fn setup_stays_setting_up_until_the_instance_answers() {
    let fixture = Fixture::new();
    fixture.server.down.store(true, Ordering::SeqCst);
    fixture.become_hub().await;
    // The listener goes out at once, because the instance starts only on it.
    assert!(fixture.area.current().listener.is_some());
    assert_eq!(fixture.metric("fed.hub_setup"), json!("setting_up"));
    assert!(fixture.metric("fed.hub_setup_error").is_string());
    assert_eq!(
        fixture
            .area
            .leaf_issue(PEER_FP, &leaf_nkey())
            .await
            .unwrap_err()
            .code,
        issue_code::HUB_NOT_READY
    );
}

/// Another account's hub has a usual port: this one takes the next pair, and everything
/// that names a port agrees on it, also after the usual ports are free again.
#[tokio::test]
async fn a_taken_usual_port_moves_the_whole_hub_to_the_next_pair_for_good() {
    let vault = KeyVault::default();
    mint_hub_keys(&vault);
    let fixture = Fixture::with_ports(
        HubTiming::default(),
        None,
        vault,
        subc_os::FIRST_ACCOUNT,
        |port| port != HUB_LEAF_PORT,
    );
    fixture.become_hub().await;
    fixture.assert_ports(&fixture.area, 7432, 17432).await;

    fixture.vault.mint(
        &key(RootCredential::BusHubOperator),
        KeyPair::new_operator(),
    );
    let before = fixture.record();
    let rotated = fixture.restart(None).await;
    assert_ne!(fixture.record().operator_public, before.operator_public);
    fixture.assert_ports(&rotated, 7432, 17432).await;
}

/// The second account's hub doesn't take the usual ports even when they are free, because
/// the first account may only be signed out. Its record then keeps the pair, whatever
/// account number a later start sees.
#[tokio::test]
async fn the_second_accounts_hub_has_ports_of_its_own_and_keeps_them() {
    let vault = KeyVault::default();
    mint_hub_keys(&vault);
    let second = subc_os::FIRST_ACCOUNT + 1;
    let fixture = Fixture::with_ports(HubTiming::default(), None, vault, second, |_| true);
    fixture.become_hub().await;
    fixture.assert_ports(&fixture.area, 7432, 17432).await;

    fixture.vault.mint(
        &key(RootCredential::BusHubOperator),
        KeyPair::new_operator(),
    );
    let rotated = fixture.restart(None).await;
    fixture.assert_ports(&rotated, 7432, 17432).await;
}

/// A record from before the ports were chosen: its hub stays on the usual ones, and the
/// record gets no port members, not even when a key rotation rewrites it.
#[tokio::test]
async fn a_record_without_ports_keeps_the_usual_ones() {
    let fixture = Fixture::new();
    fixture.become_hub().await;
    let mut old = fixture.record();
    assert_eq!(old.leaf_port, Some(HUB_LEAF_PORT));
    (old.leaf_port, old.admin_port) = (None, None);
    record::write(&fixture.files.store_root, &old).unwrap();
    let path = record::record_path(&fixture.files.store_root);
    let bytes = std::fs::read(&path).unwrap();

    let restarted = fixture.restart(None).await;
    fixture
        .assert_ports(&restarted, HUB_LEAF_PORT, HUB_ADMIN_PORT)
        .await;
    assert_eq!(std::fs::read(&path).unwrap(), bytes);

    fixture.vault.mint(
        &key(RootCredential::BusHubOperator),
        KeyPair::new_operator(),
    );
    let rotated = fixture.restart(None).await;
    fixture
        .assert_ports(&rotated, HUB_LEAF_PORT, HUB_ADMIN_PORT)
        .await;
    let after = fixture.record();
    assert_ne!(after.operator_public, old.operator_public);
    assert_eq!((after.leaf_port, after.admin_port), (None, None));
}

#[tokio::test]
async fn setup_never_uses_the_local_servers_port_as_its_admin_port() {
    let local = Some("nats://127.0.0.1:17422");
    let fixture = Fixture::with(HubTiming::default(), local);
    fixture.become_hub().await;
    fixture.assert_ports(&fixture.area, 7432, 17432).await;

    // A recorded port isn't moved. When the local server has it since, setup writes nothing.
    let fixture = Fixture::new();
    fixture.become_hub().await;
    let conf = std::fs::read(fixture.files.server_conf()).unwrap();
    let before = fixture.record();
    fixture.vault.mint(
        &key(RootCredential::BusHubOperator),
        KeyPair::new_operator(),
    );
    fixture.restart(local).await;
    assert_eq!(fixture.record(), before);
    assert_eq!(std::fs::read(fixture.files.server_conf()).unwrap(), conf);
}

#[tokio::test(start_paused = true)]
async fn leaving_the_hub_role_withdraws_the_listener_after_ten_minutes() {
    let fixture = Fixture::new();
    fixture.become_hub().await;
    let generation = fixture.area.current().generation;
    fixture.area.apply_hub(peer_hub());
    fixture.area.step(Instant::now()).await;
    assert!(fixture.area.current().listener.is_some());
    assert_eq!(fixture.metric("fed.hub_setup"), json!("ready"));
    assert!(fixture.area.leaf_issue(PEER_FP, &leaf_nkey()).await.is_ok());
    let message = URL_SAFE_NO_PAD.encode(certificate_verify(32));
    assert!(fixture.area.tls_sign(&message, "ed25519").await.is_ok());

    tokio::time::advance(Duration::from_secs(599)).await;
    fixture.area.step(Instant::now()).await;
    assert!(fixture.area.current().listener.is_some());
    tokio::time::advance(Duration::from_secs(1)).await;
    fixture.area.step(Instant::now()).await;
    let state = fixture.area.current();
    assert_eq!(state.listener, None);
    assert!(state.generation > generation);
    assert_eq!(fixture.metric("fed.hub_setup"), json!("not_hub"));
    assert_eq!(fixture.area.identity_json(), Some(json!({ "hub": null })));
    assert!(fixture.files.server_conf().exists());
    assert_eq!(
        fixture
            .area
            .tls_sign(&message, "ed25519")
            .await
            .unwrap_err()
            .code,
        tls_code::NOT_HUB
    );
}

fn peer_hub() -> HubView {
    super::super::leaf::hub::parse_hub_body(
        &serde_json::to_vec(&json!({"hub": {
            "source": "peer", "fingerprint": PEER_FP, "spki_sha256": "a".repeat(64)
        }}))
        .unwrap(),
    )
}

#[tokio::test(start_paused = true)]
async fn returning_to_self_cancels_listener_withdrawal() {
    let fixture = Fixture::new();
    fixture.become_hub().await;
    let before = fixture.area.current();
    fixture.area.apply_hub(peer_hub());
    fixture.area.step(Instant::now()).await;
    tokio::time::advance(Duration::from_secs(599)).await;
    fixture.become_hub().await;
    tokio::time::advance(Duration::from_secs(600)).await;
    fixture.area.step(Instant::now()).await;
    let after = fixture.area.current();
    assert_eq!(after.listener, before.listener);
    assert_eq!(after.generation, before.generation);
}

#[tokio::test]
async fn a_live_paired_computer_gets_a_24_hour_jwt_with_exactly_its_boxs_grant() {
    let fixture = Fixture::new();
    fixture.become_hub().await;
    let record = fixture.record();
    let nkey = leaf_nkey();
    let jwt = fixture.area.leaf_issue(PEER_FP, &nkey).await.unwrap();
    let claims = verify_self_named_issuer(&jwt).unwrap();
    assert_eq!(claims["sub"], json!(nkey));
    assert_eq!(
        nkeys::from_public_key(claims["iss"].as_str().unwrap())
            .unwrap()
            .1,
        fixture
            .vault
            .raw_public(&key(RootCredential::BusHubAccount))
    );
    assert_eq!(claims["nats"]["issuer_account"], json!(record.hub_account));
    assert_eq!(
        claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(),
        86_400
    );
    let hub = HubName::from_key_pin(&record.spki_sha256).unwrap();
    let (publish, subscribe) = leaf_permissions(&BoxId::parse(PEER_BOX).unwrap(), &hub, &[]);
    assert_eq!(claims["nats"]["pub"], json!({ "allow": publish }));
    assert_eq!(claims["nats"]["sub"], json!({ "allow": subscribe }));
    assert!(fixture
        .server
        .streams
        .lock()
        .unwrap()
        .contains(&HubStream::Inbox {
            box_id: PEER_BOX.to_string(),
            hub,
        }));
    assert_eq!(
        issued(&fixture.area)[PEER_FP],
        (PEER_BOX.to_string(), nkey.clone())
    );
    assert_eq!(fixture.metric("fed.hub_issued"), json!(1));
    // Idempotent: a re-issue keeps one record.
    fixture.area.leaf_issue(PEER_FP, &nkey).await.unwrap();
    assert_eq!(fixture.record().issued.len(), 1);
}

#[tokio::test]
async fn issue_is_refused_for_anything_but_a_live_computer_with_a_valid_machine_id() {
    let fixture = Fixture::new();
    fixture.become_hub().await;
    let code = |result: Result<String, super::area::Refusal>| result.unwrap_err().code;
    // A phone, and a fingerprint callosum does not list.
    assert_eq!(
        code(fixture.area.leaf_issue(PHONE_FP, &leaf_nkey()).await),
        issue_code::NOT_PAIRED
    );
    assert_eq!(
        code(fixture.area.leaf_issue(&"a".repeat(32), &leaf_nkey()).await),
        issue_code::NOT_PAIRED
    );
    // A tombstoned computer, even while still listed.
    fixture.devices.devices.lock().unwrap()["tombstones"] =
        json!([{"fingerprint": PEER_FP, "removal_id": "1:permanent:1"}]);
    assert_eq!(
        code(fixture.area.leaf_issue(PEER_FP, &leaf_nkey()).await),
        issue_code::NOT_PAIRED
    );
    fixture.devices.devices.lock().unwrap()["tombstones"] = json!([]);
    // No machine id, or one in another spelling.
    fixture.devices.peers.lock().unwrap()["peers"][0]
        .as_object_mut()
        .unwrap()
        .remove("machine_id");
    assert_eq!(
        code(fixture.area.leaf_issue(PEER_FP, &leaf_nkey()).await),
        issue_code::NO_MACHINE_ID
    );
    fixture.devices.peers.lock().unwrap()["peers"][0]["machine_id"] =
        json!(PEER_BOX.to_uppercase());
    assert_eq!(
        code(fixture.area.leaf_issue(PEER_FP, &leaf_nkey()).await),
        issue_code::INVALID_MACHINE_ID
    );
    // Not a user nkey.
    assert_eq!(
        code(fixture.area.leaf_issue(PEER_FP, "UNOTAKEY").await),
        issue_code::BAD_REQUEST
    );
    assert!(fixture.record().issued.is_empty());
}

#[tokio::test]
async fn a_removed_computer_is_revoked_pushed_and_refused_afterwards() {
    let fixture = Fixture::new();
    fixture.become_hub().await;
    let nkey = leaf_nkey();
    fixture.area.leaf_issue(PEER_FP, &nkey).await.unwrap();
    // Its own machine's credential is never treated as a removed peer.
    fixture.area.issue(&leaf_nkey()).await.unwrap();
    fixture.area.apply_devices(fixture.devices.snapshot());
    fixture.area.step(Instant::now()).await;
    assert_eq!(fixture.record().issued.len(), 2, "both still live");

    // A local unpair shows as the fingerprint leaving the list.
    fixture.devices.devices.lock().unwrap()["devices"] =
        json!([{"class": "phone", "fingerprint": PHONE_FP}]);
    fixture.area.apply_devices(fixture.devices.snapshot());
    let pushed_before = fixture.server.applied.lock().unwrap().len();
    fixture.area.step(Instant::now()).await;

    let record = fixture.record();
    assert!(!record.issued.contains_key(PEER_FP));
    assert!(record.issued.contains_key(HUB_FP));
    assert_eq!(record.removed[PEER_FP].leaf_nkey, nkey);
    assert!(record.revocations.contains_key(&nkey));
    assert!(record.revocations_pushed);
    let applied = fixture.server.applied.lock().unwrap().clone();
    assert_eq!(applied.len(), pushed_before + 1);
    let account = decode_claims(&applied.last().unwrap().1).unwrap();
    assert!(account["nats"]["revocations"][&nkey].is_i64());

    // A tombstone keeps it refused even if it reappears in the list.
    fixture.devices.devices.lock().unwrap()["devices"] =
        json!([{"class": "computer", "fingerprint": PEER_FP}]);
    fixture.devices.devices.lock().unwrap()["tombstones"] =
        json!([{"fingerprint": PEER_FP, "removal_id": "1:permanent:1"}]);
    assert_eq!(
        fixture
            .area
            .leaf_issue(PEER_FP, &nkey)
            .await
            .unwrap_err()
            .code,
        issue_code::NOT_PAIRED
    );
}

#[tokio::test]
async fn a_revocation_waits_for_the_instance_and_is_pushed_when_it_returns() {
    let fixture = Fixture::new();
    fixture.become_hub().await;
    let nkey = leaf_nkey();
    fixture.area.leaf_issue(PEER_FP, &nkey).await.unwrap();
    fixture.server.down.store(true, Ordering::SeqCst);
    fixture.devices.devices.lock().unwrap()["tombstones"] =
        json!([{"fingerprint": PEER_FP, "removal_id": "1:permanent:1"}]);
    fixture.area.apply_devices(fixture.devices.snapshot());
    fixture.area.step(Instant::now()).await;
    assert!(!fixture.record().revocations_pushed);
    fixture.server.down.store(false, Ordering::SeqCst);
    // The retry backoff starts at one second.
    fixture
        .area
        .step(Instant::now() + Duration::from_secs(2))
        .await;
    assert!(fixture.record().revocations_pushed);
}

#[tokio::test]
async fn the_hub_machines_own_leaf_uses_its_machine_id_and_the_local_identity() {
    let fixture = Fixture::new();
    let local: &dyn LocalHub = fixture.area.as_ref();
    assert_eq!(
        local.identity().await.unwrap_err(),
        "the hub on this computer hasn't been told yet that it is the hub"
    );
    fixture.become_hub().await;
    let identity = local.identity().await.unwrap();
    assert_eq!(identity.leaf_port, 7422);
    assert_eq!(identity.spki_sha256, fixture.record().spki_sha256);
    let nkey = leaf_nkey();
    let jwt = local.issue(&nkey).await.unwrap();
    let golden: Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/foundation/hub.json")).unwrap();
    assert_eq!(golden["box_id"], OWN_BOX);
    let claims = decode_claims(&jwt).unwrap();
    let publish: Vec<_> = golden["grant"]["publish"]
        .as_array()
        .unwrap()
        .iter()
        .map(|subject| {
            subject
                .as_str()
                .unwrap()
                .replace("0f1e2d3c4b5a6978", &identity.spki_sha256[..16])
        })
        .collect();
    assert_eq!(claims["nats"]["pub"], json!({ "allow": publish }));
    assert_eq!(
        claims["nats"]["sub"],
        json!({ "allow": golden["grant"]["subscribe"] })
    );
    assert_eq!(issued(&fixture.area)[HUB_FP], (OWN_BOX.to_string(), nkey));
}

// Paused time: the bucket refills at 20 a second, so a real clock could hand back a
// token between the calls and hide the refusal.
#[tokio::test(start_paused = true)]
async fn tls_signing_takes_only_certificate_verify_content_and_stops_at_the_burst() {
    let fixture = Fixture::new();
    fixture.become_hub().await;
    let tls = KeyPair::from_public_key(&encode_public(
        NkeyRole::User,
        &fixture.vault.raw_public(&key(RootCredential::BusHubTls)),
    ))
    .unwrap();
    let message = certificate_verify(32);
    let signed = fixture
        .area
        .tls_sign(&URL_SAFE_NO_PAD.encode(&message), "ed25519")
        .await
        .unwrap();
    let signature = URL_SAFE_NO_PAD
        .decode(signed["signature_b64"].as_str().unwrap())
        .unwrap();
    tls.verify(&message, &signature).unwrap();

    let refusal = |result: Result<Value, super::area::Refusal>| result.unwrap_err().code;
    assert_eq!(
        refusal(
            fixture
                .area
                .tls_sign(&URL_SAFE_NO_PAD.encode(b"anything else"), "ed25519")
                .await
        ),
        tls_code::INVALID_MESSAGE
    );
    assert_eq!(
        refusal(
            fixture
                .area
                .tls_sign(&URL_SAFE_NO_PAD.encode(certificate_verify(48)), "rsa")
                .await
        ),
        tls_code::BAD_REQUEST
    );
    // Three of the burst of 40 are spent; 37 more pass and the next is refused.
    let encoded = URL_SAFE_NO_PAD.encode(certificate_verify(48));
    for _ in 0..37 {
        fixture.area.tls_sign(&encoded, "ed25519").await.unwrap();
    }
    let signs = fixture.vault.calls.lock().unwrap().len();
    assert_eq!(
        refusal(fixture.area.tls_sign(&encoded, "ed25519").await),
        tls_code::RATE_LIMITED
    );
    assert_eq!(
        fixture.vault.calls.lock().unwrap().len(),
        signs,
        "a refused handshake never reaches the vault"
    );
}

#[tokio::test]
async fn a_rotated_tls_key_reissues_the_certificate_and_keeps_the_accounts() {
    let timing = HubTiming {
        key_poll: Duration::ZERO,
        ..HubTiming::default()
    };
    let fixture = Fixture::with(timing, None);
    fixture.become_hub().await;
    let before = fixture.record();
    fixture
        .vault
        .mint(&key(RootCredential::BusHubTls), KeyPair::new_user());
    // A signature under the new key is refused until the certificate names it.
    assert_eq!(
        fixture
            .area
            .tls_sign(&URL_SAFE_NO_PAD.encode(certificate_verify(32)), "ed25519")
            .await
            .unwrap_err()
            .code,
        tls_code::KEY_ROTATED
    );
    fixture.area.step(Instant::now()).await;
    let after = fixture.record();
    assert_ne!(after.spki_sha256, before.spki_sha256);
    assert_ne!(after.cert_der, before.cert_der);
    assert_eq!(after.hub_account, before.hub_account);
    assert_eq!(after.system_account, before.system_account);
    assert_eq!(fixture.area.current().listener, Some((&after).into()));
}

fn caller(principal: Option<Principal>, harness: &str) -> Caller {
    Caller {
        principal,
        harness: harness.to_string(),
    }
}

fn reserved(module_id: &str) -> Option<Principal> {
    Some(Principal::Reserved {
        module_id: module_id.to_string(),
    })
}

fn outcome_code(outcome: Option<HandlerOutcome>) -> String {
    match outcome {
        Some(HandlerOutcome::Error { code, .. }) => code,
        Some(HandlerOutcome::ErrorWithDetail { code, detail, .. }) => format!("{code} {detail}"),
        Some(HandlerOutcome::Response(body)) => {
            format!("response {}", String::from_utf8_lossy(&body))
        }
        _ => "no answer".to_string(),
    }
}

#[test]
fn only_callosum_with_a_fed_computer_harness_names_a_forwarded_computer() {
    let fed = format!("fed-computer:{PEER_FP}");
    assert_eq!(
        forwarded_computer(Some(&caller(reserved("callosum"), &fed))).as_deref(),
        Some(PEER_FP)
    );
    for refused in [
        caller(reserved("nats-hub"), &fed),
        caller(Some(Principal::Direct), &fed),
        caller(None, &fed),
        caller(reserved("callosum"), "ck-bus"),
        caller(reserved("callosum"), "fed-computer:ABC"),
        caller(
            reserved("callosum"),
            &format!("fed-computer:{}", PEER_FP.to_uppercase()),
        ),
    ] {
        assert_eq!(forwarded_computer(Some(&refused)), None, "{refused:?}");
    }
}

#[tokio::test]
async fn each_op_answers_only_its_admitted_caller() {
    let fixture = Fixture::new();
    fixture.become_hub().await;
    let (leaf, _store_dir) = crate::federation::leaf::tests::test_area();
    let request = |method: &str, params: Value| json!({ "method": method, "params": params });
    let tls = request(
        "ckbus.hub_tls_sign",
        json!({ "message_b64": URL_SAFE_NO_PAD.encode(certificate_verify(32)), "scheme": "ed25519" }),
    );
    let identity = request("ckbus.hub_identity_read", json!({}));
    let port_taken = request(
        "ckbus.hub_port_taken",
        json!({ "generation": 1, "port": HUB_LEAF_PORT }),
    );
    let issue = request("ckbus.hub_leaf_issue", json!({ "leaf_nkey": leaf_nkey() }));
    let hub = caller(reserved("nats-hub"), "ck-nats-server");
    let callosum = caller(reserved("callosum"), "callosum");
    let peer = caller(reserved("callosum"), &format!("fed-computer:{PEER_FP}"));

    assert!(
        outcome_code(query(&fixture.area, &leaf, Some(&hub), &tls).await).starts_with("response")
    );
    assert_eq!(
        outcome_code(query(&fixture.area, &leaf, Some(&callosum), &tls).await),
        "not admitted"
    );
    assert_eq!(
        outcome_code(query(&fixture.area, &leaf, Some(&hub), &port_taken).await),
        r#"response {"result":{"changed":false}}"#
    );
    let direct = caller(Some(Principal::Direct), "ck-nats-server");
    for refused in [Some(&callosum), Some(&peer), Some(&direct), None] {
        assert_eq!(
            outcome_code(query(&fixture.area, &leaf, refused, &port_taken).await),
            "not admitted"
        );
    }
    assert!(
        outcome_code(query(&fixture.area, &leaf, Some(&callosum), &identity).await)
            .starts_with("response")
    );
    assert_eq!(
        outcome_code(query(&fixture.area, &leaf, Some(&hub), &identity).await),
        "not admitted"
    );
    let issued = outcome_code(query(&fixture.area, &leaf, Some(&peer), &issue).await);
    let body: Value = serde_json::from_str(issued.strip_prefix("response ").unwrap()).unwrap();
    assert!(body["result"]["jwt"].as_str().unwrap().contains('.'));
    assert_eq!(body.as_object().unwrap().len(), 1);
    for refused in [&callosum, &hub] {
        assert_eq!(
            outcome_code(query(&fixture.area, &leaf, Some(refused), &issue).await),
            "not admitted"
        );
    }
    assert_eq!(
        outcome_code(
            query(
                &fixture.area,
                &leaf,
                None,
                &request("ckbus.other", json!({}))
            )
            .await
        ),
        "no answer"
    );
}

#[tokio::test]
async fn hub_status_answers_only_direct_callers_callosum_and_entorhinal() {
    let fixture = Fixture::new();
    let request = json!({"method": "ckbus.hub_status", "params": {}});
    let (leaf, _store_dir) = crate::federation::leaf::tests::test_area();
    leaf.apply_hub(HubView::None);
    let fed = format!("fed-computer:{PEER_FP}");
    for admitted in [
        caller(Some(Principal::Direct), "ck"),
        caller(reserved("callosum"), "callosum"),
        caller(reserved("callosum"), &fed),
        caller(reserved("entorhinal"), "entorhinal"),
    ] {
        let Some(HandlerOutcome::Response(body)) =
            query(&fixture.area, &leaf, Some(&admitted), &request).await
        else {
            panic!("{admitted:?} must receive hub status");
        };
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({
                "result": {"hub": null, "linked": false, "state": "not_set_up"}
            })
        );
    }
    for refused in [caller(reserved("nats-hub"), &fed), caller(None, &fed)] {
        assert_eq!(
            outcome_code(query(&fixture.area, &leaf, Some(&refused), &request).await),
            issue_code::NOT_ADMITTED
        );
    }
    assert_eq!(
        outcome_code(query(&fixture.area, &leaf, None, &request).await),
        issue_code::NOT_ADMITTED
    );
}

#[tokio::test]
async fn hub_status_tells_a_paired_computer_the_digest_of_its_own_grant() {
    let fixture = Fixture::new();
    fixture.become_hub().await;
    let (leaf, _store_dir) = crate::federation::leaf::tests::test_area();
    let request = json!({"method": "ckbus.hub_status", "params": {}});
    let reported = |caller: Caller| {
        let (area, leaf, request) = (fixture.area.clone(), leaf.clone(), request.clone());
        async move {
            let Some(HandlerOutcome::Response(body)) =
                query(&area, &leaf, Some(&caller), &request).await
            else {
                panic!("{caller:?} must receive hub status");
            };
            let status = serde_json::from_slice::<Value>(&body).unwrap();
            status["result"].get("leaf_grant_digest").cloned()
        }
    };
    let peer = caller(reserved("callosum"), &format!("fed-computer:{PEER_FP}"));
    assert_eq!(reported(peer.clone()).await, None, "nothing issued yet");

    let nkey = leaf_nkey();
    let jwt = fixture.area.leaf_issue(PEER_FP, &nkey).await.unwrap();
    let digest = reported(peer.clone()).await.expect("an issued computer");
    // The leaf computer derives the same digest from the JWT alone.
    let credential = crate::federation::leaf::credential::LeafCredential::accept(
        &jwt,
        &crate::federation::leaf::credential::LeafKey {
            nkey,
            key_id: "k".to_string(),
        },
        HUB_FP,
        Duration::ZERO,
    )
    .unwrap();
    assert_eq!(digest, json!(credential.grant_digest));

    assert_eq!(reported(caller(Some(Principal::Direct), "ck")).await, None);
    let other = caller(reserved("callosum"), &format!("fed-computer:{PHONE_FP}"));
    assert_eq!(reported(other).await, None);

    // A restarted hub on the same build reports the same digest from its record.
    let vault_calls = fixture.vault.calls.lock().unwrap().len();
    let restarted = HubArea::new(
        HubDeps {
            callosum: Arc::new(NoCallosum),
            devices: fixture.devices.clone(),
            vault: fixture.vault.clone(),
            server: fixture.server.clone(),
            own: Arc::new(FakeOwn),
            files: fixture.files.clone(),
            local_server_url: None,
            account: subc_os::FIRST_ACCOUNT,
            port_is_free: |_| true,
        },
        HubTiming::default(),
    );
    assert_eq!(fixture.vault.calls.lock().unwrap().len(), vault_calls);
    restarted.apply_hub(HubView::SelfHub {
        fingerprint: HUB_FP.to_string(),
        generation: None,
        resume_hub_id: None,
    });
    restarted.step(Instant::now()).await;
    assert_eq!(
        restarted.leaf_grant_digest(PEER_FP).map(Value::from),
        Some(digest)
    );
}

/// The previous inbox names in a grant are part of its digest, in any order.
#[test]
fn the_grant_digest_covers_the_draining_hub_names() {
    let machine = BoxId::parse(PEER_BOX).unwrap();
    let hub = |byte: &str| HubName::from_key_pin(&byte.repeat(32)).unwrap();
    let digest =
        |draining: &[HubName]| super::grant::leaf_grant_digest(&machine, &hub("ab"), draining);
    assert_eq!(
        digest(&[hub("cd"), hub("ef")]),
        digest(&[hub("ef"), hub("cd")])
    );
    assert_ne!(digest(&[]), digest(&[hub("cd")]));
}

#[test]
fn the_share_and_the_watch_are_declared() {
    use subc_protocol::manifest::{Concurrency, ProviderRole};
    let manifest = ModuleManifest::builder("ckbus", "0.0.0")
        .provides(vec![ProviderRole::ManagementSurface {
            operations: vec![],
            config_schema: json!({}),
            observability: vec![],
            identity_scope: vec![],
            concurrency: Concurrency::ModuleManaged,
        }])
        .build();
    let manifest = advertise(manifest);
    assert!(manifest.is_watch_operation("ckbus.hub_server_watch"));
    for op in [
        "ckbus.hub_port_taken",
        "ckbus.hub_tls_sign",
        "ckbus.hub_identity_read",
        "ckbus.own_hub_read",
        "ckbus.hub_leaf_issue",
        "ckbus.hub_status",
    ] {
        assert!(!manifest.is_watch_operation(op));
        assert!(manifest.provides.iter().any(|role| matches!(
            role,
            ProviderRole::ManagementSurface { operations, .. }
                if operations.iter().any(|declared| declared.name == op)
        )));
    }
    assert_eq!(
        serde_json::to_string(&manifest.role_declarations["peer-sharing/v1"]).unwrap(),
        r#"{"shares":[{"id":"hub","label":"Use this computer as the main computer","operations":["ckbus.hub_leaf_issue","ckbus.hub_status"],"peer_classes":["computer"]}]}"#
    );
    assert_eq!(
        hub_share()["operations"],
        json!(["ckbus.hub_leaf_issue", "ckbus.hub_status"])
    );
}

/// The seconds up to `last` at which `count` went up.
async fn seconds_asked(
    fixture: &Fixture,
    began: Instant,
    seconds: std::ops::RangeInclusive<u64>,
    count: impl Fn() -> usize,
) -> Vec<u64> {
    let mut asked = Vec::new();
    for second in seconds {
        let before = count();
        fixture.area.step(began + Duration::from_secs(second)).await;
        if count() > before {
            asked.push(second);
        }
    }
    asked
}

fn hub_view() -> HubView {
    HubView::SelfHub {
        fingerprint: HUB_FP.to_string(),
        generation: None,
        resume_hub_id: None,
    }
}

#[tokio::test]
async fn hub_setup_with_a_refused_key_is_tried_less_often_until_the_role_changes() {
    let fixture = Fixture::with_vault(HubTiming::default(), None, KeyVault::default());
    fixture.area.apply_hub(hub_view());
    let began = Instant::now();
    let reads = || fixture.vault.calls.lock().unwrap().len();
    assert_eq!(
        seconds_asked(&fixture, began, 0..=1_300, reads).await,
        [0, 5, 15, 35, 75, 155, 315, 635, 1_235]
    );
    mint_hub_keys(&fixture.vault);
    fixture.area.apply_hub(HubView::None);
    fixture.area.apply_hub(hub_view());
    fixture.area.step(began + Duration::from_secs(1_301)).await;
    assert_eq!(fixture.metric("fed.hub_setup"), json!("ready"));
}

#[tokio::test]
async fn a_running_hub_asks_less_often_for_keys_it_may_no_longer_use() {
    let fixture = Fixture::new();
    fixture.become_hub().await;
    let began = Instant::now();
    fixture.vault.forget();
    fixture.server.key_refused.store(true, Ordering::SeqCst);
    let reads = || fixture.vault.calls.lock().unwrap().len();
    let polls = seconds_asked(&fixture, began, 1..=1_800, reads).await;
    // Every minute, until the growing wait is longer than that.
    let gaps: Vec<u64> = polls.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert_eq!(gaps, [60, 60, 60, 60, 80, 160, 320, 600]);

    let leafs = || fixture.server.leaf_reads.load(Ordering::SeqCst);
    let polls = seconds_asked(&fixture, began, 3_000..=5_000, leafs).await;
    assert!(polls.len() <= 4, "{polls:?}");
}

thread_local! {
    /// The ports another program holds, for the test on this thread.
    static TAKEN: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) };
}

fn take(ports: &[u16]) {
    TAKEN.set(ports.to_vec());
}

/// A hub that runs on the usual ports, on a computer where only `take` takes ports.
async fn running_hub() -> Fixture {
    take(&[]);
    let vault = KeyVault::default();
    mint_hub_keys(&vault);
    let fixture = Fixture::with_ports(
        HubTiming::default(),
        None,
        vault,
        subc_os::FIRST_ACCOUNT,
        |port| !TAKEN.with_borrow(|taken| taken.contains(&port)),
    );
    fixture.become_hub().await;
    fixture
        .assert_ports(&fixture.area, HUB_LEAF_PORT, HUB_ADMIN_PORT)
        .await;
    fixture
}

impl Fixture {
    async fn report(&self, port: u16) -> bool {
        self.area
            .port_taken(self.area.current().generation, port)
            .await
    }

    /// Every file the hub keeps, by name.
    fn hub_files(&self) -> Vec<(std::path::PathBuf, Vec<u8>)> {
        [
            self.files.server_conf(),
            self.files.operator_jwt(),
            record::record_path(&self.files.store_root),
        ]
        .into_iter()
        .map(|path| (path.clone(), std::fs::read(path).unwrap()))
        .collect()
    }
}

/// Only the ports change: the accounts, keys, certificate, issued records and revocations
/// stay, and so does every other byte of `server.conf`.
#[tokio::test]
async fn a_taken_port_moves_the_hub_and_changes_nothing_else() {
    for taken in [
        &[HUB_ADMIN_PORT][..],
        &[HUB_LEAF_PORT],
        &[HUB_LEAF_PORT, HUB_ADMIN_PORT],
    ] {
        let fixture = running_hub().await;
        let (first, second) = (leaf_nkey(), leaf_nkey());
        fixture.area.leaf_issue(PEER_FP, &first).await.unwrap();
        // A new key revokes the first one.
        fixture.area.leaf_issue(PEER_FP, &second).await.unwrap();
        let before = fixture.record();
        assert!(before.revocations.contains_key(&first));
        assert!(before.issued.contains_key(PEER_FP));
        let files = fixture.hub_files();
        let state = fixture.area.current();
        let mut updates = fixture.area.subscribe();
        updates.mark_unchanged();
        super::super::leaf::area::LOGGED.take();

        // The next pair in the list has a taken port, too.
        take(&[taken, &[17432]].concat());
        let (leaf, _store_dir) = crate::federation::leaf::tests::test_area();
        let request = json!({
            "method": "ckbus.hub_port_taken",
            "params": { "generation": state.generation, "port": taken[0] },
        });
        let server = caller(reserved("nats-hub"), "ck-nats-server");
        assert_eq!(
            outcome_code(query(&fixture.area, &leaf, Some(&server), &request).await),
            r#"response {"result":{"changed":true}}"#
        );

        fixture.assert_ports(&fixture.area, 7442, 17442).await;
        assert!(updates.has_changed().unwrap());
        let moved = fixture.area.current();
        assert!(moved.generation > state.generation);
        assert_eq!(
            moved.listener.unwrap().cert_der,
            state.listener.unwrap().cert_der
        );
        let expected = HubRecord {
            leaf_port: Some(7442),
            admin_port: Some(17442),
            ..before
        };
        let mut written: Value = serde_json::from_slice(&files[2].1).unwrap();
        (written["leaf_port"], written["admin_port"]) = (json!(7442), json!(17442));
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(&files[2].0).unwrap()).unwrap(),
            written
        );
        assert_eq!(fixture.record(), expected);
        let conf = String::from_utf8(files[0].1.clone()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&files[0].0).unwrap(),
            conf.replace("\"127.0.0.1:17422\"", "\"127.0.0.1:17442\"")
        );
        assert_eq!(std::fs::read(&files[1].0).unwrap(), files[1].1);

        let events: Vec<Value> = super::super::leaf::area::LOGGED
            .take()
            .into_iter()
            .filter(|event| event["event"] == "ckbus.federation.hub_ports_changed")
            .collect();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["old"], json!({ "leaf": 7422, "admin": 17422 }));
        assert_eq!(events[0]["new"], json!({ "leaf": 7442, "admin": 17442 }));
    }
}

#[tokio::test]
async fn a_report_that_no_longer_holds_changes_nothing() {
    let fixture = running_hub().await;
    let files = fixture.hub_files();
    let state = fixture.area.current();

    // An earlier state, and one that ck-bus never sent.
    take(&[HUB_ADMIN_PORT]);
    for generation in [state.generation - 1, state.generation + 1] {
        assert!(!fixture.area.port_taken(generation, HUB_ADMIN_PORT).await);
    }
    // A port that isn't the hub's.
    take(&[HUB_ADMIN_PORT, 14222]);
    assert!(!fixture.report(14222).await);
    // A port that is free again.
    take(&[]);
    assert!(!fixture.report(HUB_ADMIN_PORT).await);
    assert!(!fixture.report(HUB_LEAF_PORT).await);
    // No other pair is free.
    take(&(7422..18200).collect::<Vec<_>>());
    assert!(!fixture.report(HUB_ADMIN_PORT).await);
    assert_eq!(fixture.hub_files(), files);
    assert_eq!(fixture.area.current(), state);

    let (leaf, _store_dir) = crate::federation::leaf::tests::test_area();
    let server = caller(reserved("nats-hub"), "ck-nats-server");
    for params in [
        json!({}),
        json!({ "generation": 1 }),
        json!({ "port": 7422 }),
        json!({ "generation": 1, "port": 70000 }),
    ] {
        let request = json!({ "method": "ckbus.hub_port_taken", "params": params });
        assert_eq!(
            outcome_code(query(&fixture.area, &leaf, Some(&server), &request).await),
            issue_code::BAD_REQUEST
        );
    }

    // Without the hub role there is no listener to move.
    take(&[HUB_ADMIN_PORT]);
    fixture.area.apply_hub(HubView::None);
    fixture
        .area
        .step(Instant::now() + Duration::from_secs(601))
        .await;
    assert_eq!(fixture.area.current().listener, None);
    assert!(!fixture.report(HUB_ADMIN_PORT).await);
    assert_eq!(fixture.hub_files(), files);
}

/// The hub's own ports are never chosen again, not even while they are free. A move to the
/// leaf port it has would send no new listener, and the server waits for one.
#[tokio::test]
async fn a_move_never_chooses_a_port_the_hub_has_now() {
    // The other program ends right after the look that finds its port taken.
    for taken in [HUB_LEAF_PORT, HUB_ADMIN_PORT] {
        let fixture = running_hub().await;
        let area = fixture
            .restart_with(None, |port| {
                !TAKEN.with_borrow_mut(|taken| {
                    let found = taken.contains(&port);
                    taken.retain(|other| *other != port);
                    found
                })
            })
            .await;
        let generation = area.current().generation;
        take(&[taken]);
        assert!(area.port_taken(generation, taken).await);
        assert!(area.current().generation > generation);
        fixture.assert_ports(&area, 7432, 17432).await;
    }

    // After a change that stopped halfway the hub's two ports are from different pairs, so
    // its leaf port is free together with the admin port of the first pair.
    let fixture = running_hub().await;
    let conf = std::fs::read_to_string(fixture.files.server_conf()).unwrap();
    std::fs::write(
        fixture.files.server_conf(),
        with_admin_port(&conf, 17432).unwrap(),
    )
    .unwrap();
    let area = fixture
        .restart_with(None, |port| {
            !TAKEN.with_borrow(|taken| taken.contains(&port))
        })
        .await;
    fixture.assert_ports(&area, HUB_LEAF_PORT, 17432).await;
    let generation = area.current().generation;
    take(&[17432]);
    assert!(area.port_taken(generation, 17432).await);
    assert!(area.current().generation > generation);
    fixture.assert_ports(&area, 7442, 17442).await;
}

#[tokio::test(start_paused = true)]
async fn the_hub_moves_at_most_once_in_60_seconds() {
    let fixture = running_hub().await;
    take(&[HUB_ADMIN_PORT]);
    assert!(fixture.report(HUB_ADMIN_PORT).await);
    fixture.assert_ports(&fixture.area, 7432, 17432).await;

    take(&[HUB_ADMIN_PORT, 17432]);
    let files = fixture.hub_files();
    assert!(!fixture.report(17432).await);
    tokio::time::advance(Duration::from_secs(59)).await;
    assert!(!fixture.report(17432).await);
    assert_eq!(fixture.hub_files(), files);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(fixture.report(17432).await);
    fixture.assert_ports(&fixture.area, 7442, 17442).await;
}

/// ck-bus stopped after it wrote `server.conf` and before it wrote the record.
#[tokio::test]
async fn a_change_of_ports_that_stopped_halfway_ends_in_a_hub_that_starts() {
    let fixture = running_hub().await;
    let before = fixture.record();
    let conf = std::fs::read_to_string(fixture.files.server_conf()).unwrap();
    std::fs::write(
        fixture.files.server_conf(),
        with_admin_port(&conf, 17432).unwrap(),
    )
    .unwrap();
    fixture.server.asked_at.lock().unwrap().clear();

    // The engine and ck-bus agree on both ports, and the hub is up on them.
    let restarted = fixture.restart(None).await;
    fixture.assert_ports(&restarted, HUB_LEAF_PORT, 17432).await;
    assert_eq!(restarted.health_metrics()["fed.hub_setup"], json!("ready"));
    let asked = fixture.server.asked_at.lock().unwrap().clone();
    assert!(!asked.is_empty() && asked.iter().all(|port| *port == 17432));
    assert_eq!(
        fixture.record(),
        HubRecord {
            admin_port: Some(17432),
            ..before
        }
    );
}

/// With the two files written in the other order, the record would be the one that changed.
#[tokio::test]
async fn a_change_of_ports_that_cannot_be_written_leaves_the_old_ones() {
    // `server.conf` can't be written, so the record stays as well.
    let fixture = running_hub().await;
    let before = fixture.record();
    std::fs::remove_file(fixture.files.server_conf()).unwrap();
    take(&[HUB_ADMIN_PORT]);
    assert!(!fixture.report(HUB_ADMIN_PORT).await);
    assert_eq!(fixture.record(), before);

    // The record can't be written, so `server.conf` gets its old port back.
    let fixture = running_hub().await;
    let state = fixture.area.current();
    let conf = std::fs::read_to_string(fixture.files.server_conf()).unwrap();
    let path = record::record_path(&fixture.files.store_root);
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir_all(path.join("in the way")).unwrap();
    take(&[HUB_ADMIN_PORT]);
    assert!(!fixture.report(HUB_ADMIN_PORT).await);
    assert_eq!(
        std::fs::read_to_string(fixture.files.server_conf()).unwrap(),
        conf
    );
    assert_eq!(fixture.area.current(), state);
}

/// Everything in ck-bus that talks to the hub uses the new ports after a change, without a
/// restart. (The leaf of this computer: `a_self_hub_that_moved_is_dialed_at_its_new_port_at_once`.
/// The connections behind `HubServer`: `production::tests`.)
#[tokio::test]
async fn after_a_change_of_ports_every_request_goes_to_the_new_ones() {
    let fixture = running_hub().await;
    let nkey = leaf_nkey();
    fixture.area.leaf_issue(PEER_FP, &nkey).await.unwrap();
    assert_eq!(fixture.server.release_connections(), (1, 1));
    assert_eq!(fixture.metric("fed.hub_leafs_connected"), json!(0));

    take(&[HUB_ADMIN_PORT]);
    fixture.server.asked_at.lock().unwrap().clear();
    let applied = fixture.server.applied.lock().unwrap().len();
    assert!(fixture.report(HUB_ADMIN_PORT).await);
    // The old connections are gone before the new instance answers.
    assert_eq!(fixture.server.release_connections(), (1, 0));
    assert_eq!(fixture.server.disconnects.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.metric("fed.hub_setup"), json!("setting_up"));
    assert_eq!(fixture.metric("fed.hub_leafs_connected"), Value::Null);
    assert_eq!(
        fixture
            .area
            .leaf_issue(PEER_FP, &nkey)
            .await
            .unwrap_err()
            .code,
        issue_code::HUB_NOT_READY
    );

    fixture.area.step(Instant::now()).await;
    assert_eq!(fixture.metric("fed.hub_setup"), json!("ready"));
    assert_eq!(fixture.metric("fed.hub_leafs_connected"), json!(0));
    assert_eq!(fixture.server.applied.lock().unwrap().len(), applied + 1);
    assert_eq!(fixture.server.release_connections(), (2, 1));
    fixture.area.leaf_issue(PEER_FP, &nkey).await.unwrap();
    let asked = fixture.server.asked_at.lock().unwrap().clone();
    assert!(asked.iter().all(|port| *port == 17432), "{asked:?}");
}

/// A request that was under way when the ports changed brings nothing of the old hub back.
#[tokio::test]
async fn a_request_that_outlasts_a_change_of_ports_leaves_nothing_behind() {
    for release_connection in [true, false] {
        let fixture = running_hub().await;
        if release_connection {
            fixture.server.releases.lock().unwrap()[0].store(false, Ordering::SeqCst);
        }
        let answer = Arc::new(Notify::new());
        *fixture.server.answers_after.lock().unwrap() = Some(answer.clone());
        fixture.server.leafs.store(3, Ordering::SeqCst);
        take(&[HUB_ADMIN_PORT]);
        // The leaf count is due after ten seconds.
        let step = fixture.area.step(Instant::now() + Duration::from_secs(11));
        tokio::join!(step, async {
            while fixture.server.answers_after.lock().unwrap().is_some() {
                tokio::task::yield_now().await;
            }
            assert!(fixture.report(HUB_ADMIN_PORT).await);
            answer.notify_one();
        });
        assert_eq!(fixture.server.release_connections().1, 0);
        assert_eq!(fixture.metric("fed.hub_leafs_connected"), Value::Null);
        fixture.area.step(Instant::now()).await;
        assert_eq!(fixture.server.release_connections().1, 1);
        assert_eq!(fixture.metric("fed.hub_leafs_connected"), json!(3));
    }
}

/// The same with real ports: whichever one another program holds, the hub ends on two that
/// can be bound.
#[tokio::test]
async fn a_hub_moves_off_a_port_with_a_real_listener() {
    for hold in [&["leaf"][..], &["admin"], &["leaf", "admin"]] {
        let vault = KeyVault::default();
        mint_hub_keys(&vault);
        let fixture = Fixture::with_ports(
            HubTiming::default(),
            None,
            vault,
            subc_os::account_number(),
            port_is_free,
        );
        fixture.become_hub().await;
        let old = fixture.record().ports();
        assert!(!fixture.report(old.leaf).await, "its ports are free");
        let held: Vec<_> = hold
            .iter()
            .map(|name| if *name == "leaf" { old.leaf } else { old.admin })
            .map(|port| std::net::TcpListener::bind(("127.0.0.1", port)).unwrap())
            .collect();
        let taken = held[0].local_addr().unwrap().port();
        assert!(fixture.report(taken).await);
        let new = fixture.record().ports();
        assert!(new.leaf != old.leaf && new.admin != old.admin);
        assert!(port_is_free(new.leaf) && port_is_free(new.admin));
        let conf = std::fs::read_to_string(fixture.files.server_conf()).unwrap();
        assert_eq!(admin_port(&conf), Ok(new.admin));
    }
}
