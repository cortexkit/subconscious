use super::*;
use crate::{
    control::{
        staged_upgrade::{
            review::{PrepareReview, ReviewOptions},
            Ownership, PrepareTask,
        },
        upgrade_in_place::{BootImage, Runtime},
    },
    supervise::handover::{HexBytes, LockRole},
};
use cortexkit_test_support::ScratchDir;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    path::PathBuf,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};
use subc_control::{
    upgrade_in_place::{UPGRADE_BUSY, UPGRADE_EXECUTABLE_MISMATCH, UPGRADE_IN_PLACE_UNSUPPORTED},
    DaemonPrepareUpgradeRequest,
};

const CANDIDATE: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const WINDOW: u64 = 300_000_000_000;
const BOOT: &[u8] = b"#!/bin/sh\n: > \"$SUBC_TEST_UPGRADE_TARGET_MARKER\"\n";

struct Staged {
    service: ServiceFixture,
    _root: ScratchDir,
    image: PathBuf,
    marker: PathBuf,
    owner: Ownership,
    /// An upgrade is refused once the supervisor's child list is gone.
    _supervisor: crate::supervise::Supervisor,
}

impl Staged {
    async fn new(provider: Arc<dyn OperatorProvider>, capture_identity: bool) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let mut service = ServiceFixture::new(provider).await;
        let root = ScratchDir::new("staged-review");
        let image = root.path().join("executable");
        let marker = root.path().join("probe-ran");
        fs::write(&image, BOOT).unwrap();
        fs::set_permissions(&image, fs::Permissions::from_mode(0o700)).unwrap();
        let (file, digest) = if capture_identity {
            (
                File::open(&image).unwrap(),
                Some(HexBytes(Sha256::digest(BOOT).into())),
            )
        } else {
            // A directory cannot be read as an executable, so the background
            // boot digest computation ends without publishing an identity.
            (File::open(root.path()).unwrap(), None)
        };
        let boot = BootImage::capture(
            image.clone(),
            Arc::new(file),
            "running".into(),
            None,
            digest,
            &Default::default(),
        )
        .await
        .with_fixture_probe(marker.clone());
        let run = crate::run_dir_lock::RunDirLock::acquire(&root.path().join("live-children.json"))
            .unwrap();
        let mut handler = (*service.f.handler).clone();
        let supervisor =
            crate::supervise::Supervisor::new(Arc::new(Registry::default()), Default::default());
        handler.upgrade = Some(Arc::new(Runtime::for_settings_cutover_test(
            boot,
            &[LockRole::RunDir],
            run,
            supervisor.retained_children(),
        )));
        service.f.handler = Arc::new(handler);
        Self {
            service,
            _root: root,
            image,
            marker,
            owner: Ownership::default(),
            _supervisor: supervisor,
        }
    }

    fn inputs(&self, corr: u64) -> (Arc<ControlHandler>, RouteCtx, Frame, PrepareTask) {
        (
            self.service.f.handler.clone(),
            self.service.client.clone(),
            frame(
                FrameType::Request,
                corr,
                serde_json::to_value(DaemonPrepareUpgradeRequest::new(CANDIDATE).unwrap()).unwrap(),
            ),
            self.owner.start_prepare(corr).unwrap(),
        )
    }

    fn assert_unchanged(&mut self, bytes: &[u8]) {
        assert_eq!(fs::read(&self.image).unwrap(), bytes);
        assert!(!self.marker.exists(), "review ran a build probe");
        assert!(
            self.service._client_rx.try_recv().is_err(),
            "review sent a frame"
        );
        assert!(!self.service.f.supervisor.upgrade_active());
        assert!(!self.service.f.forwarding.upgrade_admission.phase().fenced());
    }
}

fn refusal(review: PrepareReview, code: &str) -> Frame {
    let PrepareReview::Refused(frame) = review else {
        panic!("expected a refusal, got {review:?}")
    };
    assert_eq!(frame.header.ty, FrameType::Error);
    assert_eq!(body(&frame)["code"], code);
    frame
}

fn clock(now: &Arc<AtomicU64>) -> ReviewOptions {
    let now = now.clone();
    ReviewOptions {
        clock: crate::operator_confirm::staged_upgrade::Clock::for_test(move || {
            Some(now.load(Ordering::SeqCst))
        }),
        ..Default::default()
    }
}

struct NeverPrompt;

impl OperatorProvider for NeverPrompt {
    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        panic!("refused prepare must not prompt")
    }
}

#[tokio::test]
async fn bad_request_or_boot_never_prompts() {
    for kind in [
        "malformed",
        "module",
        "no runtime",
        "no identity",
        "different bytes",
        "missing",
        "not regular",
    ] {
        let staged = Staged::new(Arc::new(NeverPrompt), kind != "no identity").await;
        let (handler, mut ctx, mut request, task) = staged.inputs(10);
        let mut handler = (*handler).clone();
        let code = match kind {
            "malformed" => {
                request = frame(
                    FrameType::Request,
                    10,
                    json!({"op":"daemon.prepare_upgrade","executable_sha256":CANDIDATE.to_uppercase()}),
                );
                "invalid_control_body"
            }
            "module" => {
                ctx = staged.service.relay.ctx.clone();
                "unsupported_control_frame"
            }
            "no runtime" => {
                handler.upgrade = None;
                UPGRADE_IN_PLACE_UNSUPPORTED
            }
            "no identity" => UPGRADE_IN_PLACE_UNSUPPORTED,
            "different bytes" => {
                fs::write(&staged.image, b"other bytes").unwrap();
                UPGRADE_EXECUTABLE_MISMATCH
            }
            "missing" => {
                fs::remove_file(&staged.image).unwrap();
                UPGRADE_EXECUTABLE_MISMATCH
            }
            "not regular" => {
                fs::remove_file(&staged.image).unwrap();
                fs::create_dir(&staged.image).unwrap();
                UPGRADE_EXECUTABLE_MISMATCH
            }
            _ => unreachable!(),
        };
        refusal(
            handler
                .review_staged_prepare(&ctx, &request, &task, &ReviewOptions::default())
                .await
                .unwrap(),
            code,
        );
        drop(task);
        assert!(
            staged.owner.start_prepare(10).is_ok(),
            "{kind} retained its reservation"
        );
        assert!(!staged.marker.exists(), "{kind} ran a probe");
    }
}

#[tokio::test]
async fn ingress_without_runtime_refuses_before_prompt() {
    let mut staged = Staged::new(Arc::new(NeverPrompt), true).await;
    let (handler, ctx, request, task) = staged.inputs(10);
    let mut handler = (*handler).clone();
    handler.upgrade = None;
    handler.prepare_staged(&ctx, request, task).await.unwrap();
    let reply = receive(&mut staged.service._client_rx).await;
    assert_eq!(reply.header.corr, 10);
    refusal(PrepareReview::Refused(reply), UPGRADE_IN_PLACE_UNSUPPORTED);
    assert!(staged.owner.start_prepare(10).is_ok());
    staged.assert_unchanged(BOOT);
}

#[tokio::test]
async fn technical_details_show_the_candidates_checksum() {
    let (provider, mut events) =
        Controlled::new(ProviderResult::Declined, false, false, Duration::ZERO);
    let mut staged = Staged::new(Arc::new(provider.clone()), true).await;
    let _settings = settings_fixture(&mut staged.service.f, &json!({"question_details":true}));
    let (handler, ctx, request, task) = staged.inputs(10);
    let options = ReviewOptions::default();
    let prepare = handler.review_staged_prepare(&ctx, &request, &task, &options);
    tokio::pin!(prepare);
    let (_, offer) = tokio::select! {
        ready = staged.service.opening() => ready,
        result = &mut prepare => panic!("review should wait for a person: {result:?}"),
    };
    let Event::Shown(text) = event(&mut events).await else {
        panic!("local prompt did not open")
    };
    let checksum = format!("Requester-supplied SHA-256, not yet verified: {CANDIDATE}");
    assert!(text.contains(&checksum), "{text}");
    let document = verify_canonical_review(
        offer["review"].as_str().unwrap(),
        offer["review_digest"].as_str().unwrap(),
        offer["request_id"].as_str().unwrap(),
        offer["expires_at_ms"].as_u64().unwrap(),
        "Prepare CortexKit service update",
    )
    .unwrap()
    .review;
    let candidate = &document.sections[1];
    assert_eq!(candidate.heading, "Candidate (not the running image)");
    let entry = &candidate.entries[0];
    assert_eq!(entry.label, "Requester-supplied, not yet verified SHA-256");
    assert_eq!(entry.detail.as_deref(), Some(CANDIDATE));
    provider.release();
    refusal(prepare.await.unwrap(), error_codes::OPERATOR_DECLINED);
}

async fn confirm_stalled(paired: bool, elapsed: u64) {
    use crate::forwarding::{DataRoute, DataRouteState, RequestAdmission};

    let (provider, mut events) =
        Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
    let mut staged = Staged::new(Arc::new(provider.clone()), true).await;
    let ordinary = staged.service.f.module("ordinary-tool", 830, "nonce").await;
    let (handler, ctx, request, task) = staged.inputs(10);
    let now = Arc::new(AtomicU64::new(100));
    let options = clock(&now);
    let prepare = handler.review_staged_prepare(&ctx, &request, &task, &options);
    tokio::pin!(prepare);
    let (carrier, offer) = tokio::select! {
        ready = staged.service.opening() => ready,
        result = &mut prepare => panic!("review should wait for a person: {result:?}"),
    };
    let Event::Shown(text) = event(&mut events).await else {
        panic!("local prompt did not open")
    };
    assert_eq!(
        text,
        "Prepare an update of the CortexKit service — requested by a program that CortexKit can't identify"
    );
    let document = verify_canonical_review(
        offer["review"].as_str().unwrap(),
        offer["review_digest"].as_str().unwrap(),
        offer["request_id"].as_str().unwrap(),
        offer["expires_at_ms"].as_u64().unwrap(),
        "Prepare CortexKit service update",
    )
    .unwrap()
    .review;
    assert_eq!(document.sections.len(), 2);
    assert!(!format!("{document:?}").contains(&CANDIDATE[..12]));

    // Admission and read-only guards are usable while neither surface has answered.
    let forwarding = &staged.service.f.forwarding;
    let DataRoute::Client(DataRouteState::Bound(route)) = forwarding
        .lookup_data_route(
            ordinary.client.connection_id,
            ordinary.client.channel,
            ordinary.client_epoch,
        )
        .unwrap()
    else {
        panic!("ordinary route was lost while review waited");
    };
    assert_eq!(
        forwarding
            .try_admit_request(&route, ordinary.client_epoch, 1, false)
            .unwrap(),
        RequestAdmission::Admitted
    );
    route.flow.release_corr(1);
    let reply = handler
        .handle_control_frame(
            &ctx,
            frame(FrameType::Request, 11, json!({"op":"server.describe"})),
        )
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Response);
    assert!(handler
        .upgrade
        .as_ref()
        .unwrap()
        .settings_operation_for_prepare_test());
    assert!(staged
        .service
        .f
        .supervisor
        .lifecycle_refusal(None)
        .is_none());
    staged.assert_unchanged(BOOT);

    now.store(1_000, Ordering::SeqCst);
    if paired {
        staged
            .service
            .paired_answer(&carrier, &offer, "verified")
            .await;
    } else {
        provider.release();
    }
    // The operator arbiter has accepted the winning decision and closed the
    // other surface. Deliberately do not poll prepare until the clock advances.
    staged
        .service
        .desktop
        .expect_ended(&offer, "answered")
        .await;
    now.fetch_add(elapsed, Ordering::SeqCst);
    if elapsed < WINDOW {
        let PrepareReview::Reviewed(review) = prepare.await.unwrap() else {
            panic!("expected an eligible approval")
        };
        assert_eq!(review.request.executable_sha256(), CANDIDATE);
        assert_eq!(
            review.boot,
            handler
                .upgrade
                .as_ref()
                .unwrap()
                .prepare_boot()
                .await
                .unwrap()
        );
        assert_eq!(review.expires_at_monotonic_ns, 1_000 + WINDOW);
    } else {
        assert_reason(
            &refusal(
                prepare.await.unwrap(),
                error_codes::OPERATOR_PRESENCE_UNAVAILABLE,
            ),
            "approval_expired",
        );
    }
    staged.assert_unchanged(BOOT);
}

#[tokio::test]
async fn local_decision_uses_the_winning_time_even_when_prepare_stalls() {
    confirm_stalled(false, 42).await;
    confirm_stalled(false, WINDOW).await;
}

#[tokio::test]
async fn paired_decision_uses_the_winning_time_even_when_prepare_stalls() {
    confirm_stalled(true, 42).await;
    confirm_stalled(true, WINDOW).await;
}

#[tokio::test]
async fn paired_answer_can_win_after_the_120_second_local_deadline() {
    let (provider, mut events) =
        Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
    let mut staged = Staged::new(Arc::new(provider), true).await;
    let (handler, ctx, request, task) = staged.inputs(10);
    let now = Arc::new(AtomicU64::new(10));
    let options = clock(&now);
    let prepare = handler.review_staged_prepare(&ctx, &request, &task, &options);
    tokio::pin!(prepare);
    let (carrier, offer) = tokio::select! {
        ready = staged.service.opening() => ready,
        result = &mut prepare => panic!("review should be open: {result:?}"),
    };
    assert!(matches!(event(&mut events).await, Event::Shown(_)));
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(121)).await;
    tokio::time::resume();
    assert_eq!(event(&mut events).await, Event::Withdraw("timeout".into()));
    assert_eq!(event(&mut events).await, Event::Returned);
    now.store(121_000_000_010, Ordering::SeqCst);
    staged
        .service
        .paired_answer(&carrier, &offer, "verified")
        .await;
    staged
        .service
        .desktop
        .expect_ended(&offer, "answered")
        .await;
    let PrepareReview::Reviewed(result) = prepare.await.unwrap() else {
        panic!("paired approval should still be eligible")
    };
    assert_eq!(result.expires_at_monotonic_ns, 121_000_000_010 + WINDOW);
    staged.assert_unchanged(BOOT);
}

#[tokio::test]
async fn recheck_rejects_replaced_bytes_but_not_a_replacement_with_boot_bytes() {
    for replacement in [b"another executable".as_slice(), BOOT] {
        let (provider, mut events) =
            Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
        let mut staged = Staged::new(Arc::new(provider.clone()), true).await;
        let (handler, ctx, request, task) = staged.inputs(10);
        let options = ReviewOptions::default();
        let prepare = handler.review_staged_prepare(&ctx, &request, &task, &options);
        tokio::pin!(prepare);
        tokio::select! {
            shown = event(&mut events) => assert!(matches!(shown, Event::Shown(_))),
            result = &mut prepare => panic!("review should wait: {result:?}"),
        };
        let new = staged.image.with_extension("replacement");
        fs::write(&new, replacement).unwrap();
        fs::rename(new, &staged.image).unwrap();
        provider.release();
        let result = prepare.await.unwrap();
        if replacement == BOOT {
            assert!(matches!(result, PrepareReview::Reviewed(_)), "{result:?}");
        } else {
            refusal(result, UPGRADE_EXECUTABLE_MISMATCH);
        }
        staged.assert_unchanged(replacement);
    }
}

#[tokio::test]
async fn check_rejects_a_path_retargeted_during_hash_even_with_identical_bytes() {
    let mut staged = Staged::new(Arc::new(Immediate(ProviderResult::Approved)), true).await;
    let (handler, ctx, request, task) = staged.inputs(10);
    let image = staged.image.clone();
    let new = image.with_extension("replacement");
    fs::write(&new, BOOT).unwrap();
    let options = ReviewOptions {
        before_hash: Some(Arc::new(move || fs::rename(&new, &image).unwrap())),
        ..Default::default()
    };
    refusal(
        handler
            .review_staged_prepare(&ctx, &request, &task, &options)
            .await
            .unwrap(),
        UPGRADE_EXECUTABLE_MISMATCH,
    );
    staged.assert_unchanged(BOOT);
}

#[tokio::test]
async fn cancelled_post_decision_check_keeps_capacity_until_file_work_finishes() {
    let mut staged = Staged::new(Arc::new(Immediate(ProviderResult::Approved)), true).await;
    let (handler, ctx, request, task) = staged.inputs(10);
    let (entered, reached) = tokio::sync::oneshot::channel();
    let (resume, release) = tokio::sync::oneshot::channel();
    let barrier = Mutex::new(Some((entered, release)));
    let checks = AtomicUsize::new(0);
    let options = ReviewOptions {
        before_hash: Some(Arc::new(move || {
            if checks.fetch_add(1, Ordering::SeqCst) == 1 {
                let (entered, release) = barrier.lock().unwrap().take().unwrap();
                entered.send(()).unwrap();
                let _ = release.blocking_recv();
            }
        })),
        ..Default::default()
    };
    let prepare = tokio::spawn(async move {
        tokio::select! {
            biased;
            () = task.revoked() => None,
            result = handler.review_staged_prepare(&ctx, &request, &task, &options) => Some(result),
        }
    });
    tokio::time::timeout(Duration::from_secs(4), reached)
        .await
        .unwrap()
        .unwrap();
    assert!(staged.owner.cancel(10));
    assert!(prepare.await.unwrap().is_none());
    let Err(error) = staged.owner.start_prepare(12) else {
        panic!("file work still holds capacity")
    };
    assert_eq!(error.code, UPGRADE_BUSY);
    assert_eq!(error.detail.unwrap()["reason"], "prepare_image_check");
    resume.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if staged.owner.start_prepare(12).is_ok() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    staged.assert_unchanged(BOOT);
}

#[tokio::test]
async fn cancellation_and_disconnect_withdraw_both_surfaces_without_approval() {
    for disconnect in [false, true] {
        let (provider, mut events) =
            Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
        let mut staged = Staged::new(Arc::new(provider), true).await;
        let (handler, ctx, request, task) = staged.inputs(10);
        let prepare = tokio::spawn(async move {
            let options = ReviewOptions::default();
            tokio::select! {
                biased;
                () = task.revoked() => None,
                result = handler.review_staged_prepare(&ctx, &request, &task, &options) => Some(result),
            }
        });
        let (carrier, offer) = staged.service.opening().await;
        assert!(matches!(event(&mut events).await, Event::Shown(_)));
        if disconnect {
            staged.owner.close();
        } else {
            assert!(staged.owner.cancel(10));
        }
        assert!(prepare.await.unwrap().is_none());
        assert!(matches!(event(&mut events).await, Event::Withdraw(_)));
        assert_eq!(event(&mut events).await, Event::Returned);
        staged
            .service
            .desktop
            .expect_ended(&offer, "withdrawn")
            .await;
        expect_paired_cancel(&mut staged.service.relay, carrier.header.corr).await;
        staged
            .service
            .paired_answer(&carrier, &offer, "verified")
            .await;
        staged.assert_unchanged(BOOT);
    }
}

#[tokio::test]
async fn paired_denials_share_cooldown_and_no_answer_expires() {
    let mut staged = Staged::new(Arc::new(Immediate(ProviderResult::NoPresence)), true).await;
    let confirms = staged.service.f.forwarding.operator_confirms();
    // Put the first review's deadline beyond any real-time review deadline so
    // leaking the simulated clock into the next request fails on any schedule.
    let simulated_deadline = 1 << 52;
    confirms.set_review_fixture_inputs_for_test(
        "0123456789abcdef0123456789abcdef".into(),
        "Staged review test".into(),
        simulated_deadline,
        None,
    );
    for corr in 1..=4 {
        let (handler, ctx, request, task) = staged.inputs(corr);
        let options = ReviewOptions::default();
        let prepare = handler.review_staged_prepare(&ctx, &request, &task, &options);
        tokio::pin!(prepare);
        let (carrier, offer) = tokio::select! {
            ready = staged.service.opening() => ready,
            result = &mut prepare => panic!("the review should stay open for a paired answer: {result:?}"),
        };
        let (code, reason) = if corr == 1 {
            assert_eq!(offer["expires_at_ms"], simulated_deadline);
            confirms.set_review_wall_ms_for_test(simulated_deadline);
            staged.service.desktop.expect_ended(&offer, "expired").await;
            expect_paired_cancel(&mut staged.service.relay, carrier.header.corr).await;
            staged
                .service
                .paired_answer(&carrier, &offer, "verified")
                .await;
            (error_codes::OPERATOR_PRESENCE_UNAVAILABLE, "timeout")
        } else {
            staged
                .service
                .paired_answer(&carrier, &offer, "declined")
                .await;
            staged
                .service
                .desktop
                .expect_ended(&offer, "answered")
                .await;
            (error_codes::OPERATOR_DECLINED, "person")
        };
        assert_reason(&refusal(prepare.await.unwrap(), code), reason);
        if corr == 1 {
            // Wait for the expiry refusal before restoring the wall clock or
            // submitting the first request that must remain open for a denial.
            confirms.clear_review_wall_ms_for_test();
        }
    }
    let (handler, ctx, request, task) = staged.inputs(5);
    let refusal = refusal(
        handler
            .review_staged_prepare(&ctx, &request, &task, &ReviewOptions::default())
            .await
            .unwrap(),
        error_codes::OPERATOR_DECLINED,
    );
    assert_reason(&refusal, "backoff");
    staged.assert_unchanged(BOOT);
}

#[tokio::test]
async fn unavailable_provider_and_invalid_decision_clock_fail_closed() {
    for (provider, now, reason) in [
        (ProviderResult::NoPresence, Some(1), "no_presence"),
        (ProviderResult::Approved, None, "approval_clock"),
        (
            ProviderResult::Approved,
            Some(u64::MAX - WINDOW + 1),
            "approval_clock",
        ),
    ] {
        let mut staged = Staged::new(Arc::new(Immediate(provider.clone())), true).await;
        let (review, ctx, request, task) = staged.inputs(10);
        // Use the same upgrade runtime without registering any remote surface.
        let no_surfaces = Fixture::new(Arc::new(Immediate(provider)), OperatorLimits::default());
        let mut handler = (*no_surfaces.handler).clone();
        handler.upgrade = review.upgrade.clone();
        let options = ReviewOptions {
            clock: crate::operator_confirm::staged_upgrade::Clock::for_test(move || now),
            ..Default::default()
        };
        let refused = refusal(
            handler
                .review_staged_prepare(&ctx, &request, &task, &options)
                .await
                .unwrap(),
            error_codes::OPERATOR_PRESENCE_UNAVAILABLE,
        );
        assert_reason(&refused, reason);
        staged.assert_unchanged(BOOT);
    }
}

#[tokio::test]
async fn queue_timeout_releases_pending_prepare_without_opening_a_second_review() {
    let (provider, mut events) =
        Controlled::new(ProviderResult::Approved, false, false, Duration::ZERO);
    let mut staged = Staged::new(Arc::new(provider), true).await;
    let (handler, ctx, request, task) = staged.inputs(10);
    let first = tokio::spawn(async move {
        let options = ReviewOptions::default();
        tokio::select! {
            biased;
            () = task.revoked() => None,
            result = handler.review_staged_prepare(&ctx, &request, &task, &options) => Some(result),
        }
    });
    let (carrier, offer) = staged.service.opening().await;
    assert!(matches!(event(&mut events).await, Event::Shown(_)));
    let (ctx, _) = ctx_fn(812);
    let handler = staged.service.f.handler.clone();
    let request = frame(
        FrameType::Request,
        11,
        json!({"op":"daemon.prepare_upgrade","executable_sha256":CANDIDATE}),
    );
    let owner = Ownership::default();
    let task = owner.start_prepare(11).unwrap();
    let second = tokio::spawn(async move {
        handler
            .review_staged_prepare(&ctx, &request, &task, &ReviewOptions::default())
            .await
            .unwrap()
    });
    let confirms = staged.service.f.forwarding.operator_confirms();
    tokio::time::timeout(Duration::from_secs(4), async {
        while confirms.lock().queue.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(151)).await;
    tokio::time::resume();
    let refused = refusal(
        second.await.unwrap(),
        error_codes::OPERATOR_PRESENCE_UNAVAILABLE,
    );
    assert_reason(&refused, "queue_wait");
    assert!(owner.start_prepare(11).is_ok());
    assert!(staged.owner.cancel(10));
    assert!(first.await.unwrap().is_none());
    staged
        .service
        .desktop
        .expect_ended(&offer, "withdrawn")
        .await;
    expect_paired_cancel(&mut staged.service.relay, carrier.header.corr).await;
    assert_eq!(event(&mut events).await, Event::Withdraw("timeout".into()));
    assert_eq!(event(&mut events).await, Event::Returned);
    assert!(events.try_recv().is_err());
}
