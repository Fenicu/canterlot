//! Рутины: отчёты по расписанию из контекста существующей сессии через скрытую боковую копию.

use crate::support::locks::{assert_free, pid, waiting_behind};
use crate::support::task7::Fixture;

use axum::http::Method;
use canterlot_hub::{
    session::CAPABILITY_SIDE_CHAT_V1,
    testkit::{self, FakeSession},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

fn caps() -> Vec<&'static str> {
    vec![
        "pilot_v1",
        "instructions_v1",
        "session_tools_v1",
        "schedule_precheck_v1",
        CAPABILITY_SIDE_CHAT_V1,
        "run_outcome_v1",
    ]
}

fn session(f: &Fixture) -> FakeSession {
    testkit::fake_session(&f.state.registry, f.seed.machine_id, &caps(), true)
}

fn report_target(conversation_id: Uuid) -> Value {
    json!({"kind": "session_report", "conversation_id": conversation_id})
}

/// Родитель с нативной записью: есть что форкать.
async fn with_native(f: &Fixture) {
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state,native_conversation_id)
         values($1,$2,1,'stopped','parent-native')",
    )
    .bind(Uuid::now_v7())
    .bind(f.seed.conversation_id)
    .execute(&f.pool)
    .await
    .unwrap();
    testkit::seed_recorded_turn(&f.pool, f.seed.conversation_id).await;
}

async fn post_schedule(f: &Fixture, target: Value) -> (u16, Value) {
    let r = f
        .client
        .send(
            Method::POST,
            "/api/v1/schedules",
            Some(&format!("routine-{}", Uuid::now_v7())),
            Some(json!({
                "name": "Стендап",
                "cron": "0 9 * * 1-5",
                "target": target,
                "prompt": "Вчера сделано / Сегодня в планах / Блокеры",
            })),
        )
        .await;
    (r.status.as_u16(), r.json())
}

#[tokio::test]
async fn session_report_target_is_created_for_an_owned_session() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let _session = session(&f);
    let (status, body) = post_schedule(&f, report_target(f.seed.conversation_id)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["target"]["kind"], "session_report");
    assert_eq!(
        body["target"]["conversation_id"],
        f.seed.conversation_id.to_string()
    );
}

// ---------------------------------------------------------------------------
// Запуск отчёта: заявка тика, копия-читатель, карточка в ленте родителя.
// ---------------------------------------------------------------------------

use canterlot_hub::scheduler::Scheduler;
use chrono::{DateTime, TimeDelta, Utc};

const PROMPT: &str = "Вчера сделано / Сегодня в планах / Блокеры";

fn scheduler(f: &Fixture) -> Scheduler {
    Scheduler::new(
        f.pool.clone(),
        f.state.dispatcher.clone(),
        Default::default(),
    )
    .with_limits(f.state.registry.clone(), Default::default())
}

async fn make_schedule(f: &Fixture, name: &str) -> Uuid {
    let r = f
        .client
        .send(
            Method::POST,
            "/api/v1/schedules",
            Some(&format!("routine-{}", Uuid::now_v7())),
            Some(json!({
                "name": name,
                "cron": "0 9 * * 1-5",
                "target": report_target(f.seed.conversation_id),
                "prompt": PROMPT,
            })),
        )
        .await;
    assert_eq!(
        r.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    r.json::<Value>()["id"].as_str().unwrap().parse().unwrap()
}

async fn make_due(pool: &PgPool, schedule: Uuid, at: DateTime<Utc>) {
    sqlx::query("update schedules set next_fire_at=$2 where id=$1")
        .bind(schedule)
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
}

async fn latest_run(pool: &PgPool, schedule: Uuid) -> Uuid {
    sqlx::query_scalar(
        "select id from schedule_runs where schedule_id=$1 order by created_at desc limit 1",
    )
    .bind(schedule)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn run_state(pool: &PgPool, run: Uuid) -> (String, Value) {
    sqlx::query_as("select state,detail from schedule_runs where id=$1")
        .bind(run)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn wait_run(pool: &PgPool, run: Uuid, expected: &str) -> Value {
    for _ in 0..20_000 {
        let (state, detail) = run_state(pool, run).await;
        if state == expected {
            return detail;
        }
        tokio::task::yield_now().await;
    }
    let (state, detail) = run_state(pool, run).await;
    panic!("run never reached {expected}: {state}, {detail}");
}

/// Срабатывание расписания: тик заявляет запуск, приёмка доводит его до `started`.
async fn fire(f: &Fixture, schedule: Uuid) -> Uuid {
    let now = Utc::now();
    make_due(&f.pool, schedule, now - TimeDelta::seconds(30)).await;
    scheduler(f).tick(now).await.unwrap();
    let run = latest_run(&f.pool, schedule).await;
    wait_run(&f.pool, run, "started").await;
    run
}

async fn copies(pool: &PgPool, parent: Uuid) -> Vec<(Uuid, String)> {
    sqlx::query_as("select id, side_kind from conversations where side_of=$1 order by id")
        .bind(parent)
        .fetch_all(pool)
        .await
        .unwrap()
}

#[derive(sqlx::FromRow)]
struct Card {
    id: Uuid,
    state: String,
    title: String,
    body: Option<String>,
    dismiss_reason: Option<String>,
    copy_id: Option<Uuid>,
}

async fn cards(pool: &PgPool, schedule: Uuid) -> Vec<Card> {
    sqlx::query_as(
        "select id,state,title,body,dismiss_reason,copy_id
           from routine_reports where schedule_id=$1 order by created_at,id",
    )
    .bind(schedule)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn open_cards(pool: &PgPool, schedule: Uuid) -> Vec<Card> {
    cards(pool, schedule)
        .await
        .into_iter()
        .filter(|card| card.dismiss_reason.is_none())
        .collect()
}

/// Запись хода копии в `runs`: `finished` — ход закончился штатно (`run_finished`),
/// `forced` — исполнение умерло посреди хода, и строку закрыл переход исполнения.
async fn record_copy_run(pool: &PgPool, copy: Uuid, finished: bool, forced: bool) {
    let execution: Uuid = sqlx::query_scalar(
        "select id from executions where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(copy)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into runs(input_command_id,execution_id,conversation_id,provider,finished_at,
                          duration_ms,forced_close,outcome,last_block_seq)
         select i.command_id,$2,$1,'claude',case when $3 then clock_timestamp() end,
                case when $3 then 1000 end,$4,case when $3 and not $4 then 'completed' end,
                case when $3 then coalesce((select max(created_seq) from blocks
                                             where conversation_id=$1),0) end
           from inputs i where i.conversation_id=$1 and i.command_id is not null
         on conflict do nothing",
    )
    .bind(copy)
    .bind(execution)
    .bind(finished)
    .bind(forced)
    .execute(pool)
    .await
    .unwrap();
}

/// Копия отчёта в тесте: ход «закончился» ответом `answer` (как после `run_finished`).
async fn finish_copy_turn(pool: &PgPool, copy: Uuid, answer: &str) {
    let execution: Uuid = match sqlx::query_scalar(
        "select id from executions where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(copy)
    .fetch_optional(pool)
    .await
    .unwrap()
    {
        Some(id) => id,
        None => {
            let id = Uuid::now_v7();
            sqlx::query("insert into executions(id,conversation_id,generation,state) values($1,$2,1,'running')")
                .bind(id)
                .bind(copy)
                .execute(pool)
                .await
                .unwrap();
            id
        }
    };
    sqlx::query("update inputs set state='accepted' where conversation_id=$1")
        .bind(copy)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "update queue_state set run_slot='free',run_slot_input_id=null,run_slot_attempt=null
          where conversation_id=$1",
    )
    .bind(copy)
    .execute(pool)
    .await
    .unwrap();
    // Промежуточная реплика и итоговый ответ: отчётом становится последний текст.
    for (seq, text) in [(1_i64, "Смотрю журнал…"), (2, answer)] {
        sqlx::query(
            "insert into blocks(block_id,execution_id,conversation_id,kind,state,rev,content,created_seq)
             values($1,$2,$3,'text','final',1,$4,$5)",
        )
        .bind(Uuid::now_v7())
        .bind(execution)
        .bind(copy)
        .bind(text)
        .bind(1000 + seq)
        .execute(pool)
        .await
        .unwrap();
    }
    record_copy_run(pool, copy, true, false).await;
}

async fn sweep(f: &Fixture) {
    scheduler(f).tick(Utc::now()).await.unwrap();
}

/// Воркер подтвердил остановку копии: исполнения закончились, строки можно убирать.
async fn worker_stops_copies(pool: &PgPool) {
    sqlx::query(
        "update executions set state='stopped'
          where state in ('created','starting','running','stopping')
            and conversation_id in (select id from conversations where side_kind='report')",
    )
    .execute(pool)
    .await
    .unwrap();
}

/// Пока откат родителя не засеян, копия отчёта не форкается: форк унёс бы либо откаченный
/// разговор, либо пустую новую сессию.
/// Копия отчёта тоже `read_only`: без песочницы Codex запуск отказывает, копии нет.
#[tokio::test]
async fn a_codex_report_is_refused_without_the_sandbox() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let _session = session(&f);
    with_native(&f).await;
    let schedule = make_schedule(&f, "Стендап").await;
    sqlx::query("update conversations set harness='codex' where id=$1")
        .bind(f.seed.conversation_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,images,settings_midsession,
                                       permission_modes,models,sandbox_unavailable)
         values($1,'codex','codex','Codex',true,true,'[\"bypass\"]','[]','bwrap_namespace_denied')",
    )
    .bind(f.seed.machine_id)
    .execute(&pool)
    .await
    .unwrap();
    let now = Utc::now();
    make_due(&pool, schedule, now - TimeDelta::seconds(30)).await;
    scheduler(&f).tick(now).await.unwrap();
    let run = latest_run(&pool, schedule).await;
    let detail = wait_run(&pool, run, "failed").await;
    assert_eq!(detail["reason"], "codex_sandbox_unavailable", "{detail}");
    assert!(copies(&pool, f.seed.conversation_id).await.is_empty());
}

#[tokio::test]
async fn a_report_waits_while_the_parent_rewind_is_not_seeded() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let _session = session(&f);
    with_native(&f).await;
    let rewind = Uuid::now_v7();
    sqlx::query(
        "insert into conversation_rewinds
           (id,conversation_id,input_id,cut_input_id,from_seq,fence_generation,excerpt,
            restore_text,state,created_seq)
         values($1,$2,$3,$3,1,1,'','','pending',2)",
    )
    .bind(rewind)
    .bind(f.seed.conversation_id)
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    let schedule = make_schedule(&f, "Стендап").await;
    fire(&f, schedule).await;
    let made = copies(&pool, f.seed.conversation_id).await;
    assert_eq!(made.len(), 1);
    let copy = made[0].0;
    let starts = || async {
        sqlx::query_scalar::<_, Value>(
            "select payload from commands where conversation_id=$1 and kind='start_execution'",
        )
        .bind(copy)
        .fetch_all(&pool)
        .await
        .unwrap()
    };
    assert!(starts().await.is_empty());
    canterlot_hub::side::sweep(&pool, Utc::now()).await.unwrap();
    assert!(starts().await.is_empty());
    assert_eq!(open_cards(&pool, schedule).await[0].state, "pending");

    sqlx::query(
        "insert into executions(id,conversation_id,generation,state,native_conversation_id)
         values($1,$2,2,'stopped','seeded-native')",
    )
    .bind(Uuid::now_v7())
    .bind(f.seed.conversation_id)
    .execute(&pool)
    .await
    .unwrap();
    testkit::seed_recorded_turn(&pool, f.seed.conversation_id).await;
    sqlx::query("update conversation_rewinds set state='seeded' where id=$1")
        .bind(rewind)
        .execute(&pool)
        .await
        .unwrap();
    canterlot_hub::side::sweep(&pool, Utc::now()).await.unwrap();
    let started = starts().await;
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["fork_from_native"], "seeded-native");
}

/// Откат, ещё не зафиксированный к приёмке отчёта: приёмка берёт строку родителя `for update`
/// и поэтому видит его только после фиксации и копию не форкает.
#[tokio::test]
async fn a_report_admission_waits_for_a_concurrent_rewind() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let _session = session(&f);
    with_native(&f).await;
    let schedule = make_schedule(&f, "Стендап").await;
    let mut rewind = pool.begin().await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(f.seed.conversation_id)
        .execute(&mut *rewind)
        .await
        .unwrap();
    sqlx::query("select id from conversations where id=$1 for no key update")
        .bind(f.seed.conversation_id)
        .execute(&mut *rewind)
        .await
        .unwrap();
    sqlx::query(
        "insert into conversation_rewinds
           (id,conversation_id,input_id,cut_input_id,from_seq,fence_generation,excerpt,
            restore_text,state,created_seq)
         values($1,$2,$3,$3,1,1,'','','pending',2)",
    )
    .bind(Uuid::now_v7())
    .bind(f.seed.conversation_id)
    .bind(Uuid::now_v7())
    .execute(&mut *rewind)
    .await
    .unwrap();
    let release = async {
        // Приёмка упёрлась в замок отката.
        for _ in 0..200_000 {
            let blocked: bool = sqlx::query_scalar(
                "select exists(select 1 from pg_stat_activity
                  where datname=current_database() and wait_event_type='Lock')",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::task::yield_now().await;
        }
        rewind.commit().await.unwrap();
    };
    tokio::join!(fire(&f, schedule), release);
    let made = copies(&pool, f.seed.conversation_id).await;
    assert_eq!(made.len(), 1);
    let starts: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='start_execution'",
    )
    .bind(made[0].0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(starts, 0);
}

#[tokio::test]
async fn run_makes_a_pending_card_then_the_report_then_deletes_the_copy() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let _session = session(&f);
    with_native(&f).await;
    let schedule = make_schedule(&f, "Стендап").await;
    let run = fire(&f, schedule).await;

    // Идёт сбор: карточка уже в ленте, копия работает.
    let pending = open_cards(&pool, schedule).await;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].state, "pending");
    assert!(
        pending[0].title.starts_with("Стендап · "),
        "{}",
        pending[0].title
    );
    let made = copies(&pool, f.seed.conversation_id).await;
    assert_eq!(made.len(), 1);
    assert_eq!(made[0].1, "report");
    let copy = made[0].0;
    let (_, detail) = run_state(&pool, run).await;
    assert_eq!(detail["report"]["state"], "pending", "{detail}");

    // Ход копии кончился: отчёт — её последний ответ.
    finish_copy_turn(&pool, copy, "Вчера: релиз. Сегодня: ревью. Блокеров нет.").await;
    sweep(&f).await;
    let ready = open_cards(&pool, schedule).await;
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].id, pending[0].id);
    assert_eq!(ready[0].state, "ready");
    assert_eq!(
        ready[0].body.as_deref(),
        Some("Вчера: релиз. Сегодня: ревью. Блокеров нет.")
    );
    let (state, detail) = run_state(&pool, run).await;
    assert_eq!(state, "started");
    assert_eq!(detail["report"]["state"], "ready");
    assert_eq!(
        detail["report"]["text"],
        "Вчера: релиз. Сегодня: ревью. Блокеров нет."
    );

    // Копии заказана остановка; когда воркер её подтверждает, следующий проход удаляет строки.
    let stops: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='stop_execution'",
    )
    .bind(copy)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(stops >= 1, "copy stop was not ordered");
    worker_stops_copies(&pool).await;
    sweep(&f).await;
    assert!(copies(&pool, f.seed.conversation_id).await.is_empty());
    assert!(cards(&pool, schedule).await[0].copy_id.is_none());
}

// ---------------------------------------------------------------------------
// «Завершить»: идемпотентно, событием, текст остаётся в истории запусков.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Пуш «{имя} готов»: один на отчёт, по настройкам владельца, без пуша за ожидание.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Отказы: упавшая копия, нет нативной записи, пределы времени. Карточка с ошибкой
// и запуск `failed` с причиной; копия убирается.
// ---------------------------------------------------------------------------

/// Родитель — Codex с рабочей песочницей: отчёт принимается, а отчёт машины о песочнице
/// потом меняет сам тест.
async fn codex_parent(f: &Fixture) {
    sqlx::query("update conversations set harness='codex' where id=$1")
        .bind(f.seed.conversation_id)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,images,settings_midsession,
                                       permission_modes,models,sandbox_unavailable)
         values($1,'codex','codex','Codex',true,true,'[\"bypass\"]','[]','')",
    )
    .bind(f.seed.machine_id)
    .execute(&f.pool)
    .await
    .unwrap();
}

async fn card_error(pool: &PgPool, schedule: Uuid) -> (String, Option<String>) {
    sqlx::query_as("select state,error from routine_reports where schedule_id=$1")
        .bind(schedule)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Копия ждала отката родителя, а песочница пропала: отказ хаба при запуске виден карточке
/// сразу, без двух часов ожидания и без чужой причины.
#[tokio::test]
async fn a_report_copy_refused_for_the_sandbox_fails_the_card_at_once() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let _session = session(&f);
    with_native(&f).await;
    codex_parent(&f).await;
    let rewind = Uuid::now_v7();
    sqlx::query(
        "insert into conversation_rewinds
           (id,conversation_id,input_id,cut_input_id,from_seq,fence_generation,excerpt,
            restore_text,state,created_seq)
         values($1,$2,$3,$3,1,1,'','','pending',2)",
    )
    .bind(rewind)
    .bind(f.seed.conversation_id)
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    let schedule = make_schedule(&f, "Стендап").await;
    fire(&f, schedule).await;
    assert_eq!(open_cards(&pool, schedule).await[0].state, "pending");

    sqlx::query("update machine_harnesses set sandbox_unavailable='bwrap_namespace_denied'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state,native_conversation_id)
         values($1,$2,2,'stopped','seeded-native')",
    )
    .bind(Uuid::now_v7())
    .bind(f.seed.conversation_id)
    .execute(&pool)
    .await
    .unwrap();
    testkit::seed_recorded_turn(&pool, f.seed.conversation_id).await;
    sqlx::query("update conversation_rewinds set state='seeded' where id=$1")
        .bind(rewind)
        .execute(&pool)
        .await
        .unwrap();
    canterlot_hub::side::sweep(&pool, Utc::now()).await.unwrap();
    sweep(&f).await;
    let (state, error) = card_error(&pool, schedule).await;
    assert_eq!(state, "failed");
    assert_eq!(error.as_deref(), Some("codex_sandbox_unavailable"));
}

/// Воркер отказал запуску копии из-за песочницы: исход исполнения называет причину карточки.
#[tokio::test]
async fn a_report_copy_refused_by_the_worker_for_the_sandbox_names_that_reason() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let _session = session(&f);
    with_native(&f).await;
    let schedule = make_schedule(&f, "Стендап").await;
    fire(&f, schedule).await;
    let copy = copies(&pool, f.seed.conversation_id).await[0].0;
    sqlx::query(
        "update executions set state='failed',outcome='codex_sandbox_unavailable'
          where conversation_id=$1",
    )
    .bind(copy)
    .execute(&pool)
    .await
    .unwrap();
    sweep(&f).await;
    let (state, error) = card_error(&pool, schedule).await;
    assert_eq!(state, "failed");
    assert_eq!(error.as_deref(), Some("codex_sandbox_unavailable"));
}

/// Любой другой отказ запуска копии остаётся общим сбоем копии.
#[tokio::test]
async fn a_report_copy_that_failed_for_another_reason_stays_a_copy_failure() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let _session = session(&f);
    with_native(&f).await;
    let schedule = make_schedule(&f, "Стендап").await;
    fire(&f, schedule).await;
    let copy = copies(&pool, f.seed.conversation_id).await[0].0;
    sqlx::query(
        "update executions set state='failed',outcome='start_rejected' where conversation_id=$1",
    )
    .bind(copy)
    .execute(&pool)
    .await
    .unwrap();
    sweep(&f).await;
    let (state, error) = card_error(&pool, schedule).await;
    assert_eq!(state, "failed");
    assert_eq!(error.as_deref(), Some("copy_failed"));
}

// ---------------------------------------------------------------------------
// Допуск: перекрытие и лимиты пропускают запуск, не оставляя ни карточки, ни копии.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Уборка: текст отчёта живёт в истории запусков 30 дней.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Агент родителя карточки не видит: она не ввод и не блок, в доставку не попадает.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Контракт событий: настоящие события карточки укладываются в events.schema.json.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Уборка копий: порядок замков, отказ по одной копии, потерянные исполнения.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Удаление родителя и пересечение запусков.
// ---------------------------------------------------------------------------

/// Удаление расписания убирает копии всех карточек одной транзакцией. Все их очереди берутся
/// до первого события: разбор лимитов держит очередь копии и пишет в тот же общий журнал.
#[tokio::test]
async fn deleting_a_schedule_takes_every_copy_before_announcing_any() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let _session = session(&f);
    with_native(&f).await;
    let schedule = make_schedule(&f, "Стендап").await;
    fire(&f, schedule).await;
    let first = cards(&pool, schedule).await.remove(0);
    // Вторая карточка с готовым отчётом и своей копией, ещё не убранной.
    let (card, copy) = (Uuid::now_v7(), Uuid::now_v7());
    sqlx::query(
        "insert into conversations(id,owner_id,machine_id,harness,workdir,title,side_of,side_kind)
         select $1,owner_id,machine_id,harness,workdir,title,side_of,'report'
           from conversations where id=$2",
    )
    .bind(copy)
    .bind(first.copy_id.unwrap())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("insert into queue_state(conversation_id,hold_reasons) values($1,'[]')")
        .bind(copy)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into routine_reports(id,owner_id,conversation_id,schedule_id,copy_id,title,state,
                                     dismissed_at,dismiss_reason)
         select $1,owner_id,conversation_id,schedule_id,$2,title,'ready',clock_timestamp(),'owner'
           from routine_reports where id=$3",
    )
    .bind(card)
    .bind(copy)
    .bind(first.id)
    .execute(&pool)
    .await
    .unwrap();
    worker_stops_copies(&pool).await;
    sqlx::query("update journal_cursors set closed=true")
        .execute(&pool)
        .await
        .unwrap();

    let list = format!("owner:{}:conversations", f.seed.owner_id);
    let mut limits = pool.begin().await.unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(copy)
        .execute(&mut *limits)
        .await
        .unwrap();
    let holder = pid(&mut limits).await;
    let revision: i64 = sqlx::query_scalar("select revision from schedules where id=$1")
        .bind(schedule)
        .fetch_one(&pool)
        .await
        .unwrap();
    let removal = canterlot_hub::schedules::delete(
        &pool,
        f.seed.owner_id,
        schedule,
        "delete-schedule",
        revision,
        Uuid::now_v7(),
    );
    let probe = async {
        waiting_behind(&pool, holder, 1).await;
        assert_free(
            &mut limits,
            "select scope from scope_counters where scope=$1 for update nowait",
            list.clone(),
        )
        .await;
        limits.commit().await.unwrap();
    };
    let (removed, ()) = tokio::join!(removal, probe);
    removed.unwrap();
    assert!(copies(&pool, f.seed.conversation_id).await.is_empty());
}

/// Счётчик ленты родителя берётся раньше общего счётчика списка, как в пересчёте активности:
/// сначала снимаются все карточки, потом удаляются копии. Иначе удаление копии старой
/// карточки занимает список, а снятие следующей ждёт ленту, которую держит пересчёт.
#[tokio::test]
async fn deleting_a_schedule_dismisses_every_card_before_removing_any_copy() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let _session = session(&f);
    with_native(&f).await;
    let parent = f.seed.conversation_id;
    let schedule = make_schedule(&f, "Стендап").await;
    fire(&f, schedule).await;
    // Старая карточка уже снята, но её остановленная копия ещё не убрана.
    let old = cards(&pool, schedule).await.remove(0);
    sqlx::query(
        "update routine_reports set state='ready',dismissed_at=clock_timestamp(),
           dismiss_reason='owner' where id=$1",
    )
    .bind(old.id)
    .execute(&pool)
    .await
    .unwrap();
    worker_stops_copies(&pool).await;
    sqlx::query("update journal_cursors set closed=true")
        .execute(&pool)
        .await
        .unwrap();
    // Следующая карточка открыта: её снятие пишет в ленту родителя.
    sqlx::query(
        "insert into routine_reports(id,owner_id,conversation_id,schedule_id,title,state)
         select $1,owner_id,conversation_id,schedule_id,title,'ready'
           from routine_reports where id=$2",
    )
    .bind(Uuid::now_v7())
    .bind(old.id)
    .execute(&pool)
    .await
    .unwrap();
    // Пересчёту есть что опубликовать и в ленту, и в список.
    sqlx::query("update conversation_derived set unread_count=999 where conversation_id=$1")
        .bind(parent)
        .execute(&pool)
        .await
        .unwrap();
    let revision: i64 = sqlx::query_scalar("select revision from schedules where id=$1")
        .bind(schedule)
        .fetch_one(&pool)
        .await
        .unwrap();

    let mut feed = pool.begin().await.unwrap();
    canterlot_hub::events::lock_scope(
        &mut feed,
        &canterlot_hub::events::Scope::Conversation { id: parent },
    )
    .await
    .unwrap();
    let holder = pid(&mut feed).await;
    let thresholds = canterlot_hub::activity::Thresholds::from(
        &canterlot_hub::config::ActivityConfig::default(),
    );
    let refresh =
        canterlot_hub::activity::refresh(&pool, parent, Utc::now(), &thresholds, Uuid::now_v7());
    let removal = async {
        // Пересчёт встаёт за счётчиком ленты первым.
        waiting_behind(&pool, holder, 1).await;
        canterlot_hub::schedules::delete(
            &pool,
            f.seed.owner_id,
            schedule,
            "delete-schedule",
            revision,
            Uuid::now_v7(),
        )
        .await
    };
    let list = format!("owner:{}:conversations", f.seed.owner_id);
    let probe = async {
        waiting_behind(&pool, holder, 2).await;
        assert_free(
            &mut feed,
            "select scope from scope_counters where scope=$1 for update nowait",
            list.clone(),
        )
        .await;
        feed.commit().await.unwrap();
    };
    let (refreshed, removed, ()) = tokio::join!(refresh, removal, probe);
    refreshed.unwrap();
    removed.unwrap();
    assert!(copies(&pool, parent).await.is_empty());
    assert!(open_cards(&pool, schedule).await.is_empty());
}

/// Отчёт идёт на подтверждённой модели родителя: ожидающая смена её не меняет, а
/// модель без подписки не ждёт красного окна харнесса.
#[tokio::test]
async fn session_report_runs_on_the_confirmed_model_and_ignores_the_harness_window() {
    use canterlot_hub::limits::{self, DataConfidence, Observation, ObservationSource, Window};

    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool.clone()).await;
    let _session = session(&f);
    with_native(&f).await;
    let parent = f.seed.conversation_id;
    sqlx::query(
        "insert into machine_harnesses
            (machine_id,harness,provider,title,account,models,permission_modes,settings_midsession)
         values($1,'opencode','opencode','OpenCode','owner',$2,'[\"bypass\"]'::jsonb,true)
         on conflict (machine_id,harness) do update set
            models=excluded.models, permission_modes=excluded.permission_modes",
    )
    .bind(f.seed.machine_id)
    .bind(json!([
        {"id": "opencode-go/deepseek-v4.1-flash", "title": "Go", "efforts": ["low", "high"]},
        {"id": "anthropic/claude-opus-4-8", "title": "API", "efforts": ["low", "high"]},
    ]))
    .execute(&pool)
    .await
    .unwrap();
    // Родитель на модели без подписки; ожидающая смена на Go копию не касается.
    sqlx::query(
        "update conversations set harness='opencode',model='anthropic/claude-opus-4-8',
                effort='low',permission_mode='bypass',
                pending_settings='{\"model\":\"opencode-go/deepseek-v4.1-flash\"}'::jsonb
          where id=$1",
    )
    .bind(parent)
    .execute(&pool)
    .await
    .unwrap();
    let now = Utc::now();
    let mut tx = pool.begin().await.unwrap();
    limits::record_observation_in_tx(
        &mut tx,
        f.seed.owner_id,
        &Observation {
            provider: "opencode".into(),
            account: "owner".into(),
            window: Window::Weekly,
            used_permille: 990,
            resets_at: Some(now + TimeDelta::days(2)),
            observed_at: now,
            source: ObservationSource::Session,
            data_confidence: DataConfidence::Exact,
            machine_id: f.seed.machine_id,
            execution_id: None,
        },
        now,
        &Default::default(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let schedule = make_schedule(&f, "Отчёт на модели без подписки").await;
    fire(&f, schedule).await;
    let copy: (String, String) = sqlx::query_as(
        "select model,pending_settings::text from conversations
          where side_of=$1 and side_kind='report'",
    )
    .bind(parent)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        copy.0, "anthropic/claude-opus-4-8",
        "the copy runs on the confirmed model"
    );
    assert_eq!(
        copy.1, "{}",
        "the copy does not carry the parent's pending switch"
    );
}
