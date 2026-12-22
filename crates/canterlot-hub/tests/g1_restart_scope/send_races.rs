use super::*;
use canterlot_hub::{
    bus::EventBus,
    delivery::control::{StopOutcome, request_stop},
    executions,
    fault_injection::Point,
    model::ExecutionState,
    session::Availability,
};
use tokio::time::timeout;

async fn ready(pool: &PgPool, hub: &TestHub) -> Peer {
    let machine = machines::add(pool, hub.installation.owner_id, "race-peer")
        .await
        .unwrap();
    let mut peer = Peer::connect(hub, &machine, wire::GO).await;
    peer.announce(OWNER).await;
    peer.catalog(catalog(&[(GO, OWNER)])).await;
    if !has_allowing_status(&peer.frames) {
        peer.until("allowed old address", |d| {
            matches!(d, Down::GoLegacySuppression(s)
            if s.account == OWNER && !s.suppressed)
        })
        .await;
    }
    let at = anchor(pool, &mut peer).await;
    seen(&mut peer, weekly(GO, OWNER, 180, at)).await;
    peer.fence(hub, "healthy old address").await;
    peer
}

#[tokio::test]
async fn poll_dequeued_before_data_detach_does_not_reach_degraded_control() {
    let pool = testkit::db().await;
    let hub = start(&pool, None).await;
    let mut peer = ready(&pool, &hub).await;
    assert_eq!(poll(&pool, &hub, GO, OWNER).await, PollRequest::Sent);
    let initial = peer.fence(&hub, "healthy poll").await;
    assert!(quota_frames(&initial).contains(&("poll", GO, OWNER)));

    let pause = hub.faults.pause_next(Point::BeforeCommandSend);
    assert_eq!(poll(&pool, &hub, GO, OWNER).await, PollRequest::Sent);
    let release = within("dequeued poll", pause).await.unwrap();
    drop(peer.data.take().unwrap());
    within("Data detached while Control remains", async {
        while hub.registry.availability(peer.machine) != Availability::Degraded {
            assert_eq!(
                hub.registry.connection_id(peer.machine),
                Some(peer.connection)
            );
            tokio::task::yield_now().await;
        }
    })
    .await;
    eprintln!("Control still live with Data detached: {}", peer.connection);
    release.send(()).unwrap();
    let frames = peer
        .fence(&hub, "degraded Control still sends command")
        .await;
    peer.pulse(0).await;
    drop(peer);
    finish(hub).await;
    assert!(
        !quota_frames(&frames).contains(&("poll", GO, OWNER)),
        "dequeued poll crossed the Data detach"
    );
}

async fn hold_lifecycle(pool: &PgPool) -> (Transaction<'_, Postgres>, i32) {
    let mut tx = pool.begin().await.unwrap();
    let pid = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    sqlx::query("lock table quota_pair_lifecycle in access exclusive mode")
        .execute(&mut *tx)
        .await
        .unwrap();
    (tx, pid)
}

fn notify(hub: &TestHub, n: i64) {
    EventBus::local().publish(
        &format!("owner:{}:conversations", hub.installation.owner_id),
        "limits_providers_changed",
        n,
    );
}

#[tokio::test]
async fn timed_out_initial_declaration_recovers_status_and_current_snapshot() {
    let pool = testkit::db().await;
    let hub = start(&pool, None).await;
    let original = ready(&pool, &hub).await;
    let machine = machines::add(&pool, hub.installation.owner_id, "late-declaration")
        .await
        .unwrap();
    let mut peer = Peer::connect(&hub, &machine, wire::GO).await;
    peer.catalog(catalog(&[(GO, OWNER)])).await;
    assert_catalog(&pool, &peer, &[(GO, OWNER)]).await;
    let pre = peer.fence(&hub, "report before declaration").await;
    assert!(quota_frames(&pre).is_empty() && !has_allowing_status(&pre));

    let (lock, holder) = hold_lifecycle(&pool).await;
    peer.announce(OWNER).await;
    wait_blocked(&pool, holder, "quota_pair_lifecycle").await;
    peer.pulse(0).await;
    let while_locked = peer.fence(&hub, "declaration lookup timed out").await;
    assert!(quota_frames(&while_locked).is_empty() && !has_allowing_status(&while_locked));
    lock.rollback().await.unwrap();
    notify(&hub, 1);
    peer.until("allowed after lookup recovery", |d| {
        matches!(d, Down::GoLegacySuppression(s)
        if s.account == OWNER && !s.suppressed)
    })
    .await;
    let current_snapshot = timeout(Duration::from_secs(4), peer.receive_until(
        "initial sync after recovered allowing status", |frame| matches!(frame, Down::LimitsSnapshot(s)
            if s.provider == GO && s.account == OWNER && s.current.iter().any(|w| w.used_permille == 180)),
    )).await;
    peer.fence(&hub, "Control after declaration recovery").await;
    drop((original, peer));
    finish(hub).await;
    assert!(
        current_snapshot.is_ok(),
        "notice sent an allowing status without synchronizing current limits"
    );
}

async fn running(pool: &PgPool, hub: &TestHub, machine: Uuid) -> Uuid {
    let owner = hub.installation.owner_id;
    let conversation = testkit::seed_conversation(pool, owner, machine).await;
    let started = executions::start(pool, owner, conversation, Uuid::now_v7())
        .await
        .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, started.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    sqlx::query("update commands set delivery_state='completed', completed_at=now() where id=$1")
        .bind(started.command_id)
        .execute(pool)
        .await
        .unwrap();
    conversation
}

async fn stop_id(pool: &PgPool, hub: &TestHub, conversation: Uuid) -> Uuid {
    let outcome = request_stop(
        pool,
        hub.installation.owner_id,
        conversation,
        &Uuid::now_v7().to_string(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let StopOutcome::Requested {
        interrupt_command_id: Some(id),
        withdraw_command_id: None,
    } = outcome
    else {
        panic!("fixture could not request stop: {outcome:?}");
    };
    hub.dispatcher.trigger(conversation);
    id
}

async fn confirm_stop(peer: &mut Peer, id: Uuid, cj_seq: u64) {
    let id = id.to_string();
    peer.until(
        "real interrupt packet",
        |d| matches!(d, Down::Command(c) if c.command_id == id),
    )
    .await;
    complete_received_stop(peer, id.parse().unwrap(), cj_seq).await;
}

async fn complete_received_stop(peer: &mut Peer, id: Uuid, cj_seq: u64) {
    let id = id.to_string();
    let command = peer
        .frames
        .iter()
        .find_map(|frame| match frame {
            Down::Command(c) if c.command_id == id => Some(c.clone()),
            _ => None,
        })
        .unwrap();
    assert!(matches!(
        command.kind,
        Some(pb::command::Kind::Interrupt(_))
    ));
    peer.cj(
        vec![record(
            cj_seq,
            Body::CommandStored(pb::CommandStored {
                command_id: id.clone(),
                dispatch_attempt: command.dispatch_attempt,
                machine_time_ms: 0,
            }),
        )],
        cj_seq,
    )
    .await;
    peer.data
        .as_mut()
        .unwrap()
        .sj(
            &Uuid::now_v7().to_string(),
            vec![record(
                1,
                Body::InterruptStatus(pb::InterruptStatus {
                    command_id: id,
                    dispatch_attempt: command.dispatch_attempt,
                    state: pb::InterruptState::Completed as i32,
                }),
            )],
            1,
        )
        .await;
}

async fn completed(pool: &PgPool, id: Uuid) {
    let state: (String, Option<String>, bool) = sqlx::query_as(
        "select delivery_state, last_status, stored_at is not null from commands where id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    eprintln!("interrupt {id} persisted: {state:?}");
    assert_eq!(state, ("completed".into(), Some("completed".into()), true));
}

#[tokio::test]
async fn provider_notice_backlog_does_not_hold_heartbeat_stop_or_receipts() {
    let pool = testkit::db().await;
    let hub = start(&pool, None).await;
    let mut peer = ready(&pool, &hub).await;
    let chat = running(&pool, &hub, peer.machine).await;
    let healthy_stop = stop_id(&pool, &hub, chat).await;
    confirm_stop(&mut peer, healthy_stop, 1).await;
    completed(&pool, healthy_stop).await;
    peer.fence(&hub, "healthy stop complete").await;

    let pause = hub.faults.pause_next(Point::BeforeCommandSend);
    publish(&pool, &hub, GO, OWNER).await;
    let release = within("paused quota send", pause).await.unwrap();
    let stop = stop_id(&pool, &hub, chat).await;
    let sender = hub.registry.command_sender(peer.machine).unwrap();
    within("queued stop during pause", async {
        while sender.capacity() == sender.max_capacity() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let (lock, _) = hold_lifecycle(&pool).await;
    let heartbeat = peer.send_heartbeat(0).await;
    for n in 1..=40 {
        notify(&hub, n);
    }
    release.send(()).unwrap();
    let progress = timeout(Duration::from_secs(4), async {
        peer.receive_until(
            "heartbeat during notice pressure",
            |d| matches!(d, Down::HeartbeatAck(a) if a.seq == heartbeat),
        )
        .await;
        if !peer
            .frames
            .iter()
            .any(|d| matches!(d, Down::Command(c) if c.command_id == stop.to_string()))
        {
            confirm_stop(&mut peer, stop, 2).await;
        } else {
            // Остановка могла уйти перед квитанцией сердцебиения.
            complete_received_stop(&mut peer, stop, 2).await;
        }
        completed(&pool, stop).await;
    })
    .await;
    lock.rollback().await.unwrap();
    drop(peer);
    finish(hub).await;
    assert!(
        progress.is_ok(),
        "heartbeat, stop and journal receipts stalled behind 40 provider notices"
    );
}

#[tokio::test]
async fn blocked_live_quota_write_does_not_hold_real_stop_receipts() {
    let pool = testkit::db().await;
    let hub = start(&pool, None).await;
    let mut peer = ready(&pool, &hub).await;
    let chat = running(&pool, &hub, peer.machine).await;
    let at = anchor(&pool, &mut peer).await;
    let (lock, holder) = lock_pair(&pool, GO, OWNER).await;
    report(
        &peer,
        vec![weekly(GO, OWNER, 225, at + TimeDelta::seconds(3))],
    )
    .await;
    wait_blocked(&pool, holder, "provider_limits").await;
    let stop = stop_id(&pool, &hub, chat).await;
    let progress = timeout(Duration::from_secs(4), async {
        confirm_stop(&mut peer, stop, 1).await;
        completed(&pool, stop).await;
    })
    .await;
    lock.rollback().await.unwrap();
    peer.snapshot(GO, OWNER, 225).await;
    drop(peer);
    finish(hub).await;
    assert!(
        progress.is_ok(),
        "the quota row lock held back real stop receipts"
    );
}
