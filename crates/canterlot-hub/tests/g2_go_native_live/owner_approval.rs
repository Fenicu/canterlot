//! Приёмочные сценарии #284. В #283 модуль не подключён и не компилировался.
use super::*;
use canterlot_hub::{
    go_native_approval::{self as approval, ApprovalReceipt, Eligibility, Outcome, Preview, Scope},
    go_usage::{self, AuthenticatedConnection, PollReplyTrust, PollStart, PollStartRequest},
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

async fn preview(pool: &PgPool, hub: &TestHub, scope: Scope, profile: &str) -> Preview {
    approval::preview(pool, &hub.registry, scope, profile)
        .await
        .unwrap()
        .expect("live Ready pair can be presented for owner approval")
}

async fn confirm(pool: &PgPool, hub: &TestHub, preview: &Preview, request: Uuid) -> Outcome {
    approval::confirm(
        pool,
        &hub.registry,
        hub.installation.owner_id,
        preview,
        request,
    )
    .await
    .unwrap()
}

fn applied(outcome: Outcome) -> ApprovalReceipt {
    let Outcome::Applied(receipt) = outcome else {
        panic!("current exact preview must approve: {outcome:?}");
    };
    receipt
}

async fn eligibility(pool: &PgPool, hub: &TestHub, scope: Scope, profile: &str) -> Eligibility {
    approval::eligibility(pool, &hub.registry, scope, profile)
        .await
        .unwrap()
}

#[tokio::test]
async fn stale_confirmation_rejects_both_kinds_of_aba_without_touching_the_other_pair() {
    let pool = testkit::db().await;
    let (hub, machine) = start(&pool).await;
    let mut peer = Peer::connect(&hub, &machine, &[PILOT, V1, NATIVE]).await;
    let scope = scope(&hub, &machine, &peer);
    let a = report("a", Some(declarations()), Some(catalog()));
    publish(&hub, &machine, &mut peer, a.clone()).await;
    let pi = preview(&pool, &hub, scope, "native-pi").await;
    let pi_receipt = applied(confirm(&pool, &hub, &pi, Uuid::now_v7()).await);
    let mut rotated_usage = declarations();
    rotated_usage.sources[0].binding_revision = Uuid::from_u128(25).to_string();
    for b in [
        report("native-b", Some(declarations()), Some(rotated_native())),
        report("usage-b", Some(rotated_usage), Some(catalog())),
    ] {
        let held_a = preview(&pool, &hub, scope, "native-main").await;
        applied(confirm(&pool, &hub, &held_a, Uuid::now_v7()).await);
        publish(&hub, &machine, &mut peer, b).await;
        assert_eq!(
            confirm(&pool, &hub, &held_a, Uuid::now_v7()).await,
            Outcome::Rejected
        );
        assert_eq!(
            eligibility(&pool, &hub, scope, "native-main").await,
            Eligibility::Unapproved
        );

        publish(&hub, &machine, &mut peer, a.clone()).await;
        assert_eq!(
            confirm(&pool, &hub, &held_a, Uuid::now_v7()).await,
            Outcome::Rejected
        );
        assert_eq!(
            eligibility(&pool, &hub, scope, "native-main").await,
            Eligibility::Unapproved
        );
        assert_eq!(
            eligibility(&pool, &hub, scope, "native-pi").await,
            Eligibility::AwaitingFreshPoll(pi_receipt.clone())
        );
    }

    let current_a = preview(&pool, &hub, scope, "native-main").await;
    applied(confirm(&pool, &hub, &current_a, Uuid::now_v7()).await);
}

#[tokio::test]
async fn duplicate_and_exact_replay_are_stable_but_disable_and_restart_do_not_revive_approval() {
    let pool = testkit::db().await;
    let (hub, machine) = start(&pool).await;
    let offers = [PILOT, V1, NATIVE];
    let mut peer = Peer::connect(&hub, &machine, &offers).await;
    let old_scope = scope(&hub, &machine, &peer);
    let a = report("a", Some(declarations()), Some(catalog()));
    publish(&hub, &machine, &mut peer, a.clone()).await;
    let held_a = preview(&pool, &hub, old_scope, "native-main").await;
    let pi = preview(&pool, &hub, old_scope, "native-pi").await;
    assert_eq!(
        eligibility(&pool, &hub, old_scope, "native-main").await,
        Eligibility::Unapproved
    );
    assert_eq!(
        approval::confirm(
            &pool,
            &hub.registry,
            Uuid::now_v7(),
            &held_a,
            Uuid::now_v7()
        )
        .await
        .unwrap(),
        Outcome::Rejected
    );

    publish(&hub, &machine, &mut peer, a.clone()).await;
    let request = Uuid::now_v7();
    let receipt = applied(confirm(&pool, &hub, &held_a, request).await);
    assert_eq!(
        confirm(&pool, &hub, &held_a, request).await,
        Outcome::Replay(receipt.clone())
    );
    assert_eq!(confirm(&pool, &hub, &pi, request).await, Outcome::Rejected);
    assert_eq!(
        eligibility(&pool, &hub, old_scope, "native-pi").await,
        Eligibility::Unapproved
    );
    assert_eq!(
        eligibility(&pool, &hub, old_scope, "native-main").await,
        Eligibility::AwaitingFreshPoll(receipt)
    );

    assert!(
        approval::disable(&pool, &hub.registry, old_scope, "native-main")
            .await
            .unwrap()
    );
    // Повтор доставки может вернуть прежнюю квитанцию. Нового решения быть не должно.
    assert!(!matches!(
        confirm(&pool, &hub, &held_a, request).await,
        Outcome::Applied(_)
    ));
    assert_eq!(
        confirm(&pool, &hub, &held_a, Uuid::now_v7()).await,
        Outcome::Rejected
    );
    assert_eq!(
        eligibility(&pool, &hub, old_scope, "native-main").await,
        Eligibility::Unapproved
    );

    peer = peer.reconnect(&hub, &machine, &offers).await;
    let reconnected = scope(&hub, &machine, &peer);
    wait_synced(&hub, machine.machine_id, peer.connection).await;
    assert!(
        approval::preview(&pool, &hub.registry, reconnected, "native-main")
            .await
            .unwrap()
            .is_none()
    );
    publish(&hub, &machine, &mut peer, a.clone()).await;
    assert_eq!(
        eligibility(&pool, &hub, reconnected, "native-main").await,
        Eligibility::Unapproved
    );
    assert_eq!(
        confirm(&pool, &hub, &pi, Uuid::now_v7()).await,
        Outcome::Rejected,
        "an unchanged pair on a new Control still needs a new preview"
    );
    let before_restart = preview(&pool, &hub, reconnected, "native-main").await;
    assert_eq!(
        confirm(&pool, &hub, &held_a, Uuid::now_v7()).await,
        Outcome::Rejected
    );

    let journal = peer.journal.clone();
    drop(peer);
    hub.shutdown.send(()).unwrap();
    timeout(WAIT, hub.join).await.unwrap().unwrap().unwrap();
    let hub = testkit::spawn_test_hub(pool.clone(), HubTimers::default()).await;
    let mut peer = Peer::open(&hub, &machine, &offers, journal).await;
    let restarted = scope(&hub, &machine, &peer);
    assert_eq!(restarted.restore, old_scope.restore);
    wait_synced(&hub, machine.machine_id, peer.connection).await;
    assert!(
        approval::preview(&pool, &hub.registry, restarted, "native-main")
            .await
            .unwrap()
            .is_none()
    );
    publish(&hub, &machine, &mut peer, a).await;
    assert_eq!(
        eligibility(&pool, &hub, restarted, "native-main").await,
        Eligibility::Unapproved
    );
    assert_eq!(
        confirm(&pool, &hub, &before_restart, Uuid::now_v7()).await,
        Outcome::Rejected
    );
    assert!(!matches!(
        confirm(&pool, &hub, &held_a, request).await,
        Outcome::Applied(_)
    ));
    assert_eq!(
        eligibility(&pool, &hub, restarted, "native-main").await,
        Eligibility::Unapproved
    );
    let fresh = preview(&pool, &hub, restarted, "native-main").await;
    applied(confirm(&pool, &hub, &fresh, Uuid::now_v7()).await);
}

#[tokio::test]
async fn owner_confirmation_records_latest_attempt_without_refreshing_or_reusing_the_old_reading() {
    let pool = testkit::db().await;
    let (hub, machine) = start(&pool).await;
    let mut peer = Peer::connect(&hub, &machine, &[PILOT, V1, NATIVE]).await;
    publish(
        &hub,
        &machine,
        &mut peer,
        report("a", Some(declarations()), Some(catalog())),
    )
    .await;
    let scope = scope(&hub, &machine, &peer);
    let account = "usage-main";
    let mut tx = pool.begin().await.unwrap();
    let now: DateTime<Utc> = sqlx::query_scalar("select transaction_timestamp()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let fetched = now - TimeDelta::seconds(2);
    let connection = AuthenticatedConnection {
        machine_id: scope.machine,
        connection_id: scope.control,
    };
    let request = PollStartRequest {
        owner_id: scope.owner,
        account: account.into(),
        connection,
        restore_generation: scope.restore,
        reply_deadline: now + TimeDelta::minutes(1),
    };
    go_usage::request_poll_in_tx(&mut tx, scope.owner, account, fetched)
        .await
        .unwrap();
    let PollStart::Started(old) = go_usage::start_poll_in_tx(&mut tx, &request, fetched)
        .await
        .unwrap()
    else {
        panic!("historical reading fixture needs a started attempt");
    };
    let wire = old.to_wire();
    let window = |percent, reset: DateTime<Utc>| pb::GoUsagePollWindow {
        status: pb::GoUsageWindowStatus::Ok as i32,
        percent: Some(percent),
        resets_at_seconds: u64::try_from(reset.timestamp()).unwrap(),
        resets_at_nanos: reset.timestamp_subsec_nanos(),
    };
    let reply = pb::GoUsagePollResult {
        account: wire.account,
        profile_id: wire.profile_id,
        binding_revision: wire.binding_revision,
        attempt: wire.attempt,
        restore_generation: wire.restore_generation,
        connection_id: wire.connection_id,
        success: Some(pb::GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(fetched.timestamp_millis()).unwrap(),
            rolling: Some(window(20, fetched + TimeDelta::hours(4))),
            weekly: Some(window(30, fetched + TimeDelta::days(6))),
            monthly: Some(window(40, fetched + TimeDelta::days(20))),
        }),
        failure: None,
    };
    let trust = PollReplyTrust {
        owner_id: scope.owner,
        connection,
        restore_generation: scope.restore,
        hub_received_at: now,
        next_due_at: now,
    };
    assert!(matches!(
        go_usage::record_reply_in_tx(&mut tx, trust, &reply)
            .await
            .unwrap(),
        go_usage::RecordedPollReply::Published { .. }
    ));
    tx.commit().await.unwrap();
    let p = preview(&pool, &hub, scope, "native-main").await;
    assert_eq!(
        eligibility(&pool, &hub, scope, "native-main").await,
        Eligibility::Unapproved
    );

    let mut tx = pool.begin().await.unwrap();
    let PollStart::Started(in_flight) = go_usage::start_poll_in_tx(&mut tx, &request, now)
        .await
        .unwrap()
    else {
        panic!("floor must include an attempt started after the preview");
    };
    tx.commit().await.unwrap();

    let request_id = Uuid::now_v7();
    let receipt = applied(confirm(&pool, &hub, &p, request_id).await);
    assert_eq!(receipt.request_id, request_id);
    assert_eq!(receipt.attempt_floor, in_flight.request.attempt);
    assert!(receipt.attempt_floor > reply.attempt);
    assert_eq!(
        eligibility(&pool, &hub, scope, "native-main").await,
        Eligibility::AwaitingFreshPoll(receipt.clone())
    );

    let mut conn = pool.acquire().await.unwrap();
    let snapshot = go_usage::load_latest_snapshot_in_tx(&mut conn, scope.owner, account)
        .await
        .unwrap()
        .expect("retain historical reading");
    assert_eq!(snapshot.attempt, reply.attempt);
    assert_eq!(snapshot.hub_received_at, now);
    let state = go_usage::load_poll_state_in_tx(&mut conn, scope.owner, account)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.latest_attempt, receipt.attempt_floor);
    assert_eq!(state.last_success_attempt, Some(reply.attempt));
    assert_eq!(state.last_success_received_at, Some(now));
    assert!(!state.pending_refresh);
}
