use super::*;
use canterlot_hub::{
    go_native_approval::{self as approval, Eligibility, Outcome, Scope},
    go_usage::{self, AuthenticatedConnection, PollStart, PollStartRequest},
};
use chrono::{DateTime, TimeDelta, Utc};

fn scope(hub: &TestHub, machine: &NewMachine, peer: &Peer) -> Scope {
    Scope {
        owner: hub.installation.owner_id,
        machine: machine.machine_id,
        control: peer.connection,
        restore: hub.installation.restore_generation,
    }
}

#[tokio::test]
async fn observed_identity_change_invalidates_unconfirmed_preview_and_keeps_unrelated_pair() {
    let pool = testkit::db().await;
    let (hub, machine) = start(&pool).await;
    let mut peer = Peer::connect(&hub, &machine, &[PILOT, V1, NATIVE]).await;
    let scope = scope(&hub, &machine, &peer);
    let a = report("a", Some(declarations()), Some(catalog()));
    publish(&hub, &machine, &mut peer, a.clone()).await;

    let pi = approval::preview(&pool, &hub.registry, scope, "native-pi")
        .await
        .unwrap()
        .expect("Pi pair is live");
    let pi_receipt = match approval::confirm(&pool, &hub.registry, scope.owner, &pi, Uuid::now_v7())
        .await
        .unwrap()
    {
        Outcome::Applied(receipt) => receipt,
        other => panic!("Pi pair must approve: {other:?}"),
    };

    let pending = approval::preview(&pool, &hub.registry, scope, "native-main")
        .await
        .unwrap()
        .expect("main pair is live before any decision");
    publish(
        &hub,
        &machine,
        &mut peer,
        report("b", Some(declarations()), Some(rotated_native())),
    )
    .await;
    publish(&hub, &machine, &mut peer, a).await;

    assert_eq!(
        approval::confirm(&pool, &hub.registry, scope.owner, &pending, Uuid::now_v7())
            .await
            .unwrap(),
        Outcome::Rejected,
        "A→B→A must invalidate a preview even before any confirmation"
    );
    assert_eq!(
        approval::eligibility(&pool, &hub.registry, scope, "native-main")
            .await
            .unwrap(),
        Eligibility::Unapproved
    );
    assert_eq!(
        approval::eligibility(&pool, &hub.registry, scope, "native-pi")
            .await
            .unwrap(),
        Eligibility::AwaitingFreshPoll(pi_receipt)
    );
}

#[tokio::test]
async fn replay_does_not_advance_the_attempt_floor_or_touch_poll_state() {
    let pool = testkit::db().await;
    let (hub, machine) = start(&pool).await;
    let mut peer = Peer::connect(&hub, &machine, &[PILOT, V1, NATIVE]).await;
    let scope = scope(&hub, &machine, &peer);
    let owner = scope.owner;
    let account = "usage-main";
    publish(
        &hub,
        &machine,
        &mut peer,
        report("a", Some(declarations()), Some(catalog())),
    )
    .await;

    let mut tx = pool.begin().await.unwrap();
    let now: DateTime<Utc> = sqlx::query_scalar("select transaction_timestamp()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let request = PollStartRequest {
        owner_id: owner,
        account: account.into(),
        connection: AuthenticatedConnection {
            machine_id: scope.machine,
            connection_id: scope.control,
        },
        restore_generation: scope.restore,
        reply_deadline: now + TimeDelta::minutes(1),
    };
    go_usage::request_poll_in_tx(&mut tx, owner, account, now)
        .await
        .unwrap();
    let PollStart::Started(first) = go_usage::start_poll_in_tx(&mut tx, &request, now)
        .await
        .unwrap()
    else {
        panic!("first attempt must start");
    };
    tx.commit().await.unwrap();

    let preview = approval::preview(&pool, &hub.registry, scope, "native-main")
        .await
        .unwrap()
        .expect("live pair");
    let request_id = Uuid::now_v7();
    let receipt = match approval::confirm(&pool, &hub.registry, owner, &preview, request_id)
        .await
        .unwrap()
    {
        Outcome::Applied(receipt) => receipt,
        other => panic!("first decision must apply: {other:?}"),
    };
    assert_eq!(receipt.attempt_floor, first.request.attempt);

    let later = now + TimeDelta::minutes(2);
    let mut tx = pool.begin().await.unwrap();
    let expired = go_usage::expire_poll_attempt_in_tx(&mut tx, owner, account, later, later)
        .await
        .unwrap()
        .expect("active attempt expires after its deadline");
    assert_eq!(expired.attempt, first.request.attempt);
    go_usage::request_poll_in_tx(&mut tx, owner, account, later)
        .await
        .unwrap();
    let request2 = PollStartRequest {
        reply_deadline: later + TimeDelta::minutes(1),
        ..request
    };
    let PollStart::Started(second) = go_usage::start_poll_in_tx(&mut tx, &request2, later)
        .await
        .unwrap()
    else {
        panic!("second attempt must start");
    };
    assert_eq!(
        second.request.attempt,
        first.request.attempt + 1,
        "a later poll must have a higher started attempt"
    );
    tx.commit().await.unwrap();

    let mut conn = pool.acquire().await.unwrap();
    let state_before = go_usage::load_poll_state_in_tx(&mut conn, owner, account)
        .await
        .unwrap()
        .expect("poll state");
    assert_eq!(state_before.latest_attempt, second.request.attempt);

    assert_eq!(
        approval::confirm(&pool, &hub.registry, owner, &preview, request_id)
            .await
            .unwrap(),
        Outcome::Replay(receipt.clone())
    );
    assert_eq!(
        approval::confirm(&pool, &hub.registry, Uuid::now_v7(), &preview, request_id)
            .await
            .unwrap(),
        Outcome::Rejected
    );
    let state_after = go_usage::load_poll_state_in_tx(&mut conn, owner, account)
        .await
        .unwrap()
        .expect("poll state");
    assert_eq!(
        state_after, state_before,
        "replay must not advance or clear poll state, refresh demand or failure history"
    );
    assert_eq!(
        go_usage::load_latest_snapshot_in_tx(&mut conn, owner, account)
            .await
            .unwrap(),
        None,
        "confirmation and replay must not publish a snapshot"
    );
    assert_eq!(
        approval::eligibility(&pool, &hub.registry, scope, "native-main")
            .await
            .unwrap(),
        Eligibility::AwaitingFreshPoll(receipt),
        "a later started poll does not rewrite the stored floor on replay"
    );
}
