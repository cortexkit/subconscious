use super::*;
use crate::federation::hub::{handler, seams::RestartBus, HUB_RENEW_OP};
use subc_protocol::ErrorBody;

#[derive(Default)]
struct Restart(AtomicUsize);

#[async_trait]
impl RestartBus for Restart {
    async fn restart(&self) -> Result<bool, String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(false)
    }
}

struct RequestedHub {
    earlier: Earlier,
    restart: Arc<Restart>,
}

impl RequestedHub {
    async fn new() -> Self {
        let vault = KeyVault::default();
        mint_hub_keys(&vault);
        Self::with_vault(vault).await
    }

    async fn with_vault(vault: KeyVault) -> Self {
        vault.can_rotate.store(true, Ordering::SeqCst);
        let fixture = Fixture::with_vault(HubTiming::default(), None, vault);
        fixture.area.apply_hub(own_row(Some("1")));
        fixture.area.step(Instant::now()).await;
        let old = fixture.record();
        let earlier = Earlier { fixture, old };
        for stream in ["HUB_IDLOG", "KV_residence", INBOX] {
            fs::create_dir_all(earlier.streams().join(stream)).unwrap();
            fs::write(earlier.streams().join(stream).join("meta.inf"), stream).unwrap();
        }
        let restart = Arc::new(Restart::default());
        earlier.fixture.area.set_restarter(restart.clone());
        Self { earlier, restart }
    }

    fn fixture(&self) -> &Fixture {
        &self.earlier.fixture
    }

    fn pending(&self) -> PathBuf {
        self.fixture().files.store_root.join("hub-renewal.json")
    }

    fn restarted(&self) -> Arc<HubArea> {
        let area = self.earlier.restarted(Some("1"));
        area.set_restarter(self.restart.clone());
        area
    }

    fn restart_count(&self) -> usize {
        self.restart.0.load(Ordering::SeqCst)
    }

    fn wire_request(&self, request_key: &str) -> Value {
        json!({
            "method": HUB_RENEW_OP,
            "params": {
                "request_key": request_key,
                "expected_hub_id": self.earlier.old.spki_sha256,
                "reason": "restored"
            }
        })
    }

    async fn ask(&self, area: &HubArea, request_key: &str) -> Wire {
        send(
            area,
            &self.wire_request(request_key),
            reserved("entorhinal"),
        )
        .await
    }

    fn assert_new(&self, area: &HubArea) -> String {
        let record = self.fixture().record();
        assert_eq!(record.ports(), self.earlier.old.ports());
        assert_eq!(record.system_account, self.earlier.old.system_account);
        assert_eq!(record.hub_account, self.earlier.old.hub_account);
        assert_eq!(record.removed, self.earlier.old.removed);
        assert_eq!(record.revocations, self.earlier.old.revocations);
        assert_eq!(record.role_generation, self.earlier.old.role_generation);
        assert_eq!(
            area.identity_json().unwrap()["spki_sha256"],
            record.spki_sha256
        );
        assert_ne!(record.spki_sha256, self.earlier.old.spki_sha256);
        assert_eq!(self.earlier.rotations(), 1);
        assert_eq!(names(&self.earlier.streams()), [INBOX]);
        assert_eq!(self.earlier.set_aside(), ["HUB_IDLOG", "KV_residence"]);
        assert!(!self.pending().exists());
        record.spki_sha256
    }
}

#[derive(Debug)]
enum Wire {
    Reply(Vec<u8>),
    Error(ErrorBody),
}

impl Wire {
    fn from(outcome: HandlerOutcome) -> Self {
        match outcome {
            HandlerOutcome::Response(body) => Self::Reply(body),
            HandlerOutcome::Error { code, message } => Self::Error(ErrorBody::new(code, message)),
            HandlerOutcome::ErrorWithDetail {
                code,
                message,
                detail,
            } => Self::Error(ErrorBody::new(code, message).with_detail(detail)),
            _ => panic!("a renewal must answer exactly once"),
        }
    }

    fn result(self) -> Value {
        match self {
            Self::Reply(body) => serde_json::from_slice::<Value>(&body).unwrap()["result"].clone(),
            other => panic!("expected a renewal result, got {other:?}"),
        }
    }

    fn refusal(self, want: &str) -> ErrorBody {
        match self {
            Self::Error(error) => {
                assert_eq!(error.code, want);
                error
            }
            other => panic!("expected {want}, got {other:?}"),
        }
    }

    fn json(self) -> Value {
        match self {
            Self::Reply(bytes) => serde_json::from_slice(&bytes).unwrap(),
            Self::Error(error) => serde_json::to_value(&error).unwrap(),
        }
    }
}

async fn send(area: &HubArea, body: &Value, principal: Option<Principal>) -> Wire {
    send_bytes(area, &serde_json::to_vec(body).unwrap(), principal).await
}

async fn send_bytes(area: &HubArea, body: &[u8], principal: Option<Principal>) -> Wire {
    Wire::from(handler::renew_answer(area, Some(&caller(principal, "entorhinal")), body).await)
}

fn assert_renewing(outcome: Wire) {
    assert_eq!(outcome.result(), json!({"state": "renewing"}));
}

fn assert_renewed(outcome: Wire, id: &str) {
    assert_eq!(outcome.result(), json!({"state": "renewed", "hub_id": id}));
}

#[tokio::test(start_paused = true)]
async fn requested_renewal_is_durable_idempotent_and_restarts_the_online_bus_once() {
    let hub = RequestedHub::new().await;
    let fixture = hub.fixture();
    let area = &fixture.area;
    let _wrapper = Wrapper::start(area, &fixture.server).await;
    assert_renewing(hub.ask(area, "first").await);
    let saved = fs::read(hub.pending()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(hub.pending()).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert_eq!(area.identity_json(), None);
    assert_renewing(hub.ask(area, "first").await);
    let busy = hub.ask(area, "other").await.refusal("hub_renewing");
    assert_eq!(busy.detail.unwrap()["retry_after_ms"], 1000);
    assert_eq!(fs::read(hub.pending()).unwrap(), saved);
    hub.earlier.assert_streams_untouched();

    hub.earlier.finishes(area).await;
    let id = hub.assert_new(area);
    assert_renewed(hub.ask(area, "first").await, &id);
    assert_eq!(hub.restart_count(), 1);
    let again = hub.restarted();
    again.step(Instant::now()).await;
    assert_renewed(hub.ask(&again, "first").await, &id);
    assert_eq!(hub.restart_count(), 1);
}

#[tokio::test(start_paused = true)]
async fn requested_renewal_resumes_at_every_durable_boundary() {
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Stop {
        BeforeFile,
        Accepted,
        StreamsMoved,
        KeyRotated,
        RecordWritten,
    }

    for stop in [
        Stop::BeforeFile,
        Stop::Accepted,
        Stop::StreamsMoved,
        Stop::KeyRotated,
        Stop::RecordWritten,
    ] {
        let hub = RequestedHub::new().await;
        let fixture = hub.fixture();
        let area = &fixture.area;
        let wrapper = Wrapper::start(area, &fixture.server).await;
        if stop >= Stop::Accepted {
            assert_renewing(hub.ask(area, "same").await);
        }
        let mut rotated = None;
        if stop >= Stop::StreamsMoved {
            area.step(Instant::now()).await;
            tokio::task::yield_now().await;
            assert!(area.current().listener.is_none());
            *fixture.vault.refuses.lock().unwrap() = Some("vault_locked");
            tokio::time::advance(Duration::from_secs(1)).await;
            area.step(Instant::now()).await;
            assert_eq!(hub.earlier.set_aside(), ["HUB_IDLOG", "KV_residence"]);
            assert_eq!(hub.earlier.rotations(), 0);
            assert_renewing(hub.ask(area, "same").await);
            *fixture.vault.refuses.lock().unwrap() = None;
            if stop >= Stop::KeyRotated {
                // The vault sent the rotation reply, but ck-bus stopped before using it.
                let old = certificate_public_key(&hub.earlier.old.cert_der).unwrap();
                let new = fixture.vault.rotate_hub_tls(&old).await.unwrap();
                rotated = Some(spki_sha256_hex(&new.public));
            }
            if stop == Stop::RecordWritten {
                // Stop after writing the new id but before removing the request or restarting.
                let saved = fs::read(hub.pending()).unwrap();
                fixture.server.down.store(true, Ordering::SeqCst);
                hub.earlier.finishes(area).await;
                fs::write(hub.pending(), saved).unwrap();
                assert_eq!(hub.restart_count(), 0);
                fixture.server.down.store(false, Ordering::SeqCst);
            } else {
                assert_eq!(fixture.record(), hub.earlier.old);
            }
        }
        drop(wrapper);

        let next = hub.restarted();
        let _wrapper = Wrapper::start(&next, &fixture.server).await;
        if stop == Stop::BeforeFile {
            next.step(Instant::now()).await;
            assert_eq!(
                next.identity_json().unwrap()["spki_sha256"],
                hub.earlier.old.spki_sha256
            );
            hub.earlier.assert_streams_untouched();
            assert_renewing(hub.ask(&next, "same").await);
        } else if stop != Stop::RecordWritten {
            fixture.vault.down.store(true, Ordering::SeqCst);
            next.step(Instant::now()).await;
            assert_renewing(hub.ask(&next, "same").await);
            assert_eq!(next.identity_json(), None);
            fixture.vault.down.store(false, Ordering::SeqCst);
        } else {
            assert_renewed(hub.ask(&next, "same").await, rotated.as_deref().unwrap());
        }
        hub.earlier.finishes(&next).await;
        let id = hub.assert_new(&next);
        if let Some(rotated) = rotated {
            assert_eq!(id, rotated);
        }
        assert_renewed(hub.ask(&next, "same").await, &id);
        assert_eq!(hub.restart_count(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn requested_renewal_drops_if_a_computer_gets_a_login_while_the_vault_is_waited_for() {
    let hub = RequestedHub::new().await;
    let fixture = hub.fixture();
    let area = &fixture.area;
    let _wrapper = Wrapper::start(area, &fixture.server).await;
    *fixture.vault.refuses.lock().unwrap() = Some("vault_locked");
    assert_renewing(hub.ask(area, "same").await);
    area.step(Instant::now()).await;
    assert!(area.current().listener.is_some());
    assert_eq!(area.identity_json(), None);
    hub.earlier.assert_streams_untouched();

    // The vault opens and a login gets in before the renewal's next retry.
    *fixture.vault.refuses.lock().unwrap() = None;
    area.leaf_issue(PEER_FP, &leaf_nkey()).await.unwrap();
    let with_login = fixture.record();
    hub.earlier.comes_back(area).await;
    assert!(!hub.pending().exists());
    hub.earlier.assert_streams_untouched();
    assert_eq!(fixture.record(), with_login);
    assert_eq!(hub.earlier.rotations(), 0);
    assert_eq!(hub.restart_count(), 0);
    hub.ask(area, "same").await.refusal("hub_in_use");
}

#[tokio::test(start_paused = true)]
async fn requested_renewal_refuses_a_pinned_return_and_drops_if_the_row_changes() {
    for pinned in [false, true] {
        let hub = RequestedHub::new().await;
        let fixture = hub.fixture();
        let area = &fixture.area;
        let changed = if pinned {
            HubView::SelfHub {
                fingerprint: HUB_FP.to_string(),
                generation: Some("1".into()),
                resume_hub_id: Some(hub.earlier.old.spki_sha256.clone()),
            }
        } else {
            peer_hub()
        };
        let code = if pinned { "not_ready" } else { "hub_elsewhere" };
        let _wrapper = Wrapper::start(area, &fixture.server).await;
        *fixture.vault.refuses.lock().unwrap() = Some("vault_locked");
        assert_renewing(hub.ask(area, "same").await);
        area.step(Instant::now()).await;
        area.apply_hub(changed);
        *fixture.vault.refuses.lock().unwrap() = None;
        for _ in 0..10 {
            area.step(Instant::now()).await;
            if !hub.pending().exists() {
                break;
            }
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        assert!(!hub.pending().exists());
        assert_eq!(fixture.record(), hub.earlier.old);
        hub.earlier.assert_streams_untouched();
        hub.ask(area, "same").await.refusal(code);
        assert!(!hub.pending().exists());
        assert_eq!(fixture.record(), hub.earlier.old);
        hub.earlier.assert_streams_untouched();
    }
}

#[tokio::test(start_paused = true)]
async fn requested_renewal_leaves_both_tls_keys_behind_even_when_the_vault_key_was_already_adopted()
{
    for already_adopted in [false, true] {
        let mut hub = RequestedHub::new().await;
        let fixture = hub.fixture();
        let area = fixture.area.clone();
        let _wrapper = Wrapper::start(&area, &fixture.server).await;
        let id = key(RootCredential::BusHubTls);
        fixture.vault.mint(&id, KeyPair::new_user());
        let restored = spki_sha256_hex(&fixture.vault.raw_public(&id));
        tokio::time::advance(HubTiming::default().key_poll).await;
        if already_adopted {
            area.step(Instant::now()).await;
            let record = fixture.record();
            assert_eq!(record.spki_sha256, restored);
            hub.earlier.old = record;
        }
        assert_renewing(hub.ask(&area, "same").await);
        hub.earlier.finishes(&area).await;
        let id = hub.assert_new(&area);
        assert_ne!(id, restored);
        assert_renewed(hub.ask(&area, "same").await, &id);
    }
}

#[tokio::test(start_paused = true)]
async fn requested_renewal_preempts_setup_already_reading_the_restored_key() {
    let hub = RequestedHub::new().await;
    let fixture = hub.fixture();
    let area = fixture.area.clone();
    let _wrapper = Wrapper::start(&area, &fixture.server).await;
    fixture
        .vault
        .mint(&key(RootCredential::BusHubTls), KeyPair::new_user());
    tokio::time::advance(HubTiming::default().key_poll).await;
    let began = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *fixture.vault.pause_public.lock().unwrap() = Some((began.clone(), release.clone()));
    let setup = tokio::spawn({
        let area = area.clone();
        async move { area.step(Instant::now()).await }
    });
    began.notified().await;
    let mut request = std::pin::pin!(hub.ask(&area, "same"));
    tokio::select! {
        biased;
        _ = &mut request => panic!("the setup still holds the record lock"),
        () = tokio::task::yield_now() => {}
    }
    release.notify_one();
    assert_renewing(request.await);
    setup.await.unwrap();
    assert_eq!(fixture.record(), hub.earlier.old);
    assert_eq!(area.identity_json(), None);
    hub.earlier.finishes(&area).await;
    hub.assert_new(&area);
}

/// Compared as JSON: the order of the keys depends on the features that the whole
/// workspace turns on in `serde_json`, and isn't part of the contract.
fn vector(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vectors/ckbus-hub-renew-v1")
        .join(name);
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn fixed_pair(seed: &str) -> KeyPair {
    let raw = data_encoding::HEXLOWER.decode(seed.as_bytes()).unwrap();
    KeyPair::new_from_raw(nkeys::KeyPairType::User, raw.try_into().unwrap()).unwrap()
}

#[tokio::test(start_paused = true)]
async fn requested_renewal_matches_wire_vectors() {
    let vault = KeyVault::default();
    mint_hub_keys(&vault);
    vault.mint(
        &key(RootCredential::BusHubTls),
        fixed_pair("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60"),
    );
    *vault.next_tls.lock().unwrap() = Some(fixed_pair(
        "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
    ));
    let hub = RequestedHub::with_vault(vault).await;
    let fixture = hub.fixture();
    let area = &fixture.area;
    let request = vector("request.json");
    assert_eq!(request, hub.wire_request("restore-1"));
    let request = serde_json::to_vec(&request).unwrap();
    let ask = |area| send_bytes(area, &request, reserved("entorhinal"));
    let assert_untouched = |record| {
        assert_eq!(fixture.record(), record);
        assert!(!hub.pending().exists());
        hub.earlier.assert_streams_untouched();
        assert_eq!(hub.earlier.rotations(), 0);
    };

    let not_started = Fixture::new();
    assert_eq!(
        ask(&not_started.area).await.json(),
        vector("not-ready.error.json")
    );
    assert_untouched(hub.earlier.old.clone());
    for principal in [
        None,
        Some(Principal::Direct),
        reserved("callosum"),
        reserved("nats-hub"),
    ] {
        // Even a spoofed harness name is not an attested principal.
        assert_eq!(
            send_bytes(area, &request, principal).await.json(),
            vector("not-admitted.error.json")
        );
        assert_untouched(hub.earlier.old.clone());
    }
    assert_eq!(
        send_bytes(
            area,
            br#"{"method":"ckbus.hub_renew","params":{}}"#,
            reserved("entorhinal")
        )
        .await
        .json(),
        vector("bad-request.error.json")
    );
    assert_untouched(hub.earlier.old.clone());
    let mut stale = hub.wire_request("restore-1");
    stale["params"]["expected_hub_id"] = json!("0".repeat(64));
    assert_eq!(
        send(area, &stale, reserved("entorhinal")).await.json(),
        vector("hub-changed.error.json")
    );
    assert_untouched(hub.earlier.old.clone());
    area.apply_hub(peer_hub());
    assert_eq!(ask(area).await.json(), vector("hub-elsewhere.error.json"));
    assert_untouched(hub.earlier.old.clone());
    area.apply_hub(own_row(Some("1")));
    fixture.vault.can_rotate.store(false, Ordering::SeqCst);
    assert_eq!(ask(area).await.json(), vector("vault-too-old.error.json"));
    assert_untouched(hub.earlier.old.clone());
    fixture.vault.can_rotate.store(true, Ordering::SeqCst);

    area.leaf_issue(PEER_FP, &leaf_nkey()).await.unwrap();
    let mut old_login = fixture.record();
    old_login.issued.get_mut(PEER_FP).unwrap().issued_at = 1;
    record::write(&fixture.files.store_root, &old_login).unwrap();
    let area = hub.restarted();
    area.step(Instant::now()).await;
    let _wrapper = Wrapper::start(&area, &fixture.server).await;
    assert_eq!(ask(&area).await.json(), vector("hub-in-use.error.json"));
    assert_untouched(old_login.clone());
    let mut devices = fixture.devices.snapshot();
    devices.tombstoned.insert(PEER_FP.to_string());
    area.apply_devices(devices);
    area.step(Instant::now()).await;
    let revoked = fixture.record();
    assert!(revoked.issued.is_empty());
    assert!(revoked.removed.contains_key(PEER_FP));
    assert_eq!(ask(&area).await.json(), vector("reply-renewing.json"));
    let saved = fs::read(hub.pending()).unwrap();
    assert_eq!(
        hub.ask(&area, "different").await.json(),
        vector("hub-renewing.error.json")
    );
    assert_eq!(fs::read(hub.pending()).unwrap(), saved);
    assert_eq!(fixture.record(), revoked);
    hub.earlier.assert_streams_untouched();
    hub.earlier.finishes(&area).await;
    assert_eq!(ask(&area).await.json(), vector("reply-renewed.json"));
    assert_eq!(fixture.record().removed, revoked.removed);
    assert_eq!(fixture.record().revocations, revoked.revocations);
}

#[tokio::test(start_paused = true)]
async fn requested_renewal_requires_strict_params_but_accepts_an_undo_and_a_vault_that_is_away() {
    let hub = RequestedHub::new().await;
    let area = &hub.fixture().area;
    let mut cases = vec![];
    for (field, invalid) in [
        ("request_key", json!("")),
        ("request_key", json!("a".repeat(129))),
        ("request_key", json!("a\n")),
        ("request_key", json!("é")),
        ("expected_hub_id", json!("a".repeat(63))),
        ("expected_hub_id", json!("A".repeat(64))),
        ("expected_hub_id", json!("g".repeat(64))),
        ("reason", json!("other")),
        ("reason", json!(false)),
        ("extra", Value::Null),
    ] {
        let mut wire = hub.wire_request("first");
        wire["params"][field] = invalid;
        cases.push(serde_json::to_vec(&wire).unwrap());
    }
    let wire = serde_json::to_string(&hub.wire_request("first")).unwrap();
    cases.push(
        wire.replace(
            r#""request_key":"first""#,
            r#""request_key":"wrong","request_key":"first""#,
        )
        .into_bytes(),
    );
    for body in cases {
        send_bytes(area, &body, reserved("entorhinal"))
            .await
            .refusal("bad request");
        assert!(!hub.pending().exists());
        assert_eq!(hub.fixture().record(), hub.earlier.old);
        hub.earlier.assert_streams_untouched();
    }
    for known in ["restored", "restore_undone", "unpaired"] {
        let mut request = hub.wire_request("known");
        request["params"]["reason"] = json!(known);
        assert!(
            serde_json::from_value::<crate::federation::hub::area::RenewRequest>(
                request["params"].clone()
            )
            .is_ok_and(|request| request.valid()),
            "{known}"
        );
    }
    let mut undo = hub.wire_request(&" ~".repeat(64));
    undo["params"]["reason"] = json!("restore_undone");
    hub.fixture().vault.down.store(true, Ordering::SeqCst);
    assert_renewing(send(area, &undo, reserved("entorhinal")).await);
    area.step(Instant::now()).await;
    assert!(hub.pending().exists());
    assert!(area.current().listener.is_some());
    hub.earlier.assert_streams_untouched();
}
