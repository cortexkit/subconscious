use super::*;

#[cfg(feature = "test-support")]
mod handover_tests;

#[tokio::test]
async fn commit_while_pending_withdraws_review_and_cannot_grant_later() {
    let mut rig = Rig::new(control());
    let owner = rig.prepare(1).await;
    let callback = owner.ticket.clone();
    let (entered, reviewing) = oneshot::channel();
    let (local, local_withdrawn) = oneshot::channel();
    let (paired, paired_withdrawn) = oneshot::channel();
    owner
        .commands
        .send(Action::Register(entered, local, paired))
        .unwrap();
    timeout(WAIT, reviewing).await.unwrap().unwrap();
    rig.wire.assert_spent(2, A, D).await;
    owner.stop().await;
    timeout(WAIT, local_withdrawn).await.unwrap().unwrap();
    timeout(WAIT, paired_withdrawn).await.unwrap().unwrap();
    assert!(callback
        .approve(unexpired_review(), Clock::default())
        .is_err());
    rig.wire.assert_spent(3, A, D).await;
    rig.wire.close().await;
}

#[tokio::test]
async fn wrong_attempt_id_or_digest_spends_the_grant() {
    let mut rig = Rig::new(control());
    for wrong_digest in [false, true] {
        let owner = rig.prepare(1).await;
        let id = owner.approve(&mut rig.wire, 1).await;
        let other_id = if id == A {
            "22222222222222222222222222222222"
        } else {
            A
        };
        let (submitted_id, submitted_digest) = if wrong_digest {
            (
                id.as_str(),
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            )
        } else {
            (other_id, D)
        };
        rig.wire
            .assert_spent(2, submitted_id, submitted_digest)
            .await;
        owner.stop().await;
        rig.wire.assert_spent(3, &id, D).await;
    }
    rig.wire.close().await;
}
