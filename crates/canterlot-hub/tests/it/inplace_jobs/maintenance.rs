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
