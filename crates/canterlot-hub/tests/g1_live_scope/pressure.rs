use super::*;
use canterlot_hub::{
    delivery::control::{StopOutcome, request_stop},
    executions,
    fault_injection::Point,
    model::ExecutionState,
};
use canterlot_proto::worker::v1::{
    Command, DataUp, InterruptState, InterruptStatus, JournalRecord, JournalRecords, RecordBody,
    command, data_down, data_up, record_body,
};

async fn request_interrupt(pool: &PgPool, hub: &TestHub, conversation: Uuid) -> Uuid {
    let outcome = request_stop(
        pool,
        hub.installation.owner_id,
        conversation,
        &Uuid::now_v7().to_string(),
        Uuid::now_v7(),
    )
    .await
    .expect("fixture stop request");
    let StopOutcome::Requested {
        interrupt_command_id: Some(id),
        withdraw_command_id: None,
    } = outcome
    else {
        panic!("fixture did not produce an interrupt: {outcome:?}");
    };
    id
}

async fn complete(peer: &mut Peer, command: &Command, cj_seq: u64) {
    assert!(matches!(command.kind, Some(command::Kind::Interrupt(_))));
    peer.stored(command, cj_seq).await;

    let journal = Uuid::now_v7().to_string();
    peer.data
        .send(DataUp {
            msg: Some(data_up::Msg::SjRecords(JournalRecords {
                journal_id: journal.clone(),
                records: vec![JournalRecord {
                    seq: 1,
                    body: Some(RecordBody {
                        body: Some(record_body::Body::InterruptStatus(InterruptStatus {
                            command_id: command.command_id.clone(),
                            dispatch_attempt: command.dispatch_attempt,
                            state: InterruptState::Completed as i32,
                        })),
                    }),
                }],
            })),
        })
        .await
        .unwrap();
    let msg = peer
        .data_down
        .message()
        .await
        .unwrap()
        .expect("SJ stream closed");
    assert!(
        matches!(msg.msg, Some(data_down::Msg::SjAck(ack)) if ack.journal_id == journal && ack.up_to_seq == 1)
    );
    eprintln!(
        "SJ receipt command={} journal={journal} up_to=1",
        command.command_id
    );
}

async fn assert_completed(pool: &PgPool, command: &Command) {
    let id = Uuid::parse_str(&command.command_id).unwrap();
    let state: (String, Option<String>, bool, i32) = sqlx::query_as(
        "select delivery_state, last_status, stored_at is not null, dispatch_attempt
         from commands where id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    eprintln!("persisted interrupt {id} state={state:?}");
    assert_eq!(
        state,
        (
            "completed".into(),
            Some("completed".into()),
            true,
            i32::try_from(command.dispatch_attempt).unwrap()
        )
    );
}

#[tokio::test]
async fn legacy_validation_under_pool_pressure_does_not_stall_stop_and_receipts() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = machine(&pool, &hub).await;
    let conversation =
        testkit::seed_conversation(&pool, hub.installation.owner_id, machine.machine_id).await;
    let execution = executions::start(
        &pool,
        hub.installation.owner_id,
        conversation,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(&pool, execution.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    sqlx::query("update commands set delivery_state='completed', completed_at=now() where id=$1")
        .bind(execution.command_id)
        .execute(&pool)
        .await
        .unwrap();
    let mut peer = Peer::connect(&hub, &machine, Uuid::now_v7(), WITH_SUPPRESSION).await;
    legacy_ready(&pool, &hub, &mut peer, &[(GO, OWNER), (CLAUDE, OWNER)]).await;
    let baseline = request_interrupt(&pool, &hub, conversation).await;
    let baseline_id = baseline.to_string();
    peer.until(
        "fixture ordinary stop",
        |m| matches!(m, Down::Command(c) if c.command_id == baseline_id),
    )
    .await;
    let command = peer.frames.commands.last().unwrap().clone();
    timeout(WAIT, complete(&mut peer, &command, 1))
        .await
        .expect("fixture CJ and SJ stop receipts");
    assert_completed(&pool, &command).await;
    let frames = peer.fence(&hub, "fixture stop with both receipts").await;
    assert_eq!(
        frames
            .commands
            .iter()
            .filter(|c| c.command_id == baseline_id)
            .count(),
        1
    );

    // Снимок уже снят из очереди, stop ставится штатным outbox после него.
    let paused = hub.faults.pause_next(Point::BeforeCommandSend);
    assert_eq!(snapshot(&pool, &hub, GO, OWNER).await, 1);
    let release = timeout(WAIT, paused)
        .await
        .expect("fixture did not dequeue the snapshot")
        .unwrap();
    let stop = request_interrupt(&pool, &hub, conversation).await;
    let stop_id = stop.to_string();
    let sender = hub.registry.command_sender(peer.machine).unwrap();
    timeout(WAIT, async {
        while sender.capacity() == sender.max_capacity() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("fixture outbox did not queue stop behind the snapshot");

    // Удерживаем большинство соединений и блокируем только чтение режима квоты.
    // Остаются соединения для квитанций и для чтения результата испытания.
    let (lock, reserved, blocker) = timeout(WAIT, async {
        let mut lock = pool.begin().await.unwrap();
        sqlx::query("lock table quota_pair_lifecycle in access exclusive mode")
            .execute(&mut *lock)
            .await
            .unwrap();
        let blocker: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut *lock)
            .await
            .unwrap();
        let mut reserved = Vec::new();
        for _ in 0..pool
            .options()
            .get_max_connections()
            .checked_sub(4)
            .expect("fixture pool too small")
        {
            reserved.push(pool.acquire().await.unwrap());
        }
        (lock, reserved, blocker)
    })
    .await
    .expect("fixture could not apply pool pressure");
    eprintln!(
        "pool capacity={} reserved={} lifecycle lock held",
        pool.options().get_max_connections(),
        reserved.len()
    );
    release.send(()).unwrap();
    let seq = peer.send_heartbeat().await;
    let mut heartbeat = false;
    let mut delivered = None;
    let delivery = timeout(
        WAIT,
        peer.read_until("pressure stop and heartbeat", |m| {
            if matches!(m, Down::HeartbeatAck(a) if a.seq == seq) {
                heartbeat = true;
            }
            if let Down::Command(c) = m
                && c.command_id == stop_id
            {
                delivered = Some(c.clone());
            }
            heartbeat && delivered.is_some()
        }),
    )
    .await;
    let receipts_committed = if let Some(command) = &delivered {
        let received = timeout(WAIT, complete(&mut peer, command, 2)).await.is_ok();
        if received {
            assert_completed(&pool, command).await;
        }
        received
    } else {
        false
    };
    let blocked: i64 = sqlx::query_scalar(
        "select count(*) from pg_stat_activity where datname=current_database() and $1=any(pg_blocking_pids(pid))",
    ).bind(blocker).fetch_one(&pool).await.unwrap();
    eprintln!(
        "before release: heartbeat={heartbeat} stop={} CJ+SJ={receipts_committed} SQL lock waiters={blocked}",
        usize::from(delivered.is_some())
    );
    drop(reserved);
    lock.rollback().await.unwrap();

    if delivered.is_none() {
        peer.until(
            "stop after releasing pressure",
            |m| matches!(m, Down::Command(c) if c.command_id == stop_id),
        )
        .await;
        let command = peer.frames.commands.last().unwrap().clone();
        timeout(WAIT, complete(&mut peer, &command, 2))
            .await
            .expect("stop receipts after releasing pressure");
        assert_completed(&pool, &command).await;
    }
    let frames = peer.fence(&hub, "control after pressure").await;
    assert_eq!(
        frames
            .commands
            .iter()
            .filter(|c| c.command_id == stop_id)
            .count(),
        1
    );
    peer.close(&hub).await;
    finish(hub).await;
    assert!(
        delivery.is_ok() && receipts_committed,
        "legacy quota validation stalled live control: before release heartbeat={heartbeat} stop={} CJ+SJ={receipts_committed}; SQL lock waiters={blocked}",
        usize::from(delivered.is_some())
    );
}
