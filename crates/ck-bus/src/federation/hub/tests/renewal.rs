//! A computer that takes the hub role back after it was linked to another computer's hub
//! starts as a new hub: another key, empty account-wide streams, and nobody ever hears the
//! old id again.

use std::{
    fs,
    path::{Path, PathBuf},
};

use super::*;
use crate::{
    bootstrap::store::Store,
    credentials::vault::VaultSigning as _,
    federation::hub::{area::HubListener, handler::send_states},
};

mod requested;

const INBOX: &str = "HUB_INBOX_fedcba9876543210fedcba9876543210_0f1e2d3c4b5a6978";

fn own_row(generation: Option<&str>) -> HubView {
    HubView::SelfHub {
        fingerprint: HUB_FP.to_string(),
        generation: generation.map(str::to_string),
        resume_hub_id: None,
    }
}

/// What the hub server's wrapper and its engine do: they take every state, and the engine
/// answers at the admin port while it has a listener.
struct Wrapper(tokio::task::JoinHandle<()>);

impl Wrapper {
    async fn start(area: &Arc<HubArea>, server: &Arc<FakeServer>) -> Self {
        let (area, server) = (area.clone(), server.clone());
        let task = tokio::spawn(async move {
            send_states(&area, |body| {
                let state: Value = serde_json::from_slice(&body).unwrap();
                let listens = state["result"].get("hub_listener").is_some();
                server.listening.store(listens, Ordering::SeqCst);
                async { true }
            })
            .await;
        });
        tokio::task::yield_now().await;
        Self(task)
    }
}

impl Drop for Wrapper {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A computer that was the hub under the row "1" and whose leaf then linked to the hub of
/// another computer.
struct Earlier {
    fixture: Fixture,
    old: HubRecord,
}

impl Earlier {
    async fn new() -> Self {
        let fixture = running_hub().await;
        fixture.vault.can_rotate.store(true, Ordering::SeqCst);
        fixture.area.apply_hub(own_row(Some("1")));
        fixture.area.step(Instant::now()).await;
        fixture
            .area
            .leaf_issue(PEER_FP, &leaf_nkey())
            .await
            .unwrap();
        let old = fixture.record();
        assert_eq!(old.role_generation.as_deref(), Some("1"));
        let earlier = Self { fixture, old };
        for stream in ["HUB_IDLOG", "KV_residence", INBOX] {
            fs::create_dir_all(earlier.streams().join(stream)).unwrap();
            fs::write(earlier.streams().join(stream).join("meta.inf"), stream).unwrap();
        }
        // A real server makes this folder, too, once its settings changed while it ran.
        fs::create_dir_all(earlier.fixture.files.js_dir().join("ocsp")).unwrap();
        earlier.linked_to(PEER_FP);
        earlier
    }

    fn linked_to(&self, computer: &str) {
        Store::new(self.fixture.files.store_root.clone())
            .write_last_linked_hub(computer)
            .unwrap();
    }

    fn streams(&self) -> PathBuf {
        self.fixture
            .files
            .js_dir()
            .join("jetstream")
            .join(&self.old.hub_account)
            .join("streams")
    }

    /// The streams that were set aside, whichever call moved them.
    fn set_aside(&self) -> Vec<String> {
        let earlier = self.fixture.files.hub_dir.join("earlier");
        if !earlier.exists() {
            return Vec::new();
        }
        let mut streams: Vec<_> = names(&earlier)
            .iter()
            .flat_map(|folder| names(&earlier.join(folder)))
            .collect();
        streams.sort();
        streams
    }

    fn assert_streams_untouched(&self) {
        assert_eq!(names(&self.streams()), ["HUB_IDLOG", INBOX, "KV_residence"]);
        assert!(self.set_aside().is_empty());
    }

    fn rotations(&self) -> usize {
        self.fixture.vault.rotations.load(Ordering::SeqCst)
    }

    /// The computer without the role, long enough that its hub server has ended.
    async fn away(&self) {
        let area = &self.fixture.area;
        area.apply_hub(peer_hub());
        area.step(Instant::now()).await;
        tokio::time::advance(Duration::from_secs(600)).await;
        area.step(Instant::now()).await;
        assert_eq!(area.current().listener, None);
    }

    /// ck-bus after a restart, which hears the hub row `generation` but hasn't acted on it.
    fn restarted(&self, generation: Option<&str>) -> Arc<HubArea> {
        self.restarted_beside(None, generation)
    }

    fn restarted_beside(
        &self,
        local_server_url: Option<&str>,
        generation: Option<&str>,
    ) -> Arc<HubArea> {
        let area = HubArea::new(
            HubDeps {
                callosum: Arc::new(NoCallosum),
                devices: self.fixture.devices.clone(),
                vault: self.fixture.vault.clone(),
                server: self.fixture.server.clone(),
                own: Arc::new(FakeOwn),
                files: self.fixture.files.clone(),
                local_server_url: local_server_url.map(str::to_string),
                account: subc_os::FIRST_ACCOUNT,
                port_is_free: |port| !TAKEN.with_borrow(|taken| taken.contains(&port)),
            },
            HubTiming::default(),
        );
        area.apply_hub(own_row(generation));
        area
    }

    /// Lets `area` work for `seconds`, one step a second, and checks at each one that it
    /// serves nothing and tells nobody the old identity.
    async fn waits(&self, area: &Arc<HubArea>, seconds: u64) {
        for _ in 0..seconds {
            area.step(Instant::now()).await;
            tokio::task::yield_now().await;
            assert_eq!(area.identity_json(), None);
            assert_eq!(area.current().listener, None);
            tokio::time::advance(Duration::from_secs(1)).await;
        }
    }

    /// Lets `area` work until it knows its identity, and says after how many seconds.
    async fn finishes(&self, area: &Arc<HubArea>) -> u64 {
        let began = Instant::now();
        loop {
            area.step(Instant::now()).await;
            tokio::task::yield_now().await;
            match area.identity_json() {
                Some(identity) => {
                    assert_ne!(identity["spki_sha256"], json!(self.old.spki_sha256));
                    return began.elapsed().as_secs();
                }
                None => assert_eq!(area.current().listener, None),
            }
            assert!(began.elapsed().as_secs() < 1_000, "the hub never came back");
            tokio::time::advance(Duration::from_secs(1)).await;
        }
    }

    /// Lets `area` work until it serves the hub that this computer had before.
    async fn comes_back(&self, area: &Arc<HubArea>) {
        for _ in 0..60 {
            area.step(Instant::now()).await;
            tokio::task::yield_now().await;
            if let Some(identity) = area.identity_json() {
                assert_eq!(identity["spki_sha256"], json!(self.old.spki_sha256));
                return;
            }
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        panic!("the earlier hub never came back");
    }

    /// The one end that every way back leads to: a new id, empty account-wide streams, one
    /// replaced key, and nothing left to do after another restart.
    async fn assert_new_hub(&self, area: &Arc<HubArea>, generation: Option<&str>) {
        let record = self.fixture.record();
        let public = self
            .fixture
            .vault
            .raw_public(&key(RootCredential::BusHubTls));
        assert_eq!(record.spki_sha256, spki_sha256_hex(&public));
        assert_ne!(record.spki_sha256, self.old.spki_sha256);
        assert_eq!(certificate_public_key(&record.cert_der), Some(public));
        assert_eq!(record.role_generation.as_deref(), generation);
        assert_eq!(record.hub_account, self.old.hub_account);
        assert_eq!(record.issued, self.old.issued);
        assert_eq!(self.rotations(), 1);
        assert_eq!(names(&self.streams()), [INBOX]);
        assert_eq!(self.set_aside(), ["HUB_IDLOG", "KV_residence"]);
        assert_eq!(area.current().listener, Some(HubListener::from(&record)));
        assert_eq!(area.health_metrics()["fed.hub_setup"], json!("ready"));
        assert_eq!(area.health_metrics()["fed.hub_setup_error"], Value::Null);

        if generation.is_some() {
            // The leaf hasn't linked to the new hub yet, so its last hub is still the other
            // computer's. Only the generation in the record says that this is done.
            let again = self.restarted(generation);
            again.step(Instant::now()).await;
            assert_eq!(
                again.identity_json().unwrap()["spki_sha256"],
                json!(record.spki_sha256)
            );
            assert_eq!(self.rotations(), 1);
        }
    }
}

fn unix_ms() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.unwrap().as_millis() as u64
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[tokio::test(start_paused = true)]
async fn a_computer_that_is_the_hub_again_after_another_one_starts_a_new_hub() {
    let earlier = Earlier::new().await;
    let area = &earlier.fixture.area;
    let _wrapper = Wrapper::start(area, &earlier.fixture.server).await;
    earlier.away().await;

    area.apply_hub(own_row(Some("3")));
    // From the first moment on, before anything else has run.
    assert_eq!(area.identity_json(), None);
    earlier.finishes(area).await;
    earlier.assert_new_hub(area, Some("3")).await;
}

#[tokio::test(start_paused = true)]
async fn hub_memory_starts_old_when_a_new_identity_gets_an_empty_store() {
    let earlier = Earlier::new().await;
    let area = &earlier.fixture.area;
    let reply = memory::memory_request(area, json!({"step": "change_over"})).await;
    assert_eq!(reply["result"]["state"], "changed");
    let server = &earlier.fixture.server;
    let _wrapper = Wrapper::start(area, server).await;
    earlier.away().await;

    // The restarted engine sees an empty store once the old store is set aside.
    server.streams.lock().unwrap().clear();
    server.memory_actions();
    area.apply_hub(own_row(Some("3")));
    earlier.finishes(area).await;
    assert!(earlier.fixture.record().memory_change.is_none());
    assert_eq!(server.memory_actions(), ["old"]);
    assert_eq!(
        memory::memory_request(area, json!({})).await["result"]["state"],
        "old"
    );
}

/// The row has no generation with an older Callosum. Then where the leaf was linked decides.
#[tokio::test(start_paused = true)]
async fn a_row_without_a_generation_is_no_reason_to_keep_the_old_hub() {
    let earlier = Earlier::new().await;
    let area = &earlier.fixture.area;
    let _wrapper = Wrapper::start(area, &earlier.fixture.server).await;
    earlier.away().await;
    area.apply_hub(own_row(None));
    earlier.finishes(area).await;
    let record = earlier.fixture.record();
    assert_ne!(record.spki_sha256, earlier.old.spki_sha256);
    assert_eq!(earlier.rotations(), 1);
}

/// A record from an earlier ck-bus says nothing about its row. That alone changes nothing,
/// and together with a link to another hub it doesn't keep the old one.
#[tokio::test(start_paused = true)]
async fn a_record_without_a_generation_gets_one_and_is_no_reason_by_itself() {
    let earlier = Earlier::new().await;
    let mut record = earlier.old.clone();
    record.role_generation = None;
    record::write(&earlier.fixture.files.store_root, &record).unwrap();

    earlier.linked_to(HUB_FP);
    let area = earlier.restarted(Some("1"));
    area.step(Instant::now()).await;
    assert_eq!(earlier.fixture.record(), earlier.old);
    assert_eq!(earlier.rotations(), 0);

    record::write(&earlier.fixture.files.store_root, &record).unwrap();
    earlier.linked_to(PEER_FP);
    let area = earlier.restarted(Some("1"));
    let _wrapper = Wrapper::start(&area, &earlier.fixture.server).await;
    earlier.finishes(&area).await;
    earlier.assert_new_hub(&area, Some("1")).await;
}

/// The hub keeps its id, its streams and its running server as long as one condition is
/// missing, after a restart and without one.
#[tokio::test(start_paused = true)]
async fn no_single_condition_makes_a_new_hub() {
    type Change = fn(&Earlier);
    let cases: [(&str, &str, Change); 5] = [
        (
            "only the generation went up; the leaf was always linked to this hub",
            "7",
            |earlier| earlier.linked_to(HUB_FP),
        ),
        ("the leaf never linked to any hub", "7", |earlier| {
            fs::remove_file(link_history(earlier)).unwrap()
        }),
        ("the leaf's last hub can't be read", "7", |earlier| {
            fs::write(link_history(earlier), b"{").unwrap()
        }),
        ("the leaf's last hub isn't named", "7", |earlier| {
            fs::write(link_history(earlier), b"{}").unwrap()
        }),
        ("the identity was made for this row", "1", |_| {}),
    ];
    for (why, generation, change) in cases {
        let earlier = Earlier::new().await;
        change(&earlier);
        let before = earlier.fixture.area.current();
        let restarted = earlier.restarted(Some(generation));
        earlier.fixture.area.apply_hub(own_row(Some(generation)));
        for area in [&earlier.fixture.area, &restarted] {
            area.step(Instant::now()).await;
            assert_eq!(
                area.identity_json().expect(why)["spki_sha256"],
                json!(earlier.old.spki_sha256),
                "{why}"
            );
            assert_eq!(
                area.current().listener,
                Some((&earlier.old).into()),
                "{why}"
            );
            assert_eq!(area.health_metrics()["fed.hub_setup"], json!("ready"));
        }
        assert_eq!(
            earlier.fixture.area.current().generation,
            before.generation,
            "the running server isn't touched: {why}"
        );
        assert_eq!(earlier.rotations(), 0, "{why}");
        earlier.assert_streams_untouched();
    }
}

fn link_history(earlier: &Earlier) -> PathBuf {
    earlier
        .fixture
        .files
        .store_root
        .join("last_linked_hub.json")
}

#[tokio::test(start_paused = true)]
async fn an_unreadable_link_history_is_logged_once() {
    let earlier = Earlier::new().await;
    fs::write(link_history(&earlier), b"{").unwrap();
    let area = &earlier.fixture.area;
    crate::federation::leaf::area::LOGGED.take();
    for generation in ["7", "8", "9"] {
        area.apply_hub(own_row(Some(generation)));
        area.step(Instant::now()).await;
    }
    let logged = crate::federation::leaf::area::LOGGED.take();
    let kept = logged
        .iter()
        .filter(|line| line.to_string().contains("hub_identity_kept"));
    assert_eq!(kept.count(), 1);
}

/// A first hub has nothing old, wherever its leaf was linked before.
#[tokio::test(start_paused = true)]
async fn a_first_hub_setup_after_a_link_to_another_hub_replaces_no_key() {
    let fixture = Fixture::new();
    fixture.vault.can_rotate.store(true, Ordering::SeqCst);
    let store = Store::new(fixture.files.store_root.clone());
    store.write_last_linked_hub(PEER_FP).unwrap();
    fixture.area.apply_hub(own_row(Some("4")));
    fixture.area.step(Instant::now()).await;
    let record = fixture.record();
    assert_eq!(record.role_generation.as_deref(), Some("4"));
    assert_eq!(fixture.metric("fed.hub_setup"), json!("ready"));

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
    restarted.apply_hub(own_row(Some("4")));
    restarted.step(Instant::now()).await;
    assert_eq!(restarted.current().listener, Some((&record).into()));
    assert_eq!(fixture.vault.rotations.load(Ordering::SeqCst), 0);
}

/// Whatever else is written to the record notes the row that the hub serves under now.
#[tokio::test(start_paused = true)]
async fn a_record_that_is_written_anyway_notes_the_current_row() {
    let earlier = Earlier::new().await;
    earlier.linked_to(HUB_FP);
    let area = &earlier.fixture.area;
    let generation = || earlier.fixture.record().role_generation.unwrap();
    area.apply_hub(own_row(Some("2")));
    area.step(Instant::now()).await;
    assert_eq!(generation(), "1", "a new row alone writes nothing");
    area.leaf_issue(PEER_FP, &leaf_nkey()).await.unwrap();
    assert_eq!(generation(), "2");

    area.apply_hub(own_row(Some("3")));
    take(&[HUB_ADMIN_PORT]);
    assert!(earlier.fixture.report(HUB_ADMIN_PORT).await);
    take(&[]);
    assert_eq!(generation(), "3");

    area.apply_hub(own_row(Some("4")));
    earlier.fixture.vault.mint(
        &key(RootCredential::BusHubOperator),
        KeyPair::new_operator(),
    );
    tokio::time::advance(Duration::from_secs(60)).await;
    area.step(Instant::now()).await;
    assert_eq!(generation(), "4");

    // A hub that only serves its last leaves isn't the hub of the new row.
    area.apply_hub(peer_hub());
    area.leaf_issue(PEER_FP, &leaf_nkey()).await.unwrap();
    assert_eq!(generation(), "4");
}

/// The way back comes while the old server still serves its last leaves. It has to end
/// before any of its files move, and then nothing else is waited for.
#[tokio::test(start_paused = true)]
async fn nothing_moves_while_the_old_server_runs() {
    let earlier = Earlier::new().await;
    let (area, server) = (&earlier.fixture.area, &earlier.fixture.server);
    let wrapper = Wrapper::start(area, server).await;
    area.apply_hub(peer_hub());
    area.step(Instant::now()).await;
    assert!(area.current().listener.is_some());

    area.apply_hub(own_row(Some("3")));
    drop(wrapper);
    let taken = earlier.fixture.area.current();
    // An engine that takes ten seconds to end.
    earlier.waits(area, 10).await;
    assert!(area.current().generation > taken.generation);
    earlier.assert_streams_untouched();
    assert_eq!(earlier.rotations(), 0);
    assert_eq!(area.health_metrics()["fed.hub_setup"], json!("setting_up"));
    let error = area.health_metrics()["fed.hub_setup_error"].to_string();
    assert!(error.contains("earlier server has ended"), "{error}");

    server.listening.store(false, Ordering::SeqCst);
    assert_eq!(earlier.finishes(area).await, 0, "a closed port is enough");
    earlier.assert_new_hub(area, Some("3")).await;
}

/// NATS reads its store before it opens a port, so silence proves nothing about a server
/// that was never seen to answer.
#[tokio::test(start_paused = true)]
async fn a_silent_server_counts_as_ended_only_after_its_wrapper_had_the_withdrawal_for_30_s() {
    let earlier = Earlier::new().await;
    let server = &earlier.fixture.server;
    let area = earlier.restarted(Some("3"));
    earlier.waits(&area, 120).await;
    let error = area.health_metrics()["fed.hub_setup_error"].to_string();
    assert!(
        error.contains("its server program runs and answers"),
        "{error}"
    );

    let first = Wrapper::start(&area, server).await;
    earlier.waits(&area, 25).await;
    // The connection is lost. The next wrapper has to hear of the withdrawal, too.
    drop(first);
    earlier.waits(&area, 60).await;
    let _second = Wrapper::start(&area, server).await;
    earlier.waits(&area, 30).await;
    earlier.assert_streams_untouched();
    assert_eq!(earlier.finishes(&area).await, 0);
    earlier.assert_new_hub(&area, Some("3")).await;
}

/// The other program has had the port since this computer was the hub last. The new hub
/// comes up all the same and then moves to other ports, as any hub does.
#[tokio::test(start_paused = true)]
async fn another_program_at_the_admin_port_does_not_keep_the_hub_off() {
    let earlier = Earlier::new().await;
    let area = earlier.restarted(Some("3"));
    let states = area.clone();
    // Whatever the wrapper is told, something answers at the port.
    earlier
        .fixture
        .server
        .listening
        .store(true, Ordering::SeqCst);
    let wrapper = tokio::spawn(async move { send_states(&states, |_| async { true }).await });
    earlier.waits(&area, 30).await;
    earlier.assert_streams_untouched();
    earlier.finishes(&area).await;
    earlier.assert_new_hub(&area, Some("3")).await;
    let pin = earlier.fixture.record().spki_sha256;

    take(&[HUB_ADMIN_PORT]);
    let generation = area.current().generation;
    assert!(area.port_taken(generation, HUB_ADMIN_PORT).await);
    take(&[]);
    earlier.fixture.assert_ports(&area, 7432, 17432).await;
    assert_eq!(earlier.fixture.record().spki_sha256, pin);
    wrapper.abort();
}

/// Nobody reports a port that the local message server has while the hub has no listener, so
/// the renewal itself moves the hub.
#[tokio::test(start_paused = true)]
async fn the_local_servers_port_is_left_to_it() {
    let earlier = Earlier::new().await;
    let area = earlier.restarted_beside(Some("nats://127.0.0.1:17422"), Some("3"));
    let _wrapper = Wrapper::start(&area, &earlier.fixture.server).await;
    earlier.finishes(&area).await;
    earlier.fixture.assert_ports(&area, 7432, 17432).await;
    earlier.assert_new_hub(&area, Some("3")).await;
}

/// ck-bus can end at any point. Whatever was done by then, the next start ends with the same
/// hub and one replaced key.
#[tokio::test(start_paused = true)]
async fn a_stop_after_any_step_ends_in_the_same_new_hub() {
    enum Stop {
        AfterTheWithdrawal,
        HalfwayThroughTheMove,
        AfterTheMove,
        AfterTheNewKey,
        BeforeTheRecord,
    }
    for stop in [
        Stop::AfterTheWithdrawal,
        Stop::HalfwayThroughTheMove,
        Stop::AfterTheMove,
        Stop::AfterTheNewKey,
        Stop::BeforeTheRecord,
    ] {
        let earlier = Earlier::new().await;
        let fixture = &earlier.fixture;
        let conf = fixture.files.server_conf();
        let conf_before = fs::read(&conf).unwrap();
        let area = earlier.restarted(Some("3"));
        let wrapper = Wrapper::start(&area, &fixture.server).await;
        earlier.waits(&area, 30).await;
        earlier.assert_streams_untouched();
        match stop {
            Stop::AfterTheWithdrawal => {}
            Stop::HalfwayThroughTheMove => {
                let folder = fixture.files.hub_dir.join("earlier");
                let target = folder.join(unix_ms().to_string());
                fs::create_dir_all(&target).unwrap();
                fs::rename(
                    earlier.streams().join("HUB_IDLOG"),
                    target.join("HUB_IDLOG"),
                )
                .unwrap();
            }
            Stop::AfterTheMove | Stop::AfterTheNewKey => {
                *fixture.vault.refuses.lock().unwrap() = Some("vault_locked");
                earlier.waits(&area, 1).await;
                assert_eq!(earlier.set_aside(), ["HUB_IDLOG", "KV_residence"]);
                assert_eq!(earlier.rotations(), 0);
                *fixture.vault.refuses.lock().unwrap() = None;
                if matches!(stop, Stop::AfterTheNewKey) {
                    // The answer to this one never arrived.
                    let old = certificate_public_key(&earlier.old.cert_der).unwrap();
                    fixture.vault.rotate_hub_tls(&old).await.unwrap();
                }
            }
            Stop::BeforeTheRecord => {
                // A folder with an entry can't be replaced by a file.
                fs::remove_file(&conf).unwrap();
                fs::create_dir_all(conf.join("entry")).unwrap();
                earlier.waits(&area, 1).await;
                assert_eq!(earlier.rotations(), 1);
                fs::remove_dir_all(&conf).unwrap();
                fs::write(&conf, &conf_before).unwrap();
            }
        }
        assert_eq!(fixture.record(), earlier.old);
        drop(wrapper);
        drop(area);

        let next = earlier.restarted(Some("3"));
        let _wrapper = Wrapper::start(&next, &fixture.server).await;
        earlier.finishes(&next).await;
        earlier.assert_new_hub(&next, Some("3")).await;
    }
}

/// Emptied streams under an id that other computers know would look like damage, so without
/// a new key everything stays as it was.
#[tokio::test(start_paused = true)]
async fn a_vault_without_the_new_operation_leaves_the_hub_as_it_is() {
    for within_ten_minutes in [true, false] {
        let earlier = Earlier::new().await;
        let area = &earlier.fixture.area;
        earlier
            .fixture
            .vault
            .can_rotate
            .store(false, Ordering::SeqCst);
        let before = area.current();
        if within_ten_minutes {
            area.apply_hub(peer_hub());
            area.step(Instant::now()).await;
        } else {
            earlier.away().await;
        }
        crate::federation::leaf::area::LOGGED.take();
        area.apply_hub(own_row(Some("3")));
        for _ in 0..3 {
            area.step(Instant::now()).await;
        }
        assert_eq!(
            area.identity_json().unwrap()["spki_sha256"],
            json!(earlier.old.spki_sha256)
        );
        assert_eq!(area.current().listener, before.listener);
        assert_eq!(
            area.current().generation == before.generation,
            within_ten_minutes
        );
        assert_eq!(area.health_metrics()["fed.hub_setup"], json!("ready"));
        assert_eq!(area.health_metrics()["fed.hub_setup_error"], Value::Null);
        earlier.assert_streams_untouched();
        let calls = earlier.fixture.vault.calls.lock().unwrap().clone();
        assert!(!calls.iter().any(|call| call.starts_with("rotate")));
        let logged = crate::federation::leaf::area::LOGGED.take();
        let kept: Vec<_> = logged
            .iter()
            .map(|line| line.to_string())
            .filter(|line| line.contains("hub_identity_kept"))
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert!(kept[0].contains("bus-hub-tls-rotate/v1"), "{kept:?}");
    }
}

/// While the vault can't make a key, nothing has been given up yet: the streams stay and a
/// server that still runs isn't stopped. Nobody gets the old identity meanwhile.
#[tokio::test(start_paused = true)]
async fn a_vault_that_is_locked_or_away_is_waited_for_before_anything_changes() {
    // The second code is what the vault answers in its first seconds after a start.
    for refusal in [
        Some("vault_locked"),
        Some("grant_revocations_pending"),
        None,
    ] {
        let earlier = Earlier::new().await;
        let area = &earlier.fixture.area;
        let vault = &earlier.fixture.vault;
        let _wrapper = Wrapper::start(area, &earlier.fixture.server).await;
        area.apply_hub(peer_hub());
        area.step(Instant::now()).await;
        let running = area.current();

        *vault.refuses.lock().unwrap() = refusal;
        vault.down.store(refusal.is_none(), Ordering::SeqCst);
        area.apply_hub(own_row(Some("3")));
        for _ in 0..120 {
            area.step(Instant::now()).await;
            assert_eq!(area.identity_json(), None);
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        assert_eq!(area.current(), running);
        earlier.assert_streams_untouched();
        assert_eq!(area.health_metrics()["fed.hub_setup"], json!("failed"));
        let error = area.health_metrics()["fed.hub_setup_error"].to_string();
        assert!(
            error.contains("If the vault is locked, unlock it"),
            "{error}"
        );
        assert_eq!(told_why(area, Principal::Direct, "ck").await, error);
        let fed = format!("fed-computer:{PEER_FP}");
        let callosum = reserved("callosum").unwrap();
        assert_eq!(told_why(area, callosum.clone(), &fed).await, "null");
        assert_eq!(told_why(area, callosum, "callosum").await, error);
        let fonsos = reserved("entorhinal").unwrap();
        assert_eq!(told_why(area, fonsos, "entorhinal").await, "null");

        *vault.refuses.lock().unwrap() = None;
        vault.down.store(false, Ordering::SeqCst);
        earlier.finishes_after_a_running_server(area).await;
        earlier.assert_new_hub(area, Some("3")).await;
    }
}

/// What `ckbus.hub_status` tells this caller about a hub that can't start.
async fn told_why(area: &Arc<HubArea>, principal: Principal, harness: &str) -> String {
    let (leaf, _store_dir) = crate::federation::leaf::tests::test_area();
    let request = json!({"method": "ckbus.hub_status", "params": {}});
    let caller = caller(Some(principal), harness);
    let Some(HandlerOutcome::Response(body)) = query(area, &leaf, Some(&caller), &request).await
    else {
        panic!("no hub status");
    };
    serde_json::from_slice::<Value>(&body).unwrap()["result"]["hub_setup_error"].to_string()
}

impl Earlier {
    /// Like [`Self::finishes`], for a server that keeps running until the vault is back.
    async fn finishes_after_a_running_server(&self, area: &Arc<HubArea>) {
        let running = area.current();
        for _ in 0..400 {
            area.step(Instant::now()).await;
            tokio::task::yield_now().await;
            if area.current() != running {
                self.finishes(area).await;
                return;
            }
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        panic!("the vault is back and the hub didn't notice");
    }
}

/// A vault that locks after the server was stopped: the hub stays off, because the old
/// streams are gone and the old id must not come back.
#[tokio::test(start_paused = true)]
async fn a_vault_that_locks_halfway_keeps_the_hub_off_until_it_opens() {
    let earlier = Earlier::new().await;
    let area = earlier.restarted(Some("3"));
    let vault = &earlier.fixture.vault;
    let _wrapper = Wrapper::start(&area, &earlier.fixture.server).await;
    earlier.waits(&area, 10).await;
    *vault.refuses.lock().unwrap() = Some("vault_locked");
    earlier.waits(&area, 300).await;
    assert_eq!(earlier.set_aside(), ["HUB_IDLOG", "KV_residence"]);
    let error = area.health_metrics()["fed.hub_setup_error"].to_string();
    assert!(
        error.contains("If the vault is locked, unlock it"),
        "{error}"
    );
    *vault.refuses.lock().unwrap() = None;
    earlier.finishes(&area).await;
    earlier.assert_new_hub(&area, Some("3")).await;
}

fn back_to(hub_id: &str) -> HubView {
    HubView::SelfHub {
        fingerprint: HUB_FP.to_string(),
        generation: Some("7".to_string()),
        resume_hub_id: Some(hub_id.to_string()),
    }
}

/// A computer whose join came to nothing gets its own hub back whole, although it was linked
/// to another one and its row has a new generation.
#[tokio::test(start_paused = true)]
async fn a_computer_goes_back_to_the_hub_that_it_had() {
    let earlier = Earlier::new().await;
    let area = &earlier.fixture.area;
    let (leaf, _store_dir) = crate::federation::leaf::tests::test_area();
    let read = json!({ "method": "ckbus.own_hub_read", "params": {} });
    let callosum = caller(reserved("callosum"), "callosum");
    let own = json!({ "own_hub": { "hub_id": earlier.old.spki_sha256, "generation": "1" } });
    let answer = format!("response {}", json!({ "result": own }));
    earlier.away().await;
    assert_eq!(
        outcome_code(query(area, &leaf, Some(&callosum), &read).await),
        answer
    );
    for refused in [
        caller(Some(Principal::Direct), "ck"),
        caller(reserved("nats-hub"), "ck-nats-server"),
    ] {
        assert_eq!(
            outcome_code(query(area, &leaf, Some(&refused), &read).await),
            "not admitted"
        );
    }
    // A computer that started while another one was the hub hasn't read its record.
    let started = earlier.restarted(Some("1"));
    started.apply_hub(peer_hub());
    started.step(Instant::now()).await;
    assert_eq!(
        outcome_code(query(&started, &leaf, Some(&callosum), &read).await),
        answer
    );

    started.apply_hub(back_to(&earlier.old.spki_sha256));
    let _wrapper = Wrapper::start(&started, &earlier.fixture.server).await;
    earlier.comes_back(&started).await;
    assert_eq!(started.health_metrics()["fed.hub_setup"], json!("ready"));
    let record = earlier.fixture.record();
    assert_eq!(record.spki_sha256, earlier.old.spki_sha256);
    assert_eq!(record.role_generation.as_deref(), Some("7"));
    assert_eq!(earlier.rotations(), 0);
    assert!(earlier.set_aside().is_empty());
    assert_eq!(
        started.identity_json().unwrap()["spki_sha256"],
        json!(earlier.old.spki_sha256)
    );

    // Once that is done callosum leaves `resume_hub_id` out. A restart keeps the hub, too.
    let again = earlier.restarted(Some("7"));
    let _wrapper = Wrapper::start(&again, &earlier.fixture.server).await;
    earlier.comes_back(&again).await;
    assert_eq!(earlier.rotations(), 0);
}

/// A computer that is to go back to a hub which isn't here gets no hub at all, never an
/// empty one.
#[tokio::test(start_paused = true)]
async fn a_computer_that_lost_its_own_hub_gets_no_empty_one() {
    let earlier = Earlier::new().await;
    earlier.away().await;
    let gone = earlier.fixture.files.store_root.join("hub.json");
    assert!(gone.is_file());
    for lost in [false, true] {
        if lost {
            fs::remove_file(&gone).unwrap();
        }
        let area = earlier.restarted(None);
        area.apply_hub(back_to(&"ab".repeat(32)));
        let _wrapper = Wrapper::start(&area, &earlier.fixture.server).await;
        earlier.waits(&area, 60).await;
        assert_eq!(area.current().listener, None);
        assert_eq!(area.identity_json(), None);
        let local: &dyn LocalHub = area.as_ref();
        assert!(local.identity().await.is_err());
        assert_eq!(area.health_metrics()["fed.hub_setup"], json!("failed"));
        assert!(area
            .setup_failure()
            .unwrap()
            .contains("isn't here any more"));
        assert_eq!(earlier.rotations(), 0);
        assert_eq!(gone.is_file(), !lost);
    }
}

/// Every way to the old identity is closed, for the other computers and for this one.
#[tokio::test(start_paused = true)]
async fn nobody_gets_the_old_identity_while_the_hub_is_made_new() {
    let earlier = Earlier::new().await;
    let area = &earlier.fixture.area;
    // The old server still runs, as within ten minutes of the change.
    earlier
        .fixture
        .server
        .listening
        .store(true, Ordering::SeqCst);
    area.apply_hub(peer_hub());
    area.step(Instant::now()).await;
    area.apply_hub(own_row(Some("3")));
    let (leaf, _store_dir) = crate::federation::leaf::tests::test_area();
    let read = json!({ "method": "ckbus.hub_identity_read", "params": {} });
    let callosum = caller(reserved("callosum"), "callosum");
    let message = URL_SAFE_NO_PAD.encode(certificate_verify(32));
    for _ in 0..3 {
        assert_eq!(
            outcome_code(query(area, &leaf, Some(&callosum), &read).await),
            r#"not_ready {"retry_after_ms":1000}"#
        );
        let local: &dyn LocalHub = area.as_ref();
        assert!(local.identity().await.is_err());
        assert_eq!(local.leaf_port(), None);
        assert_eq!(area.leaf_grant_digest(PEER_FP), None);
        assert_eq!(
            area.leaf_issue(PEER_FP, &leaf_nkey())
                .await
                .unwrap_err()
                .code,
            issue_code::HUB_NOT_READY
        );
        assert_eq!(
            area.tls_sign(&message, "ed25519").await.unwrap_err().code,
            tls_code::NOT_HUB
        );
        area.step(Instant::now()).await;
    }
}

/// The role can go away again halfway. The next time it comes, the rest is done.
#[tokio::test(start_paused = true)]
async fn a_role_lost_halfway_is_finished_the_next_time() {
    let earlier = Earlier::new().await;
    let area = earlier.restarted(Some("3"));
    let vault = &earlier.fixture.vault;
    let _wrapper = Wrapper::start(&area, &earlier.fixture.server).await;
    earlier.waits(&area, 10).await;
    *vault.refuses.lock().unwrap() = Some("vault_locked");
    earlier.waits(&area, 25).await;
    assert_eq!(earlier.set_aside(), ["HUB_IDLOG", "KV_residence"]);
    area.apply_hub(peer_hub());
    area.step(Instant::now()).await;
    assert_eq!(area.identity_json(), Some(json!({ "hub": null })));
    assert_eq!(area.current().listener, None);

    *vault.refuses.lock().unwrap() = None;
    area.apply_hub(own_row(Some("5")));
    earlier.finishes(&area).await;
    earlier.assert_new_hub(&area, Some("5")).await;
}

/// Also on a computer that isn't the hub any more, and not only at the start.
#[tokio::test(start_paused = true)]
async fn streams_set_aside_are_deleted_after_a_week() {
    let fixture = Fixture::new();
    let earlier = fixture.files.hub_dir.join("earlier");
    let now_ms = unix_ms();
    let day = 24 * 60 * 60 * 1_000;
    let folder = |age_days: u64| (now_ms - age_days * day).to_string();
    for name in [folder(6), folder(8)] {
        fs::create_dir_all(earlier.join(name).join("HUB_IDLOG")).unwrap();
    }
    fixture.area.apply_hub(peer_hub());
    fixture.area.step(Instant::now()).await;
    assert_eq!(names(&earlier), [folder(6)]);

    fs::create_dir_all(earlier.join(folder(9))).unwrap();
    tokio::time::advance(Duration::from_secs(60 * 60)).await;
    fixture.area.step(Instant::now()).await;
    assert_eq!(names(&earlier), [folder(6)]);
}
