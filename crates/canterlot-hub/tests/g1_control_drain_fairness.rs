//! Давление отложенной старой выдачи не должно задерживать управление и квитанции.

#[path = "g1_restart_scope/wire_common.rs"]
mod wire;

use std::time::Duration;

use canterlot_hub::{
    config::HubTimers,
    delivery::control::{StopOutcome, request_stop},
    executions,
    go_usage::GoUsageSchedulerConfig,
    grpc::Ingest as _,
    ingest::Ingest,
    machines,
    model::ExecutionState,
    session::Availability,
    testkit::{self, TestHub, TestHubOptions},
};
use canterlot_proto::worker::v1::{
    self as pb, ControlDown, control_down::Msg as Down, control_up::Msg as Up,
};
use sqlx::PgPool;
use tokio::time::timeout;
use uuid::Uuid;
use wire::{Peer, within};

const GO: &str = "opencode";
const ADDRESS: &str = "drain";

async fn start(pool: &PgPool) -> TestHub {
    testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            timers: HubTimers {
                dispatch_sweep: Duration::from_secs(60),
                ..Default::default()
            },
            go_usage_poll: Some(GoUsageSchedulerConfig {
                tick: Duration::from_secs(3600),
                startup_invalidate: false,
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await
}

async fn finish(hub: TestHub) {
    hub.shutdown.send(()).unwrap();
    within("hub shutdown", hub.join).await.unwrap().unwrap();
}

fn catalog(version: &str) -> pb::MachineReport {
    pb::MachineReport {
        worker_version: version.into(),
        allowed_roots: vec!["/tmp".into()],
        harnesses: vec![pb::HarnessInfo {
            harness: GO.into(),
            provider: GO.into(),
            title: "OpenCode".into(),
            account: ADDRESS.into(),
            models: vec![pb::ModelInfo {
                id: "opencode-go/deepseek-v4.1-flash".into(),
                title: "Synthetic".into(),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    }
}

async fn wait_blocked(pool: &PgPool, holder: i32, pattern: &str) -> i32 {
    within("fixture backend waits on lock", async {
        loop {
            let waiter: Option<i32> = sqlx::query_scalar(
                "select pid from pg_stat_activity
                  where datname=current_database()
                    and wait_event_type='Lock'
                    and $1=any(pg_blocking_pids(pid))
                    and query like $2
                  limit 1",
            )
            .bind(holder)
            .bind(pattern)
            .fetch_optional(pool)
            .await
            .unwrap();
            if let Some(pid) = waiter {
                return pid;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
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
    id.to_string()
}

async fn receive_stop(peer: &mut Peer, id: &str) -> pb::Command {
    peer.until(
        "interrupt during drain",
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
        "CJ receipt during drain",
        |d| matches!(d, Down::CjAck(a) if a.journal_id == journal && a.up_to_seq == seq),
    )
    .await;
}

async fn complete_stop(peer: &mut Peer, command: &pb::Command) {
    let journal = Uuid::now_v7().to_string();
    peer.data
        .as_mut()
        .unwrap()
        .sj(
            &journal,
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

#[tokio::test]
async fn unsolicited_control_readiness_reply_preserves_ordinary_stop() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = machines::add(&pool, hub.installation.owner_id, "readiness-peer")
        .await
        .unwrap();
    let mut peer = Peer::connect(&hub, &machine, wire::GO).await;
    peer.announce(ADDRESS).await;
    peer.catalog(catalog("1.78.1")).await;
    peer.fence(&hub, "readiness peer established").await;
    let conversation = running(&pool, &hub, peer.machine).await;
    peer.send(Up::GoNativeInputReadinessReply(
        pb::GoNativeInputReadinessReply {
            go_native_input_reconcile_v1: None,
            correlation: Some(pb::GoNativeInputProbe {
                request_id: Uuid::now_v7().to_string(),
                ..Default::default()
            }),
            status: pb::GoNativeInputReadinessStatus::ProbeReady as i32,
            offer_id: Uuid::now_v7().to_string(),
        },
    ))
    .await;
    let seq = peer.send_heartbeat(0).await;
    peer.until(
        "heartbeat after unsolicited readiness",
        |frame| matches!(frame, Down::HeartbeatAck(ack) if ack.seq == seq),
    )
    .await;
    let stop = issue_stop(&pool, &hub, conversation).await;
    let command = receive_stop(&mut peer, &stop).await;
    send_stored(&peer, &command, 1).await;
    cj_ack(&mut peer, 1).await;
    complete_stop(&mut peer, &command).await;
    finish(hub).await;
}

#[tokio::test]
async fn deferred_legacy_drain_does_not_starve_control_or_receipts() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let machine = machines::add(&pool, hub.installation.owner_id, "drain-peer")
        .await
        .unwrap();
    let mut peer = Peer::connect(&hub, &machine, wire::GO).await;
    peer.announce(ADDRESS).await;
    peer.catalog(catalog("1.78.1")).await;
    if !peer
        .frames
        .iter()
        .any(|d| matches!(d, Down::GoLegacySuppression(s) if s.account == ADDRESS && !s.suppressed))
    {
        peer.until(
            "startup allowing status",
            |d| matches!(d, Down::GoLegacySuppression(s) if s.account == ADDRESS && !s.suppressed),
        )
        .await;
    }
    peer.fence(&hub, "initial drain state").await;
    let conversation = running(&pool, &hub, peer.machine).await;

    // Подтверждаем, что рабочий путь остановки и обеих квитанций жив до давления.
    let healthy = issue_stop(&pool, &hub, conversation).await;
    let healthy_cmd = receive_stop(&mut peer, &healthy).await;
    send_stored(&peer, &healthy_cmd, 1).await;
    cj_ack(&mut peer, 1).await;
    complete_stop(&mut peer, &healthy_cmd).await;
    peer.fence(&hub, "healthy stop receipts").await;

    // Отложенный отчёт завершается ошибкой фиксации после того, как управление
    // уже приняло 64 старых пакета в отложенную очередь.
    sqlx::query(
        "create function g1_drain_fail_report_commit() returns trigger
         language plpgsql as $$
         begin
           if new.worker_version = 'fail-drain' then
             raise exception 'g1_drain_report_commit_failed';
           end if;
           return new;
         end
         $$",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "create constraint trigger g1_drain_fail_report_commit_trigger
         after insert or update on machines
         deferrable initially deferred
         for each row execute function g1_drain_fail_report_commit()",
    )
    .execute(&pool)
    .await
    .unwrap();

    let mut machine_lock = pool.begin().await.unwrap();
    sqlx::query("select id from machines where id=$1 for update")
        .bind(peer.machine)
        .execute(&mut *machine_lock)
        .await
        .unwrap();
    let machine_holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *machine_lock)
        .await
        .unwrap();
    let reporter = tokio::spawn({
        let pool = pool.clone();
        let registry = hub.registry.clone();
        let machine = peer.machine;
        let connection = peer.connection;
        async move {
            Ingest::new(pool)
                .with_registry(registry)
                .machine_report(machine, connection, catalog("fail-drain"))
                .await
        }
    });
    wait_blocked(
        &pool,
        machine_holder,
        "%select id from machines where id=$1 and owner_id=$2 for no key update%",
    )
    .await;

    let sender = hub.registry.command_sender(peer.machine).unwrap();
    within("queue deferred legacy frames", async {
        let mut queued = 0usize;
        while queued < 64 {
            match sender.try_send(ControlDown {
                msg: Some(Down::PollLimits(pb::PollLimits {
                    provider: GO.into(),
                    account: ADDRESS.into(),
                    owner_refresh: true,
                })),
            }) {
                Ok(()) => queued += 1,
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!("queue deferred frame: {error}"),
            }
        }
    })
    .await;
    within(
        "control consumed deferred frames while report pending",
        async {
            while sender.capacity() != sender.max_capacity() {
                tokio::task::yield_now().await;
            }
        },
    )
    .await;

    machine_lock.rollback().await.unwrap();
    let failed = timeout(Duration::from_secs(5), reporter)
        .await
        .expect("failed fixture report did not finish")
        .expect("fixture report task panicked");
    assert!(
        failed.is_err(),
        "fixture report commit unexpectedly succeeded"
    );
    sqlx::query("drop trigger g1_drain_fail_report_commit_trigger on machines")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("drop function g1_drain_fail_report_commit()")
        .execute(&pool)
        .await
        .unwrap();
    let mut lifecycle_lock = pool.begin().await.unwrap();
    sqlx::query("lock table quota_pair_lifecycle in access exclusive mode")
        .execute(&mut *lifecycle_lock)
        .await
        .unwrap();
    assert_eq!(
        hub.registry.availability(peer.machine),
        Availability::Available
    );

    // Первое событие будит разбор отложенной очереди; второе сердцебиение должно
    // обогнать оставшиеся 63 проверки под замком жизненного цикла.
    let first = peer.send_heartbeat(0).await;
    timeout(
        Duration::from_secs(2),
        peer.until(
            "first control event after report",
            |frame| matches!(frame, Down::HeartbeatAck(ack) if ack.seq == first),
        ),
    )
    .await
    .expect("first heartbeat during deferred drain");
    let second = peer.send_heartbeat(0).await;
    let second_ok = timeout(
        Duration::from_millis(500),
        peer.until(
            "second heartbeat during deferred drain",
            |frame| matches!(frame, Down::HeartbeatAck(ack) if ack.seq == second),
        ),
    )
    .await
    .is_ok();
    assert!(
        second_ok,
        "deferred legacy drain starved the second heartbeat for 500 ms"
    );

    let stop = issue_stop(&pool, &hub, conversation).await;
    let stop_cmd = timeout(Duration::from_millis(1500), receive_stop(&mut peer, &stop))
        .await
        .expect("deferred legacy drain starved stop command");
    send_stored(&peer, &stop_cmd, 2).await;
    timeout(Duration::from_millis(1500), cj_ack(&mut peer, 2))
        .await
        .expect("deferred legacy drain starved CJ receipt");
    timeout(
        Duration::from_millis(1500),
        complete_stop(&mut peer, &stop_cmd),
    )
    .await
    .expect("deferred legacy drain starved SJ receipt");

    lifecycle_lock.rollback().await.unwrap();
    drop(peer);
    finish(hub).await;
}
