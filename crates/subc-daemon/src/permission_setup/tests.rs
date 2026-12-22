use std::future::{ready, Future};

use tokio::sync::{mpsc, oneshot};

use super::*;
use subc_control::{
    PermissionSetupFeature as Feature, PermissionSetupPermission as Permission, RouteTargetPin,
};

fn issuer(connection: u64, spawn: u64) -> SetupIssuer {
    SetupIssuer {
        connection: ConnectionId::new(connection),
        module: PermissionSetupModule::Cerebellum,
        target: RouteTargetPin {
            incarnation: "d1".into(),
            spawn,
        }
        .into(),
    }
}

fn provides(feature: Feature) -> Vec<String> {
    vec![format!("permission-feature-{}/v1", feature.as_str())]
}

fn show(
    state: &mut PermissionSetupState,
    issuer: &SetupIssuer,
    feature: Feature,
    permissions: &[Permission],
    seconds: u64,
) -> Result<PermissionSetupShowReply, SetupStateError> {
    state.show(
        issuer,
        &provides(feature),
        PermissionSetupShowRequest::new(feature, permissions.to_vec()).unwrap(),
        at(seconds),
    )
}

fn at(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

fn snapshot(
    state: &mut PermissionSetupState,
    watch: &SetupWatch,
    now: u64,
) -> Option<PermissionSetupWatchSnapshot> {
    state.publish_snapshot(watch.key, at(now), |value| value)
}

fn assert_requests(snapshot: PermissionSetupWatchSnapshot, expected: &[(&str, u64)]) {
    let rows: Vec<_> = snapshot
        .requests
        .iter()
        .map(|row| (row.request_id.as_str(), row.remaining_ms))
        .collect();
    assert_eq!(rows, expected);
}

#[test]
fn validates_subset_and_declaration_before_desktop_admission() {
    let mut state = PermissionSetupState::new(1);
    let module = issuer(50, 7);
    let mut request =
        PermissionSetupShowRequest::new(Feature::Messages, vec![Permission::FullDiskAccess])
            .unwrap();
    let mail_only = provides(Feature::Mail);
    assert_eq!(
        state
            .show(&module, &mail_only, request.clone(), at(0))
            .unwrap_err()
            .code(),
        "invalid_params",
    );
    let messages = provides(Feature::Messages);
    assert_eq!(
        state
            .show(&module, &messages, request.clone(), at(0))
            .unwrap_err()
            .code(),
        "desktop_unavailable",
    );
    let watch = state.open_watch(ConnectionId::new(1)).unwrap();
    assert_requests(snapshot(&mut state, &watch, 0).unwrap(), &[]);
    for bad in [
        vec![],
        vec![Permission::FullDiskAccess, Permission::FullDiskAccess],
        vec![Permission::Accessibility],
    ] {
        request.permissions = bad;
        assert_eq!(
            state.show(&module, &messages, request.clone(), at(0)),
            Err(SetupStateError::InvalidParams),
        );
    }
    assert!(snapshot(&mut state, &watch, 0).is_none());
    assert_eq!(state.next_deadline(), None);
}

#[test]
fn deduplicates_normalized_sets_without_extending_or_retracting() {
    let mut state = PermissionSetupState::new(1);
    let module = issuer(50, 7);
    let watch = state.open_watch(ConnectionId::new(1)).unwrap();
    assert_requests(snapshot(&mut state, &watch, 0).unwrap(), &[]);
    let first = show(
        &mut state,
        &module,
        Feature::ComputerUse,
        &[Permission::InputMonitoring, Permission::Accessibility],
        0,
    )
    .unwrap();
    assert_eq!(first.remaining_ms, 300_000);
    let push = snapshot(&mut state, &watch, 1).unwrap();
    assert_eq!(
        push.requests[0].permissions,
        [Permission::Accessibility, Permission::InputMonitoring]
    );
    assert_requests(push, &[(first.request_id.as_str(), 299_000)]);
    let (reply_tx, reply_rx) = oneshot::channel();
    drop(reply_rx);
    let repeated = show(
        &mut state,
        &module,
        Feature::ComputerUse,
        &[Permission::Accessibility, Permission::InputMonitoring],
        12,
    )
    .unwrap();
    let undelivered = reply_tx.send(repeated).unwrap_err();
    assert_eq!(undelivered.request_id, first.request_id);
    assert_eq!(undelivered.remaining_ms, 288_000);
    assert_eq!(state.next_deadline(), Some(at(300)));
    assert!(snapshot(&mut state, &watch, 12).is_none());

    let other_watch = state.open_watch(ConnectionId::new(2)).unwrap();
    assert_requests(
        snapshot(&mut state, &other_watch, 298).unwrap(),
        &[(first.request_id.as_str(), 2_000)],
    );
    state.expire(at(300));
    assert_requests(snapshot(&mut state, &watch, 300).unwrap(), &[]);
}

#[test]
fn limits_live_requests_but_can_replace_at_capacity() {
    let mut state = PermissionSetupState::new(1);
    let watch = state.open_watch(ConnectionId::new(1)).unwrap();
    let mut first_ids = Vec::new();
    for i in 0..16 {
        let accepted = show(
            &mut state,
            &issuer(50 + i, i),
            Feature::ComputerUse,
            &[Permission::Accessibility],
            0,
        )
        .unwrap();
        assert!(!first_ids.contains(&accepted.request_id));
        first_ids.push(accepted.request_id);
    }
    let first_push = snapshot(&mut state, &watch, 0).unwrap();
    assert_eq!(first_push.requests.len(), 16);
    assert_eq!(
        show(
            &mut state,
            &issuer(70, 16),
            Feature::Mail,
            &[Permission::FullDiskAccess],
            1,
        )
        .unwrap_err()
        .code(),
        "busy",
    );
    assert!(snapshot(&mut state, &watch, 1).is_none());
    let replacement = show(
        &mut state,
        &issuer(50, 0),
        Feature::ComputerUse,
        &[Permission::ScreenRecording],
        2,
    )
    .unwrap();
    assert!(!first_ids.contains(&replacement.request_id));
    let mut expected: Vec<_> = first_ids[1..]
        .iter()
        .map(|id| (id.as_str(), 298_000))
        .collect();
    expected.push((replacement.request_id.as_str(), 300_000));
    assert_requests(snapshot(&mut state, &watch, 2).unwrap(), &expected);

    let fresh = show(
        &mut state,
        &issuer(51, 1),
        Feature::ComputerUse,
        &[Permission::Accessibility],
        300,
    )
    .unwrap();
    assert!(!first_ids.contains(&fresh.request_id));
    assert_ne!(replacement.request_id, fresh.request_id);
    assert_requests(
        snapshot(&mut state, &watch, 300).unwrap(),
        &[
            (replacement.request_id.as_str(), 2_000),
            (fresh.request_id.as_str(), 300_000),
        ],
    );
}

#[test]
fn withdraw_and_invalidation_are_scoped_to_the_issuing_registration() {
    let mut state = PermissionSetupState::new(1);
    let left = state.open_watch(ConnectionId::new(1)).unwrap();
    let right = state.open_watch(ConnectionId::new(2)).unwrap();
    let original = issuer(50, 7);
    let carried = issuer(51, 7);
    let other = issuer(52, 8);
    let first = show(
        &mut state,
        &original,
        Feature::ComputerUse,
        &[Permission::Accessibility],
        0,
    )
    .unwrap();
    let calendar = show(
        &mut state,
        &original,
        Feature::Calendar,
        &[Permission::Calendars],
        0,
    )
    .unwrap();
    let mail = show(
        &mut state,
        &other,
        Feature::Mail,
        &[Permission::FullDiskAccess],
        1,
    )
    .unwrap();
    let changed = show(
        &mut state,
        &original,
        Feature::ComputerUse,
        &[Permission::ScreenRecording],
        2,
    )
    .unwrap();
    for watch in [&left, &right] {
        assert_requests(
            snapshot(&mut state, watch, 2).unwrap(),
            &[
                (calendar.request_id.as_str(), 298_000),
                (mail.request_id.as_str(), 299_000),
                (changed.request_id.as_str(), 300_000),
            ],
        );
    }
    state.withdraw(&original, &first.request_id, at(3));
    state.withdraw(
        &original,
        &PermissionSetupRequestId::new("r1").unwrap(),
        at(3),
    );
    state.withdraw(&original, &mail.request_id, at(3));
    state.withdraw(&carried, &changed.request_id, at(3));
    for watch in [&left, &right] {
        assert!(snapshot(&mut state, watch, 3).is_none());
    }

    state.invalidate_issuer(&original); // original registration retired
    for watch in [&left, &right] {
        assert_requests(
            snapshot(&mut state, watch, 4).unwrap(),
            &[(mail.request_id.as_str(), 297_000)],
        );
    }
    let current = show(
        &mut state,
        &carried,
        Feature::ComputerUse,
        &[Permission::ScreenRecording],
        5,
    )
    .unwrap();
    assert_ne!(current.request_id, changed.request_id);
    state.invalidate_issuer(&original); // delayed retirement of the old connection
    state.invalidate_issuer(&other); // other registration lost its mark
    for watch in [&left, &right] {
        assert_requests(
            snapshot(&mut state, watch, 6).unwrap(),
            &[(current.request_id.as_str(), 299_000)],
        );
    }
}

#[tokio::test]
async fn desktop_gap_preserves_the_original_request_and_deadline() {
    let mut state = PermissionSetupState::new(1);
    let module = issuer(50, 7);
    let mut revoked = state.open_watch(ConnectionId::new(1)).unwrap();
    let mut disconnected = state.open_watch(ConnectionId::new(2)).unwrap();
    let first = show(
        &mut state,
        &module,
        Feature::ComputerUse,
        &[Permission::Accessibility],
        0,
    )
    .unwrap();
    for watch in [&revoked, &disconnected] {
        assert_requests(
            snapshot(&mut state, watch, 0).unwrap(),
            &[(first.request_id.as_str(), 300_000)],
        );
    }
    assert!(state.close_watch(revoked.key, SetupWatchEnd::Revoked));
    assert_eq!(
        revoked.wait_for_snapshot().await,
        Err(SetupWatchEnd::Revoked)
    );
    state.disconnect_watch(ConnectionId::new(2));
    assert_eq!(disconnected.wait_for_end().await, SetupWatchEnd::Closed);

    for permission in [Permission::Accessibility, Permission::ScreenRecording] {
        assert_eq!(
            show(
                &mut state,
                &module,
                Feature::ComputerUse,
                &[permission],
                120
            ),
            Err(SetupStateError::DesktopUnavailable),
        );
    }
    assert_eq!(state.next_deadline(), Some(at(300)));
    let before_deadline = state.open_watch(ConnectionId::new(3)).unwrap();
    let push = snapshot(&mut state, &before_deadline, 240).unwrap();
    assert_eq!(push.requests[0].permissions, [Permission::Accessibility]);
    assert_requests(push, &[(first.request_id.as_str(), 60_000)]);
    state.disconnect_watch(ConnectionId::new(3));

    let after_deadline = state.open_watch(ConnectionId::new(4)).unwrap();
    assert_requests(snapshot(&mut state, &after_deadline, 301).unwrap(), &[]);
    assert_eq!(state.next_deadline(), None);
}

#[tokio::test]
async fn watches_have_an_independent_limit_and_close_without_egress() {
    let mut state = PermissionSetupState::new(1);
    let mut watches: Vec<_> = (1..=16)
        .map(|connection| state.open_watch(ConnectionId::new(connection)).unwrap())
        .collect();
    let connection = ConnectionId::new(1);
    let first_key = watches[0].key;
    assert_eq!(
        state.open_watch(connection).err(),
        Some(SetupStateError::Busy)
    );
    assert_eq!(
        state.open_watch(ConnectionId::new(17)).err(),
        Some(SetupStateError::Busy)
    );
    assert_requests(snapshot(&mut state, &watches[0], 0).unwrap(), &[]);

    let shown = show(
        &mut state,
        &issuer(50, 7),
        Feature::Mail,
        &[Permission::FullDiskAccess],
        1,
    )
    .unwrap();
    assert_requests(
        snapshot(&mut state, &watches[0], 1).unwrap(),
        &[(shown.request_id.as_str(), 300_000)],
    );

    // Keep the only egress slot occupied throughout all three close paths.
    let (writer, _reader) = mpsc::channel::<PermissionSetupWatchSnapshot>(1);
    let _occupied = writer.clone().try_reserve_owned().unwrap();
    let reserve = writer.reserve_owned();
    tokio::pin!(reserve);
    assert_pending(reserve.as_mut()).await;
    assert!(state.close_watch(first_key, SetupWatchEnd::Closed));
    let replacement = state.open_watch(connection).unwrap();
    assert!(!state.close_watch(first_key, SetupWatchEnd::Revoked));
    assert!(state
        .publish_snapshot(first_key, at(1), |_| panic!("cancelled watch published"))
        .is_none());
    assert_eq!(watches[0].wait_for_end().await, SetupWatchEnd::Closed);
    assert_requests(
        snapshot(&mut state, &replacement, 1).unwrap(),
        &[(shown.request_id.as_str(), 300_000)],
    );

    assert!(state.close_watch(watches[1].key, SetupWatchEnd::Revoked));
    let _opened = state.open_watch(ConnectionId::new(17)).unwrap();
    assert_eq!(watches[1].wait_for_end().await, SetupWatchEnd::Revoked);
    state.disconnect_watch(ConnectionId::new(3));
    let _opened = state.open_watch(ConnectionId::new(18)).unwrap();
    assert_eq!(watches[2].wait_for_end().await, SetupWatchEnd::Closed);
    assert_eq!(
        state.open_watch(ConnectionId::new(19)).err(),
        Some(SetupStateError::Busy)
    );
    assert_pending(reserve).await;
}

async fn assert_pending(future: impl Future) {
    tokio::select! {
        biased;
        _ = future => panic!("egress reservation did not block"),
        () = ready(()) => {},
    }
}

#[tokio::test]
async fn blocked_watch_coalesces_replacement_withdrawal_and_expiry() {
    let mut state = PermissionSetupState::new(1);
    let module = issuer(50, 7);
    let mut blocked = state.open_watch(ConnectionId::new(1)).unwrap();
    let draining = state.open_watch(ConnectionId::new(2)).unwrap();
    assert_requests(snapshot(&mut state, &draining, 0).unwrap(), &[]);
    let (writer, mut reader) = mpsc::channel::<PermissionSetupWatchSnapshot>(1);
    let occupied = writer.clone().try_reserve_owned().unwrap();
    blocked.wait_for_snapshot().await.unwrap();
    let reserve = writer.clone().reserve_owned();
    tokio::pin!(reserve);
    assert_pending(reserve.as_mut()).await;

    let first = show(
        &mut state,
        &module,
        Feature::ComputerUse,
        &[Permission::Accessibility],
        0,
    )
    .unwrap();
    assert_requests(
        snapshot(&mut state, &draining, 0).unwrap(),
        &[(first.request_id.as_str(), 300_000)],
    );
    let mail = show(
        &mut state,
        &module,
        Feature::Mail,
        &[Permission::FullDiskAccess],
        10,
    )
    .unwrap();
    assert_requests(
        snapshot(&mut state, &draining, 10).unwrap(),
        &[
            (first.request_id.as_str(), 290_000),
            (mail.request_id.as_str(), 300_000),
        ],
    );
    let replacement = show(
        &mut state,
        &module,
        Feature::ComputerUse,
        &[Permission::ScreenRecording],
        20,
    )
    .unwrap();
    assert_requests(
        snapshot(&mut state, &draining, 20).unwrap(),
        &[
            (mail.request_id.as_str(), 290_000),
            (replacement.request_id.as_str(), 300_000),
        ],
    );
    state.withdraw(&module, &mail.request_id, at(30));
    assert_requests(
        snapshot(&mut state, &draining, 30).unwrap(),
        &[(replacement.request_id.as_str(), 290_000)],
    );
    assert!(
        !blocked.signal.has_changed().unwrap(),
        "pending watch woke again"
    );
    assert!(matches!(
        reader.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    drop(occupied);
    let permit = reserve.await.unwrap();
    assert!(state
        .publish_snapshot(blocked.key, at(40), |push| permit.send(push))
        .is_some());
    assert_requests(
        reader.try_recv().unwrap(),
        &[(replacement.request_id.as_str(), 280_000)],
    );
    assert!(snapshot(&mut state, &blocked, 40).is_none());

    let occupied = writer.clone().try_reserve_owned().unwrap();
    let live_mail = show(
        &mut state,
        &module,
        Feature::Mail,
        &[Permission::FullDiskAccess],
        60,
    )
    .unwrap();
    blocked.wait_for_snapshot().await.unwrap();
    let reserve = writer.reserve_owned();
    tokio::pin!(reserve);
    assert_pending(reserve.as_mut()).await;
    assert_requests(
        snapshot(&mut state, &draining, 60).unwrap(),
        &[
            (replacement.request_id.as_str(), 260_000),
            (live_mail.request_id.as_str(), 300_000),
        ],
    );
    state.expire(at(320));
    assert_requests(
        snapshot(&mut state, &draining, 320).unwrap(),
        &[(live_mail.request_id.as_str(), 40_000)],
    );
    assert!(
        !blocked.signal.has_changed().unwrap(),
        "expiry woke an already pending watch"
    );
    drop(occupied);
    let permit = reserve.await.unwrap();
    assert!(state
        .publish_snapshot(blocked.key, at(330), |push| permit.send(push))
        .is_some());
    assert_requests(
        reader.try_recv().unwrap(),
        &[(live_mail.request_id.as_str(), 30_000)],
    );
    assert!(snapshot(&mut state, &blocked, 330).is_none());
}

#[tokio::test]
async fn restarting_service_discards_live_requests_and_ends_watches() {
    let mut state = PermissionSetupState::new(1);
    let mut previous = state.open_watch(ConnectionId::new(1)).unwrap();
    let module = issuer(50, 7);
    let first = show(
        &mut state,
        &module,
        Feature::Mail,
        &[Permission::FullDiskAccess],
        0,
    )
    .unwrap();
    drop(state);
    assert_eq!(
        previous.wait_for_snapshot().await,
        Err(SetupWatchEnd::Closed)
    );

    let mut state = PermissionSetupState::new(2);
    let watch = state.open_watch(ConnectionId::new(1)).unwrap();
    assert_requests(snapshot(&mut state, &watch, 1).unwrap(), &[]);
    let fresh = show(
        &mut state,
        &module,
        Feature::Mail,
        &[Permission::FullDiskAccess],
        2,
    )
    .unwrap();
    assert_ne!(first.request_id, fresh.request_id);
}
