use super::*;
use canterlot_hub::fault_injection::Point;
use canterlot_hub::grpc::Ingest as _;
use sqlx::postgres::PgPoolOptions;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Stage {
    Probe,
    Issue,
    Enqueue,
    Dequeue,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Change {
    Stop,
    StartDispute,
    OtherJournal,
    OtherSj,
    Age,
    Reset,
    Fresh,
}

// Подмена часов видна только соединениям стенда в клоне теста. После захвата
// назначения можно задержать возврат уже снятого времени. Следующее чтение
// получает новое время. Часы фонового пересчёта, билета и Control не меняем.
async fn clock_pool(pool: &PgPool, slots: u32) -> PgPool {
    PgPoolOptions::new()
        .max_connections(slots)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("set search_path = grant_fixture, public, pg_catalog")
                    .execute(&mut *conn)
                    .await?;
                sqlx::query("set application_name = 'grant_fixture'")
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap()
}

async fn fixture(pool: &PgPool) -> GrantNative {
    sqlx::raw_sql(
        "create schema grant_fixture;
         create sequence grant_fixture.resumed;
         create table grant_fixture.sample (at_time timestamptz, delayed boolean, waiter int, vxid text);
         insert into grant_fixture.sample values(null, false, null, null);
         create function grant_fixture.clock_timestamp() returns timestamptz
         language plpgsql volatile as $$
         declare sampled timestamptz; delayed_sample boolean;
         begin
           if current_query() <> 'select clock_timestamp()' or not exists (
               select 1 from pg_locks where pid=pg_backend_pid() and granted
               and relation='quota_turn_assignments'::regclass and mode='RowShareLock'
           ) then
             return pg_catalog.clock_timestamp();
           end if;
           if exists (
               select 1 from grant_fixture.sample s join pg_locks l
                 on l.pid=s.waiter and l.virtualtransaction=s.vxid
               where s.waiter=pg_backend_pid() and l.granted and l.locktype='virtualxid'
           ) then
             perform nextval('grant_fixture.resumed');
           end if;
           select coalesce(at_time,pg_catalog.clock_timestamp()), delayed
             into sampled, delayed_sample from grant_fixture.sample;
           if delayed_sample then
             perform 1 from grant_fixture.sample for update;
           end if;
           return sampled;
         end $$",
    )
    .execute(pool)
    .await
    .unwrap();
    GrantNative::new(clock_pool(pool, 16).await).await
}

async fn publish_stop(n: &GrantNative, journal: Uuid) {
    publish_from(n, journal, &n.g.f.pool).await;
}

async fn ship_start_cj(n: &GrantNative, pool: &PgPool, seq: u64, body: Body) {
    let records = pb::JournalRecords {
        journal_id: n.cj.to_string(),
        records: vec![pb::JournalRecord {
            seq,
            body: Some(pb::RecordBody { body: Some(body) }),
        }],
    };
    let ack = Ingest::new(pool.clone())
        .cj_records(n.g.f.scope().machine, &n.credential(), records)
        .await
        .unwrap();
    assert_eq!(ack.journal_id, n.cj.to_string());
    assert_eq!(ack.up_to_seq, 2);
}

async fn start_disputed(n: &GrantNative) -> bool {
    sqlx::query_scalar(
        "select exists(select 1 from go_native_screened_records
           where command_id=$1 and journal_id=$2 and seq=1 and dispute)",
    )
    .bind(n.start.command_id.parse::<Uuid>().unwrap())
    .bind(n.cj)
    .fetch_one(&n.g.f.pool)
    .await
    .unwrap()
}

async fn publish_from(n: &GrantNative, journal: Uuid, pool: &PgPool) {
    ship_unknown(n, journal, pool, journal == n.sj).await;
}

async fn ship_unknown(n: &GrantNative, journal: Uuid, pool: &PgPool, sj: bool) {
    let seq = if journal == n.sj {
        4
    } else if journal == n.cj {
        2
    } else {
        1
    };
    let records = pb::JournalRecords {
        journal_id: journal.to_string(),
        records: vec![pb::JournalRecord {
            seq,
            body: Some(pb::RecordBody { body: None }),
        }],
    };
    let ingest = Ingest::new(pool.clone());
    let machine = n.g.f.machine.machine_id;
    let credential = n.credential();
    let error = if sj {
        ingest.sj_records(machine, &credential, records).await
    } else {
        ingest.cj_records(machine, &credential, records).await
    }
    .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(error.message(), "unknown_record");
    let stop: (String, i64, String) = sqlx::query_as(
        "select kind,seq,reason from journal_stops where machine_id=$1 and journal_id=$2",
    )
    .bind(machine)
    .bind(journal)
    .fetch_one(&n.g.f.pool)
    .await
    .unwrap();
    assert_eq!(
        stop,
        (
            if sj { "sj" } else { "cj" }.into(),
            seq as i64,
            "unknown_record".into()
        )
    );
}

// При обработке сигнала процесс может выйти из WaitLatch, оставаясь в
// очереди того же замка. Метка ожидания нужна при входе и для диагностики.
// Непрерывность доказываем по самой заявке, включая момент её постановки.
#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
struct GrantWait {
    pid: i32,
    vxid: String,
    holder_xid: String,
    query: String,
    query_start: DateTime<Utc>,
    wait_start: DateTime<Utc>,
}

#[derive(Debug, sqlx::FromRow)]
struct Observation {
    #[sqlx(flatten)]
    request: GrantWait,
    wait_event_type: Option<String>,
    wait_event: Option<String>,
}

// pg_stat_activity может обрезать конец длинного запроса записи события.
const APPEND: &str = "with next_seq as ( insert into scope_counters (scope, last_seq) values ($1, 1) \
    on conflict (scope) do update set last_seq = scope_counters.last_seq + 1 returning last_seq \
    ), inserted as ( insert into events (id, scope, scope_seq, kind, conversation_id, execution_id,";

// Держатель владеет ровно одной строкой. Для Control соединение выбирает
// сам хаб. Устанавливаем его PID по точным запросу, XID и физической строке,
// затем до снятия барьера проверяем тот же PID второй раз.
struct Barrier {
    tx: Transaction<'static, Postgres>,
    holder: i32,
    relation: &'static str,
    tuple: String,
    query: &'static str,
}

impl Barrier {
    async fn hold(
        pool: &PgPool,
        n: &GrantNative,
        draft: &GrantDraft,
        stage: Stage,
        change: Change,
    ) -> Self {
        let mut tx = pool.begin().await.unwrap();
        let holder = locks::pid(&mut tx).await;
        let (relation, tuple, query) = if matches!(
            change,
            Change::Stop | Change::StartDispute | Change::OtherJournal | Change::OtherSj
        ) {
            (
                "inputs",
                sqlx::query_scalar("select ctid::text from inputs where id=$1 for update")
                    .bind(draft.input)
                    .fetch_one(&mut *tx)
                    .await
                    .unwrap(),
                "select i.state,i.cancel_requested,i.service_note,i.owner_authored,i.direct_owner_input, \
                 i.origin is null as no_origin,i.retry_of is null as no_retry,i.content from inputs i \
                 where i.id=$1 and i.command_id=$2 and i.conversation_id=$3 and i.owner_id=$4 for update",
            )
        } else if stage == Stage::Issue {
            (
                "scope_counters",
                sqlx::query_scalar(
                    "select ctid::text from scope_counters where scope=$1 for update",
                )
                .bind(format!("conversation:{}", n.conversation))
                .fetch_one(&mut *tx)
                .await
                .unwrap(),
                APPEND,
            )
        } else {
            sqlx::query("update grant_fixture.sample set delayed=true")
                .execute(pool)
                .await
                .unwrap();
            (
                "grant_fixture.sample",
                sqlx::query_scalar("select ctid::text from grant_fixture.sample for update")
                    .fetch_one(&mut *tx)
                    .await
                    .unwrap(),
                "select clock_timestamp()",
            )
        };
        Self {
            tx,
            holder,
            relation,
            tuple,
            query,
        }
    }

    async fn waiter(&self, observer: &mut sqlx::PgConnection) -> Option<Observation> {
        // Сначала берём один снимок замков, затем читаем активность найденного
        // PID. Иначе можно получить query_start ещё от Bind, а замки уже от
        // Execute того же SQL. OFFSET 0 сохраняет зависимый подзапрос LATERAL.
        let mut rows = sqlx::query_as::<_, Observation>(
            "with locks as materialized (select * from pg_locks)
             select a.pid, w.virtualtransaction as vxid, h.transactionid::text as holder_xid,
                    a.query, a.query_start, w.waitstart as wait_start, a.wait_event_type, a.wait_event
             from locks w
             join locks t on t.pid=w.pid and t.virtualtransaction=w.virtualtransaction
               and t.locktype='tuple' and t.granted and t.relation=$2::text::regclass
               and format('(%s,%s)',t.page,t.tuple)=$3
             join locks h on h.transactionid=w.transactionid and h.granted and h.pid=$1
               and h.locktype='transactionid' and h.mode='ExclusiveLock'
             cross join lateral (
                 select pid, query, query_start, wait_event_type, wait_event
                 from pg_stat_activity
                 where pid=w.pid and datid=t.database and datname=current_database()
                   and application_name='grant_fixture' and state='active'
                 offset 0
             ) a
             where w.locktype='transactionid' and not w.granted and w.mode='ShareLock'
               and w.waitstart is not null and pg_blocking_pids(a.pid)=array[$1]
               and case when $5 then starts_with(regexp_replace(a.query, '\\s+', ' ', 'g'), $4)
                        else regexp_replace(a.query, '\\s+', ' ', 'g')=$4 end",
        )
        .bind(self.holder)
        .bind(self.relation)
        .bind(&self.tuple)
        .bind(self.query)
        .bind(self.query == APPEND)
        .fetch_all(observer)
        .await
        .unwrap();
        assert!(rows.len() <= 1, "ambiguous grant barrier: {rows:?}");
        rows.pop()
    }

    async fn arrive(&self, observer: &mut sqlx::PgConnection, pid: Option<i32>) -> GrantWait {
        let first = observe_backend(async || {
            self.waiter(observer).await.filter(|o| {
                o.wait_event_type.as_deref() == Some("Lock")
                    && o.wait_event.as_deref() == Some("transactionid")
            })
        })
        .await
        .unwrap_or_else(|| {
            panic!(
                "no grant wait: pid={pid:?} holder={} {}{}",
                self.holder, self.relation, self.tuple
            )
        });
        if let Some(pid) = pid {
            assert_eq!(first.request.pid, pid, "wrong waiter: {first:?}");
        }
        first.request
    }

    async fn confirm(&self, observer: &mut sqlx::PgConnection, first: &GrantWait) {
        let second = self.waiter(observer).await;
        if second.as_ref().map(|o| &o.request) != Some(first) {
            let activity: Option<String> = sqlx::query_scalar(
                "select format('state=%s event=%s.%s blockers=%s query=%s',
                               state,wait_event_type,wait_event,pg_blocking_pids(pid),query)
                 from pg_stat_activity where datname=current_database() and pid=$1",
            )
            .bind(first.pid)
            .fetch_optional(observer)
            .await
            .unwrap();
            panic!(
                "lost barrier: holder={} {}{} first={first:?} second={second:?} current={activity:?}",
                self.holder, self.relation, self.tuple
            );
        }
    }

    async fn release(mut self, pool: &PgPool, n: &GrantNative, change: Change, pid: Option<i32>) {
        let mut observer = pool.acquire().await.unwrap();
        let waiter = self.arrive(&mut observer, pid).await;
        let mut sampled = None;
        match change {
            Change::Stop => publish_stop(n, n.cj).await,
            Change::StartDispute => {
                ship_start_cj(n, pool, 1, stored_body(&n.start.command_id, 2)).await;
                assert!(start_disputed(n).await);
            }
            Change::OtherJournal => publish_stop(n, Uuid::now_v7()).await,
            Change::OtherSj => ship_unknown(n, Uuid::now_v7(), pool, true).await,
            Change::Age | Change::Reset | Change::Fresh => {
                let (started, reset): (DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
                    "select hub_started_at,rolling_resets_at from go_usage_snapshots
                     where owner_id=$1 and account=$2 order by attempt desc limit 1",
                )
                .bind(n.owner())
                .bind(&n.binding.usage_source)
                .fetch_one(&mut *observer)
                .await
                .unwrap();
                let now = match change {
                    Change::Age => started + TimeDelta::seconds(301),
                    Change::Reset => reset,
                    _ => started + TimeDelta::seconds(30),
                };
                assert_eq!(now >= reset, change == Change::Reset);
                assert_eq!(now > started + TimeDelta::minutes(5), change == Change::Age);
                sampled = Some(now);
            }
        }
        // Метка следующего чтения в той же транзакции переживает её откат.
        // Повторное использование соединения после таймаута не подходит.
        if sampled.is_some() || pid.is_none() {
            sqlx::query(
                "update grant_fixture.sample set at_time=$1, delayed=false, waiter=$2, vxid=$3",
            )
            .bind(sampled)
            .bind(waiter.pid)
            .bind(&waiter.vxid)
            .execute(&mut *self.tx)
            .await
            .unwrap();
        }
        self.confirm(&mut observer, &waiter).await;
        self.tx.commit().await.unwrap();
    }
}

async fn probe(n: &GrantNative, draft: &GrantDraft, pool: &PgPool) -> bool {
    let command = n.key_command(draft.command).await;
    testkit::start_persisted_native_input_probe(
        pool,
        &n.g.f.hub.registry,
        n.control(),
        testkit::NativeOperationKey {
            conversation: n.conversation,
            operation_id: draft.operation,
            command: &command,
        },
        &n.credential(),
        ReleaseGates::tests_with_native_input_and_catalog(),
        &LimitsConfig::default(),
    )
    .await
    .unwrap()
    .is_some()
}

async fn state(n: &GrantNative) -> (String, String, i64, i64, i64) {
    sqlx::query_as(
        "select q.run_slot, i.state, s.last_seq,
            (select count(*) from events where conversation_id=$1),
            (select count(*) from go_native_transfer_intents where command_id=i.command_id)
         from queue_state q join inputs i using(conversation_id)
         join scope_counters s on s.scope='conversation:'||q.conversation_id::text
         where q.conversation_id=$1",
    )
    .bind(n.conversation)
    .fetch_one(&n.g.f.pool)
    .await
    .unwrap()
}

async fn race(pool: PgPool, stage: Stage, change: Change) {
    let mut n = fixture(&pool).await;
    let draft = n.draft("synthetic grant barrier");
    n.submit(&draft).await;
    if change == Change::StartDispute {
        ship_start_cj(&n, &pool, 2, stored_body(&Uuid::now_v7().to_string(), 1)).await;
    }
    if change == Change::Reset {
        sqlx::query(
            "update go_usage_snapshots set rolling_resets_at=hub_started_at+interval '2 minutes'
                     where owner_id=$1 and account=$2",
        )
        .bind(n.owner())
        .bind(&n.binding.usage_source)
        .execute(&pool)
        .await
        .unwrap();
    }
    // Пересчёт после постановки ввода пишет derived_changed в две области.
    // Завершаем его до снимка и захвата счётчика, иначе он может опередить A.
    canterlot_hub::activity::refresh_live(
        &pool,
        n.conversation,
        &canterlot_hub::activity::Thresholds::from(
            &canterlot_hub::config::ActivityConfig::default(),
        ),
        canterlot_hub::config::MachinesConfig::default().metrics_stale_after,
        true,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let before = state(&n).await;
    let isolated = clock_pool(&pool, 1).await;
    let pid = locks::pid(&mut isolated.acquire().await.unwrap()).await;
    let limits = LimitsConfig::default();
    let control = n.control();
    let fresh = matches!(
        change,
        Change::Fresh | Change::OtherJournal | Change::OtherSj
    );
    let mut wrappers = 0;
    let success = match stage {
        Stage::Probe => {
            let barrier = Barrier::hold(&pool, &n, &draft, stage, change).await;
            let (sent, ()) = tokio::join!(
                probe(&n, &draft, &isolated),
                barrier.release(&pool, &n, change, Some(pid))
            );
            sent
        }
        Stage::Issue => {
            let ticket = n.ready_ticket(&draft).await;
            let barrier = Barrier::hold(&pool, &n, &draft, stage, change).await;
            let (issued, ()) = tokio::join!(
                ticket.issue(&isolated, control, &limits),
                barrier.release(&pool, &n, change, Some(pid))
            );
            match issued {
                Ok(_) => true,
                Err(testkit::NativeGrantError::Refused) => false,
                Err(error) => panic!("unexpected issue failure: {error:?}"),
            }
        }
        Stage::Enqueue | Stage::Dequeue => {
            let ticket = n.ready_ticket(&draft).await;
            let grant = n.issue(ticket).await.unwrap();
            let issuance = grant.issuance_id();
            let queued = if stage == Stage::Enqueue {
                let barrier = Barrier::hold(&pool, &n, &draft, stage, change).await;
                let (result, ()) = tokio::join!(
                    grant.enqueue(&isolated, control, &limits),
                    barrier.release(&pool, &n, change, Some(pid))
                );
                match result {
                    Ok(()) => true,
                    Err(testkit::NativeGrantError::Refused) => false,
                    Err(error) => panic!("unexpected enqueue failure: {error:?}"),
                }
            } else {
                let paused = n.g.f.hub.faults.pause_next(Point::BeforeCommandSend);
                grant.enqueue(&isolated, control, &limits).await.unwrap();
                let resume = timeout(WAIT, paused).await.unwrap().unwrap();
                let barrier = Barrier::hold(&pool, &n, &draft, stage, change).await;
                resume.send(()).unwrap();
                barrier.release(&pool, &n, change, None).await;
                true
            };
            let marker = send_marker(&n).await;
            wrappers = delivered_wrappers(&drain_until_marker(&mut n.g.f.peer, marker).await);
            assert_control_alive(&mut n.g.f.peer, 587).await;
            assert_after_issue_charge(&n, &draft).await;
            let saved: Uuid = sqlx::query_scalar(
                "select issuance_id from go_native_transfer_intents where command_id=$1",
            )
            .bind(draft.command)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(saved, issuance);
            assert!(!probe(&n, &draft, &isolated).await);
            if stage == Stage::Enqueue {
                queued
            } else {
                wrappers != 0
            }
        }
    };
    if stage == Stage::Dequeue || matches!(change, Change::Age | Change::Reset | Change::Fresh) {
        let resumed: bool = sqlx::query_scalar("select is_called from grant_fixture.resumed")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            resumed,
            "{stage:?} {change:?} did not resume after the lock"
        );
    }
    if stage == Stage::Issue && success {
        assert_after_issue_charge(&n, &draft).await;
    }
    let after = state(&n).await;
    let published: (i64, i64) = sqlx::query_as(
        "select count(*) filter (where kind='queue_state_changed'
                    and payload #>> '{run_slot,dispatching,input_id}'=$2),
                count(*) filter (where kind='input_state_changed'
                    and payload->>'input_id'=$2 and payload->>'state'='dispatched')
           from events where conversation_id=$1",
    )
    .bind(n.conversation)
    .bind(draft.input.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(workload(&n.g.f).await.active_paid, 1);
    assert_eq!(grant_counts(&n).await.assignments, 1);
    shutdown(n).await;
    assert_eq!(
        success, fresh,
        "decision {stage:?} {change:?} wrappers={wrappers} state={after:?}"
    );
    if stage == Stage::Probe || (stage == Stage::Issue && !fresh) {
        assert_eq!(after, before);
        assert_eq!(published, (0, 0));
    } else {
        assert_eq!(published, (1, 1));
    }
    if matches!(stage, Stage::Enqueue | Stage::Dequeue) {
        assert_eq!(wrappers, usize::from(fresh));
    }
}

async fn stopped_launch(pool: PgPool, sj: bool) {
    let n = fixture(&pool).await;
    let draft = n.draft("preflight");
    n.submit(&draft).await;
    publish_stop(&n, if sj { n.sj } else { n.cj }).await;
    assert!(!probe(&n, &draft, &pool).await);
    shutdown(n).await;
}

#[tokio::test]
async fn cj_stop_after_attempt_keeps_one_in_flight_delivery() {
    let pool = testkit::db().await;
    let mut n = fixture(&pool).await;
    let draft = n.draft("in flight");
    n.submit(&draft).await;
    let ticket = n.ready_ticket(&draft).await;
    let grant = n.issue(ticket).await.unwrap();
    let paused =
        n.g.f
            .hub
            .faults
            .pause_next(Point::BeforePrivateDeliveryYield);
    grant
        .enqueue(&pool, n.control(), &LimitsConfig::default())
        .await
        .unwrap();
    let resume = timeout(WAIT, paused).await.unwrap().unwrap();
    publish_stop(&n, n.cj).await;
    let marker = send_marker(&n).await;
    resume.send(()).unwrap();
    assert_eq!(
        delivered_wrappers(&drain_until_marker(&mut n.g.f.peer, marker).await),
        1
    );
    assert_after_issue_charge(&n, &draft).await;
    assert_control_alive(&mut n.g.f.peer, 588).await;
    shutdown(n).await;
}

#[tokio::test]
async fn stopped_sj_refuses_preflight() {
    let pool = testkit::db().await;
    stopped_launch(pool, true).await;
}

#[tokio::test]
async fn stopped_cj_refuses_preflight() {
    let pool = testkit::db().await;
    stopped_launch(pool, false).await;
}

#[tokio::test]
async fn probe_wait_cj_stop() {
    let pool = testkit::db().await;
    race(pool, Stage::Probe, Change::Stop).await;
}

#[tokio::test]
async fn probe_wait_unrelated_stop() {
    let pool = testkit::db().await;
    race(pool, Stage::Probe, Change::OtherJournal).await;
}

#[tokio::test]
async fn probe_wait_stale_age() {
    let pool = testkit::db().await;
    race(pool, Stage::Probe, Change::Age).await;
}

#[tokio::test]
async fn probe_wait_fresh() {
    let pool = testkit::db().await;
    race(pool, Stage::Probe, Change::Fresh).await;
}

#[tokio::test]
async fn issue_wait_cj_stop() {
    let pool = testkit::db().await;
    race(pool, Stage::Issue, Change::Stop).await;
}

#[tokio::test]
async fn issue_wait_cj_start_dispute() {
    race(testkit::db().await, Stage::Issue, Change::StartDispute).await;
}

#[tokio::test]
async fn issue_wait_unrelated_stop() {
    let pool = testkit::db().await;
    race(pool, Stage::Issue, Change::OtherJournal).await;
}

#[tokio::test]
async fn issue_wait_stale_age() {
    let pool = testkit::db().await;
    race(pool, Stage::Issue, Change::Age).await;
}

#[tokio::test]
async fn issue_wait_exact_reset() {
    let pool = testkit::db().await;
    race(pool, Stage::Issue, Change::Reset).await;
}

#[tokio::test]
async fn issue_wait_fresh() {
    let pool = testkit::db().await;
    race(pool, Stage::Issue, Change::Fresh).await;
}

#[tokio::test]
async fn enqueue_wait_cj_stop() {
    let pool = testkit::db().await;
    race(pool, Stage::Enqueue, Change::Stop).await;
}

#[tokio::test]
async fn enqueue_wait_cj_start_dispute() {
    race(testkit::db().await, Stage::Enqueue, Change::StartDispute).await;
}

#[tokio::test]
async fn enqueue_wait_unrelated_stop() {
    let pool = testkit::db().await;
    race(pool, Stage::Enqueue, Change::OtherJournal).await;
}

#[tokio::test]
async fn enqueue_wait_stale_age() {
    let pool = testkit::db().await;
    race(pool, Stage::Enqueue, Change::Age).await;
}

#[tokio::test]
async fn enqueue_wait_exact_reset() {
    let pool = testkit::db().await;
    race(pool, Stage::Enqueue, Change::Reset).await;
}

#[tokio::test]
async fn enqueue_wait_fresh() {
    let pool = testkit::db().await;
    race(pool, Stage::Enqueue, Change::Fresh).await;
}

#[tokio::test]
async fn dequeue_wait_cj_stop() {
    let pool = testkit::db().await;
    race(pool, Stage::Dequeue, Change::Stop).await;
}

#[tokio::test]
async fn dequeue_wait_unrelated_stop() {
    let pool = testkit::db().await;
    race(pool, Stage::Dequeue, Change::OtherJournal).await;
}

#[tokio::test]
async fn dequeue_wait_stale_age() {
    let pool = testkit::db().await;
    race(pool, Stage::Dequeue, Change::Age).await;
}

#[tokio::test]
async fn dequeue_wait_exact_reset() {
    let pool = testkit::db().await;
    race(pool, Stage::Dequeue, Change::Reset).await;
}

#[tokio::test]
async fn dequeue_wait_fresh() {
    let pool = testkit::db().await;
    race(pool, Stage::Dequeue, Change::Fresh).await;
}

#[tokio::test]
async fn covering_cj_ack_restores_unissued_probe() {
    let pool = testkit::db().await;
    let n = fixture(&pool).await;
    let draft = n.draft("recovery");
    n.submit(&draft).await;
    publish_stop(&n, n.cj).await;
    assert!(!probe(&n, &draft, &pool).await);
    let records = pb::JournalRecords {
        journal_id: n.cj.to_string(),
        records: vec![pb::JournalRecord {
            seq: 2,
            body: Some(pb::RecordBody {
                body: Some(stored_body(&Uuid::now_v7().to_string(), 1)),
            }),
        }],
    };
    let ack = Ingest::new(pool.clone())
        .cj_records(n.g.f.machine.machine_id, &n.credential(), records)
        .await
        .unwrap();
    assert_eq!(ack.up_to_seq, 2);
    assert_eq!(ack.journal_id, n.cj.to_string());
    assert!(probe(&n, &draft, &pool).await);
    shutdown(n).await;
}

// Пока приём ждёт счётчик машин, строка стопа уже вставлена, но другим
// транзакциям ещё не видна. Под очередью выдача не должна ждать приёма.
async fn publishing(pool: PgPool, related: bool) {
    let mut n = fixture(&pool).await;
    let draft = n.draft("publishing");
    n.submit(&draft).await;
    let ticket = n.ready_ticket(&draft).await;
    let journal = if related { n.cj } else { Uuid::now_v7() };
    let scope = format!("owner:{}:machines", n.owner());
    sqlx::query("insert into scope_counters(scope,last_seq) values($1,0) on conflict do nothing")
        .bind(&scope)
        .execute(&pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    let barrier = Barrier {
        holder: locks::pid(&mut tx).await,
        relation: "scope_counters",
        tuple: sqlx::query_scalar(
            "select ctid::text from scope_counters where scope=$1 for update",
        )
        .bind(scope)
        .fetch_one(&mut *tx)
        .await
        .unwrap(),
        query: APPEND,
        tx,
    };
    let sender = clock_pool(&pool, 1).await;
    let pid = locks::pid(&mut sender.acquire().await.unwrap()).await;
    let mut observer = pool.acquire().await.unwrap();
    let issue = async {
        let waiter = barrier.arrive(&mut observer, Some(pid)).await;
        let result = timeout(WAIT, n.issue(ticket))
            .await
            .expect("grant waited for stop");
        barrier.confirm(&mut observer, &waiter).await;
        barrier.tx.commit().await.unwrap();
        result
    };
    let (result, ()) = tokio::join!(issue, publish_from(&n, journal, &sender));
    let issued = match result {
        Ok(_) => true,
        Err(testkit::NativeGrantError::Refused) => false,
        Err(error) => panic!("unexpected failure: {error:?}"),
    };
    assert_eq!(issued, !related, "decision during stop publication");
    assert_eq!(grant_counts(&n).await.intents, i64::from(issued));
    shutdown(n).await;
}

#[tokio::test]
async fn same_journal_publication_refuses_issue_without_waiting() {
    let pool = testkit::db().await;
    publishing(pool, true).await;
}

#[tokio::test]
async fn unrelated_publication_allows_issue_without_waiting() {
    let pool = testkit::db().await;
    publishing(pool, false).await;
}

// Обратный порядок проверяет окно между последним чтением и фиксацией.
// Даже успешная повторная проверка без общего замка пропустила бы стоп.
#[tokio::test]
async fn stop_after_issue_decision_cannot_commit_first() {
    let pool = testkit::db().await;
    let n = fixture(&pool).await;
    let draft = n.draft("commit boundary");
    n.submit(&draft).await;
    let command = n.key_command(draft.command).await;
    let mut tx = pool.begin().await.unwrap();
    let holder = locks::pid(&mut tx).await;
    let result = testkit::materialize_native_input_issue_in_tx(
        &mut tx,
        &n.g.f.hub.registry,
        n.control(),
        testkit::NativeOperationKey {
            conversation: n.conversation,
            operation_id: draft.operation,
            command: &command,
        },
        Uuid::now_v7(),
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(result, Some(testkit::NativeIssueOutcome::Issued));
    let sender = clock_pool(&pool, 1).await;
    let pid = locks::pid(&mut sender.acquire().await.unwrap()).await;
    {
        let stop = publish_from(&n, n.cj, &sender);
        tokio::pin!(stop);
        let blocked = observe_backend(async || {
            sqlx::query_scalar::<_, i32>(
                "select pid from pg_stat_activity where datname=current_database() and pid=$1
                   and wait_event_type='Lock' and pg_blocking_pids(pid)=array[$2]",
            )
            .bind(pid)
            .bind(holder)
            .fetch_optional(&pool)
            .await
            .unwrap()
        });
        tokio::select! {
            () = &mut stop => panic!("decision lost exclusion before commit"),
            observed = blocked => assert_eq!(observed, Some(pid)),
        }
        tx.commit().await.unwrap();
        timeout(WAIT, stop).await.unwrap();
    }
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}

#[tokio::test]
async fn start_dispute_after_issue_decision_cannot_commit_first() {
    let pool = testkit::db().await;
    let n = fixture(&pool).await;
    let draft = n.draft("replay during issue commit");
    n.submit(&draft).await;
    ship_start_cj(&n, &pool, 2, stored_body(&Uuid::now_v7().to_string(), 1)).await;
    let command = n.key_command(draft.command).await;
    let mut tx = pool.begin().await.unwrap();
    let holder = locks::pid(&mut tx).await;
    let issued = testkit::materialize_native_input_issue_in_tx(
        &mut tx,
        &n.g.f.hub.registry,
        n.control(),
        testkit::NativeOperationKey {
            conversation: n.conversation,
            operation_id: draft.operation,
            command: &command,
        },
        Uuid::now_v7(),
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(issued, Some(testkit::NativeIssueOutcome::Issued));
    let sender = clock_pool(&pool, 1).await;
    let pid = locks::pid(&mut sender.acquire().await.unwrap()).await;
    {
        let replay = ship_start_cj(&n, &sender, 1, stored_body(&n.start.command_id, 2));
        tokio::pin!(replay);
        let blocked = observe_backend(async || {
            sqlx::query_scalar::<_, i32>(
                "select pid from pg_stat_activity where datname=current_database() and pid=$1
                   and wait_event_type='Lock' and wait_event='advisory'
                   and pg_blocking_pids(pid)=array[$2]",
            )
            .bind(pid)
            .bind(holder)
            .fetch_optional(&pool)
            .await
            .unwrap()
        });
        tokio::select! {
            () = &mut replay => panic!("below-head dispute committed ahead of the decision"),
            observed = blocked => assert_eq!(observed, Some(pid)),
        }
        assert!(!start_disputed(&n).await);
        tx.commit().await.unwrap();
        timeout(WAIT, &mut replay).await.unwrap();
    }
    assert!(start_disputed(&n).await);
    assert_after_issue_charge(&n, &draft).await;
    shutdown(n).await;
}

#[tokio::test]
async fn dequeue_wait_unrelated_sj_stop() {
    let pool = testkit::db().await;
    race(pool, Stage::Dequeue, Change::OtherSj).await;
}

// Воспроизводим разрыв между показаниями pg_stat_activity и таблицей замков.
// Только наблюдатель видит пустую метку, только после UPDATE в транзакции
// держателя. Запрос выдачи, очередь ожидания и оба PID настоящие.
#[tokio::test]
async fn issue_still_blocked_without_wait_event_after_mutation() {
    let pool = testkit::db().await;
    sqlx::query("create sequence masked_event")
        .execute(&pool)
        .await
        .unwrap();
    let observers = PgPoolOptions::new()
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query(
                    "create temporary view pg_stat_activity as
                     select datname, datid, pid, application_name, state, query, query_start,
                            xact_start, backend_xid, backend_start, wait_event,
                            case when datname=current_database() and application_name='grant_fixture'
                              and exists (
                                select 1 from pg_locks
                                where pid=any(pg_blocking_pids(a.pid)) and granted
                                  and relation=to_regclass('grant_fixture.sample')
                                  and mode='RowExclusiveLock'
                              ) then (select null::text where nextval('masked_event') > 0)
                              else wait_event_type end as wait_event_type
                       from pg_catalog.pg_stat_activity a",
                )
                .execute(conn)
                .await?;
                Ok(())
            })
        })
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    race(observers, Stage::Issue, Change::Age).await;
    let masked: bool = sqlx::query_scalar("select is_called from masked_event")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        masked,
        "second observation did not exercise the missing event"
    );
}

// Оба запроса ждут один XID с одинаковым текстом, но на разных строках.
// После отката к точке сохранения оба продолжаются. На тех же соединениях
// следующая пара запросов не должна подтвердить предыдущее ожидание.
#[tokio::test]
async fn grant_barrier_distinguishes_rows_and_reused_connections() {
    let pool = testkit::db().await;
    sqlx::query("insert into scope_counters values ('target',0),('other',0)")
        .execute(&pool)
        .await
        .unwrap();
    const LOCK: &str = "select ctid::text from scope_counters where scope=$1 for update";
    let actors = clock_pool(&pool, 2).await;
    let mut target = actors.acquire().await.unwrap();
    let mut other = actors.acquire().await.unwrap();
    let pid = locks::pid(&mut target).await;
    let other_pid = locks::pid(&mut other).await;
    let mut observer = pool.acquire().await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    let holder = locks::pid(&mut tx).await;
    let mut barrier = Barrier {
        tx,
        holder,
        relation: "scope_counters",
        tuple: String::new(),
        query: LOCK,
    };
    let mut previous: Option<GrantWait> = None;
    for _ in 0..2 {
        sqlx::query("savepoint held")
            .execute(&mut *barrier.tx)
            .await
            .unwrap();
        let tuple: String = sqlx::query_scalar(LOCK)
            .bind("target")
            .fetch_one(&mut *barrier.tx)
            .await
            .unwrap();
        barrier.tuple = sqlx::query_scalar(LOCK)
            .bind("other")
            .fetch_one(&mut *barrier.tx)
            .await
            .unwrap();
        let observe = async {
            barrier.arrive(&mut observer, Some(other_pid)).await;
            barrier.tuple = tuple;
            let first = barrier.arrive(&mut observer, Some(pid)).await;
            if let Some(old) = previous.as_ref() {
                assert_eq!(first.pid, old.pid);
                assert_ne!(first.vxid, old.vxid);
                assert_ne!(&first, old);
            }
            barrier.holder = other_pid;
            assert!(barrier.waiter(&mut observer).await.is_none());
            barrier.holder = holder;
            barrier.query = APPEND;
            assert!(barrier.waiter(&mut observer).await.is_none());
            barrier.query = LOCK;
            barrier.confirm(&mut observer, &first).await;
            previous = Some(first);
            sqlx::query("rollback to held")
                .execute(&mut *barrier.tx)
                .await
                .unwrap();
        };
        let (a, b, ()) = tokio::join!(
            sqlx::query(LOCK).bind("target").fetch_one(&mut *target),
            sqlx::query(LOCK).bind("other").fetch_one(&mut *other),
            observe,
        );
        a.unwrap();
        b.unwrap();
        assert!(barrier.waiter(&mut observer).await.is_none());
    }
    barrier.tx.rollback().await.unwrap();
}
