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
