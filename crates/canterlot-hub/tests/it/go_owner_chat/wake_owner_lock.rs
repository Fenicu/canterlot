use super::*;
use canterlot_hub::{
    config::LimitsConfig,
    crunch::{self, JobOutcome},
    delivery::{dispatch, receipts},
    dispatcher::Dispatcher,
    scheduler::{ClaimedJob, JobKind, Scheduler},
};
use sqlx::{PgConnection, postgres::PgPoolOptions};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

async fn setup_paid_wake() -> (Fixture, ClaimedJob) {
    let f = fixture(
        &[ACC_A],
        &["opencode"],
        vec![candidate("opencode", MODEL_PAID, None)],
    )
    .await
    .unwrap();
    f.set_auto(ACC_A, true).await.unwrap();
    let response = f
        .create(
            "wake-chat",
            create_body(
                f.machine,
                "opencode",
                MODEL_PAID,
                "medium",
                json!({"kind":"auto"}),
            ),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let body: Value = response.json();
    let conversation = serde_json::from_value(body["conversation_id"].clone()).unwrap();
    let execution_id = serde_json::from_value(body["execution"]["execution_id"].clone()).unwrap();
    confirm_go_start(&f, execution_id).await.unwrap();
    let first = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some("wake-preceding-turn"),
            Some(json!({"content":[{"type":"text","text":"Предыдущий ввод"}]})),
        )
        .await;
    assert_eq!(
        first.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&first.body)
    );
    let command = serde_json::from_value(first.json::<Value>()["command_id"].clone()).unwrap();
    let outcome = dispatch::dispatch_next_with_named_context(
        &f.pool,
        conversation,
        dispatch::GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec![
                "pilot_v1".into(),
                "instructions_v1".into(),
                "go_execution_v1".into(),
            ],
        },
        Some(f.named_context()),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, dispatch::DispatchOutcome::Dispatched { command_id, attempt: 1, .. } if command_id == command),
        "{outcome:?}"
    );
    for receipt in [
        receipts::InputReceipt::Stored,
        receipts::InputReceipt::TransmissionStarted,
        receipts::InputReceipt::Accepted,
    ] {
        receipts::apply_input_receipt(&f.pool, command, 1, receipt, Uuid::now_v7())
            .await
            .unwrap();
    }
    let intent: String =
        sqlx::query_scalar("select intent from go_command_policies where command_id=$1")
            .bind(command)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(intent, "auto");

    // Подтверждённое недельное пробуждение уже не держит квотную паузу.
    let now = at(60);
    let mut tx = f.pool.begin().await.unwrap();
    sqlx::query("update conversations set crunch_enabled=true,resume_pending=true where id=$1")
        .bind(conversation)
        .execute(&mut *tx)
        .await
        .unwrap();
    let hold_key = canterlot_hub::quota_store::weekly_reason_key("opencode", ACC_A);
    let job = ClaimedJob {
        id: Uuid::now_v7(),
        kind: JobKind::Wake,
        owner_id: f.owner,
        conversation_id: Some(conversation),
        run_at: now,
        payload: json!({"provider":"opencode","account":ACC_A,"window":"weekly","verified":true,"hold_key":hold_key,"resets_at":now}),
        attempts: 0,
    };
    insert_wake(&mut tx, &job).await.unwrap();
    canterlot_hub::quota_store::record_wake_epoch_in_tx(
        &mut tx,
        f.owner,
        conversation,
        job.id,
        &hold_key,
        now,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    (f, job)
}

async fn insert_wake(conn: &mut PgConnection, job: &ClaimedJob) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload)
                 values($1,'wake',$2,$3,$4,$5)",
    )
    .bind(job.id)
    .bind(job.owner_id)
    .bind(job.conversation_id)
    .bind(job.run_at)
    .bind(&job.payload)
    .execute(conn)
    .await?;
    Ok(())
}

async fn lock_owner(conn: &mut PgConnection, owner: Uuid) -> Result<(), sqlx::Error> {
    // Ключ conversations::lock_owner, доступный здесь через SQL.
    sqlx::query(
        "select pg_advisory_xact_lock(hashtextextended('canterlot:attributes:'||$1::text,0))",
    )
    .bind(owner)
    .execute(conn)
    .await?;
    Ok(())
}

async fn wait_for_owner_lock(holder: &mut PgConnection, owner: Uuid) -> Result<i32, sqlx::Error> {
    loop {
        if let Some(pid) = sqlx::query_scalar(
            "select waiting.pid
               from pg_locks held
               join pg_locks waiting using (locktype,database,classid,objid,objsubid)
              where held.pid=pg_backend_pid() and held.locktype='advisory'
                and held.granted and not waiting.granted and held.objsubid=1
                and held.classid::bigint=(hashtextextended('canterlot:attributes:'||$1::text,0) >> 32) & 4294967295
                and held.objid::bigint=hashtextextended('canterlot:attributes:'||$1::text,0) & 4294967295
                and held.pid=any(pg_blocking_pids(waiting.pid))",
        )
        .bind(owner)
        .fetch_optional(&mut *holder)
        .await?
        {
            return Ok(pid);
        }
        tokio::task::yield_now().await;
    }
}

async fn run_direct(
    conn: &mut PgConnection,
    f: &Fixture,
    job: &ClaimedJob,
) -> Result<(), sqlx::Error> {
    let outcome = crunch::handle_wake_in_tx_with_named_context(
        conn,
        job,
        &LimitsConfig::default(),
        job.run_at,
        Uuid::now_v7(),
        Some(&f.named_context()),
    )
    .await?;
    assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    Ok(())
}

async fn run_scheduler(f: &Fixture, at: DateTime<Utc>) -> Result<(), sqlx::Error> {
    let (dispatcher, _notifications) = Dispatcher::channel();
    let scheduler = Scheduler::new(f.pool.clone(), dispatcher, Default::default())
        .with_limits(f.registry.clone(), LimitsConfig::default())
        .with_named_authority(Arc::new(PolicyNamedAuthority::new(price_book())));
    scheduler.tick(at).await?;
    Ok(())
}

async fn assignment(
    conn: &mut PgConnection,
    job: &ClaimedJob,
) -> Result<Option<(String, String, String)>, sqlx::Error> {
    sqlx::query_as(
        "select a.billing,a.account,p.intent from inputs i
           join quota_turn_assignments a on a.turn_id=i.command_id
           join go_command_policies p on p.command_id=a.turn_id
          where i.conversation_id=$1 and i.idempotency_key=$2",
    )
    .bind(job.conversation_id)
    .bind(format!("wake:{}", job.id))
    .fetch_optional(conn)
    .await
}

async fn assert_assignment(conn: &mut PgConnection, job: &ClaimedJob) -> TestResult {
    assert_eq!(
        assignment(conn, job).await?,
        Some(("paid".into(), ACC_A.into(), "auto".into())),
        "the wake must commit a paid Auto assignment",
    );
    Ok(())
}

async fn run_wake(f: &Fixture, job: &ClaimedJob, scheduler: bool) -> TestResult {
    if scheduler {
        run_scheduler(f, job.run_at).await?;
    } else {
        let mut tx = f.pool.begin().await?;
        run_direct(&mut tx, f, job).await?;
        tx.commit().await?;
    }
    Ok(())
}

async fn check_owner_first(scheduler: bool) -> TestResult {
    let (f, job) = setup_paid_wake().await;
    let mut holder = f.pool.begin().await?;
    lock_owner(&mut holder, f.owner).await?;
    let wake = run_wake(&f, &job, scheduler);
    tokio::pin!(wake);
    let waiter = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            waited = wait_for_owner_lock(&mut holder, f.owner) => Ok::<_, Box<dyn std::error::Error + Send + Sync>>(Some(waited?)),
            done = &mut wake => {
                done?;
                Ok(None)
            }
        }
    }).await??;
    assert_assignment_or_wait(&mut holder, &job, waiter).await?;
    holder.rollback().await?;
    wake.await?;
    assert_assignment(&mut *f.pool.acquire().await?, &job).await
}

async fn assert_assignment_or_wait(
    holder: &mut PgConnection,
    job: &ClaimedJob,
    waiter: Option<i32>,
) -> TestResult {
    let Some(pid) = waiter else {
        assert_assignment(holder, job).await?;
        panic!("paid Auto wake committed while its owner held the advisory lock");
    };
    let other_advisory: bool = sqlx::query_scalar(
        "select exists(select 1 from pg_locks where pid=$1 and locktype='advisory' and granted)",
    )
    .bind(pid)
    .fetch_one(&mut *holder)
    .await?;
    assert!(
        !other_advisory,
        "the owner fence must precede the pair lock"
    );
    sqlx::query(
        "select conversation_id from queue_state where conversation_id=$1 for update nowait",
    )
    .bind(job.conversation_id)
    .fetch_one(&mut *holder)
    .await?;
    assert_eq!(assignment(holder, job).await?, None);
    Ok(())
}

#[tokio::test]
async fn scheduler_paid_named_wake_waits_for_owner_before_pair() -> TestResult {
    check_owner_first(true).await
}

#[tokio::test]
async fn direct_paid_named_wake_waits_for_owner_before_pair() -> TestResult {
    check_owner_first(false).await
}

#[tokio::test]
async fn direct_paid_named_wake_rollback_leaves_no_assignment() -> TestResult {
    let (f, job) = setup_paid_wake().await;
    let mut tx = f.pool.begin().await?;
    run_direct(&mut tx, &f, &job).await?;
    assert_assignment(&mut tx, &job).await?;
    assert_eq!(assignment(&mut *f.pool.acquire().await?, &job).await?, None);
    tx.rollback().await?;
    assert_eq!(assignment(&mut *f.pool.acquire().await?, &job).await?, None);
    run_wake(&f, &job, false).await?;
    assert_assignment(&mut *f.pool.acquire().await?, &job).await
}

#[tokio::test]
async fn scheduler_paid_named_wake_ignores_other_owner_lock() -> TestResult {
    let (f, job) = setup_paid_wake().await;
    let mut holder = f.pool.begin().await?;
    lock_owner(&mut holder, Uuid::now_v7()).await?;
    tokio::time::timeout(Duration::from_secs(10), run_wake(&f, &job, true)).await??;
    assert_assignment(&mut holder, &job).await?;
    holder.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn scheduler_legacy_and_non_go_wakes_ignore_owner_lock() -> TestResult {
    let (f, named_job) = setup_paid_wake().await;
    let legacy = testkit::seed(&f.pool).await;
    let mut holder = f.pool.begin().await?;
    sqlx::query("update scheduled_jobs set state='cancelled' where id=$1")
        .bind(named_job.id)
        .execute(&mut *holder)
        .await?;
    let mut jobs = Vec::new();
    for provider in ["opencode", "claude"] {
        let job = ClaimedJob {
            id: Uuid::now_v7(),
            payload: json!({"provider":provider,"window":"five_hour","hold_key":format!("quota:{provider}:five_hour")}),
            owner_id: legacy.owner_id,
            conversation_id: Some(legacy.conversation_id),
            ..named_job.clone()
        };
        insert_wake(&mut holder, &job).await?;
        jobs.push(job.id);
    }
    holder.commit().await?;
    let mut holder = f.pool.begin().await?;
    lock_owner(&mut holder, legacy.owner_id).await?;
    tokio::time::timeout(Duration::from_secs(10), run_scheduler(&f, named_job.run_at)).await??;
    let cancelled: i64 = sqlx::query_scalar(
        "select count(*) from scheduled_jobs where id=any($1)
           and state='cancelled' and result->>'reason'='hold_gone'",
    )
    .bind(&jobs)
    .fetch_one(&mut *holder)
    .await?;
    assert_eq!(cancelled, 2);
    holder.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn owner_writer_waits_for_direct_paid_named_wake_to_commit() -> TestResult {
    let (f, job) = setup_paid_wake().await;
    let mut wake = f.pool.begin().await?;
    run_direct(&mut wake, &f, &job).await?;
    assert_assignment(&mut wake, &job).await?;

    let mut writer = f.pool.begin().await?;
    {
        let request = lock_owner(&mut writer, f.owner);
        tokio::pin!(request);
        let waited = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                waited = wait_for_owner_lock(&mut wake, f.owner) => waited.map(Some),
                done = &mut request => done.map(|()| None),
            }
        })
        .await??;
        assert!(
            waited.is_some(),
            "owner writer acquired its lock before the wake committed"
        );
        wake.commit().await?;
        request.await?;
    }
    assert_assignment(&mut writer, &job).await?;
    writer.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn one_shot_cancel_waits_for_the_claimed_wake_without_owner_lock() -> TestResult {
    let (f, mut job) = setup_paid_wake().await;
    job.payload["one_shot"] = json!(true);
    sqlx::query("update scheduled_jobs set payload=$2 where id=$1")
        .bind(job.id)
        .bind(&job.payload)
        .execute(&f.pool)
        .await?;
    let mut holder = f.pool.begin().await?;
    lock_owner(&mut holder, f.owner).await?;
    let wake = run_scheduler(&f, job.run_at);
    tokio::pin!(wake);
    let scheduler_pid = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            waited = wait_for_owner_lock(&mut holder, f.owner) => waited,
            done = &mut wake => {
                done?;
                panic!("scheduled wake must wait for the owner");
            }
        }
    })
    .await??;

    let cancel_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with((*f.pool.connect_options()).clone())
        .await?;
    let cancel_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&cancel_pool)
        .await?;
    let observer = PgPoolOptions::new()
        .max_connections(1)
        .connect_with((*f.pool.connect_options()).clone())
        .await?;
    let stale_before: bool = sqlx::query_scalar(
        "select exists(select 1 from pg_stat_activity
          where datname=current_database() and pid=$1
            and query like 'select id,payload from scheduled_jobs%')",
    )
    .bind(cancel_pid)
    .fetch_one(&mut *holder)
    .await?;
    assert!(!stale_before, "cancellation SQL must not have started yet");

    let cancel = crunch::cancel_resume_at_reset(
        &cancel_pool,
        f.owner,
        job.conversation_id.unwrap(),
        "cancel-claimed-one-shot",
        job.run_at,
        Uuid::now_v7(),
    );
    tokio::pin!(cancel);
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            waiting = async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "select exists(select 1 from pg_stat_activity
                          where datname=current_database() and pid=$2
                            and wait_event_type='Lock'
                            and query like 'select id,payload from scheduled_jobs%'
                            and $1=any(pg_blocking_pids(pid)))",
                    )
                    .bind(scheduler_pid)
                    .bind(cancel_pid)
                    .fetch_one(&observer)
                    .await?;
                    if waiting {
                        return Ok::<(), sqlx::Error>(());
                    }
                    tokio::task::yield_now().await;
                }
            } => waiting,
            result = &mut cancel => panic!("cancellation did not wait for the scheduled job: {result:?}"),
        }
    })
    .await??;

    let seen_on_holder: bool = sqlx::query_scalar(
        "select exists(select 1 from pg_stat_activity
          where datname=current_database() and $1=any(pg_blocking_pids(pid))
            and query like 'select id,payload from scheduled_jobs%')",
    )
    .bind(scheduler_pid)
    .fetch_one(&mut *holder)
    .await?;
    assert!(
        seen_on_holder,
        "holder activity snapshot stayed stale: scheduler_pid={scheduler_pid} cancel_pid={cancel_pid}"
    );

    holder.commit().await?;
    let (wake_result, cancel_result) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(wake, cancel)
    })
    .await?;
    wake_result?;
    assert_eq!(
        cancel_result.unwrap(),
        crunch::CancelResumeOutcome::NotPending,
    );
    assert_assignment(&mut *f.pool.acquire().await?, &job).await
}
