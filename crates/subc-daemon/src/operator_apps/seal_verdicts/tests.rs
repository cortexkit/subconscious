use super::*;
use crate::operator_apps::{OperatorAppPolicy, OperatorAppStamp, TestOperatorAppPolicy};
use std::{os::unix::net::UnixStream, sync::Arc};
use subc_os::local_peer::fixture::{SignedAppFixture, SignedPeerFixture};

const IDENTIFIER: &str = "io.cortexkit.fixture.seal-verdicts";

struct App {
    bundle: SignedAppFixture,
    process: Option<SignedPeerFixture>,
    stamp: OperatorAppStamp,
    policy: OperatorAppPolicy,
    _socket: UnixStream,
    _root: cortexkit_test_support::ScratchDir,
}

/// A running signed app and its stamp, either a release stamp under a test
/// requirement or a trusted dev-build stamp. With `settle`, it waits until
/// the bundle's files are older than the two seconds within which a verdict
/// is never kept.
fn app(dev: bool, settle: bool) -> App {
    let root = cortexkit_test_support::ScratchDir::new("seal-verdicts");
    let identifier = if dev {
        dev_builds::IDENTIFIER
    } else {
        IDENTIFIER
    };
    let bundle = SignedAppFixture::new(&root.join("app"), identifier, Some("1.2.10"), true, None);
    let mut process = bundle.launch();
    let (socket, peer) = process.connect();
    let mut policy: OperatorAppPolicy = TestOperatorAppPolicy {
        macos_enabled: true,
        windows_enabled: false,
        linux_enabled: false,
        app: "test-app",
        requirement: "identifier \"io.cortexkit.fixture.seal-verdicts\"",
        floor: Version::new(1, 2, 10),
        windows_path: None,
        linux_path: None,
        windows_breakaway: true,
        linux_force_direct: false,
    }
    .into();
    let stamp = if dev {
        let store = dev_builds::TrustedBuilds::memory_for_tests();
        let code = subc_os::local_peer::check_dev_app_bundle(bundle.bundle(), identifier).unwrap();
        store
            .add(subc_control::TrustedAppBuild::new(
                identifier.into(),
                dev_builds::format_hash(code.cdhash),
                "1.2.10".into(),
                code.build_time,
                0,
            ))
            .unwrap();
        policy.trusted_builds = Arc::new(store);
        policy
            .recognize_code(peer, dev_builds::ConnectionOpened::now())
            .and_then(|evidence| evidence.stamp)
            .expect("a trusted dev build is stamped")
            .0
    } else {
        policy.stamp(peer).expect("the release fixture is stamped")
    };
    assert_eq!(stamp.is_dev_build(), dev);
    if settle {
        std::thread::sleep(Duration::from_millis(2_200));
    }
    App {
        bundle,
        process: Some(process),
        stamp,
        policy,
        _socket: socket,
        _root: root,
    }
}

fn clock() -> (Arc<Mutex<Instant>>, SealVerdictCache) {
    let now = Arc::new(Mutex::new(Instant::now()));
    let cache = SealVerdictCache::for_test(CAPACITY, {
        let now = now.clone();
        move || *now.lock().unwrap()
    });
    (now, cache)
}

#[test]
fn twenty_status_checks_of_an_unchanged_bundle_verify_the_seal_once() {
    let app = app(false, true);
    // Capacity zero keeps nothing: every check verifies the seal in full, as
    // all checks did before verdicts were kept.
    let uncached = SealVerdictCache::for_test(0, Instant::now);
    let (_, cached) = clock();
    for _ in 0..20 {
        assert!(matches!(
            app.stamp.check_requirement_with(&uncached),
            Ok(true)
        ));
        assert!(matches!(
            app.stamp.check_requirement_with(&cached),
            Ok(true)
        ));
    }
    println!(
        "full seal verifications over 20 checks: {} without kept verdicts, {} with",
        uncached.full_checks(),
        cached.full_checks()
    );
    assert_eq!(uncached.full_checks(), 20);
    assert_eq!(cached.full_checks(), 1);

    // Any change to the bundle forces a full check, which fails here.
    std::fs::write(
        app.bundle.bundle().join("Contents/Resources/index.html"),
        "changed",
    )
    .unwrap();
    assert!(matches!(
        app.stamp.check_requirement_with(&cached),
        Ok(false)
    ));
    assert!(matches!(
        app.stamp.check_requirement_with(&cached),
        Ok(false)
    ));
    assert_eq!(cached.full_checks(), 3, "a failed check is never kept");
}

/// Alfonso opens several connections at its start, and each gets a first look.
#[test]
fn the_first_looks_at_an_apps_connections_verify_the_seal_once() {
    for dev in [false, true] {
        let mut app = app(dev, true);
        let (_, cache) = clock();
        let process = app.process.as_mut().unwrap();
        let connections: Vec<_> = (0..6).map(|_| process.connect()).collect();
        let look = |peer: &subc_os::local_peer::CapturedPeer| {
            app.policy
                .recognize_code_with(peer.clone(), dev_builds::ConnectionOpened::now(), &cache)
                .and_then(|evidence| evidence.stamp)
        };
        for (_, peer) in &connections {
            let (stamp, _) = look(peer).expect("each connection of the app is recognized");
            assert_eq!(stamp.is_dev_build(), dev);
        }
        assert_eq!(cache.full_checks(), 1, "dev: {dev}");
        // The check that a route needs on such a connection reuses it, too.
        assert!(matches!(app.stamp.check_requirement_with(&cache), Ok(true)));
        assert_eq!(cache.full_checks(), 1, "dev: {dev}");

        // The kept verdict never lets in an app whose files were changed.
        std::fs::write(
            app.bundle.bundle().join("Contents/Resources/index.html"),
            "changed",
        )
        .unwrap();
        assert!(look(&connections[0].1).is_none());
    }
}

/// A build that isn't trusted has a kept verdict as well. It must say only
/// that the signature is good.
#[test]
fn a_kept_verdict_never_stands_in_for_the_trust_in_a_build() {
    let mut app = app(true, true);
    let (_, cache) = clock();
    let (_socket, peer) = app.process.as_mut().unwrap().connect();
    let look = |policy: &OperatorAppPolicy| {
        policy
            .recognize_code_with(peer.clone(), dev_builds::ConnectionOpened::now(), &cache)
            .unwrap()
    };
    assert!(look(&app.policy).stamp.is_some());
    let mut other = app.policy.clone();
    other.trusted_builds = Arc::new(dev_builds::TrustedBuilds::memory_for_tests());
    let evidence = look(&other);
    assert!(evidence.stamp.is_none());
    assert!(matches!(
        evidence.dev_build,
        Some(subc_control::ConnectionDevBuild::Untrusted { .. })
    ));
}

#[test]
fn kept_verdict_expires_after_ten_minutes() {
    let app = app(false, true);
    let (now, cache) = clock();
    assert!(matches!(app.stamp.check_requirement_with(&cache), Ok(true)));
    *now.lock().unwrap() += MAX_AGE - Duration::from_secs(1);
    assert!(matches!(app.stamp.check_requirement_with(&cache), Ok(true)));
    assert_eq!(cache.full_checks(), 1);
    *now.lock().unwrap() += Duration::from_secs(1);
    assert!(matches!(app.stamp.check_requirement_with(&cache), Ok(true)));
    assert_eq!(
        cache.full_checks(),
        2,
        "an expired verdict is checked again"
    );
}

#[test]
fn verdict_for_a_recently_changed_bundle_is_not_kept() {
    // Without settling, the bundle was signed moments before the check.
    let app = app(false, false);
    let (_, cache) = clock();
    for _ in 0..2 {
        assert!(matches!(app.stamp.check_requirement_with(&cache), Ok(true)));
    }
    assert_eq!(cache.full_checks(), 2);
}

#[test]
fn dev_build_revocation_forces_a_full_check() {
    let app = app(true, true);
    let (_, cache) = clock();
    for _ in 0..2 {
        assert!(matches!(app.stamp.check_requirement_with(&cache), Ok(true)));
    }
    assert_eq!(cache.full_checks(), 1);

    // Untrusting another build advances the revocation revision; this build
    // stays trusted, but no verdict from before the untrust is reused.
    let store = &app.policy.trusted_builds;
    let other = format!("{:040x}", 1);
    store
        .add(subc_control::TrustedAppBuild::new(
            dev_builds::IDENTIFIER.into(),
            other.clone(),
            "1.0.0".into(),
            None,
            0,
        ))
        .unwrap();
    assert!(store.remove(&other).unwrap());
    assert!(matches!(app.stamp.check_requirement_with(&cache), Ok(true)));
    assert_eq!(cache.full_checks(), 2);
    assert!(matches!(app.stamp.check_requirement_with(&cache), Ok(true)));
    assert_eq!(cache.full_checks(), 2);
}

#[test]
fn kept_verdict_still_checks_the_running_process() {
    let mut app = app(false, true);
    let (_, cache) = clock();
    assert!(matches!(app.stamp.check_requirement_with(&cache), Ok(true)));
    assert!(matches!(app.stamp.check_requirement_with(&cache), Ok(true)));
    assert_eq!(cache.full_checks(), 1);
    // The bundle is unchanged and its verdict kept, but the process the
    // stamp names has exited.
    drop(app.process.take());
    assert!(matches!(
        app.stamp.check_requirement_with(&cache),
        Ok(false)
    ));
    assert_eq!(cache.full_checks(), 1);
}
