//! Характеризация границы №11 на хабе: занятое место, ожидание аренды, попытка без
//! аренды, независимая машина и откат отчёта задач до барьера. Режима обслуживания в
//! этой базе ещё нет, поэтому проверяется фактический путь допуска и очереди.

use canterlot_proto::worker::v1::JobLease;

use super::*;

async fn submit_remote(fx: &Fx, shell: &str, lease: &str) -> Value {
    fx.call(
        "job.run",
        json!({
            "machine": "machine-b",
            "workdir": "/tmp/w",
            "shell": shell,
            "lease": lease,
            "wait_seconds": 0
        }),
    )
    .await
    .unwrap()
}

async fn set_max_running(fx: &Fx, machine: Uuid, max: i32) {
    sqlx::query("update machines set jobs_max_running=$2 where id=$1")
        .bind(machine)
        .bind(max)
        .execute(&fx.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn occupied_remote_slot_drains_queued_lease_free_job_before_cancelled_one() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    fx.switch(true).await;
    set_max_running(&fx, fx.b, 1).await;

    let waiting = job_id(&submit_remote(&fx, "leased", "build").await);
    assert_eq!(fx.state(waiting).await, "dispatched");
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 1);
    let b = fx.b;
    let fact = JobWaitingLease {
        job_id: waiting.to_string(),
        attempt: 1,
        lease: JobLease::Build as i32,
    };
    fx.apply(move |conn| {
        Box::pin(async move { facts::apply_waiting_lease(conn, b, &fact, Uuid::now_v7()).await })
    })
    .await;
    assert_eq!(fx.state(waiting).await, "waiting_lease");

    let free = job_id(&submit_remote(&fx, "free", "none").await);
    let cancelled = job_id(&submit_remote(&fx, "cancelled", "build").await);
    assert_eq!(fx.state(free).await, "queued");
    assert_eq!(fx.state(cancelled).await, "queued");
    assert_eq!(
        fx.commands(fx.b, "start_inplace_job").await,
        1,
        "a waiting lease slot still holds the machine"
    );

    fx.finished(fx.b, waiting, JobOutcome::Succeeded, Some(0))
        .await;
    assert_eq!(fx.state(free).await, "dispatched");
    assert_eq!(fx.state(cancelled).await, "queued");
    let lease: String = sqlx::query_scalar(
        "select payload->>'lease' from commands
          where machine_id=$1 and kind='start_inplace_job' and payload->>'job_id'=$2",
    )
    .bind(fx.b)
    .bind(free.to_string())
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    assert_eq!(lease, "none", "the drained job kept its lease-free command");
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 2);

    let reply = fx
        .call("job.cancel", json!({"job_id": cancelled}))
        .await
        .unwrap();
    assert_eq!(reply["state"], "canceled");
    assert_eq!(
        fx.commands(fx.b, "start_inplace_job").await,
        2,
        "a cancelled queued job gets no start command"
    );
    fx.finished(fx.b, free, JobOutcome::Succeeded, Some(0))
        .await;
    assert_eq!(fx.state(cancelled).await, "canceled");
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 2);
}

#[tokio::test]
async fn independent_machine_dispatches_while_another_is_full() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    fx.switch(true).await;
    set_max_running(&fx, fx.b, 1).await;

    let first = job_id(&submit_remote(&fx, "one", "none").await);
    let second = job_id(&submit_remote(&fx, "two", "none").await);
    assert_eq!(fx.state(first).await, "dispatched");
    assert_eq!(fx.state(second).await, "queued");

    let local = job_id(&fx.run("local").await);
    assert_eq!(fx.state(local).await, "dispatched");
    assert_eq!(fx.commands(fx.a, "start_inplace_job").await, 1);
    assert_eq!(
        fx.commands(fx.b, "start_inplace_job").await,
        1,
        "the full machine keeps exactly its issued command"
    );
}

#[tokio::test]
async fn failed_report_commit_changes_nothing_and_can_be_retried() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    fx.switch(true).await;
    set_max_running(&fx, fx.b, 2).await;

    let first = job_id(&submit_remote(&fx, "first", "none").await);
    let second = job_id(&submit_remote(&fx, "report_second", "none").await);
    let queued = job_id(&submit_remote(&fx, "queued", "none").await);
    assert_eq!(fx.state(first).await, "dispatched");
    assert_eq!(fx.state(second).await, "dispatched");
    assert_eq!(fx.state(queued).await, "queued");
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 2);

    sqlx::raw_sql(
        "create function fail_report_second() returns trigger language plpgsql as $$
         begin
           if new.shell = 'report_second' then
             raise exception 'report_commit_failed';
           end if;
           return new;
         end $$;
         create trigger fail_report_second before update on jobs
           for each row execute function fail_report_second();",
    )
    .execute(&fx.pool)
    .await
    .unwrap();

    let report = JobsReport {
        jobs: vec![
            JobSnapshot {
                job_id: first.to_string(),
                attempt: 1,
                phase: JobPhase::Running as i32,
                pid: 42,
                start_time: 7,
                started_at_ms: 1,
                ..Default::default()
            },
            JobSnapshot {
                job_id: second.to_string(),
                attempt: 1,
                phase: JobPhase::Running as i32,
                pid: 43,
                start_time: 8,
                started_at_ms: 2,
                ..Default::default()
            },
        ],
        observed_at_ms: 3,
    };
    let b = fx.b;
    let retry = report.clone();
    let failed = canterlot_hub::db::in_tx(&fx.pool, move |conn| {
        Box::pin(async move { facts::apply_report(conn, b, &report, Uuid::now_v7()).await })
    })
    .await;
    assert!(
        failed.is_err(),
        "the report must fail at the second snapshot"
    );
    assert_eq!(fx.state(first).await, "dispatched");
    assert_eq!(fx.state(second).await, "dispatched");
    assert_eq!(fx.state(queued).await, "queued");
    assert_eq!(
        fx.commands(fx.b, "start_inplace_job").await,
        2,
        "no start command was issued by the failed transaction"
    );

    sqlx::raw_sql(
        "drop trigger fail_report_second on jobs;
         drop function fail_report_second();",
    )
    .execute(&fx.pool)
    .await
    .unwrap();
    let b = fx.b;
    canterlot_hub::db::in_tx(&fx.pool, move |conn| {
        Box::pin(async move { facts::apply_report(conn, b, &retry, Uuid::now_v7()).await })
    })
    .await
    .unwrap();
    assert_eq!(fx.state(first).await, "running");
    assert_eq!(fx.state(second).await, "running");
    assert_eq!(fx.state(queued).await, "queued");
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 2);
}

// ───────── Устойчивый запрет обслуживания ─────────

use canterlot_hub::maintenance::{
    self, AttemptKind, HandoffState, MaintenanceError, MaintenanceOwner, MaintenanceState,
    TerminalOutcome,
};
use canterlot_hub::outbox::{self, CommandRow};

const REV: &str = "0123456789abcdef0123456789abcdef01234567";

async fn bind_runner(fx: &Fx) -> Uuid {
    sqlx::query(
        "update machines set is_carrier=true,
           capabilities=array['jobs_inplace_v1','runners_v1'],
           allowed_roots='[\"/tmp\",\"/srv\"]' where id=$1",
    )
    .bind(fx.a)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "update machines set role='runner', parent_machine_id=$2, root_dir='/tmp',
           capabilities=array['jobs_inplace_v1'], availability='available',
           allowed_roots='[\"/tmp\",\"/srv\"]',
           accepts_remote_work=true where id=$1",
    )
    .bind(fx.b)
    .bind(fx.a)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into machine_credentials(machine_id, token_sha256)
         values($1, $2) on conflict do nothing",
    )
    .bind(fx.b)
    .bind(Uuid::now_v7().as_bytes().to_vec())
    .execute(&fx.pool)
    .await
    .unwrap();
    fx.b
}

const HUB_INSTALLATION_ID: &str = "00000000-0000-7000-8000-000000000601";
const HUB_RESTORE_GENERATION: &str = "00000000-0000-7000-8000-000000000602";

async fn installation(fx: &Fx) -> (Uuid, Uuid) {
    sqlx::query(
        "insert into installation(singleton, installation_id, restore_generation, owner_id)
         values(true, $1, $2, $3)
         on conflict (singleton) do nothing",
    )
    .bind(Uuid::parse_str(HUB_INSTALLATION_ID).unwrap())
    .bind(Uuid::parse_str(HUB_RESTORE_GENERATION).unwrap())
    .bind(fx.owner)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query_as("select installation_id, restore_generation from installation")
        .fetch_one(&fx.pool)
        .await
        .unwrap()
}

async fn owner(fx: &Fx, round: i64, coordinator: Uuid, generation: Uuid) -> MaintenanceOwner {
    let (installation_id, _) = installation(fx).await;
    MaintenanceOwner {
        installation_id,
        operation_id: Uuid::parse_str("00000000-0000-7000-8000-000000000501").unwrap(),
        round,
        coordinator_id: coordinator,
        coordinator_generation: generation,
        carrier_id: fx.a,
    }
}

async fn add_worker(fx: &Fx, name: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into machines(id, owner_id, name, availability, capabilities, allowed_roots,
                              accepts_remote_work, jobs_max_running)
         values($1,$2,$3,'available',array['jobs_inplace_v1'],'[\"/tmp\",\"/srv\"]',true,2)",
    )
    .bind(id)
    .bind(fx.owner)
    .bind(name)
    .execute(&fx.pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn begin_is_idempotent_fenced_and_binds_exact_scope() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    // Недоступный раннер остаётся участником точного состава.
    sqlx::query("update machines set availability='unavailable' where id=$1")
        .bind(fx.b)
        .execute(&fx.pool)
        .await
        .unwrap();
    let coordinator = Uuid::now_v7();
    let generation = Uuid::now_v7();
    let request = owner(&fx, 1, coordinator, generation).await;

    let first = maintenance::begin(&fx.pool, &request, "upgrade 1.83")
        .await
        .unwrap();
    assert_eq!(first.state, MaintenanceState::Held);
    assert_eq!(first.handoff, HandoffState::None);
    assert_eq!(first.reason, "upgrade 1.83");
    assert!(!first.scope_changed, "{first:?}");
    assert_eq!(first.members.len(), 2, "{first:?}");
    assert!(
        first
            .members
            .iter()
            .any(|m| m.machine_id == fx.a && m.role == "carrier")
    );
    assert!(
        first
            .members
            .iter()
            .any(|m| m.machine_id == fx.b && m.role == "runner")
    );
    assert_eq!(first.unresolved_attempts, 0);
    assert_eq!(first.pending_undelivered_starts, 0);

    let again = maintenance::begin(&fx.pool, &request, "upgrade 1.83")
        .await
        .unwrap();
    assert_eq!(again.owner.round, first.owner.round);
    assert_eq!(again.owner.operation_id, first.owner.operation_id);
    assert_eq!(again.created_at, first.created_at);
    assert_eq!(again.scope_digest, first.scope_digest);
    assert_eq!(again.members, first.members);

    let conflicting = MaintenanceOwner {
        coordinator_id: Uuid::now_v7(),
        ..request.clone()
    };
    assert!(matches!(
        maintenance::begin(&fx.pool, &conflicting, "other").await,
        Err(MaintenanceError::CoordinatorConflict)
    ));
    let unrelated = add_worker(&fx, "machine-c").await;
    let mismatched = MaintenanceOwner {
        carrier_id: unrelated,
        ..request.clone()
    };
    assert!(matches!(
        maintenance::begin(&fx.pool, &mismatched, "upgrade").await,
        Err(MaintenanceError::ScopeMismatch)
    ));
    let stale = MaintenanceOwner {
        round: 0,
        ..request.clone()
    };
    assert!(matches!(
        maintenance::begin(&fx.pool, &stale, "upgrade").await,
        Err(MaintenanceError::InvalidRequest)
    ));
    let inspected = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(inspected.owner.coordinator_id, coordinator);
    assert_eq!(inspected.state, MaintenanceState::Held);
}

#[tokio::test]
async fn unknown_handoff_keeps_held_and_abort_is_owned_idempotent() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    let coordinator = Uuid::now_v7();
    let generation = Uuid::now_v7();
    let request = owner(&fx, 1, coordinator, generation).await;
    maintenance::begin(&fx.pool, &request, "upgrade")
        .await
        .unwrap();

    let wrong = MaintenanceOwner {
        operation_id: Uuid::now_v7(),
        ..request.clone()
    };
    assert!(matches!(
        maintenance::abort_pre_handoff(&fx.pool, &wrong, "cancel").await,
        Err(MaintenanceError::NotOwner)
    ));
    let wrong_coord = MaintenanceOwner {
        coordinator_id: Uuid::now_v7(),
        ..request.clone()
    };
    assert!(matches!(
        maintenance::abort_pre_handoff(&fx.pool, &wrong_coord, "cancel").await,
        Err(MaintenanceError::CoordinatorConflict)
    ));

    let unknown = maintenance::mark_handoff_unknown(&fx.pool, &request)
        .await
        .unwrap();
    assert_eq!(unknown.state, MaintenanceState::Held);
    assert_eq!(unknown.handoff, HandoffState::Unknown);
    assert!(unknown.handoff_unknown_at.is_some());
    assert_eq!(
        maintenance::mark_handoff_unknown(&fx.pool, &request)
            .await
            .unwrap()
            .handoff_unknown_at,
        unknown.handoff_unknown_at
    );
    assert!(matches!(
        maintenance::abort_pre_handoff(&fx.pool, &request, "cancel").await,
        Err(MaintenanceError::HandoffUnknown)
    ));
    let repeated = maintenance::begin(&fx.pool, &request, "upgrade")
        .await
        .unwrap();
    assert_eq!(repeated.state, MaintenanceState::Held);
    assert_eq!(repeated.handoff, HandoffState::Unknown);
    let next = MaintenanceOwner {
        operation_id: Uuid::now_v7(),
        round: 2,
        coordinator_id: Uuid::now_v7(),
        coordinator_generation: Uuid::now_v7(),
        ..request.clone()
    };
    assert!(matches!(
        maintenance::begin(&fx.pool, &next, "new round").await,
        Err(MaintenanceError::ActiveHold)
    ));
    let inspected = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(inspected.state, MaintenanceState::Held);
    assert_eq!(inspected.handoff, HandoffState::Unknown);
}

#[tokio::test]
async fn pre_handoff_abort_resumes_own_fence_idempotently_and_rounds_are_monotonic() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    let coordinator = Uuid::now_v7();
    let generation = Uuid::now_v7();
    let request = owner(&fx, 1, coordinator, generation).await;
    maintenance::begin(&fx.pool, &request, "upgrade")
        .await
        .unwrap();

    let aborted = maintenance::abort_pre_handoff(&fx.pool, &request, "pre-handoff cancel")
        .await
        .unwrap();
    assert_eq!(aborted.state, MaintenanceState::Aborted);
    assert_eq!(aborted.abort_reason.as_deref(), Some("pre-handoff cancel"));
    assert!(aborted.aborted_at.is_some());
    let again = maintenance::abort_pre_handoff(&fx.pool, &request, "ignored")
        .await
        .unwrap();
    assert_eq!(again.state, MaintenanceState::Aborted);
    assert_eq!(again.aborted_at, aborted.aborted_at);

    assert!(matches!(
        maintenance::begin(&fx.pool, &request, "reuse").await,
        Err(MaintenanceError::StaleRound)
    ));
    let next = MaintenanceOwner {
        operation_id: Uuid::now_v7(),
        round: 2,
        coordinator_id: Uuid::now_v7(),
        coordinator_generation: Uuid::now_v7(),
        ..request.clone()
    };
    let second = maintenance::begin(&fx.pool, &next, "next").await.unwrap();
    assert_eq!(second.state, MaintenanceState::Held);
    assert_eq!(second.owner.round, 2);
    // Попытка снять прежний раунд не освобождает новый.
    let old_abort = maintenance::abort_pre_handoff(&fx.pool, &request, "old")
        .await
        .unwrap();
    assert_eq!(old_abort.state, MaintenanceState::Aborted);
    let current = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(
        (current.owner.round, current.state),
        (2, MaintenanceState::Held)
    );
}

#[tokio::test]
async fn changed_membership_fails_closed_and_new_runner_stays_blocked() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx.pool, &request, "upgrade")
        .await
        .unwrap();

    let new_runner = add_worker(&fx, "machine-new-runner").await;
    sqlx::query(
        "update machines set role='runner', parent_machine_id=$2, root_dir='/tmp' where id=$1",
    )
    .bind(new_runner)
    .bind(fx.a)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into machine_credentials(machine_id, token_sha256)
         values($1, $2) on conflict do nothing",
    )
    .bind(new_runner)
    .bind(Uuid::now_v7().as_bytes().to_vec())
    .execute(&fx.pool)
    .await
    .unwrap();

    let inspected = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert!(inspected.scope_changed, "{inspected:?}");
    assert_eq!(
        inspected.scope_reason.as_deref(),
        Some("membership_changed")
    );
    assert!(matches!(
        maintenance::begin(&fx.pool, &request, "upgrade").await,
        Err(MaintenanceError::MembershipChanged)
    ));
    assert!(matches!(
        maintenance::abort_pre_handoff(&fx.pool, &request, "cancel").await,
        Err(MaintenanceError::MembershipChanged)
    ));
    let reply = fx
        .call(
            "job.run",
            json!({
                "machine": "machine-new-runner",
                "workdir": "/tmp/w",
                "shell": "echo blocked",
                "wait_seconds": 0
            }),
        )
        .await
        .unwrap();
    let id = job_id(&reply);
    assert_eq!(fx.state(id).await, "queued");
    assert_eq!(fx.commands(new_runner, "start_inplace_job").await, 0);
    let inspected = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(inspected.state, MaintenanceState::Held);
}

async fn command_for_job(fx: &Fx, machine: Uuid, job: Uuid) -> CommandRow {
    sqlx::query_as(
        "select * from commands where machine_id=$1 and kind='start_inplace_job'
           and payload->>'job_id'=$2 order by created_at desc, id desc limit 1",
    )
    .bind(machine)
    .bind(job.to_string())
    .fetch_one(&fx.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn begin_captures_exact_pending_and_claimed_start_commands() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    set_max_running(&fx, fx.b, 2).await;

    let pending_job = job_id(&submit_remote(&fx, "pending", "none").await);
    let claimed_job = job_id(&submit_remote(&fx, "claimed", "none").await);
    assert_eq!(fx.state(pending_job).await, "dispatched");
    assert_eq!(fx.state(claimed_job).await, "dispatched");
    let mut pending = command_for_job(&fx, fx.b, pending_job).await;
    let claimed = command_for_job(&fx, fx.b, claimed_job).await;
    sqlx::query("update commands set dispatch_claimed_at=clock_timestamp() where id=$1")
        .bind(claimed.id)
        .execute(&fx.pool)
        .await
        .unwrap();
    sqlx::query(
        "update commands set dispatch_attempt=1, proven_unsent_through=1,
                dispatch_claimed_at=null where id=$1",
    )
    .bind(pending.id)
    .execute(&fx.pool)
    .await
    .unwrap();
    pending = command_for_job(&fx, fx.b, pending_job).await;

    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    let view = maintenance::begin(&fx.pool, &request, "upgrade")
        .await
        .unwrap();
    assert_eq!(view.pending_undelivered_starts, 1, "{view:?}");
    assert_eq!(view.unresolved_attempts, 2, "{view:?}");
    let first = view
        .attempts
        .iter()
        .find(|a| a.job_id == pending_job)
        .unwrap();
    assert_eq!(first.issue, AttemptKind::PendingUndeliveredStart);
    assert_eq!(first.command_id, Some(pending.id));
    assert_eq!(
        first.command_dispatch_attempt,
        Some(pending.dispatch_attempt)
    );
    assert_eq!(first.command_delivery_state.as_deref(), Some("pending"));
    assert!(first.command_claimed_at.is_none());
    assert!(!first.resolved);
    let second = view
        .attempts
        .iter()
        .find(|a| a.job_id == claimed_job)
        .unwrap();
    assert_eq!(second.issue, AttemptKind::ClaimedStart);
    assert_eq!(second.command_id, Some(claimed.id));
    assert_eq!(
        second.command_dispatch_attempt,
        Some(claimed.dispatch_attempt)
    );
    assert!(second.command_claimed_at.is_some());
    assert!(!second.resolved);

    // После begin новая выдача того же ожидающего старта не захватывается.
    let attempts_before = maintenance::inspect(&fx.pool)
        .await
        .unwrap()
        .unwrap()
        .attempts;
    let claimed_before: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("select dispatch_claimed_at from commands where id=$1")
            .bind(claimed.id)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert!(claimed_before.is_some());
    assert!(
        outbox::claim_for_send(&fx.pool, &pending)
            .await
            .unwrap()
            .is_none()
    );
    let pending_claimed: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("select dispatch_claimed_at from commands where id=$1")
            .bind(pending.id)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert!(pending_claimed.is_none());
    let pending_row = command_for_job(&fx, fx.b, pending_job).await;
    assert_eq!(pending_row.id, pending.id);
    assert_eq!(pending_row.dispatch_attempt, 1);
    let pending_delivery: String =
        sqlx::query_scalar("select delivery_state from commands where id=$1")
            .bind(pending.id)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert_eq!(pending_delivery, "pending");
    assert!(
        outbox::claim_for_send(&fx.pool, &claimed)
            .await
            .unwrap()
            .is_none(),
        "claimed but unconfirmed start is not blindly replayed under the fence"
    );
    let claimed_after: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("select dispatch_claimed_at from commands where id=$1")
            .bind(claimed.id)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert_eq!(claimed_after, claimed_before);
    let attempts_after = maintenance::inspect(&fx.pool)
        .await
        .unwrap()
        .unwrap()
        .attempts;
    assert_eq!(attempts_after, attempts_before);
}

#[tokio::test]
async fn fence_holds_queued_placement_owner_and_resumes_after_abort_but_not_other_machine() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    set_max_running(&fx, fx.b, 1).await;

    let first = job_id(&submit_remote(&fx, "first", "build").await);
    assert_eq!(fx.state(first).await, "dispatched");
    let second = job_id(&submit_remote(&fx, "second", "none").await);
    let third = job_id(&submit_remote(&fx, "third", "none").await);
    assert_eq!(fx.state(second).await, "queued");
    assert_eq!(fx.state(third).await, "queued");
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    let view = maintenance::begin(&fx.pool, &request, "upgrade")
        .await
        .unwrap();
    assert_eq!(view.unresolved_attempts, 1, "{view:?}");

    // Новая заявка принимается с прежним порядком и идемпотентностью, но не выдаётся.
    let held = fx
        .call(
            "job.run",
            json!({
                "machine": "machine-b",
                "workdir": "/tmp/w",
                "shell": "held",
                "wait_seconds": 0,
                "idempotency_key": "held-key"
            }),
        )
        .await
        .unwrap();
    let held_id = job_id(&held);
    assert_eq!(held["state"], "queued");
    let replay = fx
        .call(
            "job.run",
            json!({
                "machine": "machine-b",
                "workdir": "/tmp/w",
                "shell": "held",
                "wait_seconds": 0,
                "idempotency_key": "held-key"
            }),
        )
        .await
        .unwrap();
    assert_eq!(job_id(&replay), held_id);
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 1);
    assert_eq!(
        fx.call("job.cancel", json!({"job_id": held_id}))
            .await
            .unwrap()["state"],
        "canceled"
    );
    assert_eq!(
        fx.call("job.cancel", json!({"job_id": second}))
            .await
            .unwrap()["state"],
        "canceled"
    );
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 1);

    // Независимая машина вне состава продолжает получать работу.
    let independent = add_worker(&fx, "machine-independent").await;
    let free = fx
        .call(
            "job.run",
            json!({
                "machine": "machine-independent",
                "workdir": "/tmp/w",
                "shell": "free",
                "wait_seconds": 0
            }),
        )
        .await
        .unwrap();
    let free_id = job_id(&free);
    assert_eq!(fx.state(free_id).await, "dispatched");
    assert_eq!(fx.commands(independent, "start_inplace_job").await, 1);

    // Задачи с исходниками: auto и заявка владельца ждут, не выбирая место.
    let auto = fx
        .call(
            "job.run",
            json!({
                "machine": "auto",
                "shell": "echo auto",
                "source": {"repo": "/srv/src/app", "rev": REV},
                "placement": ["runner"],
                "wait_seconds": 0
            }),
        )
        .await
        .unwrap();
    let auto_id = job_id(&auto);
    assert_eq!(fx.state(auto_id).await, "waiting_runner", "{auto}");
    let owner_id = canterlot_hub::inplace_jobs::owner::submit(
        &fx.pool,
        &fx.registry,
        fx.a,
        &json!({
            "shell": "echo owner",
            "source": {"repo": "/srv/src/app", "rev": REV},
            "placement": ["runner"]
        })
        .to_string(),
    )
    .await
    .unwrap();
    assert_eq!(fx.state(owner_id).await, "waiting_runner");
    assert_eq!(fx.commands(fx.b, "stage_source").await, 0);

    // Слот освободился под запретом: очередь не идёт, пока запрет не снят.
    let fact = JobWaitingLease {
        job_id: first.to_string(),
        attempt: 1,
        lease: JobLease::Build as i32,
    };
    let b = fx.b;
    fx.apply(move |conn| {
        Box::pin(async move { facts::apply_waiting_lease(conn, b, &fact, Uuid::now_v7()).await })
    })
    .await;
    fx.finished(fx.b, first, JobOutcome::Succeeded, Some(0))
        .await;
    assert_eq!(fx.state(third).await, "queued");
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 1);

    let aborted = maintenance::abort_pre_handoff(&fx.pool, &request, "cancel")
        .await
        .unwrap();
    assert_eq!(aborted.state, MaintenanceState::Aborted);
    sweep::dispatch_machine(&fx.pool, fx.b).await.unwrap();
    assert_eq!(fx.state(third).await, "dispatched");
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 2);
    assert_eq!(fx.state(second).await, "canceled");
}

#[tokio::test]
async fn waiting_timeout_excludes_only_overlapping_pause_and_keeps_old_part_hard() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    let view = maintenance::begin(&fx.pool, &request, "upgrade")
        .await
        .unwrap();
    assert_eq!(view.state, MaintenanceState::Held);

    let late = fx
        .call(
            "job.run",
            json!({
                "machine": "auto",
                "shell": "echo late",
                "source": {"repo": "/srv/src/app", "rev": REV},
                "placement": ["runner"],
                "wait_seconds": 0
            }),
        )
        .await
        .unwrap();
    let late_id = job_id(&late);
    assert_eq!(fx.state(late_id).await, "waiting_runner");
    // Задача, ждавшая ещё до паузы: время до запрета остаётся жёстким.
    let old = job_id(
        &fx.call(
            "job.run",
            json!({
                "machine": "auto",
                "shell": "echo old",
                "source": {"repo": "/srv/src/app", "rev": REV},
                "placement": ["runner"],
                "wait_seconds": 0
            }),
        )
        .await
        .unwrap(),
    );
    sqlx::query("update jobs set created_at=now()-interval '2 days' where id=$1")
        .bind(old)
        .execute(&fx.pool)
        .await
        .unwrap();
    let timeout = Duration::from_secs(60);
    let later = Utc::now() + chrono::TimeDelta::hours(2);
    let canceled = sweep::waiting_timeout_sweep(&fx.pool, timeout, later)
        .await
        .unwrap();
    assert_eq!(canceled, 1);
    assert_eq!(fx.state(old).await, "canceled");
    assert_eq!(fx.state(late_id).await, "waiting_runner");

    // Возврат в очередь после прерывания начинает ожидание заново, но старая пауза
    // до его начала не вычитается.
    sqlx::query("update jobs set placement_waiting_since=now() where id=$1")
        .bind(late_id)
        .execute(&fx.pool)
        .await
        .unwrap();
    assert_eq!(
        sweep::waiting_timeout_sweep(&fx.pool, timeout, later)
            .await
            .unwrap(),
        0
    );
    maintenance::abort_pre_handoff(&fx.pool, &request, "cancel")
        .await
        .unwrap();
    assert_eq!(
        sweep::waiting_timeout_sweep(&fx.pool, timeout, later)
            .await
            .unwrap(),
        1
    );
    assert_eq!(fx.state(late_id).await, "canceled");
}

#[tokio::test]
async fn result_commit_failure_leaves_barrier_blocker_until_retry_succeeds() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    let id = job_id(&submit_remote(&fx, "blocked_job", "none").await);
    fx.started(fx.b, id).await;
    assert_eq!(fx.state(id).await, "running");
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    let begun = maintenance::begin(&fx.pool, &request, "upgrade")
        .await
        .unwrap();
    assert_eq!(begun.unresolved_attempts, 1, "{begun:?}");
    let blocker = begun.attempts.iter().find(|a| a.job_id == id).unwrap();
    assert_eq!(blocker.issue, AttemptKind::InFlight);
    assert!(!blocker.resolved);

    sqlx::raw_sql(
        "create function fail_maintenance_result() returns trigger language plpgsql as $$
         begin
           if new.shell = 'blocked_job' then
             raise exception 'result_commit_failed';
           end if;
           return new;
         end $$;
         create trigger fail_maintenance_result before update on jobs
           for each row execute function fail_maintenance_result();",
    )
    .execute(&fx.pool)
    .await
    .unwrap();
    let fact = canterlot_proto::worker::v1::JobFinished {
        job_id: id.to_string(),
        attempt: 1,
        outcome: canterlot_proto::worker::v1::JobOutcome::Succeeded as i32,
        exit_code: Some(0),
        duration_ms: 1500,
        log_bytes: 12,
        tail: b"hello\nworld\n".to_vec(),
        truncated: false,
    };
    let b = fx.b;
    let failed = canterlot_hub::db::in_tx(&fx.pool, move |conn| {
        Box::pin(async move { facts::apply_finished(conn, b, &fact, Uuid::now_v7()).await })
    })
    .await;
    assert!(failed.is_err());
    let still = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(still.unresolved_attempts, 1, "{still:?}");
    assert_eq!(fx.state(id).await, "running");

    sqlx::raw_sql(
        "drop trigger fail_maintenance_result on jobs;
         drop function fail_maintenance_result();",
    )
    .execute(&fx.pool)
    .await
    .unwrap();
    fx.finished(fx.b, id, JobOutcome::Succeeded, Some(0)).await;
    let resolved = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(resolved.state, MaintenanceState::Held);
    assert_eq!(resolved.unresolved_attempts, 0, "{resolved:?}");
    assert!(resolved.attempts.iter().all(|a| a.resolved));
}

async fn source_auto_job(fx: &Fx, shell: &str) -> Uuid {
    let reply = fx
        .call(
            "job.run",
            json!({
                "machine": "auto",
                "shell": shell,
                "source": {"repo": "/srv/src/app", "rev": REV},
                "placement": ["runner"],
                "wait_seconds": 0
            }),
        )
        .await
        .unwrap();
    job_id(&reply)
}

async fn stage_command(fx: &Fx, carrier: Uuid, job: Uuid) -> CommandRow {
    sqlx::query_as(
        "select * from commands
          where machine_id=$1 and kind='stage_source'
            and payload->>'job_id'=$2
          order by created_at desc, id desc limit 1",
    )
    .bind(carrier)
    .bind(job.to_string())
    .fetch_one(&fx.pool)
    .await
    .unwrap()
}

async fn backend_blocked_by(fx: &Fx, blocker: i32) -> i32 {
    let look = fx.pool.clone();
    tokio::time::timeout(Duration::from_secs(10), async move {
        loop {
            let pid: Option<i32> = sqlx::query_scalar(
                "select a.pid
                   from pg_stat_activity a
                  where a.datname = current_database()
                    and $1 = any(pg_blocking_pids(a.pid))
                  order by a.pid
                  limit 1",
            )
            .bind(blocker)
            .fetch_optional(&look)
            .await
            .unwrap();
            if let Some(pid) = pid {
                return pid;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

async fn blocker_pid(blocker: &mut sqlx::Transaction<'static, sqlx::Postgres>) -> i32 {
    sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut **blocker)
        .await
        .unwrap()
}

#[tokio::test]
async fn remote_source_staged_attempt_resolves_only_with_exact_committed_stage_fact() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(false).await;
    set_max_running(&fx, fx.b, 3).await;

    let first = source_auto_job(&fx, "echo staged-one").await;
    let second = source_auto_job(&fx, "echo staged-two").await;
    assert_eq!(fx.state(first).await, "waiting_runner");
    assert_eq!(fx.state(second).await, "waiting_runner");
    assert_eq!(fx.commands(fx.a, "stage_source").await, 0);
    fx.switch(true).await;
    let placed = canterlot_hub::inplace_jobs::place::place_carrier(&fx.pool, &fx.registry, fx.a)
        .await
        .unwrap();
    assert_eq!(placed, 2);
    assert_eq!(fx.state(first).await, "staging");
    assert_eq!(fx.state(second).await, "staging");
    assert_eq!(fx.commands(fx.a, "stage_source").await, 2);
    let first_stage = stage_command(&fx, fx.a, first).await;
    let second_stage = stage_command(&fx, fx.a, second).await;

    // Старшая попытка и подмена цели на другой машине не должны стать доказательством.
    let decoy_id = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,kind,payload,delivery_state)
         values($1,$2,'stage_source',$3,'pending')",
    )
    .bind(decoy_id)
    .bind(fx.a)
    .bind(json!({
        "job_id": first.to_string(),
        "attempt": 2,
        "target_machine_id": fx.b.to_string(),
        "target_root_dir": "/tmp",
        "workdir": "/tmp/jobs/personal/decoy"
    }))
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into commands(id,machine_id,kind,payload,delivery_state)
         values($1,$2,'stage_source',$3,'pending')",
    )
    .bind(Uuid::now_v7())
    .bind(fx.b)
    .bind(json!({
        "job_id": first.to_string(),
        "attempt": 1,
        "target_machine_id": fx.b.to_string(),
        "target_root_dir": "/tmp",
        "workdir": "/tmp/jobs/personal/decoy"
    }))
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "update commands set payload = payload || jsonb_build_object('target_machine_id', $2::text)
          where id=$1",
    )
    .bind(second_stage.id)
    .bind(Uuid::now_v7().to_string())
    .execute(&fx.pool)
    .await
    .unwrap();

    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    let view = maintenance::begin(&fx.pool, &request, "upgrade")
        .await
        .unwrap();
    let first_attempt = view.attempts.iter().find(|a| a.job_id == first).unwrap();
    assert_eq!(
        first_attempt.issue,
        AttemptKind::InFlight,
        "{first_attempt:?}"
    );
    assert_eq!(first_attempt.command_id, Some(first_stage.id));
    assert_eq!(
        first_attempt.command_dispatch_attempt,
        Some(first_stage.dispatch_attempt)
    );
    assert_eq!(first_attempt.command_kind.as_deref(), Some("stage_source"));
    assert!(!first_attempt.resolved);
    let second_attempt = view.attempts.iter().find(|a| a.job_id == second).unwrap();
    assert_eq!(
        second_attempt.issue,
        AttemptKind::Unknown,
        "{second_attempt:?}"
    );
    assert!(second_attempt.command_id.is_none());
    assert!(!second_attempt.resolved);
    assert_eq!(view.pending_undelivered_starts, 0);

    let carrier = fx.a;
    let first_id = first;
    let second_id = second;
    fx.apply(move |conn| {
        Box::pin(async move {
            canterlot_hub::inplace_jobs::carrier::apply_source_staged(
                conn,
                carrier,
                &canterlot_proto::worker::v1::SourceStaged {
                    job_id: first_id.to_string(),
                    attempt: 1,
                },
                Uuid::now_v7(),
            )
            .await?;
            canterlot_hub::inplace_jobs::carrier::apply_source_staged(
                conn,
                carrier,
                &canterlot_proto::worker::v1::SourceStaged {
                    job_id: second_id.to_string(),
                    attempt: 1,
                },
                Uuid::now_v7(),
            )
            .await
        })
    })
    .await;
    assert_eq!(fx.state(first).await, "queued");
    assert_eq!(fx.state(second).await, "queued");
    assert_eq!(
        fx.commands(fx.b, "start_inplace_job").await,
        0,
        "staged attempts stay parked without a fresh start under the fence"
    );

    let inspected = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    let first_after = inspected
        .attempts
        .iter()
        .find(|a| a.job_id == first)
        .unwrap();
    assert!(first_after.resolved, "{first_after:?}");
    assert_eq!(first_after.current_job_state.as_deref(), Some("queued"));
    let second_after = inspected
        .attempts
        .iter()
        .find(|a| a.job_id == second)
        .unwrap();
    assert!(!second_after.resolved, "{second_after:?}");
    assert_eq!(inspected.unresolved_attempts, 1);

    let canceled = fx
        .call("job.cancel", json!({"job_id": second}))
        .await
        .unwrap();
    assert_eq!(canceled["state"], "canceled");
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 0);

    maintenance::abort_pre_handoff(&fx.pool, &request, "pre-handoff")
        .await
        .unwrap();
    sweep::dispatch_machine(&fx.pool, fx.b).await.unwrap();
    assert_eq!(fx.state(first).await, "dispatched");
    assert_eq!(fx.state(second).await, "canceled");
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 1);
    sweep::dispatch_machine(&fx.pool, fx.b).await.unwrap();
    assert_eq!(
        fx.commands(fx.b, "start_inplace_job").await,
        1,
        "only one start is issued for the parked attempt after abort"
    );
}

#[tokio::test]
async fn staging_completed_command_alone_does_not_resolve_before_job_parks() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    let job = source_auto_job(&fx, "echo completed-only").await;
    canterlot_hub::inplace_jobs::place::place_carrier(&fx.pool, &fx.registry, fx.a)
        .await
        .unwrap();
    assert_eq!(fx.state(job).await, "staging");
    let stage = stage_command(&fx, fx.a, job).await;
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=clock_timestamp()
          where id=$1",
    )
    .bind(stage.id)
    .execute(&fx.pool)
    .await
    .unwrap();
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx.pool, &request, "upgrade")
        .await
        .unwrap();
    let still_staging = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    let attempt = still_staging
        .attempts
        .iter()
        .find(|a| a.job_id == job)
        .unwrap();
    assert!(
        !attempt.resolved,
        "completed command with job still staging is not proof: {attempt:?}"
    );
    assert_eq!(still_staging.unresolved_attempts, 1);

    let carrier = fx.a;
    fx.apply(move |conn| {
        Box::pin(async move {
            canterlot_hub::inplace_jobs::carrier::apply_source_staged(
                conn,
                carrier,
                &canterlot_proto::worker::v1::SourceStaged {
                    job_id: job.to_string(),
                    attempt: 1,
                },
                Uuid::now_v7(),
            )
            .await
        })
    })
    .await;
    assert_eq!(fx.state(job).await, "queued");
    let parked = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert!(
        parked
            .attempts
            .iter()
            .find(|a| a.job_id == job)
            .unwrap()
            .resolved
    );
    assert_eq!(parked.unresolved_attempts, 0);
}

#[tokio::test]
async fn begin_waits_for_inflight_dispatch_and_captures_its_command() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    set_max_running(&fx, fx.b, 1).await;
    let first = job_id(&submit_remote(&fx, "first", "none").await);
    let race = job_id(&submit_remote(&fx, "race", "none").await);
    assert_eq!(fx.state(first).await, "dispatched");
    assert_eq!(fx.state(race).await, "queued");
    set_max_running(&fx, fx.b, 2).await;

    sqlx::raw_sql(
        "create table test_dispatch_gate(job_id uuid primary key);
         create function block_dispatch_job() returns trigger language plpgsql as $$
         begin
           if new.state = 'dispatched'
              and exists(select 1 from test_dispatch_gate where job_id = new.id) then
             perform pg_advisory_xact_lock(991250);
           end if;
           return new;
         end $$;
         create trigger block_dispatch_job before update on jobs
           for each row execute function block_dispatch_job();",
    )
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query("insert into test_dispatch_gate(job_id) values($1)")
        .bind(race)
        .execute(&fx.pool)
        .await
        .unwrap();
    let mut blocker = fx.pool.begin().await.unwrap();
    sqlx::query("select pg_advisory_xact_lock(991250)")
        .execute(&mut *blocker)
        .await
        .unwrap();

    let holder_pid = blocker_pid(&mut blocker).await;
    let dispatch_pool = fx.pool.clone();
    let dispatch_machine = fx.b;
    let dispatch =
        tokio::spawn(
            async move { sweep::dispatch_machine(&dispatch_pool, dispatch_machine).await },
        );
    let dispatch_pid = backend_blocked_by(&fx, holder_pid).await;
    assert_ne!(dispatch_pid, holder_pid);

    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    let begin_pool = fx.pool.clone();
    let begin_request = request.clone();
    let begin =
        tokio::spawn(
            async move { maintenance::begin(&begin_pool, &begin_request, "upgrade").await },
        );
    let begin_pid = backend_blocked_by(&fx, dispatch_pid).await;
    assert_ne!(begin_pid, dispatch_pid);
    let blocked: Vec<i32> = sqlx::query_scalar("select unnest(pg_blocking_pids($1))")
        .bind(begin_pid)
        .fetch_all(&fx.pool)
        .await
        .unwrap();
    assert!(
        blocked.contains(&dispatch_pid),
        "begin must wait behind dispatch: {blocked:?}"
    );
    blocker.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), dispatch)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let view = tokio::time::timeout(Duration::from_secs(10), begin)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(fx.state(race).await, "dispatched");
    let row = command_for_job(&fx, fx.b, race).await;
    let captured = view.attempts.iter().find(|a| a.job_id == race).unwrap();
    assert_eq!(captured.issue, AttemptKind::PendingUndeliveredStart);
    assert_eq!(captured.command_id, Some(row.id));
    assert_eq!(
        captured.command_dispatch_attempt,
        Some(row.dispatch_attempt)
    );
    assert_eq!(view.state, MaintenanceState::Held);
}

#[tokio::test]
async fn begin_fails_closed_when_membership_changes_while_waiting_for_locks() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    let mut blocker = fx.pool.begin().await.unwrap();
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('canterlot:jobs:'||$1::text,0))")
        .bind(fx.b)
        .execute(&mut *blocker)
        .await
        .unwrap();
    let holder_pid = blocker_pid(&mut blocker).await;
    let begin_pool = fx.pool.clone();
    let begin_request = request.clone();
    let begin =
        tokio::spawn(
            async move { maintenance::begin(&begin_pool, &begin_request, "upgrade").await },
        );
    let begin_pid = backend_blocked_by(&fx, holder_pid).await;
    assert_ne!(begin_pid, holder_pid);

    let added = Uuid::parse_str("00000000-0000-7000-8000-000000000001").unwrap();
    sqlx::query(
        "insert into machines(id, owner_id, name, availability, capabilities, allowed_roots,
                              accepts_remote_work, jobs_max_running, role, parent_machine_id,
                              root_dir)
         values($1,$2,'late-runner','available',array['jobs_inplace_v1'],
                '[\"/tmp\",\"/srv\"]',true,2,'runner',$3,'/tmp')",
    )
    .bind(added)
    .bind(fx.owner)
    .bind(fx.a)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query("insert into machine_credentials(machine_id, token_sha256) values($1, $2)")
        .bind(added)
        .bind(Uuid::now_v7().as_bytes().to_vec())
        .execute(&fx.pool)
        .await
        .unwrap();
    blocker.commit().await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), begin)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(result, Err(MaintenanceError::MembershipChanged)),
        "begin must fail closed instead of extending lock order: {result:?}"
    );
    assert!(maintenance::inspect(&fx.pool).await.unwrap().is_none());

    let retried = maintenance::begin(&fx.pool, &request, "upgrade")
        .await
        .unwrap();
    assert_eq!(retried.state, MaintenanceState::Held);
    assert_eq!(retried.members.len(), 3);
    assert!(retried.members.iter().any(|m| m.machine_id == added));
}

#[tokio::test]
async fn maintenance_fence_does_not_collide_with_maintenance_singleton() {
    use canterlot_hub::singleton::Singleton;

    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    let first_request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;

    let mut singleton = tokio::time::timeout(
        Duration::from_secs(2),
        Singleton::acquire(&fx.pool.connect_options(), "maintenance"),
    )
    .await
    .expect("acquiring maintenance singleton lock timed out")
    .expect("acquiring maintenance singleton lock failed")
    .expect("maintenance singleton lock was unexpectedly already held");
    assert!(
        singleton.still_held().await,
        "maintenance singleton lock is not held on its dedicated connection"
    );

    let first = tokio::time::timeout(
        Duration::from_secs(2),
        maintenance::begin(&fx.pool, &first_request, "upgrade"),
    )
    .await
    .unwrap_or_else(|_| {
        panic!("maintenance begin round 1 blocked behind singleton maintenance service lock")
    })
    .unwrap();
    assert_eq!(first.state, MaintenanceState::Held);
    assert_eq!(first.owner.round, 1);
    assert!(
        singleton.still_held().await,
        "maintenance singleton lock was lost during round 1 begin"
    );

    let repeated = tokio::time::timeout(
        Duration::from_secs(2),
        maintenance::begin(&fx.pool, &first_request, "upgrade"),
    )
    .await
    .unwrap_or_else(|_| {
        panic!("same-round maintenance replay blocked behind singleton maintenance service lock")
    })
    .unwrap();
    assert_eq!(repeated.owner.round, 1);
    assert_eq!(repeated.owner.operation_id, first.owner.operation_id);
    assert_eq!(repeated.created_at, first.created_at);
    assert_eq!(repeated.scope_digest, first.scope_digest);
    assert!(
        singleton.still_held().await,
        "maintenance singleton lock was lost during same-round replay"
    );

    let aborted = tokio::time::timeout(
        Duration::from_secs(2),
        maintenance::abort_pre_handoff(&fx.pool, &first_request, "cancel"),
    )
    .await
    .unwrap_or_else(|_| {
        panic!("pre-handoff maintenance abort blocked behind singleton maintenance service lock")
    })
    .unwrap();
    assert_eq!(aborted.state, MaintenanceState::Aborted);
    assert_eq!(aborted.abort_reason.as_deref(), Some("cancel"));
    assert!(
        singleton.still_held().await,
        "maintenance singleton lock was lost during pre-handoff abort"
    );

    let next_request = owner(&fx, 2, Uuid::now_v7(), Uuid::now_v7()).await;
    let next = tokio::time::timeout(
        Duration::from_secs(2),
        maintenance::begin(&fx.pool, &next_request, "upgrade 2"),
    )
    .await
    .unwrap_or_else(|_| {
        panic!("maintenance begin round 2 blocked behind singleton maintenance service lock")
    })
    .unwrap();
    assert_eq!(next.state, MaintenanceState::Held);
    assert_eq!(next.owner.round, 2);
    assert!(
        singleton.still_held().await,
        "maintenance singleton lock was lost during round 2 begin"
    );

    let unknown = tokio::time::timeout(
        Duration::from_secs(2),
        maintenance::mark_handoff_unknown(&fx.pool, &next_request),
    )
    .await
    .unwrap_or_else(|_| {
        panic!("maintenance handoff unknown blocked behind singleton maintenance service lock")
    })
    .unwrap();
    assert_eq!(unknown.state, MaintenanceState::Held);
    assert_eq!(unknown.handoff, HandoffState::Unknown);
    assert!(
        singleton.still_held().await,
        "maintenance singleton lock was lost during unknown handoff marking"
    );

    singleton.release().await;
    let mut reacquired = tokio::time::timeout(
        Duration::from_secs(2),
        Singleton::acquire(&fx.pool.connect_options(), "maintenance"),
    )
    .await
    .expect("reacquiring maintenance singleton lock after release timed out")
    .expect("reacquiring maintenance singleton lock after release failed")
    .expect("maintenance singleton lock remained held after release");
    assert!(
        reacquired.still_held().await,
        "reacquired maintenance singleton lock is not held"
    );
    reacquired.release().await;
}

fn start_ref(attempt: &maintenance::MaintenanceAttempt) -> maintenance::MaintenanceStart {
    maintenance::MaintenanceStart {
        job_id: attempt.job_id,
        attempt: attempt.attempt,
        machine_id: attempt.machine_id,
        command_id: attempt.command_id.expect("captured start command"),
        dispatch_attempt: attempt
            .command_dispatch_attempt
            .expect("captured dispatch attempt"),
    }
}

async fn captured_start(fx: &Fx, job: Uuid) -> maintenance::MaintenanceStart {
    let view = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    let attempt = view
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == job)
        .expect("captured attempt");
    start_ref(attempt)
}

async fn withdrawal_rows(
    fx: &Fx,
) -> Vec<(
    Uuid,
    Uuid,
    i64,
    Uuid,
    Uuid,
    Uuid,
    Uuid,
    i32,
    Uuid,
    i32,
    String,
)> {
    sqlx::query_as(
        "select command_id, installation_id, round, operation_id, coordinator_id,
                coordinator_generation, job_id, attempt, machine_id,
                command_dispatch_attempt, reason
           from maintenance_fence_withdrawals
          order by command_id",
    )
    .fetch_all(&fx.pool)
    .await
    .unwrap()
}

async fn job_changed_events(fx: &Fx, job: Uuid) -> i64 {
    sqlx::query_scalar(
        "select count(*) from events
          where kind='job_changed' and payload->'job'->>'id'=$1",
    )
    .bind(job.to_string())
    .fetch_one(&fx.pool)
    .await
    .unwrap()
}

async fn job_updated_at(fx: &Fx, job: Uuid) -> chrono::DateTime<chrono::Utc> {
    sqlx::query_scalar("select updated_at from jobs where id=$1")
        .bind(job)
        .fetch_one(&fx.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn park_actual_pending_start_withdraws_exactly_and_replays() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    set_max_running(&fx, fx.b, 2).await;

    let job = job_id(
        &fx.call(
            "job.run",
            json!({
                "machine": "machine-b",
                "workdir": "/tmp/w",
                "shell": "echo park",
                "title": "park-title",
                "timeout_minutes": 2,
                "lease": "build",
                "idempotency_key": "park-key",
                "wait_seconds": 0
            }),
        )
        .await
        .unwrap(),
    );
    assert_eq!(fx.state(job).await, "dispatched");
    let command = command_for_job(&fx, fx.b, job).await;
    assert_eq!(command.dispatch_attempt, 0);
    let (attempt_number, proven, delivery): (i32, i32, String) = sqlx::query_as(
        "select dispatch_attempt, proven_unsent_through, delivery_state
           from commands where id=$1",
    )
    .bind(command.id)
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    assert_eq!(
        (attempt_number, proven, delivery.as_str()),
        (0, 0, "pending")
    );
    let before = fx.job(job).await;
    let updated_before = job_updated_at(&fx, job).await;
    let events_before = job_changed_events(&fx, job).await;

    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    let begun = maintenance::begin(&fx.pool, &request, "upgrade park")
        .await
        .unwrap();
    assert_eq!(begun.pending_undelivered_starts, 1, "{begun:?}");
    assert_eq!(begun.unresolved_attempts, 1, "{begun:?}");
    let attempt = begun
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == job)
        .unwrap();
    assert_eq!(attempt.issue, AttemptKind::PendingUndeliveredStart);
    assert!(!attempt.resolved);
    let start = start_ref(attempt);

    let parked =
        maintenance::park_undelivered_start(&fx.pool, &request, &start, "proven never sent")
            .await
            .unwrap();
    assert_eq!(parked.pending_undelivered_starts, 0, "{parked:?}");
    assert_eq!(parked.unresolved_attempts, 0, "{parked:?}");
    let parked_attempt = parked
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == job)
        .unwrap();
    assert!(parked_attempt.resolved, "{parked_attempt:?}");
    assert_eq!(parked_attempt.current_job_state.as_deref(), Some("queued"));

    let after = fx.job(job).await;
    assert_eq!(after.state, "queued");
    assert_eq!(after.id, before.id);
    assert_eq!(after.owner_id, before.owner_id);
    assert_eq!(after.conversation_id, before.conversation_id);
    assert_eq!(after.domain, before.domain);
    assert_eq!(after.machine_id, before.machine_id);
    assert_eq!(after.remote, before.remote);
    assert_eq!(after.workdir, before.workdir);
    assert_eq!(after.shell, before.shell);
    assert_eq!(after.env, before.env);
    assert_eq!(after.title, before.title);
    assert_eq!(after.timeout_seconds, before.timeout_seconds);
    assert_eq!(after.lease, before.lease);
    assert_eq!(after.attempt, before.attempt);
    assert_eq!(after.delivery, before.delivery);
    assert_eq!(after.call_id, before.call_id);
    assert_eq!(after.idempotency_key, before.idempotency_key);
    assert_eq!(after.labels, before.labels);
    assert_eq!(after.expected_minutes, before.expected_minutes);
    assert_eq!(after.placement, before.placement);
    assert_eq!(after.source_repo, before.source_repo);
    assert_eq!(after.source_rev, before.source_rev);
    assert_eq!(after.source_domain, before.source_domain);
    assert_eq!(after.carrier_id, before.carrier_id);
    assert_eq!(after.admission_generation, before.admission_generation);
    assert_eq!(after.created_at, before.created_at);
    let updated_after = job_updated_at(&fx, job).await;
    assert_ne!(updated_after, updated_before, "park must emit a change");
    assert!(after.dispatched_at.is_none());
    assert!(after.last_fact_at.is_none());
    assert!(after.started_at.is_none());
    assert!(after.finished_at.is_none());
    assert!(after.cancel_requested_at.is_none());

    let (state, claimed, result_status, last_status, rank, stored, completed, stored_ms) = {
        let state: String = sqlx::query_scalar("select delivery_state from commands where id=$1")
            .bind(command.id)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
        let claimed: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("select dispatch_claimed_at from commands where id=$1")
                .bind(command.id)
                .fetch_one(&fx.pool)
                .await
                .unwrap();
        let result_status: Option<String> =
            sqlx::query_scalar("select result->>'status' from commands where id=$1")
                .bind(command.id)
                .fetch_one(&fx.pool)
                .await
                .unwrap();
        let last_status: Option<String> =
            sqlx::query_scalar("select last_status from commands where id=$1")
                .bind(command.id)
                .fetch_one(&fx.pool)
                .await
                .unwrap();
        let rank: i32 = sqlx::query_scalar("select last_status_rank from commands where id=$1")
            .bind(command.id)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
        let stored: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("select stored_at from commands where id=$1")
                .bind(command.id)
                .fetch_one(&fx.pool)
                .await
                .unwrap();
        let completed: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("select completed_at from commands where id=$1")
                .bind(command.id)
                .fetch_one(&fx.pool)
                .await
                .unwrap();
        let stored_ms: Option<i64> =
            sqlx::query_scalar("select machine_stored_at_ms from commands where id=$1")
                .bind(command.id)
                .fetch_one(&fx.pool)
                .await
                .unwrap();
        (
            state,
            claimed,
            result_status,
            last_status,
            rank,
            stored,
            completed,
            stored_ms,
        )
    };
    assert_eq!(state, "completed");
    assert!(claimed.is_none());
    assert_eq!(result_status.as_deref(), Some("withdrawn_before_delivery"));
    assert_eq!(last_status.as_deref(), Some("withdrawn_before_delivery"));
    assert_eq!(rank, 3);
    assert!(stored.is_none());
    assert!(completed.is_some());
    assert!(stored_ms.is_none());

    let evidence = withdrawal_rows(&fx).await;
    assert_eq!(evidence.len(), 1, "{evidence:?}");
    let row = &evidence[0];
    assert_eq!(row.0, command.id);
    assert_eq!(row.1, request.installation_id);
    assert_eq!(row.2, request.round);
    assert_eq!(row.3, request.operation_id);
    assert_eq!(row.4, request.coordinator_id);
    assert_eq!(row.5, request.coordinator_generation);
    assert_eq!(row.6, job);
    assert_eq!(row.7, 1);
    assert_eq!(row.8, fx.b);
    assert_eq!(row.9, 0);
    assert_eq!(row.10, "proven never sent");
    assert_eq!(job_changed_events(&fx, job).await, events_before + 1);

    let replay = maintenance::park_undelivered_start(&fx.pool, &request, &start, "ignored repeat")
        .await
        .unwrap();
    assert_eq!(replay.attempts, parked.attempts);
    assert_eq!(replay.unresolved_attempts, 0);
    assert_eq!(withdrawal_rows(&fx).await.len(), 1);
    assert_eq!(job_changed_events(&fx, job).await, events_before + 1);
    assert_eq!(job_updated_at(&fx, job).await, updated_after);
    let completed_again: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("select completed_at from commands where id=$1")
            .bind(command.id)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert_eq!(completed_again, completed);
}

#[tokio::test]
async fn park_preserves_remote_staged_job_state_until_normal_redispatch() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(false).await;
    set_max_running(&fx, fx.b, 3).await;

    let job = source_auto_job(&fx, "echo source-park").await;
    assert_eq!(fx.state(job).await, "waiting_runner");
    fx.switch(true).await;
    canterlot_hub::inplace_jobs::place::place_carrier(&fx.pool, &fx.registry, fx.a)
        .await
        .unwrap();
    assert_eq!(fx.state(job).await, "staging");
    let carrier = fx.a;
    let job_for_stage = job;
    fx.apply(move |conn| {
        Box::pin(async move {
            canterlot_hub::inplace_jobs::carrier::apply_source_staged(
                conn,
                carrier,
                &canterlot_proto::worker::v1::SourceStaged {
                    job_id: job_for_stage.to_string(),
                    attempt: 1,
                },
                Uuid::now_v7(),
            )
            .await
        })
    })
    .await;
    sweep::dispatch_machine(&fx.pool, fx.b).await.unwrap();
    assert_eq!(fx.state(job).await, "dispatched");
    let before = fx.job(job).await;
    assert!(before.remote);
    assert_eq!(before.machine_id, Some(fx.b));
    assert!(before.source_repo.is_some());
    assert!(before.carrier_id.is_some());
    assert!(before.admission_generation.is_some());
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 1);
    let start_command = command_for_job(&fx, fx.b, job).await;

    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx.pool, &request, "upgrade source park")
        .await
        .unwrap();
    let start = captured_start(&fx, job).await;
    let parked = maintenance::park_undelivered_start(&fx.pool, &request, &start, "staged unsent")
        .await
        .unwrap();
    assert_eq!(parked.unresolved_attempts, 0, "{parked:?}");
    let after = fx.job(job).await;
    assert_eq!(after.state, "queued");
    assert_eq!(after.machine_id, before.machine_id);
    assert_eq!(after.remote, before.remote);
    assert_eq!(after.workdir, before.workdir);
    assert_eq!(after.carrier_id, before.carrier_id);
    assert_eq!(after.admission_generation, before.admission_generation);
    assert_eq!(after.source_repo, before.source_repo);
    assert_eq!(after.source_rev, before.source_rev);
    assert_eq!(after.source_domain, before.source_domain);
    assert_eq!(after.outputs, before.outputs);
    assert_eq!(after.cleaned_at, before.cleaned_at);
    assert_eq!(after.attempt, before.attempt);
    assert_eq!(after.created_at, before.created_at);
    assert_eq!(fx.commands(fx.b, "stage_source").await, 0);
    assert_eq!(fx.commands(fx.a, "stage_source").await, 1);

    maintenance::abort_pre_handoff(&fx.pool, &request, "cancel")
        .await
        .unwrap();
    sweep::dispatch_machine(&fx.pool, fx.b).await.unwrap();
    sweep::dispatch_machine(&fx.pool, fx.b).await.unwrap();
    assert_eq!(fx.state(job).await, "dispatched");
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 2);
    assert_eq!(fx.commands(fx.a, "stage_source").await, 1);
    let redispatched = command_for_job(&fx, fx.b, job).await;
    assert_ne!(redispatched.id, start_command.id);
    assert_eq!(fx.job(job).await.workdir, before.workdir);
    assert_eq!(fx.job(job).await.source_repo, before.source_repo);
}

#[tokio::test]
async fn stale_outbox_claim_after_abort_is_rejected_and_next_round_captures_once() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    set_max_running(&fx, fx.b, 2).await;

    let job = job_id(&submit_remote(&fx, "echo stale claim", "none").await);
    assert_eq!(fx.state(job).await, "dispatched");
    let stale = command_for_job(&fx, fx.b, job).await;
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx.pool, &request, "upgrade stale")
        .await
        .unwrap();
    let start = captured_start(&fx, job).await;
    maintenance::park_undelivered_start(&fx.pool, &request, &start, "never sent")
        .await
        .unwrap();
    maintenance::abort_pre_handoff(&fx.pool, &request, "cancel")
        .await
        .unwrap();

    assert!(
        outbox::claim_for_send(&fx.pool, &stale)
            .await
            .unwrap()
            .is_none(),
        "withdrawn start must never be claimable by a stale outbox row"
    );
    assert_eq!(fx.state(job).await, "queued");
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 1);

    sweep::dispatch_machine(&fx.pool, fx.b).await.unwrap();
    sweep::dispatch_machine(&fx.pool, fx.b).await.unwrap();
    assert_eq!(fx.state(job).await, "dispatched");
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 2);
    let fresh = command_for_job(&fx, fx.b, job).await;
    assert_ne!(fresh.id, stale.id);
    assert_eq!(fresh.dispatch_attempt, 0);

    let next = MaintenanceOwner {
        operation_id: Uuid::now_v7(),
        round: 2,
        coordinator_id: Uuid::now_v7(),
        coordinator_generation: Uuid::now_v7(),
        ..request.clone()
    };
    let recaptured = maintenance::begin(&fx.pool, &next, "round two")
        .await
        .unwrap();
    assert_eq!(recaptured.attempts.len(), 1, "{recaptured:?}");
    let attempt = &recaptured.attempts[0];
    assert_eq!(attempt.job_id, job);
    assert_eq!(attempt.issue, AttemptKind::PendingUndeliveredStart);
    assert_eq!(attempt.command_id, Some(fresh.id));
    assert_eq!(attempt.command_dispatch_attempt, Some(0));
    assert!(!attempt.resolved);
    assert_eq!(recaptured.pending_undelivered_starts, 1);
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 2);
    assert!(
        outbox::claim_for_send(&fx.pool, &stale)
            .await
            .unwrap()
            .is_none()
    );
    sweep::dispatch_machine(&fx.pool, fx.b).await.unwrap();
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 2);
}

#[tokio::test]
async fn park_rejects_wrong_owner_round_scope_and_invalid_request() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    let job = job_id(&submit_remote(&fx, "echo wrong owner", "none").await);
    assert_eq!(fx.state(job).await, "dispatched");
    let command = command_for_job(&fx, fx.b, job).await;
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx.pool, &request, "upgrade wrong owner")
        .await
        .unwrap();
    let start = captured_start(&fx, job).await;

    let nil_job = maintenance::MaintenanceStart {
        job_id: Uuid::nil(),
        ..start.clone()
    };
    assert!(matches!(
        maintenance::park_undelivered_start(&fx.pool, &request, &nil_job, "x").await,
        Err(MaintenanceError::InvalidRequest)
    ));
    let zero_attempt = maintenance::MaintenanceStart {
        attempt: 0,
        ..start.clone()
    };
    assert!(matches!(
        maintenance::park_undelivered_start(&fx.pool, &request, &zero_attempt, "x").await,
        Err(MaintenanceError::InvalidRequest)
    ));
    let negative_dispatch = maintenance::MaintenanceStart {
        dispatch_attempt: -1,
        ..start.clone()
    };
    assert!(matches!(
        maintenance::park_undelivered_start(&fx.pool, &request, &negative_dispatch, "x").await,
        Err(MaintenanceError::InvalidRequest)
    ));
    let nil_command = maintenance::MaintenanceStart {
        command_id: Uuid::nil(),
        ..start.clone()
    };
    assert!(matches!(
        maintenance::park_undelivered_start(&fx.pool, &request, &nil_command, "x").await,
        Err(MaintenanceError::InvalidRequest)
    ));

    let wrong_installation = MaintenanceOwner {
        installation_id: Uuid::now_v7(),
        ..request.clone()
    };
    assert!(matches!(
        maintenance::park_undelivered_start(&fx.pool, &wrong_installation, &start, "x").await,
        Err(MaintenanceError::InstallationMismatch)
    ));
    let wrong_operation = MaintenanceOwner {
        operation_id: Uuid::now_v7(),
        ..request.clone()
    };
    assert!(matches!(
        maintenance::park_undelivered_start(&fx.pool, &wrong_operation, &start, "x").await,
        Err(MaintenanceError::NotOwner)
    ));
    let wrong_coordinator = MaintenanceOwner {
        coordinator_id: Uuid::now_v7(),
        ..request.clone()
    };
    assert!(matches!(
        maintenance::park_undelivered_start(&fx.pool, &wrong_coordinator, &start, "x").await,
        Err(MaintenanceError::CoordinatorConflict)
    ));
    let wrong_generation = MaintenanceOwner {
        coordinator_generation: Uuid::now_v7(),
        ..request.clone()
    };
    assert!(matches!(
        maintenance::park_undelivered_start(&fx.pool, &wrong_generation, &start, "x").await,
        Err(MaintenanceError::CoordinatorConflict)
    ));
    let wrong_carrier = MaintenanceOwner {
        carrier_id: fx.b,
        ..request.clone()
    };
    assert!(matches!(
        maintenance::park_undelivered_start(&fx.pool, &wrong_carrier, &start, "x").await,
        Err(MaintenanceError::ScopeMismatch)
    ));
    let wrong_round = MaintenanceOwner {
        round: 2,
        ..request.clone()
    };
    assert!(matches!(
        maintenance::park_undelivered_start(&fx.pool, &wrong_round, &start, "x").await,
        Err(MaintenanceError::NotFound)
    ));
    let wrong_machine = maintenance::MaintenanceStart {
        machine_id: fx.a,
        ..start.clone()
    };
    assert!(matches!(
        maintenance::park_undelivered_start(&fx.pool, &request, &wrong_machine, "x").await,
        Err(MaintenanceError::NotWithdrawable)
    ));
    let wrong_command = maintenance::MaintenanceStart {
        command_id: Uuid::now_v7(),
        ..start.clone()
    };
    assert!(matches!(
        maintenance::park_undelivered_start(&fx.pool, &request, &wrong_command, "x").await,
        Err(MaintenanceError::NotWithdrawable)
    ));
    let wrong_dispatch = maintenance::MaintenanceStart {
        dispatch_attempt: start.dispatch_attempt + 1,
        ..start.clone()
    };
    assert!(matches!(
        maintenance::park_undelivered_start(&fx.pool, &request, &wrong_dispatch, "x").await,
        Err(MaintenanceError::NotWithdrawable)
    ));

    assert_eq!(fx.state(job).await, "dispatched");
    let still_pending: String =
        sqlx::query_scalar("select delivery_state from commands where id=$1")
            .bind(command.id)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert_eq!(still_pending, "pending");
    assert!(withdrawal_rows(&fx).await.is_empty());
    let inspected = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(inspected.unresolved_attempts, 1);
    assert_eq!(inspected.pending_undelivered_starts, 1);

    let parked = maintenance::park_undelivered_start(&fx.pool, &request, &start, "exact")
        .await
        .unwrap();
    assert_eq!(parked.unresolved_attempts, 0, "{parked:?}");
    assert_eq!(fx.state(job).await, "queued");
}

#[tokio::test]
async fn park_rejects_changed_restore_membership_or_handoff_state() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    let job = job_id(&submit_remote(&fx, "echo changed scope", "none").await);
    let command = command_for_job(&fx, fx.b, job).await;
    let (installation_id, restore_generation): (Uuid, Uuid) = installation(&fx).await;
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx.pool, &request, "upgrade scope")
        .await
        .unwrap();
    let start = captured_start(&fx, job).await;

    let changed_restore = Uuid::now_v7();
    sqlx::query("update installation set restore_generation=$1 where singleton")
        .bind(changed_restore)
        .execute(&fx.pool)
        .await
        .unwrap();
    assert!(matches!(
        maintenance::park_undelivered_start(&fx.pool, &request, &start, "x").await,
        Err(MaintenanceError::GenerationChanged)
    ));
    sqlx::query("update installation set restore_generation=$1 where singleton")
        .bind(restore_generation)
        .execute(&fx.pool)
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, Uuid>("select installation_id from installation where singleton")
            .fetch_one(&fx.pool)
            .await
            .unwrap(),
        installation_id
    );
    assert_eq!(fx.state(job).await, "dispatched");
    assert!(withdrawal_rows(&fx).await.is_empty());

    let admission_generation: i64 =
        sqlx::query_scalar("select remote_admission_generation from machines where id=$1")
            .bind(fx.b)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    sqlx::query("update machines set remote_admission_generation=$2 where id=$1")
        .bind(fx.b)
        .bind(admission_generation + 1)
        .execute(&fx.pool)
        .await
        .unwrap();
    assert!(matches!(
        maintenance::park_undelivered_start(&fx.pool, &request, &start, "x").await,
        Err(MaintenanceError::MembershipChanged)
    ));
    sqlx::query("update machines set remote_admission_generation=$2 where id=$1")
        .bind(fx.b)
        .bind(admission_generation)
        .execute(&fx.pool)
        .await
        .unwrap();

    let added = add_worker(&fx, "late-park-runner").await;
    sqlx::query(
        "update machines set role='runner', parent_machine_id=$2, root_dir='/tmp' where id=$1",
    )
    .bind(added)
    .bind(fx.a)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into machine_credentials(machine_id, token_sha256)
         values($1, $2) on conflict do nothing",
    )
    .bind(added)
    .bind(Uuid::now_v7().as_bytes().to_vec())
    .execute(&fx.pool)
    .await
    .unwrap();
    assert!(matches!(
        maintenance::park_undelivered_start(&fx.pool, &request, &start, "x").await,
        Err(MaintenanceError::MembershipChanged)
    ));
    assert_eq!(fx.state(job).await, "dispatched");
    assert_eq!(
        sqlx::query_scalar::<_, String>("select delivery_state from commands where id=$1")
            .bind(command.id)
            .fetch_one(&fx.pool)
            .await
            .unwrap(),
        "pending"
    );

    let pool2 = canterlot_hub::testkit::db().await;
    let fx2 = Fx::new(pool2).await;
    bind_runner(&fx2).await;
    fx2.switch(true).await;
    let job2 = job_id(&submit_remote(&fx2, "echo unknown handoff", "none").await);
    let request2 = owner(&fx2, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx2.pool, &request2, "upgrade handoff")
        .await
        .unwrap();
    let start2 = captured_start(&fx2, job2).await;
    maintenance::mark_handoff_unknown(&fx2.pool, &request2)
        .await
        .unwrap();
    assert!(matches!(
        maintenance::park_undelivered_start(&fx2.pool, &request2, &start2, "x").await,
        Err(MaintenanceError::HandoffUnknown)
    ));
    assert_eq!(fx2.state(job2).await, "dispatched");
    assert!(withdrawal_rows(&fx2).await.is_empty());
}

async fn submit_mutation_job(fx: &Fx, n: usize) -> Uuid {
    job_id(
        &fx.call(
            "job.run",
            json!({
                "machine": "machine-b",
                "workdir": "/tmp/w",
                "shell": format!("echo mutation-{n}"),
                "wait_seconds": 0
            }),
        )
        .await
        .unwrap(),
    )
}

#[tokio::test]
async fn park_rejects_missing_replaced_duplicate_claimed_cancelled_or_contradictory() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    set_max_running(&fx, fx.b, 20).await;

    let mut jobs = Vec::new();
    for n in 0..11 {
        let job = submit_mutation_job(&fx, n).await;
        assert_eq!(fx.state(job).await, "dispatched", "job {n}");
        jobs.push(job);
    }
    let proof_command = command_for_job(&fx, fx.b, jobs[8]).await;
    sqlx::query("update commands set dispatch_attempt=1, proven_unsent_through=1 where id=$1")
        .bind(proof_command.id)
        .execute(&fx.pool)
        .await
        .unwrap();
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    let begun = maintenance::begin(&fx.pool, &request, "upgrade mutations")
        .await
        .unwrap();
    assert_eq!(begun.pending_undelivered_starts, 11, "{begun:?}");
    assert_eq!(begun.unresolved_attempts, 11, "{begun:?}");
    let mut starts = Vec::new();
    for job in &jobs {
        let attempt = begun
            .attempts
            .iter()
            .find(|attempt| attempt.job_id == *job)
            .unwrap();
        assert_eq!(attempt.issue, AttemptKind::PendingUndeliveredStart);
        starts.push(start_ref(attempt));
    }

    sqlx::query("update commands set dispatch_claimed_at=clock_timestamp() where id=$1")
        .bind(starts[0].command_id)
        .execute(&fx.pool)
        .await
        .unwrap();
    sqlx::query(
        "update jobs set cancel_requested_at=clock_timestamp(), cancel_reason='user' where id=$1",
    )
    .bind(jobs[1])
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into commands(id,machine_id,kind,payload,delivery_state)
         values($1,$2,'cancel_inplace_job',$3,'pending')",
    )
    .bind(Uuid::now_v7())
    .bind(fx.b)
    .bind(json!({"job_id": jobs[2].to_string(), "attempt": 1}))
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into commands(id,machine_id,kind,payload,delivery_state)
         select $1, machine_id, kind, payload, delivery_state
           from commands where id=$2",
    )
    .bind(Uuid::now_v7())
    .bind(starts[3].command_id)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into commands(id,machine_id,kind,payload,delivery_state)
         values($1,$2,'start_inplace_job',$3,'pending')",
    )
    .bind(Uuid::now_v7())
    .bind(fx.b)
    .bind(json!({"job_id": jobs[4].to_string(), "attempt": "bad"}))
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "update commands set payload = payload || jsonb_build_object('job_id', $2::text)
          where id=$1",
    )
    .bind(starts[5].command_id)
    .bind(Uuid::now_v7().to_string())
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query("delete from commands where id=$1")
        .bind(starts[6].command_id)
        .execute(&fx.pool)
        .await
        .unwrap();
    sqlx::query(
        "update commands set delivery_state='stored_on_machine',
                stored_at=clock_timestamp(), dispatch_claimed_at=clock_timestamp()
          where id=$1",
    )
    .bind(starts[7].command_id)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query("update commands set proven_unsent_through=0 where id=$1")
        .bind(starts[8].command_id)
        .execute(&fx.pool)
        .await
        .unwrap();
    sqlx::query("update commands set machine_id=$2 where id=$1")
        .bind(starts[9].command_id)
        .bind(fx.a)
        .execute(&fx.pool)
        .await
        .unwrap();
    sqlx::query(
        "update commands set payload = jsonb_set(payload, '{shell}', to_jsonb('other'::text))
          where id=$1",
    )
    .bind(starts[10].command_id)
    .execute(&fx.pool)
    .await
    .unwrap();

    for (index, start) in starts.iter().enumerate() {
        let result =
            maintenance::park_undelivered_start(&fx.pool, &request, start, "invalid").await;
        assert!(
            matches!(result, Err(MaintenanceError::NotWithdrawable)),
            "case {index}: {result:?}"
        );
    }
    assert!(withdrawal_rows(&fx).await.is_empty());
    let inspected = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(inspected.pending_undelivered_starts, 11, "{inspected:?}");
    assert_eq!(inspected.unresolved_attempts, 11, "{inspected:?}");
    assert_eq!(fx.state(jobs[0]).await, "dispatched");
    assert_eq!(fx.state(jobs[1]).await, "dispatched");
}

#[tokio::test]
async fn park_rejects_state_only_proof_and_requires_exact_withdrawal_evidence() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    let job = job_id(&submit_remote(&fx, "echo state only", "none").await);
    let command = command_for_job(&fx, fx.b, job).await;
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx.pool, &request, "upgrade state only")
        .await
        .unwrap();
    let start = captured_start(&fx, job).await;

    sqlx::query("update jobs set state='queued' where id=$1")
        .bind(job)
        .execute(&fx.pool)
        .await
        .unwrap();
    let queued_only = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(queued_only.unresolved_attempts, 1, "{queued_only:?}");
    assert_eq!(queued_only.pending_undelivered_starts, 1);
    assert!(
        !queued_only
            .attempts
            .iter()
            .find(|attempt| attempt.job_id == job)
            .unwrap()
            .resolved
    );
    assert!(matches!(
        maintenance::park_undelivered_start(&fx.pool, &request, &start, "x").await,
        Err(MaintenanceError::NotWithdrawable)
    ));
    assert!(withdrawal_rows(&fx).await.is_empty());

    sqlx::query("update jobs set state='dispatched' where id=$1")
        .bind(job)
        .execute(&fx.pool)
        .await
        .unwrap();
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=clock_timestamp(),
                last_status='withdrawn_before_delivery', last_status_rank=3,
                result='{\"status\":\"withdrawn_before_delivery\"}'::jsonb
          where id=$1",
    )
    .bind(command.id)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "update jobs set state='queued', dispatched_at=null, last_fact_at=null where id=$1",
    )
    .bind(job)
    .execute(&fx.pool)
    .await
    .unwrap();
    let manual = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(manual.unresolved_attempts, 1, "{manual:?}");
    assert_eq!(manual.pending_undelivered_starts, 1);
    assert!(withdrawal_rows(&fx).await.is_empty());

    let pool2 = canterlot_hub::testkit::db().await;
    let fx2 = Fx::new(pool2).await;
    bind_runner(&fx2).await;
    fx2.switch(true).await;
    let job2 = job_id(&submit_remote(&fx2, "echo tamper evidence", "none").await);
    let command2 = command_for_job(&fx2, fx2.b, job2).await;
    let request2 = owner(&fx2, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx2.pool, &request2, "upgrade tamper")
        .await
        .unwrap();
    let start2 = captured_start(&fx2, job2).await;
    maintenance::park_undelivered_start(&fx2.pool, &request2, &start2, "proven")
        .await
        .unwrap();
    assert_eq!(
        maintenance::inspect(&fx2.pool)
            .await
            .unwrap()
            .unwrap()
            .unresolved_attempts,
        0
    );

    sqlx::query(
        "update maintenance_fence_withdrawals
            set coordinator_generation=$2 where command_id=$1",
    )
    .bind(command2.id)
    .bind(Uuid::now_v7())
    .execute(&fx2.pool)
    .await
    .unwrap();
    let tampered = maintenance::inspect(&fx2.pool).await.unwrap().unwrap();
    assert_eq!(tampered.unresolved_attempts, 1, "{tampered:?}");
    assert_eq!(tampered.pending_undelivered_starts, 1);
    assert!(matches!(
        maintenance::park_undelivered_start(&fx2.pool, &request2, &start2, "repeat").await,
        Err(MaintenanceError::WithdrawalConflict)
    ));

    sqlx::query("delete from maintenance_fence_withdrawals where command_id=$1")
        .bind(command2.id)
        .execute(&fx2.pool)
        .await
        .unwrap();
    let missing = maintenance::inspect(&fx2.pool).await.unwrap().unwrap();
    assert_eq!(missing.unresolved_attempts, 1, "{missing:?}");
    assert_eq!(missing.pending_undelivered_starts, 1);
    assert_eq!(fx2.state(job2).await, "queued");
    assert!(matches!(
        maintenance::park_undelivered_start(&fx2.pool, &request2, &start2, "repeat").await,
        Err(MaintenanceError::NotWithdrawable)
    ));
}

#[tokio::test]
async fn park_rolls_back_command_job_and_evidence_when_event_commit_fails() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    let job = job_id(&submit_remote(&fx, "echo rollback park", "none").await);
    let command = command_for_job(&fx, fx.b, job).await;
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx.pool, &request, "upgrade rollback")
        .await
        .unwrap();
    let start = captured_start(&fx, job).await;
    let events_before = job_changed_events(&fx, job).await;

    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "create function fail_park_event() returns trigger language plpgsql as $$
         begin
           if new.kind = 'job_changed'
              and new.payload->'job'->>'id' = '{}' then
             raise exception 'park_event_failed';
           end if;
           return new;
         end $$;
         create trigger fail_park_event before insert on events
           for each row execute function fail_park_event();",
        job
    )))
    .execute(&fx.pool)
    .await
    .unwrap();

    let failed = maintenance::park_undelivered_start(&fx.pool, &request, &start, "rollback").await;
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(fx.state(job).await, "dispatched");
    let delivery: String = sqlx::query_scalar("select delivery_state from commands where id=$1")
        .bind(command.id)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    assert_eq!(delivery, "pending");
    let completed: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("select completed_at from commands where id=$1")
            .bind(command.id)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert!(completed.is_none());
    let result: Option<String> =
        sqlx::query_scalar("select result->>'status' from commands where id=$1")
            .bind(command.id)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert!(result.is_none());
    assert!(withdrawal_rows(&fx).await.is_empty());
    assert_eq!(job_changed_events(&fx, job).await, events_before);
    let still = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(still.unresolved_attempts, 1);
    assert_eq!(still.pending_undelivered_starts, 1);

    sqlx::raw_sql(
        "drop trigger fail_park_event on events;
         drop function fail_park_event();",
    )
    .execute(&fx.pool)
    .await
    .unwrap();
    let parked = maintenance::park_undelivered_start(&fx.pool, &request, &start, "retry")
        .await
        .unwrap();
    assert_eq!(parked.unresolved_attempts, 0, "{parked:?}");
    assert_eq!(fx.state(job).await, "queued");
    assert_eq!(withdrawal_rows(&fx).await.len(), 1);
    assert_eq!(job_changed_events(&fx, job).await, events_before + 1);
}

#[tokio::test]
async fn park_waits_for_concurrent_claim_and_fails_closed_when_claim_wins() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    let job = job_id(&submit_remote(&fx, "echo claim race", "none").await);
    let command = command_for_job(&fx, fx.b, job).await;
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx.pool, &request, "upgrade claim race")
        .await
        .unwrap();
    let start = captured_start(&fx, job).await;

    let mut blocker = fx.pool.begin().await.unwrap();
    sqlx::query("select id from commands where id=$1 for update")
        .bind(command.id)
        .execute(&mut *blocker)
        .await
        .unwrap();
    let holder_pid = blocker_pid(&mut blocker).await;

    let park_pool = fx.pool.clone();
    let park_owner = request.clone();
    let park_start = start.clone();
    let park = tokio::spawn(async move {
        maintenance::park_undelivered_start(&park_pool, &park_owner, &park_start, "race").await
    });
    let park_pid = backend_blocked_by(&fx, holder_pid).await;
    assert_ne!(park_pid, holder_pid);
    sqlx::query("update commands set dispatch_claimed_at=clock_timestamp() where id=$1")
        .bind(command.id)
        .execute(&mut *blocker)
        .await
        .unwrap();
    blocker.commit().await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), park)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(result, Err(MaintenanceError::NotWithdrawable)),
        "{result:?}"
    );
    assert_eq!(fx.state(job).await, "dispatched");
    assert!(
        sqlx::query_scalar::<_, Option<chrono::DateTime<chrono::Utc>>>(
            "select dispatch_claimed_at from commands where id=$1",
        )
        .bind(command.id)
        .fetch_one(&fx.pool)
        .await
        .unwrap()
        .is_some()
    );
    assert!(withdrawal_rows(&fx).await.is_empty());
    let inspected = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(inspected.unresolved_attempts, 1);
    assert_eq!(inspected.pending_undelivered_starts, 1);
    assert_eq!(
        inspected
            .attempts
            .iter()
            .find(|attempt| attempt.job_id == job)
            .unwrap()
            .issue,
        AttemptKind::PendingUndeliveredStart
    );
}

#[derive(Debug)]
enum ParkRace {
    Blocked(i32),
    Returned(Box<Result<maintenance::MaintenanceView, MaintenanceError>>),
}

async fn blocked_pid_by(fx: &Fx, blocker: i32) -> i32 {
    loop {
        let pid: Option<i32> = sqlx::query_scalar(
            "select a.pid
               from pg_stat_activity a
              where a.datname = current_database()
                and $1 = any(pg_blocking_pids(a.pid))
              order by a.pid
              limit 1",
        )
        .bind(blocker)
        .fetch_optional(&fx.pool)
        .await
        .unwrap();
        if let Some(pid) = pid {
            return pid;
        }
        tokio::task::yield_now().await;
    }
}

async fn wait_park_race(
    fx: &Fx,
    blocker: i32,
    park: &mut tokio::task::JoinHandle<Result<maintenance::MaintenanceView, MaintenanceError>>,
) -> ParkRace {
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            pid = blocked_pid_by(fx, blocker) => ParkRace::Blocked(pid),
            result = &mut *park => ParkRace::Returned(Box::new(result.unwrap())),
        }
    })
    .await
    .expect("park race wait")
}

async fn assert_queued_proof_contradiction_blocks(
    fx: &Fx,
    owner: &MaintenanceOwner,
    start: &maintenance::MaintenanceStart,
    job: Uuid,
) {
    let inspected = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(inspected.unresolved_attempts, 1, "{inspected:?}");
    assert_eq!(inspected.pending_undelivered_starts, 1, "{inspected:?}");
    let attempt = inspected
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == job)
        .unwrap();
    assert!(!attempt.resolved, "{attempt:?}");
    let quiet = canterlot_hub::maintenance_quiet::check_worker_quiet(&fx.pool, &fx.registry, owner)
        .await
        .unwrap();
    assert!(!quiet.ready);
    assert!(quiet.token.is_none());
    assert!(
        quiet.blockers.iter().any(|blocker| matches!(
            blocker,
            canterlot_hub::maintenance_quiet::QuietBlocker::UnresolvedAttempts { .. }
        )),
        "{:?}",
        quiet.blockers
    );
    let replay = maintenance::park_undelivered_start(&fx.pool, owner, start, "replay").await;
    assert!(replay.is_err(), "{replay:?}");
}

async fn assert_parked_proof_restored(
    fx: &Fx,
    owner: &MaintenanceOwner,
    start: &maintenance::MaintenanceStart,
) {
    let inspected = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(inspected.unresolved_attempts, 0, "{inspected:?}");
    assert_eq!(inspected.pending_undelivered_starts, 0, "{inspected:?}");
    assert!(inspected.attempts.iter().all(|attempt| attempt.resolved));
    let replay = maintenance::park_undelivered_start(&fx.pool, owner, start, "replay")
        .await
        .unwrap();
    assert_eq!(replay.unresolved_attempts, 0, "{replay:?}");
}

#[tokio::test]
async fn parked_proof_recheck_rejects_contradictions_and_replays_fail_closed() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    let shell = "echo proof recheck";
    let job = job_id(&submit_remote(&fx, shell, "none").await);
    let command = command_for_job(&fx, fx.b, job).await;
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx.pool, &request, "upgrade proof recheck")
        .await
        .unwrap();
    let start = captured_start(&fx, job).await;
    maintenance::park_undelivered_start(&fx.pool, &request, &start, "proven")
        .await
        .unwrap();
    assert_parked_proof_restored(&fx, &request, &start).await;

    sqlx::query("update jobs set machine_id=$2 where id=$1")
        .bind(job)
        .bind(fx.a)
        .execute(&fx.pool)
        .await
        .unwrap();
    assert_queued_proof_contradiction_blocks(&fx, &request, &start, job).await;
    sqlx::query("update jobs set machine_id=$2 where id=$1")
        .bind(job)
        .bind(fx.b)
        .execute(&fx.pool)
        .await
        .unwrap();
    assert_parked_proof_restored(&fx, &request, &start).await;

    sqlx::query("update jobs set started_at=clock_timestamp() where id=$1")
        .bind(job)
        .execute(&fx.pool)
        .await
        .unwrap();
    assert_queued_proof_contradiction_blocks(&fx, &request, &start, job).await;
    sqlx::query("update jobs set started_at=null where id=$1")
        .bind(job)
        .execute(&fx.pool)
        .await
        .unwrap();
    assert_parked_proof_restored(&fx, &request, &start).await;

    sqlx::query("update commands set payload = jsonb_set(payload, '{shell}', to_jsonb('other'::text)) where id=$1")
        .bind(command.id)
        .execute(&fx.pool)
        .await
        .unwrap();
    assert_queued_proof_contradiction_blocks(&fx, &request, &start, job).await;
    sqlx::query("update commands set payload = jsonb_set(payload, '{shell}', to_jsonb($2::text)) where id=$1")
        .bind(command.id)
        .bind(shell)
        .execute(&fx.pool)
        .await
        .unwrap();
    assert_parked_proof_restored(&fx, &request, &start).await;

    sqlx::query("update commands set payload = jsonb_set(payload, '{lease}', to_jsonb('gate'::text)) where id=$1")
        .bind(command.id)
        .execute(&fx.pool)
        .await
        .unwrap();
    assert_queued_proof_contradiction_blocks(&fx, &request, &start, job).await;
    sqlx::query("update commands set payload = jsonb_set(payload, '{lease}', to_jsonb('none'::text)) where id=$1")
        .bind(command.id)
        .execute(&fx.pool)
        .await
        .unwrap();
    assert_parked_proof_restored(&fx, &request, &start).await;

    sqlx::query(
        "update maintenance_fence_attempts set carrier_id=$2
          where installation_id=$1 and round=$3 and job_id=$4 and attempt=1",
    )
    .bind(request.installation_id)
    .bind(fx.a)
    .bind(request.round)
    .bind(job)
    .execute(&fx.pool)
    .await
    .unwrap();
    assert_queued_proof_contradiction_blocks(&fx, &request, &start, job).await;
    sqlx::query(
        "update maintenance_fence_attempts set carrier_id=null
          where installation_id=$1 and round=$2 and job_id=$3 and attempt=1",
    )
    .bind(request.installation_id)
    .bind(request.round)
    .bind(job)
    .execute(&fx.pool)
    .await
    .unwrap();
    assert_parked_proof_restored(&fx, &request, &start).await;

    let cancel_id = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,kind,payload,delivery_state)
         values($1,$2,'cancel_inplace_job',$3,'pending')",
    )
    .bind(cancel_id)
    .bind(fx.b)
    .bind(json!({"job_id": job.to_string(), "attempt": 1}))
    .execute(&fx.pool)
    .await
    .unwrap();
    assert_queued_proof_contradiction_blocks(&fx, &request, &start, job).await;
    sqlx::query("delete from commands where id=$1")
        .bind(cancel_id)
        .execute(&fx.pool)
        .await
        .unwrap();
    assert_parked_proof_restored(&fx, &request, &start).await;
}

#[tokio::test]
async fn terminal_cancellation_after_park_resolves_through_safe_terminal_path() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    let job = job_id(&submit_remote(&fx, "echo terminal cancel", "none").await);
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx.pool, &request, "upgrade terminal cancel")
        .await
        .unwrap();
    let start = captured_start(&fx, job).await;
    maintenance::park_undelivered_start(&fx.pool, &request, &start, "proven")
        .await
        .unwrap();
    let canceled = fx.call("job.cancel", json!({"job_id": job})).await.unwrap();
    assert_eq!(canceled["state"], "canceled");
    let inspected = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(inspected.unresolved_attempts, 0, "{inspected:?}");
    assert_eq!(inspected.pending_undelivered_starts, 0, "{inspected:?}");
    let attempt = inspected
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == job)
        .unwrap();
    assert!(attempt.resolved, "{attempt:?}");
    assert_eq!(attempt.current_job_state.as_deref(), Some("canceled"));
}

#[tokio::test]
async fn retired_command_marker_or_evidence_tamper_blocks_next_round_park_and_readiness() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    set_max_running(&fx, fx.b, 2).await;
    let job = job_id(&submit_remote(&fx, "echo retired tamper", "none").await);
    let old = command_for_job(&fx, fx.b, job).await;
    let first = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx.pool, &first, "upgrade retired")
        .await
        .unwrap();
    let start1 = captured_start(&fx, job).await;
    maintenance::park_undelivered_start(&fx.pool, &first, &start1, "proven")
        .await
        .unwrap();
    maintenance::abort_pre_handoff(&fx.pool, &first, "cancel")
        .await
        .unwrap();
    sweep::dispatch_machine(&fx.pool, fx.b).await.unwrap();
    let new = command_for_job(&fx, fx.b, job).await;
    assert_ne!(new.id, old.id);
    let second = MaintenanceOwner {
        operation_id: Uuid::now_v7(),
        round: 2,
        coordinator_id: Uuid::now_v7(),
        coordinator_generation: Uuid::now_v7(),
        ..first.clone()
    };
    let recaptured = maintenance::begin(&fx.pool, &second, "round two retired")
        .await
        .unwrap();
    assert_eq!(recaptured.attempts.len(), 1, "{recaptured:?}");
    let start2 = start_ref(&recaptured.attempts[0]);
    assert_eq!(start2.command_id, new.id);

    sqlx::query("update commands set last_status='tampered' where id=$1")
        .bind(old.id)
        .execute(&fx.pool)
        .await
        .unwrap();
    let rejected =
        maintenance::park_undelivered_start(&fx.pool, &second, &start2, "tampered marker").await;
    assert!(
        matches!(rejected, Err(MaintenanceError::NotWithdrawable)),
        "{rejected:?}"
    );
    let inspected = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(inspected.unresolved_attempts, 1, "{inspected:?}");
    assert_eq!(inspected.pending_undelivered_starts, 1, "{inspected:?}");
    let quiet =
        canterlot_hub::maintenance_quiet::check_worker_quiet(&fx.pool, &fx.registry, &second)
            .await
            .unwrap();
    assert!(!quiet.ready);
    assert!(quiet.token.is_none());
    assert!(
        quiet.blockers.iter().any(|blocker| matches!(
            blocker,
            canterlot_hub::maintenance_quiet::QuietBlocker::UnresolvedAttempts { .. }
        )),
        "{:?}",
        quiet.blockers
    );
    sqlx::query("update commands set last_status='withdrawn_before_delivery' where id=$1")
        .bind(old.id)
        .execute(&fx.pool)
        .await
        .unwrap();

    sqlx::query("update maintenance_fence_withdrawals set machine_id=$2 where command_id=$1")
        .bind(old.id)
        .bind(fx.a)
        .execute(&fx.pool)
        .await
        .unwrap();
    let rejected =
        maintenance::park_undelivered_start(&fx.pool, &second, &start2, "tampered evidence").await;
    assert!(
        matches!(rejected, Err(MaintenanceError::NotWithdrawable)),
        "{rejected:?}"
    );
    let inspected = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(inspected.unresolved_attempts, 1, "{inspected:?}");
    sqlx::query("update maintenance_fence_withdrawals set machine_id=$2 where command_id=$1")
        .bind(old.id)
        .bind(fx.b)
        .execute(&fx.pool)
        .await
        .unwrap();

    let parked = maintenance::park_undelivered_start(&fx.pool, &second, &start2, "restored")
        .await
        .unwrap();
    assert_eq!(parked.unresolved_attempts, 0, "{parked:?}");
    assert_eq!(parked.pending_undelivered_starts, 0, "{parked:?}");
}

#[tokio::test]
async fn retired_command_restored_pending_or_malformed_duplicate_fails_closed() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    set_max_running(&fx, fx.b, 3).await;
    let job = job_id(&submit_remote(&fx, "echo retired pending", "none").await);
    let old = command_for_job(&fx, fx.b, job).await;
    let first = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx.pool, &first, "upgrade retired pending")
        .await
        .unwrap();
    let start1 = captured_start(&fx, job).await;
    maintenance::park_undelivered_start(&fx.pool, &first, &start1, "proven")
        .await
        .unwrap();
    let old_completed: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("select completed_at from commands where id=$1")
            .bind(old.id)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert!(old_completed.is_some());
    maintenance::abort_pre_handoff(&fx.pool, &first, "cancel")
        .await
        .unwrap();
    sweep::dispatch_machine(&fx.pool, fx.b).await.unwrap();
    let new = command_for_job(&fx, fx.b, job).await;
    assert_ne!(new.id, old.id);
    let second = MaintenanceOwner {
        operation_id: Uuid::now_v7(),
        round: 2,
        coordinator_id: Uuid::now_v7(),
        coordinator_generation: Uuid::now_v7(),
        ..first.clone()
    };
    let recaptured = maintenance::begin(&fx.pool, &second, "round two pending")
        .await
        .unwrap();
    let start2 = start_ref(
        recaptured
            .attempts
            .iter()
            .find(|attempt| attempt.job_id == job)
            .unwrap(),
    );
    assert_eq!(start2.command_id, new.id);

    sqlx::query(
        "update commands set delivery_state='pending', completed_at=null,
                last_status=null, last_status_rank=0, result=null
          where id=$1",
    )
    .bind(old.id)
    .execute(&fx.pool)
    .await
    .unwrap();
    let rejected =
        maintenance::park_undelivered_start(&fx.pool, &second, &start2, "old restored pending")
            .await;
    assert!(
        matches!(rejected, Err(MaintenanceError::NotWithdrawable)),
        "{rejected:?}"
    );
    let inspected = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(inspected.unresolved_attempts, 1, "{inspected:?}");
    assert_eq!(inspected.pending_undelivered_starts, 1, "{inspected:?}");
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=$2,
                last_status='withdrawn_before_delivery', last_status_rank=3,
                result='{\"status\":\"withdrawn_before_delivery\"}'::jsonb
          where id=$1",
    )
    .bind(old.id)
    .bind(old_completed.unwrap())
    .execute(&fx.pool)
    .await
    .unwrap();
    let parked = maintenance::park_undelivered_start(&fx.pool, &second, &start2, "restored")
        .await
        .unwrap();
    assert_eq!(parked.unresolved_attempts, 0, "{parked:?}");

    let pool_malformed = canterlot_hub::testkit::db().await;
    let fx_malformed = Fx::new(pool_malformed).await;
    bind_runner(&fx_malformed).await;
    fx_malformed.switch(true).await;
    set_max_running(&fx_malformed, fx_malformed.b, 4).await;
    let malformed_job = job_id(&submit_remote(&fx_malformed, "echo malformed dup", "none").await);
    let huge_job = job_id(&submit_remote(&fx_malformed, "echo huge dup", "none").await);
    let malformed_duplicate = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,kind,payload,delivery_state)
         values($1,$2,'start_inplace_job',$3,'pending')",
    )
    .bind(malformed_duplicate)
    .bind(fx_malformed.b)
    .bind(json!({"job_id": malformed_job.to_string(), "attempt": "bad"}))
    .execute(&fx_malformed.pool)
    .await
    .unwrap();
    let huge_duplicate = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,kind,payload,delivery_state)
         values($1,$2,'start_inplace_job',
                jsonb_build_object('job_id',$3::text,'attempt',
                                   999999999999999999999999999999::numeric),
                'pending')",
    )
    .bind(huge_duplicate)
    .bind(fx_malformed.b)
    .bind(huge_job.to_string())
    .execute(&fx_malformed.pool)
    .await
    .unwrap();
    let request = owner(&fx_malformed, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    let view = maintenance::begin(&fx_malformed.pool, &request, "upgrade malformed")
        .await
        .unwrap();
    assert_eq!(view.pending_undelivered_starts, 2, "{view:?}");
    assert_eq!(view.unresolved_attempts, 2, "{view:?}");
    let start_malformed = start_ref(
        view.attempts
            .iter()
            .find(|attempt| attempt.job_id == malformed_job)
            .unwrap(),
    );
    let start_huge = start_ref(
        view.attempts
            .iter()
            .find(|attempt| attempt.job_id == huge_job)
            .unwrap(),
    );
    for start in [&start_malformed, &start_huge] {
        let rejected =
            maintenance::park_undelivered_start(&fx_malformed.pool, &request, start, "dup").await;
        assert!(
            matches!(rejected, Err(MaintenanceError::NotWithdrawable)),
            "{rejected:?}"
        );
    }
    let inspected = maintenance::inspect(&fx_malformed.pool)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(inspected.unresolved_attempts, 2, "{inspected:?}");
    assert_eq!(inspected.pending_undelivered_starts, 2, "{inspected:?}");
    for duplicate in [malformed_duplicate, huge_duplicate] {
        sqlx::query("delete from commands where id=$1")
            .bind(duplicate)
            .execute(&fx_malformed.pool)
            .await
            .unwrap();
    }
    let after_first = maintenance::park_undelivered_start(
        &fx_malformed.pool,
        &request,
        &start_malformed,
        "clean first",
    )
    .await
    .unwrap();
    assert_eq!(after_first.attempts.len(), 2, "{after_first:?}");
    assert_eq!(after_first.unresolved_attempts, 1, "{after_first:?}");
    assert_eq!(after_first.pending_undelivered_starts, 1, "{after_first:?}");
    let first_attempt = after_first
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == malformed_job)
        .unwrap();
    assert!(first_attempt.resolved, "{first_attempt:?}");
    assert_eq!(first_attempt.current_job_state.as_deref(), Some("queued"));
    assert_eq!(first_attempt.command_id, Some(start_malformed.command_id));
    assert_eq!(first_attempt.attempt, start_malformed.attempt);
    assert_eq!(
        first_attempt.command_dispatch_attempt,
        Some(start_malformed.dispatch_attempt)
    );
    let second_attempt = after_first
        .attempts
        .iter()
        .find(|attempt| attempt.job_id == huge_job)
        .unwrap();
    assert!(!second_attempt.resolved, "{second_attempt:?}");
    assert_eq!(
        second_attempt.current_job_state.as_deref(),
        Some("dispatched")
    );
    assert_eq!(second_attempt.command_id, Some(start_huge.command_id));
    assert_eq!(second_attempt.attempt, start_huge.attempt);
    assert_eq!(
        second_attempt.command_dispatch_attempt,
        Some(start_huge.dispatch_attempt)
    );

    let after_second = maintenance::park_undelivered_start(
        &fx_malformed.pool,
        &request,
        &start_huge,
        "clean second",
    )
    .await
    .unwrap();
    assert_eq!(after_second.attempts.len(), 2, "{after_second:?}");
    assert_eq!(after_second.unresolved_attempts, 0, "{after_second:?}");
    assert_eq!(
        after_second.pending_undelivered_starts, 0,
        "{after_second:?}"
    );
    for (job, start) in [(malformed_job, &start_malformed), (huge_job, &start_huge)] {
        let attempt = after_second
            .attempts
            .iter()
            .find(|attempt| attempt.job_id == job)
            .unwrap();
        assert!(attempt.resolved, "{attempt:?}");
        assert_eq!(attempt.current_job_state.as_deref(), Some("queued"));
        assert_eq!(attempt.command_id, Some(start.command_id));
        assert_eq!(attempt.attempt, start.attempt);
        assert_eq!(
            attempt.command_dispatch_attempt,
            Some(start.dispatch_attempt)
        );
    }
    let done = maintenance::inspect(&fx_malformed.pool)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.unresolved_attempts, 0, "{done:?}");
    assert_eq!(done.pending_undelivered_starts, 0, "{done:?}");
}

async fn reject_start_via_ingest(
    fx: &Fx,
    machine: Uuid,
    command: Uuid,
    attempt: i32,
    reason: &'static str,
) {
    let reason = reason.to_owned();
    fx.apply(move |conn| {
        Box::pin(async move {
            canterlot_hub::ingest::apply_command_rejected_in_tx(
                conn,
                machine,
                command,
                attempt,
                &reason,
                Uuid::now_v7(),
            )
            .await
            .map_err(|_| sqlx::Error::Protocol("ingest".into()))
        })
    })
    .await;
}

#[tokio::test]
async fn withdrawn_start_rejection_is_ignored_but_current_rejection_fails_job() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    let job = job_id(&submit_remote(&fx, "echo stale rejection", "none").await);
    let old = command_for_job(&fx, fx.b, job).await;
    let first = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx.pool, &first, "upgrade rejection")
        .await
        .unwrap();
    let start1 = captured_start(&fx, job).await;
    maintenance::park_undelivered_start(&fx.pool, &first, &start1, "proven")
        .await
        .unwrap();
    assert_eq!(fx.state(job).await, "queued");
    let events_before = job_changed_events(&fx, job).await;
    reject_start_via_ingest(
        &fx,
        fx.b,
        old.id,
        old.dispatch_attempt,
        "capability_missing",
    )
    .await;
    assert_eq!(fx.state(job).await, "queued");
    assert_eq!(job_changed_events(&fx, job).await, events_before);

    maintenance::abort_pre_handoff(&fx.pool, &first, "cancel")
        .await
        .unwrap();
    sweep::dispatch_machine(&fx.pool, fx.b).await.unwrap();
    let new = command_for_job(&fx, fx.b, job).await;
    assert_ne!(new.id, old.id);
    assert_eq!(fx.state(job).await, "dispatched");
    reject_start_via_ingest(
        &fx,
        fx.b,
        old.id,
        old.dispatch_attempt,
        "capability_missing",
    )
    .await;
    assert_eq!(fx.state(job).await, "dispatched");
    let job_row = fx.job(job).await;
    assert!(job_row.end_reason.is_none(), "{job_row:?}");
    let new_state: String = sqlx::query_scalar("select delivery_state from commands where id=$1")
        .bind(new.id)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    assert_eq!(new_state, "pending");
    let old_status: Option<String> =
        sqlx::query_scalar("select result->>'status' from commands where id=$1")
            .bind(old.id)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert_eq!(old_status.as_deref(), Some("withdrawn_before_delivery"));

    reject_start_via_ingest(
        &fx,
        fx.b,
        new.id,
        new.dispatch_attempt,
        "capability_missing",
    )
    .await;
    let failed = fx.job(job).await;
    assert_eq!(failed.state, "failed", "{failed:?}");
    assert_eq!(failed.end_reason.as_deref(), Some("capability_missing"));
    let new_state: String = sqlx::query_scalar("select delivery_state from commands where id=$1")
        .bind(new.id)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    assert_eq!(new_state, "completed");
}

#[tokio::test]
async fn park_rechecks_restore_after_waiting_for_locks() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    let job = job_id(&submit_remote(&fx, "echo restore wait", "none").await);
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx.pool, &request, "upgrade restore wait")
        .await
        .unwrap();
    let start = captured_start(&fx, job).await;
    let (_installation_id, old_restore): (Uuid, Uuid) = installation(&fx).await;

    let mut blocker = fx.pool.begin().await.unwrap();
    let mut locks = vec![fx.a, fx.b];
    locks.sort_unstable();
    for machine in locks {
        sqlx::query(
            "select pg_advisory_xact_lock(hashtextextended('canterlot:jobs:'||$1::text,0))",
        )
        .bind(machine)
        .execute(&mut *blocker)
        .await
        .unwrap();
    }
    let holder_pid = blocker_pid(&mut blocker).await;
    let park_pool = fx.pool.clone();
    let park_owner = request.clone();
    let park_start = start.clone();
    let mut park = tokio::spawn(async move {
        maintenance::park_undelivered_start(&park_pool, &park_owner, &park_start, "restore race")
            .await
    });
    match wait_park_race(&fx, holder_pid, &mut park).await {
        ParkRace::Blocked(pid) => assert_ne!(pid, holder_pid),
        ParkRace::Returned(result) => {
            blocker.rollback().await.unwrap();
            panic!("park did not wait for machine locks: {result:?}");
        }
    }
    let new_restore = Uuid::now_v7();
    assert_ne!(new_restore, old_restore);
    sqlx::query("update installation set restore_generation=$1 where singleton")
        .bind(new_restore)
        .execute(&mut *blocker)
        .await
        .unwrap();
    blocker.commit().await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), park)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(result, Err(MaintenanceError::GenerationChanged)),
        "{result:?}"
    );
    assert_eq!(fx.state(job).await, "dispatched");
    assert!(withdrawal_rows(&fx).await.is_empty());
}

#[tokio::test]
async fn park_rechecks_other_member_admission_generation_after_waiting_for_locks() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    let extra = add_worker(&fx, "park-extra-member").await;
    sqlx::query(
        "update machines set role='runner', parent_machine_id=$2, root_dir='/tmp' where id=$1",
    )
    .bind(extra)
    .bind(fx.a)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into machine_credentials(machine_id, token_sha256)
         values($1, $2) on conflict do nothing",
    )
    .bind(extra)
    .bind(Uuid::now_v7().as_bytes().to_vec())
    .execute(&fx.pool)
    .await
    .unwrap();
    let job = job_id(&submit_remote(&fx, "echo member wait", "none").await);
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    let begun = maintenance::begin(&fx.pool, &request, "upgrade member wait")
        .await
        .unwrap();
    assert!(
        begun
            .members
            .iter()
            .any(|member| member.machine_id == extra),
        "{begun:?}"
    );
    let start = captured_start(&fx, job).await;
    let generation: i64 =
        sqlx::query_scalar("select remote_admission_generation from machines where id=$1")
            .bind(extra)
            .fetch_one(&fx.pool)
            .await
            .unwrap();

    let mut blocker = fx.pool.begin().await.unwrap();
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('canterlot:jobs:'||$1::text,0))")
        .bind(extra)
        .execute(&mut *blocker)
        .await
        .unwrap();
    let holder_pid = blocker_pid(&mut blocker).await;
    let park_pool = fx.pool.clone();
    let park_owner = request.clone();
    let park_start = start.clone();
    let mut park = tokio::spawn(async move {
        maintenance::park_undelivered_start(&park_pool, &park_owner, &park_start, "member race")
            .await
    });
    match wait_park_race(&fx, holder_pid, &mut park).await {
        ParkRace::Blocked(pid) => assert_ne!(pid, holder_pid),
        ParkRace::Returned(result) => {
            blocker.rollback().await.unwrap();
            panic!("park did not wait for another member lock: {result:?}");
        }
    }
    sqlx::query("update machines set remote_admission_generation=$2 where id=$1")
        .bind(extra)
        .bind(generation + 1)
        .execute(&mut *blocker)
        .await
        .unwrap();
    blocker.commit().await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), park)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(result, Err(MaintenanceError::MembershipChanged)),
        "{result:?}"
    );
    assert_eq!(fx.state(job).await, "dispatched");
    assert!(withdrawal_rows(&fx).await.is_empty());
}

#[tokio::test]
async fn park_rejects_target_outside_captured_scope() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    let outside = add_worker(&fx, "park-outside-scope").await;
    let reply = fx
        .call(
            "job.run",
            json!({
                "machine": "park-outside-scope",
                "workdir": "/tmp/w",
                "shell": "echo outside scope",
                "wait_seconds": 0
            }),
        )
        .await
        .unwrap();
    let job = job_id(&reply);
    assert_eq!(fx.state(job).await, "dispatched");
    let command = command_for_job(&fx, outside, job).await;
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx.pool, &request, "upgrade outside target")
        .await
        .unwrap();
    let outside_start = maintenance::MaintenanceStart {
        job_id: job,
        attempt: 1,
        machine_id: outside,
        command_id: command.id,
        dispatch_attempt: command.dispatch_attempt,
    };
    let result =
        maintenance::park_undelivered_start(&fx.pool, &request, &outside_start, "outside").await;
    assert!(
        matches!(result, Err(MaintenanceError::ScopeMismatch)),
        "{result:?}"
    );
    assert_eq!(fx.state(job).await, "dispatched");
    let state: String = sqlx::query_scalar("select delivery_state from commands where id=$1")
        .bind(command.id)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    assert_eq!(state, "pending");
}

#[tokio::test]
async fn retired_command_unknown_check_requires_exact_marker_and_evidence() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    let job = job_id(&submit_remote(&fx, "echo retired unknown", "none").await);
    let old = command_for_job(&fx, fx.b, job).await;
    let first = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    maintenance::begin(&fx.pool, &first, "upgrade retired unknown")
        .await
        .unwrap();
    let start1 = captured_start(&fx, job).await;
    maintenance::park_undelivered_start(&fx.pool, &first, &start1, "proven")
        .await
        .unwrap();
    maintenance::abort_pre_handoff(&fx.pool, &first, "cancel")
        .await
        .unwrap();
    sweep::dispatch_machine(&fx.pool, fx.b).await.unwrap();
    let new = command_for_job(&fx, fx.b, job).await;
    assert_ne!(new.id, old.id);
    sqlx::query(
        "update jobs set dispatched_at=clock_timestamp() - interval '1 day',
                last_fact_at=clock_timestamp() - interval '1 day' where id=$1",
    )
    .bind(job)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "update commands set completed_at=clock_timestamp() - interval '1 day' where id=$1",
    )
    .bind(old.id)
    .execute(&fx.pool)
    .await
    .unwrap();
    let report = JobsReport {
        jobs: Vec::new(),
        observed_at_ms: 0,
    };
    let machine = fx.b;
    let first_report = report.clone();
    fx.apply(move |conn| {
        Box::pin(
            async move { facts::apply_report(conn, machine, &first_report, Uuid::now_v7()).await },
        )
    })
    .await;
    assert_eq!(fx.state(job).await, "dispatched");

    sqlx::query("update commands set last_status='tampered' where id=$1")
        .bind(old.id)
        .execute(&fx.pool)
        .await
        .unwrap();
    let machine = fx.b;
    fx.apply(move |conn| {
        Box::pin(async move { facts::apply_report(conn, machine, &report, Uuid::now_v7()).await })
    })
    .await;
    let lost = fx.job(job).await;
    assert_eq!(lost.state, "lost", "{lost:?}");
    assert_eq!(lost.end_reason.as_deref(), Some("unknown_to_worker"));
}

#[tokio::test]
async fn reconciled_release_resumes_queue_once_cancels_and_keeps_other_hold() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    let view = maintenance::begin(&fx.pool, &request, "upgrade")
        .await
        .unwrap();
    maintenance::mark_handoff_unknown(&fx.pool, &request)
        .await
        .unwrap();
    let released_job = job_id(&submit_remote(&fx, "echo once", "none").await);
    assert_eq!(fx.state(released_job).await, "queued");
    let canceled_job = job_id(&submit_remote(&fx, "echo cancel", "none").await);
    assert_eq!(
        fx.call("job.cancel", json!({"job_id": canceled_job}))
            .await
            .unwrap()["state"],
        "canceled"
    );
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 0);
    let waiting = fx
        .call(
            "job.run",
            json!({
                "machine": "auto",
                "shell": "echo wait",
                "source": {"repo": "/srv/src/app", "rev": REV},
                "placement": ["runner"],
                "wait_seconds": 0
            }),
        )
        .await
        .unwrap();
    let waiting_id = job_id(&waiting);
    assert_eq!(fx.state(waiting_id).await, "waiting_runner");

    let terminal = maintenance::reconcile_terminal(
        &fx.pool,
        &request,
        &view.members,
        &view.scope_digest,
        TerminalOutcome::Updated,
    )
    .await
    .unwrap();
    assert_eq!(terminal.state, MaintenanceState::Reconciled);
    assert_eq!(terminal.terminal_outcome, Some(TerminalOutcome::Updated));
    assert!(terminal.reconciled_at.is_some());
    sqlx::query(
        "update maintenance_fences
            set created_at=now()-interval '2 hours',
                reconciled_at=now()-interval '1 hour'
          where installation_id=$1 and round=$2",
    )
    .bind(request.installation_id)
    .bind(request.round)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "update jobs
            set created_at=now()-interval '2 hours',
                placement_waiting_since=now()-interval '2 hours'
          where id=$1",
    )
    .bind(waiting_id)
    .execute(&fx.pool)
    .await
    .unwrap();
    let canceled = sweep::waiting_timeout_sweep(&fx.pool, Duration::from_secs(60), Utc::now())
        .await
        .unwrap();
    assert_eq!(canceled, 1, "reconciled pause ends at reconciled_at");
    assert_eq!(fx.state(waiting_id).await, "canceled");

    sweep::dispatch_machine(&fx.pool, fx.b).await.unwrap();
    assert_eq!(fx.state(released_job).await, "dispatched");
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 1);
    assert_eq!(fx.state(canceled_job).await, "canceled");
    sweep::dispatch_machine(&fx.pool, fx.b).await.unwrap();
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 1);

    let next = owner(&fx, 2, Uuid::now_v7(), Uuid::now_v7()).await;
    let second = maintenance::begin(&fx.pool, &next, "upgrade 2")
        .await
        .unwrap();
    assert_eq!(second.state, MaintenanceState::Held);
    let third = job_id(&submit_remote(&fx, "echo third", "none").await);
    assert_eq!(fx.state(third).await, "queued");
    let old_retry = maintenance::reconcile_terminal(
        &fx.pool,
        &request,
        &view.members,
        &view.scope_digest,
        TerminalOutcome::Updated,
    )
    .await
    .unwrap();
    assert_eq!(old_retry.state, MaintenanceState::Reconciled);
    let latest = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(
        (latest.owner.round, latest.state),
        (2, MaintenanceState::Held)
    );
    sweep::dispatch_machine(&fx.pool, fx.b).await.unwrap();
    assert_eq!(fx.state(third).await, "queued");
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 1);
}

#[tokio::test]
async fn reconcile_terminal_blocks_while_captured_work_is_unknown() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    bind_runner(&fx).await;
    fx.switch(true).await;
    let job = job_id(&submit_remote(&fx, "echo work", "none").await);
    assert_eq!(fx.state(job).await, "dispatched");
    let request = owner(&fx, 1, Uuid::now_v7(), Uuid::now_v7()).await;
    let view = maintenance::begin(&fx.pool, &request, "upgrade")
        .await
        .unwrap();
    assert_eq!(view.unresolved_attempts, 1, "{view:?}");
    maintenance::mark_handoff_unknown(&fx.pool, &request)
        .await
        .unwrap();
    let refused = maintenance::reconcile_terminal(
        &fx.pool,
        &request,
        &view.members,
        &view.scope_digest,
        TerminalOutcome::Updated,
    )
    .await
    .unwrap_err();
    assert!(matches!(refused, MaintenanceError::UnresolvedWork));
    let held = maintenance::inspect(&fx.pool).await.unwrap().unwrap();
    assert_eq!(held.state, MaintenanceState::Held);
    assert_eq!(held.handoff, HandoffState::Unknown);
    fx.started(fx.b, job).await;
    fx.finished(fx.b, job, JobOutcome::Succeeded, Some(0)).await;
    let terminal = maintenance::reconcile_terminal(
        &fx.pool,
        &request,
        &view.members,
        &view.scope_digest,
        TerminalOutcome::Updated,
    )
    .await
    .unwrap();
    assert_eq!(terminal.state, MaintenanceState::Reconciled);
    assert_eq!(terminal.unresolved_attempts, 0);
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 1);
}

async fn insert_fence_shape(
    pool: &sqlx::PgPool,
    machine_id: Uuid,
    state: &str,
    handoff: &str,
    terminal_outcome: Option<&str>,
    timestamps: (bool, bool, bool),
) -> Result<(), sqlx::Error> {
    let (reconciled, aborted, unknown) = timestamps;
    sqlx::query(
        "insert into maintenance_fences
           (installation_id, round, operation_id, coordinator_id,
            coordinator_generation, restore_generation, carrier_id, scope_digest,
            state, handoff, reason, terminal_outcome, reconciled_at, aborted_at,
            handoff_unknown_at)
         values ($1, 1, $2, $3, $4, $5, $6, $7, $8::text, $9::text, 'shape test',
                 $10::text,
                 case when $11::bool then clock_timestamp() else null end,
                 case when $12::bool then clock_timestamp() else null end,
                 case when $13::bool then clock_timestamp() else null end)",
    )
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .bind(machine_id)
    .bind(vec![0u8; 32])
    .bind(state)
    .bind(handoff)
    .bind(terminal_outcome)
    .bind(reconciled)
    .bind(aborted)
    .bind(unknown)
    .execute(pool)
    .await
    .map(|_| ())
}

#[tokio::test]
async fn reconciled_fence_shape_requires_handoff_unknown_and_bounded_terminal_fields() {
    let pool = canterlot_hub::testkit::db().await;
    let seed = canterlot_hub::testkit::seed(&pool).await;
    let machine = seed.machine_id;
    for (label, state, handoff, terminal, reconciled, aborted, unknown, accepted) in [
        (
            "reconciled missing outcome",
            "reconciled",
            "unknown",
            None,
            true,
            false,
            true,
            false,
        ),
        (
            "reconciled without handoff",
            "reconciled",
            "none",
            Some("updated"),
            true,
            false,
            false,
            false,
        ),
        (
            "reconciled missing timestamp",
            "reconciled",
            "unknown",
            Some("updated"),
            false,
            false,
            true,
            false,
        ),
        (
            "reconciled unknown outcome",
            "reconciled",
            "unknown",
            Some("bogus"),
            true,
            false,
            true,
            false,
        ),
        (
            "reconciled missing unknown time",
            "reconciled",
            "unknown",
            Some("updated"),
            true,
            false,
            false,
            false,
        ),
        (
            "reconciled with aborted time",
            "reconciled",
            "unknown",
            Some("updated"),
            true,
            true,
            true,
            false,
        ),
        (
            "held with terminal fields",
            "held",
            "none",
            Some("updated"),
            true,
            false,
            false,
            false,
        ),
        (
            "held with reconciled time",
            "held",
            "none",
            None,
            true,
            false,
            false,
            false,
        ),
        (
            "aborted with terminal fields",
            "aborted",
            "none",
            Some("rolled_back"),
            true,
            true,
            false,
            false,
        ),
        (
            "valid updated",
            "reconciled",
            "unknown",
            Some("updated"),
            true,
            false,
            true,
            true,
        ),
        (
            "valid rolled back",
            "reconciled",
            "unknown",
            Some("rolled_back"),
            true,
            false,
            true,
            true,
        ),
        (
            "valid held",
            "held",
            "none",
            None,
            false,
            false,
            false,
            true,
        ),
        (
            "valid aborted",
            "aborted",
            "none",
            None,
            false,
            true,
            false,
            true,
        ),
    ] {
        let result = insert_fence_shape(
            &pool,
            machine,
            state,
            handoff,
            terminal,
            (reconciled, aborted, unknown),
        )
        .await;
        assert_eq!(result.is_ok(), accepted, "{label}: {result:?}");
    }
}
