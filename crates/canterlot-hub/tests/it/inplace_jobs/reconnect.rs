//! При подключении воркер присылает живые задачи раньше сохранённых итогов.
//! Первая меняет состояние, вторая уже закончилась и принадлежит другому разговору.

use canterlot_hub::{db, events};

use super::*;
use crate::support::locks;

struct Reconnect {
    live: Uuid,
    conversation: Uuid,
    done: Uuid,
}

impl Reconnect {
    async fn prepare(fx: &Fx) -> Self {
        fx.switch(true).await;
        let done = job_id(&fx.run("first").await);
        fx.finished(fx.a, done, JobOutcome::Succeeded, Some(0))
            .await;
        let (conversation, execution) = fx.other_conversation().await;
        let reply = session_tools::call(
            &fx.context,
            &fx.caller_of(conversation, execution),
            "job.run",
            json!({"workdir": "/tmp/w", "shell": "second", "wait_seconds": 0}),
        )
        .await
        .unwrap();
        assert_eq!(reply["state"], "dispatched");
        Self {
            live: job_id(&reply),
            conversation,
            done,
        }
    }

    async fn race(&self, fx: &Fx, on_b: impl Future<Output = Result<Value, ToolError>>) -> Value {
        let mut report = finished_report(self.done, 12);
        report.jobs.insert(
            0,
            JobSnapshot {
                job_id: self.live.to_string(),
                attempt: 1,
                phase: JobPhase::Running as i32,
                pid: 42,
                ..Default::default()
            },
        );
        // Событие Running уже заняло счётчик Machines владельца и ждёт счётчик
        // своего разговора. Второй снимок отчёт ещё не начал разбирать.
        let mut gate = db::begin(&fx.pool).await.unwrap();
        events::lock_scope(
            &mut gate,
            &events::Scope::Conversation {
                id: self.conversation,
            },
        )
        .await
        .unwrap();
        let pid = locks::pid(&mut gate).await;
        let a = fx.a;
        let apply = db::in_tx(&fx.pool, move |conn| {
            Box::pin(async move { facts::apply_report(conn, a, &report, Uuid::now_v7()).await })
        });
        let compete = async {
            locks::waiting_behind(&fx.pool, pid, 1).await;
            on_b.await
        };
        let release = async {
            // В цепочке за барьером стоят и отчёт A, и вызов на B.
            locks::waiting_behind(&fx.pool, pid, 2).await;
            gate.commit().await.unwrap();
        };
        let (applied, reply, ()) = tokio::join!(apply, compete, release);
        applied.expect("the mixed report must commit");
        let reply = reply.expect("the concurrent call must commit");
        assert_eq!(fx.state(self.live).await, "running");
        let done = fx.job(self.done).await;
        assert_eq!(done.state, "succeeded");
        assert_eq!(done.tail.as_deref(), Some(b"hello\nworld\n".as_slice()));
        assert_eq!(fx.messages(self.done).await, 1);
        assert_eq!(fx.commands(fx.a, "start_inplace_job").await, 2);
        assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 1);
        reply
    }
}

#[tokio::test]
async fn mixed_report_and_running_cancel_commit_without_duplicate_effects() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let report = Reconnect::prepare(&fx).await;
    let id = job_id(&fx.run_on_b("remote").await.unwrap());
    fx.started(fx.b, id).await;
    let reply = report
        .race(&fx, fx.call("job.cancel", json!({"job_id": id})))
        .await;
    assert_eq!(reply["cancel_requested"], true);
    assert!(fx.job(id).await.cancel_requested_at.is_some());
    assert_eq!(fx.commands(fx.b, "cancel_inplace_job").await, 1);
    assert_eq!(fx.messages(id).await, 0);
    fx.finished(fx.b, id, JobOutcome::Canceled, None).await;
    fx.finished(fx.b, id, JobOutcome::Canceled, None).await;
    assert_eq!(fx.state(id).await, "canceled");
    assert_eq!(fx.messages(id).await, 1);
}

#[tokio::test]
async fn mixed_report_and_remote_submission_do_not_invert_admission_and_events() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let report = Reconnect::prepare(&fx).await;
    sqlx::query("update machines set jobs_max_running=1 where id=$1")
        .bind(fx.a)
        .execute(&fx.pool)
        .await
        .unwrap();
    // В отличие от отмены, заявка на B держит допуск заказчика до события.
    // Тот же допуск нужен отчёту при обходе очереди A даже без свободных мест.
    let queued = job_id(&fx.run("next").await);
    assert_eq!(fx.state(queued).await, "queued");
    let reply = report.race(&fx, fx.run_on_b("remote")).await;
    assert_eq!(reply["state"], "dispatched");
    fx.finished(fx.a, report.live, JobOutcome::Succeeded, Some(0))
        .await;
    assert_eq!(fx.state(queued).await, "dispatched");
    assert_eq!(fx.commands(fx.a, "start_inplace_job").await, 3);
}

/// Одиночный итог без отчёта идёт тем же порядком: сначала допуск очереди под замком
/// машины, потом события. Иначе итог A держит событие и ждёт допуск заказчика, а заявка на B
/// держит тот же допуск и ждёт событие.
#[tokio::test]
async fn standalone_finish_and_remote_submission_do_not_invert_admission_and_events() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    fx.switch(true).await;
    let (conversation, execution) = fx.other_conversation().await;
    let reply = session_tools::call(
        &fx.context,
        &fx.caller_of(conversation, execution),
        "job.run",
        json!({"workdir": "/tmp/w", "shell": "running", "wait_seconds": 0}),
    )
    .await
    .unwrap();
    let live = job_id(&reply);
    fx.started(fx.a, live).await;
    sqlx::query("update machines set jobs_max_running=1 where id=$1")
        .bind(fx.a)
        .execute(&fx.pool)
        .await
        .unwrap();
    let queued = job_id(&fx.run("next").await);
    assert_eq!(fx.state(queued).await, "queued");
    let mut gate = db::begin(&fx.pool).await.unwrap();
    events::lock_scope(&mut gate, &events::Scope::Conversation { id: conversation })
        .await
        .unwrap();
    let pid = locks::pid(&mut gate).await;
    let a = fx.a;
    let finish = db::in_tx(&fx.pool, move |conn| {
        Box::pin(async move {
            let fact = JobFinished {
                job_id: live.to_string(),
                attempt: 1,
                outcome: JobOutcome::Succeeded as i32,
                exit_code: Some(0),
                log_bytes: 6,
                tail: b"result".to_vec(),
                ..Default::default()
            };
            facts::apply_finished(conn, a, &fact, Uuid::now_v7()).await
        })
    });
    let compete = async {
        locks::waiting_behind(&fx.pool, pid, 1).await;
        fx.run_on_b("remote").await
    };
    let release = async {
        locks::waiting_behind(&fx.pool, pid, 2).await;
        gate.commit().await.unwrap();
    };
    let (applied, reply, ()) = tokio::join!(finish, compete, release);
    applied.expect("the finish must commit");
    let reply = reply.expect("the concurrent call must commit");
    assert_eq!(reply["state"], "dispatched");
    assert_eq!(fx.state(queued).await, "dispatched");
    assert_eq!(fx.commands(fx.a, "start_inplace_job").await, 2);
    assert_eq!(fx.commands(fx.b, "start_inplace_job").await, 1);
}
