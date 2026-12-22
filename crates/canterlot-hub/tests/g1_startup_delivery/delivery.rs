use super::*;
use canterlot_hub::{
    delivery::control::{StopOutcome, request_stop},
    executions,
    fault_injection::Point,
    model::ExecutionState,
};
use tokio::time::timeout;

const PROGRESS: Duration = Duration::from_secs(4);

#[tokio::test]
async fn initially_dequeued_go_snapshot_recovers_after_last_check_cannot_read() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let (mut peer, at) = startup(&pool, &hub).await;
    let paused = hub.faults.pause_next(Point::BeforeCommandSend);

    // Свежий поток не получил других команд. Первая снятая посылка вызвана отчётом.
    announce_then_report(&peer).await;
    let resume = within("initial quota delivery reached pre-send barrier", paused)
        .await
        .unwrap();
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("lock table quota_pair_lifecycle in access exclusive mode")
        .execute(&mut *lock)
        .await
        .unwrap();
    resume.send(()).unwrap();

    // Маркер доказывает продвижение потока при недоступном чтении. Квитанцией
    // о приёме снимка считается только фактически прочитанный кадр.
    let frames = peer
        .fence(
            &hub,
            "Control after first send attempt with lifecycle locked",
        )
        .await;
    assert!(
        !frames.iter().any(seeded_window),
        "fixture did not obstruct the first delivery"
    );
    peer.frames = frames;
    peer.pulse(at).await;
    lock.rollback().await.unwrap();

    // Уведомления и опросы вручную не посылаем. Повтор должен прийти сам.
    let recovered = initial(&mut peer).await;
    let frames = peer.fence(&hub, "Control after lifecycle unlock").await;
    assert!(
        !frames.iter().any(|d| matches!(d, Down::PollLimits(_))),
        "recovering initial delivery requested an extra poll"
    );
    drop(peer);
    finish(hub).await;

    assert!(
        recovered,
        "initial Go snapshot did not recover after the last-mile rejection"
    );
    assert_ordered_startup(&frames);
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

async fn issue_stop(pool: &PgPool, hub: &TestHub, conversation: Uuid) -> String {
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
    eprintln!("interrupt issued id={id}");
    id.to_string()
}

async fn receive_stop(peer: &mut Peer, id: &str) -> pb::Command {
    peer.until(
        "interrupt on Control",
        |d| matches!(d, Down::Command(c) if c.command_id == id),
    )
    .await;
    let Some(Down::Command(command)) = peer.frames.last() else {
        unreachable!();
    };
    assert!(matches!(
        command.kind,
        Some(pb::command::Kind::Interrupt(_))
    ));
    command.clone()
}

fn record(seq: u64, body: pb::record_body::Body) -> pb::JournalRecord {
    pb::JournalRecord {
        seq,
        body: Some(pb::RecordBody { body: Some(body) }),
    }
}

async fn send_stored(peer: &Peer, command: &pb::Command, seq: u64) {
    peer.send(Up::CjRecords(pb::JournalRecords {
        journal_id: peer.journal.clone(),
        records: vec![record(
            seq,
            pb::record_body::Body::CommandStored(pb::CommandStored {
                command_id: command.command_id.clone(),
                dispatch_attempt: command.dispatch_attempt,
                machine_time_ms: 0,
            }),
        )],
    }))
    .await;
}

async fn cj_ack(peer: &mut Peer, seq: u64) {
    let journal = peer.journal.clone();
    peer.receive_until(
        "real CommandStored receipt",
        |d| matches!(d, Down::CjAck(a) if a.journal_id == journal && a.up_to_seq == seq),
    )
    .await;
}

async fn stored(pool: &PgPool, command: &pb::Command) -> bool {
    sqlx::query_scalar(
        "select stored_at is not null and dispatch_attempt=$2 from commands where id=$1",
    )
    .bind(Uuid::parse_str(&command.command_id).unwrap())
    .bind(i32::try_from(command.dispatch_attempt).unwrap())
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn complete_stop(peer: &mut Peer, command: &pb::Command) {
    peer.data
        .as_mut()
        .unwrap()
        .sj(
            &Uuid::now_v7().to_string(),
            vec![record(
                1,
                pb::record_body::Body::InterruptStatus(pb::InterruptStatus {
                    command_id: command.command_id.clone(),
                    dispatch_attempt: command.dispatch_attempt,
                    state: pb::InterruptState::Completed as i32,
                }),
            )],
            1,
        )
        .await;
}

async fn status_waiter(pool: &PgPool, holder: i32) -> i32 {
    within(
        "repeated report committed and initial snapshot blocked reading provider_status",
        async {
            loop {
                let waiter = sqlx::query_scalar(
                    "select pid from pg_stat_activity where datname=current_database()
                 and wait_event_type='Lock' and $1=any(pg_blocking_pids(pid))
                 and query like '%from provider_status order by provider%'",
                )
                .bind(holder)
                .fetch_optional(pool)
                .await
                .unwrap();
                if let Some(pid) = waiter {
                    return pid;
                }
                tokio::task::yield_now().await;
            }
        },
    )
    .await
}

#[tokio::test]
async fn repeated_wire_report_loading_initial_snapshot_does_not_stall_command_stored() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let mut peer = connect(&pool, &hub, wire::PILOT).await;
    peer.catalog(catalog("1.78.1", &[(CLAUDE, OWNER)])).await;
    let at = align_clock(&pool, &mut peer).await;
    let report = |used, at| {
        Up::LimitsReport(pb::LimitsReport {
            observations: vec![reading(CLAUDE, OWNER, pb::LimitWindow::Weekly, used, at)],
            ..Default::default()
        })
    };
    peer.send(report(283, at)).await;
    peer.snapshot(CLAUDE, OWNER, 283).await;
    let conversation = running(&pool, &hub, peer.machine).await;

    let healthy = issue_stop(&pool, &hub, conversation).await;
    let healthy = receive_stop(&mut peer, &healthy).await;
    send_stored(&peer, &healthy, 1).await;
    within(
        "healthy CommandStored acknowledgement",
        cj_ack(&mut peer, 1),
    )
    .await;
    assert!(stored(&pool, &healthy).await);
    complete_stop(&mut peer, &healthy).await;
    peer.fence(&hub, "healthy report and interrupt").await;

    let mut lock = pool.begin().await.unwrap();
    sqlx::query("lock table provider_status in access exclusive mode")
        .execute(&mut *lock)
        .await
        .unwrap();
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *lock)
        .await
        .unwrap();

    let repeated = catalog("1.78.1-test-repeat", &[(CLAUDE, OWNER)]);
    peer.send(Up::MachineReport(repeated)).await;
    let waiter = status_waiter(&pool, holder).await;
    let version: String = sqlx::query_scalar("select worker_version from machines where id=$1")
        .bind(peer.machine)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        version, "1.78.1-test-repeat",
        "fixture report must already be committed"
    );

    peer.pulse(millis(at + TimeDelta::minutes(2))).await;
    let stop = issue_stop(&pool, &hub, conversation).await;
    let stop = receive_stop(&mut peer, &stop).await;
    assert!(
        !stored(&pool, &stop).await,
        "issued interrupt should await its CJ receipt"
    );
    send_stored(&peer, &stop, 2).await;
    let ack_before = timeout(PROGRESS, cj_ack(&mut peer, 2)).await.is_ok();
    let stored_before = stored(&pool, &stop).await;
    assert_eq!(status_waiter(&pool, holder).await, waiter);
    assert_eq!(
        hub.registry.connection_id(peer.machine),
        Some(peer.connection)
    );
    eprintln!(
        "before provider_status release: heartbeat=true issued=true wire_command=true CJ_ack={ack_before} stored={stored_before} waiter={waiter}"
    );
    lock.rollback().await.unwrap();

    if !ack_before {
        within(
            "CommandStored after snapshot read unblocked",
            cj_ack(&mut peer, 2),
        )
        .await;
    }
    assert!(stored(&pool, &stop).await);
    complete_stop(&mut peer, &stop).await;
    peer.pulse(millis(at + TimeDelta::minutes(2))).await;
    drop(peer);
    finish(hub).await;

    assert!(
        ack_before && stored_before,
        "repeated MachineReport blocked CJ progress: before release CJ_ack={ack_before} stored={stored_before}",
    );
}
