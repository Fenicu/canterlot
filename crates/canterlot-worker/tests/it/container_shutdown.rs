//! Остановка воркера в контейнере (`[container] enabled`): сигнал остановки заканчивает
//! исполнения и задачи на месте итогом `machine_shutdown` без участия хаба. Подмодуль
//! `exec_e2e`: стенд тот же.
//!
//! Конец контейнера изображается явно: после выхода воркера убиваются сопровождения и CLI,
//! как это сделал бы Docker.

use super::*;

/// Стенд с живой сессией и идущей задачей на месте.
struct Busy {
    fixture: Fixture,
    identities: (Identity, Identity),
    job: Uuid,
}

impl Busy {
    async fn new(pool: &PgPool, container: bool) -> Self {
        let mut fixture = Fixture::new(pool, "synthetic", &[]).await;
        let identities = fixture.identities();
        // Один перезапуск: старый запуск ещё нативный и сессию не трогает, новый берёт раздел
        // `[container]` и подбирает задачу, поставленную, пока воркера не было.
        fixture.stop_worker().await;
        fixture.config.container.enabled = container;
        let job = Uuid::now_v7();
        sqlx::query(
            "insert into jobs(id,owner_id,conversation_id,domain,machine_id,workdir,shell,
                              timeout_seconds,state)
             values($1,$2,$3,'personal',$4,$5,'sleep 600',1800,'queued')",
        )
        .bind(job)
        .bind(fixture.owner)
        .bind(fixture.conversation)
        .bind(fixture.config.machine_id)
        .bind(fixture.root.path().join("work").to_str().unwrap())
        .execute(pool)
        .await
        .unwrap();
        // Заказчик задачи должен проходить допуск диспетчера.
        sqlx::query(
            "update conversations set permission_mode='bypass', memory_domain='personal'
             where id=$1",
        )
        .bind(fixture.conversation)
        .execute(pool)
        .await
        .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        canterlot_hub::inplace_jobs::dispatch_machine_in_tx(
            &mut conn,
            fixture.config.machine_id,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        drop(conn);
        fixture.start_worker().await;
        until("job running", async || {
            job_state(pool, job).await.0 == "running"
        })
        .await;
        fixture.wait_state("running").await;
        fixture.assert_same_processes(identities);
        Self {
            fixture,
            identities,
            job,
        }
    }

    fn job_leader(&self) -> canterlot_worker::jobs::state::Leader {
        let dir = canterlot_worker::jobs::state::attempt_dir(
            &self.fixture.config.data_dir,
            &self.job.to_string(),
            1,
        );
        canterlot_worker::jobs::state::read_leader(&dir).unwrap()
    }

    fn job_session(&self) -> canterlot_worker::jobs::state::SessionMembers {
        let dir = canterlot_worker::jobs::state::attempt_dir(
            &self.fixture.config.data_dir,
            &self.job.to_string(),
            1,
        );
        canterlot_worker::jobs::state::session_members(self.job_leader(), &dir).unwrap()
    }

    /// Контейнер уничтожен: всё, что в нём ещё жило, получает SIGKILL.
    async fn tear_down_container(&self) {
        for identity in [self.identities.0, self.identities.1] {
            self.fixture.guard.signal(identity, Signal::KILL);
        }
        until("container processes gone", async || {
            !same_process(self.identities.0) && !same_process(self.identities.1)
        })
        .await;
    }

    /// Хаб после перезапуска: оба итога названы, `supervisor_died` нет, ввод будит сессию.
    async fn assert_machine_shutdown(mut self) {
        let pool = self.fixture.pool.clone();
        self.fixture.start_worker().await;
        until("execution ended", async || {
            matches!(self.fixture.state().await.as_str(), "stopped" | "failed")
                && self.fixture.slot().await == "free"
        })
        .await;
        until("job ended", async || {
            job_state(&pool, self.job).await.0 == "failed"
        })
        .await;
        assert_eq!(
            job_state(&pool, self.job).await.1.as_deref(),
            Some("machine_shutdown")
        );
        until("execution directory removed", async || {
            !self.fixture.exec_dir().exists()
        })
        .await;
        assert_eq!(self.fixture.state().await, "stopped");
        assert_eq!(
            self.fixture.outcome().await.as_deref(),
            Some("machine_shutdown")
        );
        assert!(!self.fixture.paused("fatal_error").await);
        assert!(!self.fixture.paused("owner_lost").await);
        // Ни события, ни отклонённого факта о гибели сопровождения.
        let died: i64 = sqlx::query_scalar(
            "select count(*) from events where conversation_id=$1
             and (payload::text like '%supervisor_died%' or kind='execution_fact_rejected')",
        )
        .bind(self.fixture.conversation)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(died, 0);
        let stopped = self.fixture.execution;
        // Следующее сообщение владельца будит разговор новым исполнением.
        self.fixture
            .submit(json!({"synthetic":[{"delta":"after"}]}).to_string())
            .await;
        until("the conversation woke", async || {
            sqlx::query_scalar::<_, bool>(
                "select exists(select 1 from executions
                  where conversation_id=$1 and id<>$2 and state='running')",
            )
            .bind(self.fixture.conversation)
            .bind(stopped)
            .fetch_one(&pool)
            .await
            .unwrap()
        })
        .await;
        self.fixture.finish().await;
    }
}

fn job_is_gone(session: &canterlot_worker::jobs::state::SessionMembers) -> bool {
    session.members.is_empty() && !session.ambiguous
}

async fn job_state(pool: &PgPool, job: Uuid) -> (String, Option<String>) {
    sqlx::query_as("select state, end_reason from jobs where id=$1")
        .bind(job)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Хаб выключается, воркер продолжает жить.
async fn stop_hub(fixture: &mut Fixture) -> RestartHub {
    let hub = fixture.hub.take().unwrap();
    let restart = RestartHub {
        addr: hub.addr,
        pki: hub.pki.clone(),
        faults: hub.faults.clone(),
    };
    hub.shutdown.send(()).unwrap();
    timeout(WAIT, hub.join).await.unwrap().unwrap().unwrap();
    restart
}

struct RestartHub {
    addr: std::net::SocketAddr,
    pki: canterlot_hub::testkit::tls::TestPki,
    faults: Faults,
}

#[tokio::test]
async fn sigterm_container_mode_hub_connected() {
    let pool = canterlot_hub::testkit::db().await;
    let mut busy = Busy::new(&pool, true).await;
    busy.fixture.stop_worker().await;
    assert!(job_is_gone(&busy.job_session()));
    busy.tear_down_container().await;
    busy.assert_machine_shutdown().await;
}

#[tokio::test]
async fn sigterm_container_mode_hub_disconnected() {
    let pool = canterlot_hub::testkit::db().await;
    let mut busy = Busy::new(&pool, true).await;
    let restart = stop_hub(&mut busy.fixture).await;
    busy.fixture.stop_worker().await;
    assert!(job_is_gone(&busy.job_session()));
    busy.tear_down_container().await;
    busy.fixture.hub = Some(
        spawn_test_hub_with_faults(
            pool.clone(),
            hub_timers(),
            Some(restart.addr),
            restart.pki,
            restart.faults,
        )
        .await,
    );
    busy.assert_machine_shutdown().await;
}

#[tokio::test]
async fn sigterm_container_mode_hub_stopping() {
    let pool = canterlot_hub::testkit::db().await;
    let mut busy = Busy::new(&pool, true).await;
    let worker = busy.fixture.worker.take().unwrap();
    let ((), restart) = tokio::join!(worker.stop(), stop_hub(&mut busy.fixture));
    assert!(job_is_gone(&busy.job_session()));
    busy.tear_down_container().await;
    busy.fixture.hub = Some(
        spawn_test_hub_with_faults(
            pool.clone(),
            hub_timers(),
            Some(restart.addr),
            restart.pki,
            restart.faults,
        )
        .await,
    );
    busy.assert_machine_shutdown().await;
}

#[tokio::test]
async fn sigterm_native_mode_unchanged() {
    let pool = canterlot_hub::testkit::db().await;
    let mut busy = Busy::new(&pool, false).await;
    busy.fixture.stop_worker().await;
    busy.fixture.assert_same_processes(busy.identities);
    assert!(!busy.job_session().members.is_empty());
    busy.fixture.start_worker().await;
    busy.fixture.wait_state("running").await;
    busy.fixture.assert_same_processes(busy.identities);
    assert_eq!(job_state(&pool, busy.job).await.0, "running");
    // Уборка: задача не должна пережить тест.
    for member in busy.job_session().members {
        let _ = canterlot_worker::containment::signal_member(&member, Signal::KILL);
    }
    busy.fixture.finish().await;
}
