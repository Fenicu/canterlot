//! Автоматическое продолжение после временной ошибки API. Ходы идут настоящим приёмом
//! журнала и квитанциями; задание проверяет историю при срабатывании. Каждый сценарий
//! ревью #538 — отдельный тест.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crate::support::{
    locks::{finishes_without_waiting, pid, waiting_behind},
    task3::{Run, accepted, finished},
};
use canterlot_hub::{
    config::{HubTimers, LimitsConfig, SchedulerConfig},
    conversations::Attributes,
    delivery::{
        ContentBlock, SubmitInput,
        dispatch::{DispatchOutcome, GateInputs, dispatch_next},
        receipts::{InputReceipt, apply_input_receipt, apply_run_finished},
        submit_input, submit_service_note_in_tx,
    },
    dispatcher::Dispatcher,
    scheduler::Scheduler,
    session::Registry,
    session_tools::continuations,
    testkit::{self, Seed},
};
use canterlot_proto::worker::v1::{RunEnd, record_body::Body};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

fn scheduler(pool: &PgPool) -> Scheduler {
    Scheduler::new(
        pool.clone(),
        Dispatcher::channel().0,
        SchedulerConfig::default(),
    )
}

/// Сессия с живым исполнением на доступной машине и приёмом журнала.
struct T {
    pool: PgPool,
    r: Run,
}

#[derive(Debug)]
struct Job {
    state: String,
    run_at: DateTime<Utc>,
    payload: Value,
    result: Option<Value>,
}

impl T {
    async fn new() -> Self {
        let pool = canterlot_hub::testkit::db().await;
        let r = Run::new(&pool).await;
        sqlx::query(
            "update machines set availability='available',availability_at=now() where id=$1",
        )
        .bind(r.seed.machine_id)
        .execute(&pool)
        .await
        .unwrap();
        Self { pool, r }
    }

    fn id(&self) -> Uuid {
        self.r.seed.conversation_id
    }

    fn seed(&self) -> &Seed {
        &self.r.seed
    }

    async fn submit(&self, text: &str) -> Uuid {
        self.submit_origin(text, None).await
    }

    async fn submit_origin(&self, text: &str, origin: Option<Value>) -> Uuid {
        submit_input(
            &self.pool,
            SubmitInput {
                owner_id: self.seed().owner_id,
                conversation_id: self.id(),
                idempotency_key: Uuid::now_v7().to_string(),
                content: vec![ContentBlock::Text { text: text.into() }],
                received_at: Utc::now(),
                correlation_id: Uuid::now_v7(),
                origin,
            },
        )
        .await
        .unwrap()
        .input_id
    }

    async fn dispatch(&self) {
        assert!(matches!(
            dispatch_next(
                &self.pool,
                self.id(),
                GateInputs {
                    machine_available: true,
                    machine_reconciled: true,
                    session_capabilities: vec!["pilot_v1".into()],
                },
                Uuid::now_v7(),
            )
            .await
            .unwrap(),
            DispatchOutcome::Dispatched { .. }
        ));
    }

    async fn command_of(&self, input: Uuid) -> Uuid {
        sqlx::query_scalar("select command_id from inputs where id=$1")
            .bind(input)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn input_of(&self, command: Uuid) -> Uuid {
        sqlx::query_scalar("select id from inputs where command_id=$1")
            .bind(command)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// Ввод владельца, выданный и принятый CLI: ход идёт.
    async fn owner_turn(&mut self) -> Uuid {
        let input = self.submit("работай").await;
        self.dispatch().await;
        let command = self.command_of(input).await;
        self.accept(command).await;
        command
    }

    /// Выдать и принять уже поставленный ввод: начинается его ход.
    async fn run_input(&mut self, input: Uuid) -> Uuid {
        self.dispatch().await;
        let command = self.command_of(input).await;
        self.accept(command).await;
        command
    }

    async fn accept(&mut self, command: Uuid) {
        apply_input_receipt(
            &self.pool,
            command,
            1,
            InputReceipt::Accepted,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        let ms = Utc::now().timestamp_millis();
        self.r.send(vec![accepted(command, ms)]).await;
    }

    /// Конец хода в журнале и квитанция о нём: слот свободен.
    async fn end(&mut self, command: Uuid, end: RunEnd, category: &str, adopted: bool) {
        self.end_at(command, end, category, adopted, Utc::now())
            .await;
    }

    /// Конец хода с названным временем: журнал догнал после обрыва.
    async fn end_at(
        &mut self,
        command: Uuid,
        end: RunEnd,
        category: &str,
        adopted: bool,
        finished_at: DateTime<Utc>,
    ) {
        let ms = finished_at.timestamp_millis();
        let Body::RunFinished(mut fact) = finished(&self.r, command, ms) else {
            unreachable!()
        };
        fact.end = end as i32;
        fact.error_category = category.into();
        fact.adopted = adopted;
        self.r.send(vec![Body::RunFinished(fact)]).await;
        apply_run_finished(
            &self.pool,
            self.r.execution.execution_id,
            command,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
    }

    async fn fail(&mut self, command: Uuid) {
        self.end(command, RunEnd::Failed, "overloaded", false).await;
    }

    async fn jobs(&self) -> Vec<Job> {
        let rows: Vec<(String, DateTime<Utc>, Value, Option<Value>)> = sqlx::query_as(
            "select state,run_at,payload,result from scheduled_jobs
             where conversation_id=$1 and payload->>'action'='continuation'
             order by created_at,id",
        )
        .bind(self.id())
        .fetch_all(&self.pool)
        .await
        .unwrap();
        rows.into_iter()
            .map(|(state, run_at, payload, result)| Job {
                state,
                run_at,
                payload,
                result,
            })
            .collect()
    }

    async fn pending(&self) -> Option<Job> {
        self.jobs()
            .await
            .into_iter()
            .rev()
            .find(|job| job.state == "pending")
    }

    /// Причина, с которой закрылось последнее задание.
    async fn last_reason(&self) -> Option<String> {
        self.jobs().await.last().and_then(|job| {
            job.result
                .as_ref()?
                .get("reason")?
                .as_str()
                .map(str::to_owned)
        })
    }

    async fn tick(&self, at: DateTime<Utc>) {
        scheduler(&self.pool).tick(at).await.unwrap();
    }

    /// Срок ожидающего задания наступил: проход планировщика. Возвращает команду
    /// отправленного продолжения, если оно было.
    async fn fire(&self) -> Option<Uuid> {
        let due = self.pending().await.expect("a pending continuation").run_at;
        let before = self.automatic().await.len();
        self.tick(due).await;
        let after = self.automatic().await;
        (after.len() > before).then(|| after[after.len() - 1])
    }

    /// Отправить продолжение и сразу выдать его CLI: ход начался.
    async fn fire_and_run(&mut self) -> Uuid {
        let command = self.fire().await.expect("the continuation is sent");
        self.dispatch().await;
        self.accept(command).await;
        command
    }

    /// Команды автоматических вводов в порядке очереди.
    async fn automatic(&self) -> Vec<Uuid> {
        sqlx::query_scalar(
            "select command_id from inputs where conversation_id=$1
               and origin->>'kind'='continuation' order by input_seq",
        )
        .bind(self.id())
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    async fn gave_up_notes(&self) -> i64 {
        sqlx::query_scalar(
            "select count(*) from inputs where conversation_id=$1 and service_note
               and idempotency_key like 'continuation-gave-up:%'
               and content->0->>'text' like '[canterlot] No automatic continuation left%'",
        )
        .bind(self.id())
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn note(&self, text: &str) {
        let mut tx = canterlot_hub::db::begin(&self.pool).await.unwrap();
        submit_service_note_in_tx(
            &mut tx,
            &SubmitInput {
                owner_id: self.seed().owner_id,
                conversation_id: self.id(),
                idempotency_key: Uuid::now_v7().to_string(),
                content: vec![ContentBlock::Text { text: text.into() }],
                received_at: Utc::now(),
                correlation_id: Uuid::now_v7(),
                origin: Some(json!({"kind":"event","chain_depth":0})),
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    async fn snapshot(&self) -> Option<continuations::ContinuationView> {
        let mut conn = self.pool.acquire().await.unwrap();
        continuations::snapshot_in_tx(&mut conn, self.id())
            .await
            .unwrap()
    }

    async fn set_enabled(&self, enabled: bool) {
        let mut tx = canterlot_hub::db::begin(&self.pool).await.unwrap();
        continuations::replace_settings_in_tx(
            &mut tx,
            self.seed().owner_id,
            continuations::ContinuationSettings { enabled },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    /// Живой реестр без этой машины: авторитетный уход.
    async fn outage(&self) {
        canterlot_hub::machine_info::project_availability(
            &self.pool,
            &Registry::new(HubTimers::default()),
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        sqlx::query("update machines set availability='available' where id=$1")
            .bind(self.seed().machine_id)
            .execute(&self.pool)
            .await
            .unwrap();
    }
}

fn assert_close(actual: DateTime<Utc>, expected: DateTime<Utc>, what: &str) {
    assert!(
        (actual - expected).num_seconds().abs() <= 5,
        "{what}: due {actual} != {expected}"
    );
}

#[tokio::test]
async fn three_in_a_row_then_one_give_up_note_and_never_a_fourth() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    let mut command = first;
    for (attempt, pause) in [(1, 1), (2, 3), (3, 10)] {
        let job = t.pending().await.expect("scheduled");
        assert_eq!(job.payload["attempt"], attempt, "attempt {attempt}");
        assert_eq!(job.payload["trigger_run_id"], json!(command));
        assert_close(
            job.run_at,
            Utc::now() + TimeDelta::minutes(pause),
            "pause before {attempt}",
        );
        command = t.fire_and_run().await;
        t.fail(command).await;
    }
    assert_eq!(t.automatic().await.len(), 3);
    assert!(t.pending().await.is_none(), "no fourth job");
    assert_eq!(t.gave_up_notes().await, 1);
    assert_eq!(t.snapshot().await.unwrap().state, "exhausted");

    // Тот же ход кончается ещё раз (приписанный запуск): заметка одна, задания нет.
    t.end(command, RunEnd::Failed, "server_error", true).await;
    assert_eq!(t.gave_up_notes().await, 1);
    assert!(t.pending().await.is_none());
    t.tick(Utc::now() + TimeDelta::hours(1)).await;
    assert_eq!(t.automatic().await.len(), 3, "never a fourth send");
}

#[tokio::test]
async fn a_stale_adopted_finish_of_an_earlier_command_cannot_add_a_fourth() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    let a1 = t.fire_and_run().await;
    t.fail(a1).await;
    let a2 = t.fire_and_run().await;
    t.fail(a2).await;
    let a3 = t.fire_and_run().await;

    // Третья попытка уже у модели, а поздние приписанные концы прежних ходов приходят сейчас.
    t.end(a2, RunEnd::Failed, "overloaded", true).await;
    t.end(first, RunEnd::Failed, "overloaded", true).await;
    assert!(
        t.pending().await.is_none(),
        "stale finishes of an older turn schedule nothing"
    );
    assert_eq!(t.automatic().await.len(), 3, "stale finishes send nothing");

    t.fail(a3).await;
    assert!(t.pending().await.is_none());
    assert_eq!(t.gave_up_notes().await, 1);
    t.tick(Utc::now() + TimeDelta::hours(1)).await;
    assert_eq!(t.automatic().await.len(), 3);
}

#[tokio::test]
async fn a_stale_adopted_failure_with_a_newer_owner_input_writes_no_give_up() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    let a1 = t.fire_and_run().await;
    t.fail(a1).await;
    let a2 = t.fire_and_run().await;
    t.fail(a2).await;
    let a3 = t.fire_and_run().await;
    t.end(a3, RunEnd::Completed, "", false).await;

    // Владелец уже продолжил сессию сам, а поздний приписанный отказ третьей
    // попытки приходит после него.
    t.submit("сам продолжу").await;
    t.end(a3, RunEnd::Failed, "overloaded", true).await;
    assert_eq!(t.gave_up_notes().await, 0, "no permanent give-up note");
    assert!(t.pending().await.is_none());
}

#[tokio::test]
async fn a_late_finish_waits_the_first_pause_instead_of_firing_at_once() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    // Журнал догнал через десять минут после конца хода.
    t.end_at(
        first,
        RunEnd::Failed,
        "overloaded",
        false,
        Utc::now() - TimeDelta::minutes(10),
    )
    .await;
    let job = t.pending().await.expect("scheduled");
    assert!(
        job.run_at >= Utc::now() + TimeDelta::seconds(50),
        "the first pause still applies: due {}",
        job.run_at
    );
    assert!(t.automatic().await.is_empty());
}

#[tokio::test]
async fn a_disconnect_during_attempt_three_does_not_reset_the_series() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    let a1 = t.fire_and_run().await;
    t.fail(a1).await;
    let a2 = t.fire_and_run().await;
    t.fail(a2).await;
    let a3 = t.fire_and_run().await;
    // Машина обрывается и возвращается, пока идёт третья попытка.
    t.outage().await;
    t.fail(a3).await;
    assert!(t.pending().await.is_none(), "the count comes from history");
    assert_eq!(t.gave_up_notes().await, 1);
}

#[tokio::test]
async fn a_normal_turn_starts_a_new_series_with_a_new_input() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    let a1 = t.fire_and_run().await;
    t.end(a1, RunEnd::Completed, "", false).await;
    assert!(t.pending().await.is_none());

    let second = t.owner_turn().await;
    t.fail(second).await;
    let job = t.pending().await.unwrap();
    assert_eq!(
        job.payload["attempt"], 1,
        "an owner input starts a new series"
    );
    t.fire_and_run().await;
    let keys: Vec<String> = sqlx::query_scalar(
        "select idempotency_key from inputs where conversation_id=$1
           and origin->>'kind'='continuation' order by input_seq",
    )
    .bind(t.id())
    .fetch_all(&t.pool)
    .await
    .unwrap();
    assert_eq!(
        keys,
        vec![
            format!("continuation:{first}"),
            format!("continuation:{second}")
        ]
    );
}

#[tokio::test]
async fn a_direct_fifo_cancel_of_the_automatic_input_is_not_an_attempt() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    // Ввод встал в очередь, но ещё не выдан: владелец снимает его сам.
    let a1 = t.fire().await.unwrap();
    let input = t.input_of(a1).await;
    canterlot_hub::delivery::control::cancel_input(
        &t.pool,
        t.seed().owner_id,
        input,
        "cancel-automatic",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    // Поздний приписанный отказ первого хода: вмешательство владельца уже в истории.
    t.end(first, RunEnd::Failed, "overloaded", true).await;
    let job = t.pending().await.unwrap();
    assert_eq!(
        job.payload["attempt"], 1,
        "a cancelled input is not an attempt"
    );
    t.fire().await;
    assert_eq!(t.automatic().await.len(), 1);
    assert_eq!(t.last_reason().await.as_deref(), Some("newer_input"));
}

#[tokio::test]
async fn an_owner_message_during_the_wait_stops_the_series() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    assert_eq!(t.snapshot().await.unwrap().state, "pending");
    t.submit("сделай иначе").await;
    assert!(t.snapshot().await.is_none(), "the indicator is derived");
    let cleared: i64 = sqlx::query_scalar(
        "select count(*) from events where conversation_id=$1 and kind='continuation_changed'
           and payload->>'state'='idle' and payload->>'detail'='input'",
    )
    .bind(t.id())
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(cleared, 1, "the chat header hears about it at once");
    assert!(t.fire().await.is_none());
    assert_eq!(t.last_reason().await.as_deref(), Some("newer_input"));
}

#[tokio::test]
async fn an_owner_message_queued_and_cancelled_before_the_delayed_finish_stops_the_series() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    let replacement = t.submit("замена").await;
    canterlot_hub::delivery::control::cancel_input(
        &t.pool,
        t.seed().owner_id,
        replacement,
        "cancel-replacement",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    t.fail(first).await;
    assert!(
        t.pending().await.is_none(),
        "the late finish sees the cancelled replacement"
    );
    assert!(t.automatic().await.is_empty());
}

#[tokio::test]
async fn a_service_note_neither_blocks_nor_counts() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    t.note("[canterlot] alarm").await;
    let a1 = t.fire_and_run().await;
    t.note("[canterlot] another note").await;
    t.fail(a1).await;
    assert_eq!(t.pending().await.unwrap().payload["attempt"], 2);
}

#[tokio::test]
async fn a_nudge_neither_ends_nor_resets_the_series() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    // Толчок до срока снимает ожидающее задание, но не кончает серию.
    let nudge = t
        .submit_origin("проверь", Some(json!({"kind":"nudge","chain_depth":0})))
        .await;
    assert!(t.fire().await.is_none());
    assert_eq!(t.last_reason().await.as_deref(), Some("newer_input"));
    let nudge_command = t.run_input(nudge).await;
    t.fail(nudge_command).await;

    let a1 = t.fire_and_run().await;
    t.fail(a1).await;
    let nudge = t
        .submit_origin("проверь ещё", Some(json!({"kind":"nudge","chain_depth":0})))
        .await;
    assert!(t.fire().await.is_none());
    assert_eq!(t.last_reason().await.as_deref(), Some("newer_input"));
    let nudge_command = t.run_input(nudge).await;
    t.fail(nudge_command).await;

    let a2 = t.fire_and_run().await;
    t.fail(a2).await;
    let a3 = t.fire_and_run().await;
    t.fail(a3).await;
    assert_eq!(t.automatic().await.len(), 3);
    assert_eq!(t.gave_up_notes().await, 1);
    assert!(t.pending().await.is_none(), "never a fourth send");
}

#[tokio::test]
async fn an_interrupt_during_the_wait_or_before_the_delayed_finish_stops_the_series() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    canterlot_hub::delivery::control::request_stop(
        &t.pool,
        t.seed().owner_id,
        t.id(),
        "interrupt-wait",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(t.fire().await.is_none());
    assert_eq!(t.last_reason().await.as_deref(), Some("owner_stop"));

    // Прерывание зафиксировано раньше, чем хаб разобрал конец хода.
    let second = t.owner_turn().await;
    canterlot_hub::delivery::control::request_stop(
        &t.pool,
        t.seed().owner_id,
        t.id(),
        "interrupt-before-finish",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    t.fail(second).await;
    assert!(
        t.pending().await.is_none(),
        "the stop marker covers the delayed finish"
    );
    assert!(t.automatic().await.is_empty());
}

#[tokio::test]
async fn a_stop_during_the_wait_stops_the_series() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    canterlot_hub::delivery::control::request_stop_execution(
        &t.pool,
        t.seed().owner_id,
        t.id(),
        false,
        "stop-wait",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(t.fire().await.is_none());
    assert_eq!(t.last_reason().await.as_deref(), Some("owner_stop"));
}

#[tokio::test]
async fn archive_during_the_wait_stops_the_series() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    canterlot_hub::conversations::update_attributes(
        &t.pool,
        t.seed().owner_id,
        t.id(),
        "archive-wait",
        Attributes {
            archived: Some(true),
            force: true,
            ..Attributes::default()
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(t.fire().await.is_none());
    assert!(matches!(
        t.last_reason().await.as_deref(),
        Some("session_unavailable" | "owner_stop")
    ));
}

#[tokio::test]
async fn archive_then_unarchive_during_the_wait_stops_the_series() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    for archived in [true, false] {
        canterlot_hub::conversations::update_attributes(
            &t.pool,
            t.seed().owner_id,
            t.id(),
            &format!("archive-flip-{archived}"),
            Attributes {
                archived: Some(archived),
                force: archived,
                ..Attributes::default()
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap();
    }
    assert!(t.fire().await.is_none());
    assert_eq!(
        t.last_reason().await.as_deref(),
        Some("session_unavailable")
    );
}

#[tokio::test]
async fn trash_during_the_wait_stops_the_series() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    // Живую сессию корзина не берёт (сначала остановка, а она сама след в истории);
    // отметка корзины проверяется отдельно.
    sqlx::query("update conversations set trashed_at=now() where id=$1")
        .bind(t.id())
        .execute(&t.pool)
        .await
        .unwrap();
    assert!(t.fire().await.is_none());
    assert_eq!(
        t.last_reason().await.as_deref(),
        Some("session_unavailable")
    );
}

// Приём уже остановленного делегата с рабочей копией: уборка идёт заданием,
// `accepted_at` ещё не записан. Обе отметки приёма видны заданию продолжения.
#[tokio::test]
async fn a_worktree_being_removed_stops_the_series() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    sqlx::query(
        "update conversations set worktree=jsonb_build_object('state','removing') where id=$1",
    )
    .bind(t.id())
    .execute(&t.pool)
    .await
    .unwrap();
    assert!(t.fire().await.is_none());
    assert_eq!(t.last_reason().await.as_deref(), Some("accepting"));
}

#[tokio::test]
async fn a_pending_cleanup_job_stops_the_series() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    sqlx::query(
        "insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload)
         values($1,'session_task',$2,$3,now()+interval '1 hour',$4)",
    )
    .bind(Uuid::now_v7())
    .bind(t.seed().owner_id)
    .bind(t.id())
    .bind(json!({"action":"cleanup","conversation_id":t.id(),"force":false}))
    .execute(&t.pool)
    .await
    .unwrap();
    assert!(t.fire().await.is_none());
    assert_eq!(t.last_reason().await.as_deref(), Some("accepting"));
}

#[tokio::test]
async fn a_rewind_during_the_wait_stops_the_series() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    let input = t.input_of(first).await;
    // Ввод из PWA помечен как написанный владельцем: откатить можно только к нему.
    sqlx::query("update inputs set owner_authored=true where id=$1")
        .bind(input)
        .execute(&t.pool)
        .await
        .unwrap();
    let head = {
        let mut conn = t.pool.acquire().await.unwrap();
        canterlot_hub::events::boundary(
            &mut conn,
            &canterlot_hub::events::Scope::Conversation { id: t.id() },
        )
        .await
        .unwrap()
    };
    canterlot_hub::rewinds::create(
        &t.pool,
        t.seed().owner_id,
        t.id(),
        "rewind-wait",
        canterlot_hub::rewinds::CreateRewind {
            input_id: input,
            expected_head_seq: head.to_string(),
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(t.fire().await.is_none());
    assert_eq!(t.last_reason().await.as_deref(), Some("execution_changed"));
}

#[tokio::test]
async fn the_setting_off_or_toggled_after_scheduling_stops_the_series() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    t.set_enabled(false).await;
    assert!(t.fire().await.is_none());
    assert_eq!(t.last_reason().await.as_deref(), Some("disabled"));

    // Выключено и сразу включено снова: старое задание уже не сработает.
    t.set_enabled(true).await;
    let second = t.owner_turn().await;
    t.fail(second).await;
    t.set_enabled(false).await;
    t.set_enabled(true).await;
    assert!(t.fire().await.is_none());
    assert_eq!(t.last_reason().await.as_deref(), Some("disabled"));

    // Выключенная настройка не ставит ни заданий, ни заметки.
    let third = t.owner_turn().await;
    t.set_enabled(false).await;
    t.fail(third).await;
    assert!(t.pending().await.is_none());
}

#[tokio::test]
async fn disabling_while_a_fire_runs_serializes_on_the_settings_row() {
    let mut t = T::new().await;
    t.set_enabled(true).await;
    sqlx::query("update continuation_settings set updated_at=now()-interval '1 hour'")
        .execute(&t.pool)
        .await
        .unwrap();
    let first = t.owner_turn().await;
    t.fail(first).await;
    let due = t.pending().await.unwrap().run_at;

    // Выключение держит строку настройки; срабатывание встаёт за ним и видит итог.
    let mut toggle = t.pool.begin().await.unwrap();
    let holder = pid(&mut toggle).await;
    continuations::replace_settings_in_tx(
        &mut toggle,
        t.seed().owner_id,
        continuations::ContinuationSettings { enabled: false },
    )
    .await
    .unwrap();
    let pool = t.pool.clone();
    let fire = tokio::spawn(async move { scheduler(&pool).tick(due).await.unwrap() });
    waiting_behind(&t.pool, holder, 1).await;
    toggle.commit().await.unwrap();
    fire.await.unwrap();
    assert!(t.automatic().await.is_empty());
    assert_eq!(t.last_reason().await.as_deref(), Some("disabled"));
}

#[tokio::test]
async fn the_first_setting_save_races_a_fire_on_the_inserted_row() {
    let mut t = T::new().await;
    // Строки настройки ещё нет: умолчание включено.
    let first = t.owner_turn().await;
    t.fail(first).await;
    let due = t.pending().await.unwrap().run_at;

    // Первое сохранение вставляет строку и держит её; срабатывание встаёт за ним.
    let mut toggle = t.pool.begin().await.unwrap();
    let holder = pid(&mut toggle).await;
    continuations::replace_settings_in_tx(
        &mut toggle,
        t.seed().owner_id,
        continuations::ContinuationSettings { enabled: false },
    )
    .await
    .unwrap();
    let pool = t.pool.clone();
    let fire = tokio::spawn(async move { scheduler(&pool).tick(due).await.unwrap() });
    waiting_behind(&t.pool, holder, 1).await;
    toggle.commit().await.unwrap();
    fire.await.unwrap();
    assert!(t.automatic().await.is_empty());
    assert_eq!(t.last_reason().await.as_deref(), Some("disabled"));
}

#[tokio::test]
async fn a_short_outage_after_scheduling_drops_the_job() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    // Машина ушла и вернулась до срока.
    t.outage().await;
    assert!(t.fire().await.is_none());
    assert_eq!(t.last_reason().await.as_deref(), Some("machine_offline"));
}

#[tokio::test]
async fn a_derived_weekly_reserve_at_fire_time_stops_the_series() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    // Удержание выводится из лимитов и в очереди не записано.
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_reserve_active)
         values('claude','owner',true)
         on conflict(provider,account) do update set weekly_reserve_active=true",
    )
    .execute(&t.pool)
    .await
    .unwrap();
    assert!(t.fire().await.is_none());
    assert_eq!(t.last_reason().await.as_deref(), Some("queue_held"));
    assert!(t.automatic().await.is_empty());
}

#[tokio::test]
async fn a_disconnect_shorter_than_a_projection_pass_drops_the_job() {
    let mut t = T::new().await;
    let registry = Registry::new(HubTimers::default());
    let lease = registry.connect_for_tests_with_credential(
        t.seed().machine_id,
        &["pilot_v1".to_owned()],
        t.seed().credential_digest(),
    );
    let first = t.owner_turn().await;
    t.fail(first).await;
    // Машина ушла и вернулась между проходами проекции.
    drop(lease);
    let _lease = registry.connect_for_tests_with_credential(
        t.seed().machine_id,
        &["pilot_v1".to_owned()],
        t.seed().credential_digest(),
    );
    canterlot_hub::machine_info::project_availability(&t.pool, &registry, Uuid::now_v7())
        .await
        .unwrap();
    assert!(t.fire().await.is_none());
    assert_eq!(t.last_reason().await.as_deref(), Some("machine_offline"));
}

#[tokio::test]
async fn a_graceful_hub_restart_does_not_drop_the_pending_continuation() {
    let mut t = T::new().await;
    let registry = Registry::new(HubTimers::default());
    let lease = registry.connect_for_tests_with_credential(
        t.seed().machine_id,
        &["pilot_v1".to_owned()],
        t.seed().credential_digest(),
    );
    canterlot_hub::machine_info::project_availability(&t.pool, &registry, Uuid::now_v7())
        .await
        .unwrap();
    let first = t.owner_turn().await;
    t.fail(first).await;
    let due = t.pending().await.unwrap().run_at;

    // Плавная остановка: хабы перестают принимать, потоки кончаются, реестр пуст.
    registry.begin_shutdown();
    drop(lease);
    canterlot_hub::machine_info::project_availability(&t.pool, &registry, Uuid::now_v7())
        .await
        .unwrap();
    let disconnected: Option<DateTime<Utc>> =
        sqlx::query_scalar("select disconnected_at from machines where id=$1")
            .bind(t.seed().machine_id)
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert!(disconnected.is_none(), "shutdown is not a disconnect");

    // Перезапуск: первый проход без реестра пишет `unavailable`, но не обрыв.
    sqlx::query("update machines set availability='unavailable' where id=$1")
        .bind(t.seed().machine_id)
        .execute(&t.pool)
        .await
        .unwrap();
    let restarted_registry = Registry::new(HubTimers::default());
    let restarted =
        scheduler(&t.pool).with_limits(restarted_registry.clone(), LimitsConfig::default());
    restarted.tick(due + TimeDelta::minutes(5)).await.unwrap();
    let job = t.pending().await.expect("the job survives the restart");
    let _lease = restarted_registry.connect_for_tests_with_credential(
        t.seed().machine_id,
        &["pilot_v1".to_owned()],
        t.seed().credential_digest(),
    );
    restarted.tick(job.run_at).await.unwrap();
    assert_eq!(t.automatic().await.len(), 1, "fired once after the restart");
}

#[tokio::test]
async fn an_overdue_job_after_a_hub_restart_waits_for_the_machine() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    let due = t.pending().await.unwrap().run_at;
    // Перезапуск хаба: первый проход без реестра пишет `unavailable`, реестр пуст.
    sqlx::query("update machines set availability='unavailable' where id=$1")
        .bind(t.seed().machine_id)
        .execute(&t.pool)
        .await
        .unwrap();
    let registry = Registry::new(HubTimers::default());
    let restarted = scheduler(&t.pool).with_limits(registry.clone(), LimitsConfig::default());
    restarted.tick(due + TimeDelta::minutes(5)).await.unwrap();
    let job = t
        .pending()
        .await
        .expect("the job survives the unknown machine");
    assert!(job.run_at > due);
    assert!(
        t.automatic().await.is_empty(),
        "not fired on an offline machine"
    );

    let _lease = registry.connect_for_tests_with_credential(
        t.seed().machine_id,
        &["pilot_v1".to_owned()],
        t.seed().credential_digest(),
    );
    restarted.tick(job.run_at).await.unwrap();
    assert_eq!(
        t.automatic().await.len(),
        1,
        "fired once the machine is back"
    );
}

#[tokio::test]
async fn an_overdue_job_gives_up_on_a_machine_that_never_returns() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    let restarted = scheduler(&t.pool)
        .with_limits(Registry::new(HubTimers::default()), LimitsConfig::default());
    for _ in 0..20 {
        let Some(job) = t.pending().await else { break };
        restarted.tick(job.run_at).await.unwrap();
    }
    assert!(t.pending().await.is_none(), "bounded waiting");
    assert!(t.automatic().await.is_empty());
    assert_eq!(
        t.last_reason().await.as_deref(),
        Some("machine_unavailable")
    );
}

#[tokio::test]
async fn only_overloaded_and_server_errors_start_a_series() {
    let mut t = T::new().await;
    for category in [
        "rate_limit",
        "authentication_failed",
        "oauth_org_not_allowed",
        "account_on_hold",
        "billing_error",
        "invalid_request",
        "max_output_tokens",
        "unknown",
        "",
    ] {
        let command = t.owner_turn().await;
        t.end(command, RunEnd::Failed, category, false).await;
        assert!(t.pending().await.is_none(), "{category}");
    }
    let command = t.owner_turn().await;
    t.end(command, RunEnd::Interrupted, "overloaded", false)
        .await;
    assert!(t.pending().await.is_none(), "an interrupted turn");
    let command = t.owner_turn().await;
    t.end(command, RunEnd::Failed, "server_error", false).await;
    assert!(t.pending().await.is_some());
}

#[tokio::test]
async fn an_adopted_turn_end_decides_for_itself() {
    // Успешный приписанный запуск после отказа: ждать больше нечего.
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    t.end(first, RunEnd::Completed, "", true).await;
    assert!(t.snapshot().await.is_none());
    assert!(t.fire().await.is_none());
    assert_eq!(t.last_reason().await.as_deref(), Some("turn_ended_again"));

    // Отказ приписанного запуска после обычного хода начинает серию.
    let second = t.owner_turn().await;
    t.end(second, RunEnd::Completed, "", false).await;
    t.end(second, RunEnd::Failed, "overloaded", true).await;
    assert_eq!(t.pending().await.unwrap().payload["attempt"], 1);
    assert!(t.fire().await.is_some());
}

#[tokio::test]
async fn an_autonomous_turn_in_progress_at_fire_time_gets_no_continuation() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    // CLI уже начал свой ход без слота и без ввода: фаза говорит о работе.
    sqlx::query("update executions set phase='generating' where id=$1")
        .bind(t.r.execution.execution_id)
        .execute(&t.pool)
        .await
        .unwrap();
    assert!(t.fire().await.is_none());
    assert_eq!(t.last_reason().await.as_deref(), Some("turn_in_progress"));
    assert!(t.automatic().await.is_empty());
}

#[tokio::test]
async fn an_owner_input_under_the_queue_does_not_wait_for_a_claimed_job() {
    // Планировщик держит строку задания и ждёт очередь. Ввод владельца под этой очередью
    // читает задания без замков и не встаёт за планировщиком: цикла нет.
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    let due = t.pending().await.unwrap().run_at;

    let mut queue = t.pool.begin().await.unwrap();
    let holder = pid(&mut queue).await;
    sqlx::query("select 1 from queue_state where conversation_id=$1 for update")
        .bind(t.id())
        .execute(&mut *queue)
        .await
        .unwrap();
    let pool = t.pool.clone();
    let fire = tokio::spawn(async move { scheduler(&pool).tick(due).await.unwrap() });
    waiting_behind(&t.pool, holder, 1).await;
    canterlot_hub::delivery::submit_input_in_tx(
        &mut queue,
        &SubmitInput {
            owner_id: t.seed().owner_id,
            conversation_id: t.id(),
            idempotency_key: "owner-under-queue".into(),
            content: vec![ContentBlock::Text {
                text: "сам".into()
            }],
            received_at: Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await
    .unwrap();
    queue.commit().await.unwrap();
    fire.await.unwrap();
    assert!(t.automatic().await.is_empty());
    assert_eq!(t.last_reason().await.as_deref(), Some("newer_input"));
}

#[tokio::test]
async fn deletion_skips_a_claimed_continuation_job_instead_of_waiting() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    let mut claimed = t.pool.begin().await.unwrap();
    sqlx::query(
        "select 1 from scheduled_jobs where conversation_id=$1
           and payload->>'action'='continuation' for update",
    )
    .bind(t.id())
    .execute(&mut *claimed)
    .await
    .unwrap();
    let holder = pid(&mut claimed).await;
    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let pool = t.pool.clone();
    let (owner, id) = (t.seed().owner_id, t.id());
    let dir = tempfile::tempdir().unwrap();
    let (_, store) = testkit::test_blob_store(dir.path());
    let delete = tokio::spawn(async move {
        // Занятое задание удаление пропускает и отвечает «занято», а не ждёт его.
        let _ = canterlot_hub::deletion::delete(
            &pool,
            store.as_ref(),
            owner,
            id,
            "delete-claimed",
            Uuid::now_v7(),
        )
        .await;
        flag.store(true, Ordering::SeqCst);
    });
    finishes_without_waiting(&t.pool, holder, &done).await;
    delete.await.unwrap();
    claimed.rollback().await.unwrap();
}

#[tokio::test]
async fn a_two_machine_outage_does_not_touch_queues_held_by_a_nudge() {
    let mut a = T::new().await;
    let first = a.owner_turn().await;
    a.fail(first).await;
    let pool = a.pool.clone();
    let machine_b = Uuid::now_v7();
    sqlx::query(
        "insert into machines(id,owner_id,name,availability) values($1,$2,'machine-b','available')",
    )
    .bind(machine_b)
    .bind(a.seed().owner_id)
    .execute(&pool)
    .await
    .unwrap();
    let conversation_b = testkit::seed_conversation(&pool, a.seed().owner_id, machine_b).await;

    // Межмашинный толчок держит обе очереди в порядке ID разговоров.
    let mut nudge = pool.begin().await.unwrap();
    let holder = pid(&mut nudge).await;
    let mut ids = [a.id(), conversation_b];
    ids.sort();
    for id in ids {
        sqlx::query("select 1 from queue_state where conversation_id=$1 for update")
            .bind(id)
            .execute(&mut *nudge)
            .await
            .unwrap();
    }
    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let projection_pool = pool.clone();
    let projection = tokio::spawn(async move {
        canterlot_hub::machine_info::project_availability(
            &projection_pool,
            &Registry::new(HubTimers::default()),
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        flag.store(true, Ordering::SeqCst);
    });
    finishes_without_waiting(&pool, holder, &done).await;
    projection.await.unwrap();
    nudge.commit().await.unwrap();
    let gone: i64 = sqlx::query_scalar(
        "select count(*) from machines where owner_id=$1 and disconnected_at is not null",
    )
    .bind(a.seed().owner_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(gone, 2, "both outages are recorded");
    sqlx::query("update machines set availability='available' where owner_id=$1")
        .bind(a.seed().owner_id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(a.fire().await.is_none());
    assert_eq!(a.last_reason().await.as_deref(), Some("machine_offline"));
}

#[tokio::test]
async fn a_superseded_job_publishes_the_newer_pending_view() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    // Приписанный конец того же хода ставит второе задание; первое устарело.
    t.end(first, RunEnd::Failed, "overloaded", true).await;
    let older = t
        .jobs()
        .await
        .into_iter()
        .filter(|job| job.state == "pending")
        .min_by_key(|job| job.run_at)
        .expect("two pending jobs");
    sqlx::query(
        "update scheduled_jobs set run_at=$2 + interval '1 hour'
         where conversation_id=$1 and payload->>'action'='continuation'
           and payload->>'finish'<>$3",
    )
    .bind(t.id())
    .bind(older.run_at)
    .bind(older.payload["finish"].as_str().unwrap_or_default())
    .execute(&t.pool)
    .await
    .unwrap();
    t.tick(older.run_at).await;
    let (state, detail, attempts): (String, Option<String>, i32) = sqlx::query_as(
        "select payload->>'state',payload->>'detail',(payload->>'attempts')::int
         from events where conversation_id=$1 and kind='continuation_changed'
         order by committed_at desc,scope_seq desc limit 1",
    )
    .bind(t.id())
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(state, "pending", "the newer job is still shown");
    assert_eq!(detail.as_deref(), Some("turn_ended_again"));
    assert_eq!(attempts, 0);
}

#[tokio::test]
async fn the_next_owner_message_clears_exhausted_in_the_header() {
    let mut t = T::new().await;
    let first = t.owner_turn().await;
    t.fail(first).await;
    for _ in 0..3 {
        let command = t.fire_and_run().await;
        t.fail(command).await;
    }
    assert_eq!(t.snapshot().await.unwrap().state, "exhausted");
    t.submit("продолжаю сам").await;
    let (state, detail): (String, Option<String>) = sqlx::query_as(
        "select payload->>'state',payload->>'detail'
         from events where conversation_id=$1 and kind='continuation_changed'
         order by committed_at desc,scope_seq desc limit 1",
    )
    .bind(t.id())
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(state, "idle");
    assert_eq!(detail.as_deref(), Some("input"));
    assert!(t.snapshot().await.is_none());
}

#[tokio::test]
async fn the_setting_toggles_over_http() {
    let pool = canterlot_hub::testkit::db().await;
    let (deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let client = canterlot_hub::testkit::TestClient::in_process(canterlot_hub::http::router(
        canterlot_hub::http::AppState::new(deps),
    ))
    .as_owner();
    let read: Value = client
        .send(
            axum::http::Method::GET,
            "/api/v1/continuation-settings",
            None,
            None,
        )
        .await
        .json();
    assert_eq!(read["enabled"], true);
    let off: Value = client
        .send(
            axum::http::Method::PUT,
            "/api/v1/continuation-settings",
            Some("continuation_settings_1"),
            Some(json!({"enabled": false})),
        )
        .await
        .json();
    assert_eq!(off["enabled"], false);
}

impl T {
    async fn replace_execution(&self) {
        use canterlot_hub::{executions, model::ExecutionState};
        for (state, outcome) in [
            (ExecutionState::Stopping, None),
            (ExecutionState::Stopped, Some("normal_exit")),
        ] {
            executions::set_state(
                &self.pool,
                self.r.execution.execution_id,
                state,
                outcome,
                Uuid::now_v7(),
            )
            .await
            .unwrap();
        }
        let started =
            executions::start(&self.pool, self.seed().owner_id, self.id(), Uuid::now_v7())
                .await
                .unwrap();
        for state in [ExecutionState::Starting, ExecutionState::Running] {
            executions::set_state(
                &self.pool,
                started.execution_id,
                state,
                None,
                Uuid::now_v7(),
            )
            .await
            .unwrap();
        }
    }
}

#[tokio::test]
async fn superseded_execution_cannot_schedule_a_delayed_finish() {
    let mut t = T::new().await;
    let command = t.owner_turn().await;
    t.end(command, RunEnd::Completed, "", false).await;
    t.replace_execution().await;
    t.end_at(
        command,
        RunEnd::Failed,
        "server_error",
        true,
        Utc::now() - TimeDelta::minutes(5),
    )
    .await;
    assert!(t.jobs().await.is_empty());
    assert!(t.snapshot().await.is_none());
}

#[tokio::test]
async fn superseded_execution_hides_the_pending_projection() {
    let mut t = T::new().await;
    let command = t.owner_turn().await;
    t.fail(command).await;
    assert_eq!(t.snapshot().await.unwrap().state, "pending");
    t.replace_execution().await;
    assert!(t.snapshot().await.is_none());
    assert!(t.fire().await.is_none());
    assert_eq!(t.last_reason().await.as_deref(), Some("execution_changed"));
}

#[tokio::test]
async fn superseded_execution_cannot_emit_exhaustion() {
    let mut t = T::new().await;
    let mut command = t.owner_turn().await;
    for _ in 0..3 {
        t.fail(command).await;
        command = t.fire_and_run().await;
    }
    t.end(command, RunEnd::Completed, "", false).await;
    t.replace_execution().await;
    t.end(command, RunEnd::Failed, "overloaded", true).await;
    assert_eq!(t.gave_up_notes().await, 0);
    assert!(t.snapshot().await.is_none());
}
