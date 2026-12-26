//! Приём журнала сопровождения (SJ): факты исполнения и сверка, блоки ответа и их
//! хранение, одна транзакция и подтверждение префикса на пакет, порядок блокировок.

use canterlot_hub::{
    executions::{self, StartedExecution},
    grpc::Ingest as _,
    ingest::{Ingest, IngestOutcome, JournalKind},
    model::ExecutionState as State,
    testkit::{self, Seed},
};
use canterlot_proto::worker::v1::{record_body::Body, *};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

struct Run {
    seed: Seed,
    execution: StartedExecution,
    ingest: Ingest,
    journal: Uuid,
    seq: u64,
}
impl Run {
    async fn new(pool: &PgPool) -> Self {
        let seed = testkit::seed(pool).await;
        let execution =
            executions::start(pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
                .await
                .unwrap();
        Self {
            seed,
            execution,
            ingest: Ingest::new(pool.clone()),
            journal: Uuid::now_v7(),
            seq: 0,
        }
    }
    fn batch(&mut self, bodies: Vec<Body>) -> JournalRecords {
        JournalRecords {
            journal_id: self.journal.to_string(),
            records: bodies
                .into_iter()
                .map(|body| {
                    self.seq += 1;
                    JournalRecord {
                        seq: self.seq,
                        body: Some(RecordBody { body: Some(body) }),
                    }
                })
                .collect(),
        }
    }
    async fn send(&mut self, bodies: Vec<Body>) {
        let batch = self.batch(bodies);
        assert_eq!(
            self.ingest
                .apply_batch(
                    self.seed.machine_id,
                    &self.seed.credential_digest(),
                    JournalKind::Sj,
                    &batch
                )
                .await
                .unwrap(),
            IngestOutcome::Committed {
                up_to_seq: self.seq
            }
        );
    }
    fn state(&self, state: &str, outcome: &str) -> Body {
        Body::ExecutionState(ExecutionState {
            execution_id: self.execution.execution_id.to_string(),
            generation: self.execution.generation as u64,
            state: state.into(),
            outcome: outcome.into(),
            ..Default::default()
        })
    }
    fn opened(&self) -> Body {
        Body::JournalOpened(JournalOpened {
            execution_id: self.execution.execution_id.to_string(),
            generation: self.execution.generation as u64,
            supervisor_protocol_version: 1,
        })
    }
    fn report(&self, state: &str, outcome: &str) -> ReconcileReport {
        ReconcileReport {
            executions: vec![ExecutionObservation {
                execution_id: self.execution.execution_id.to_string(),
                generation: self.execution.generation as u64,
                state: state.into(),
                outcome: outcome.into(),
                sj_journal_id: self.journal.to_string(),
                ..Default::default()
            }],
        }
    }
}
fn start(id: Uuid) -> Body {
    Body::BlockStarted(BlockStarted {
        block_id: id.to_string(),
        kind: "text".into(),
        ..Default::default()
    })
}
fn delta(id: Uuid, rev: u64, text: String) -> Body {
    Body::BlockDelta(BlockDelta {
        block_id: id.to_string(),
        base_rev: rev - 1,
        rev,
        append: text,
    })
}

#[tokio::test]
async fn wave2_n2_sj_batch_and_stop_share_lock_order() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    use canterlot_hub::delivery::control;
    use std::time::Duration;
    use tokio::time::{sleep, timeout};

    let mut run = Run::new(&pool).await;
    let block = Uuid::now_v7();
    run.send(vec![
        run.opened(),
        run.state("starting", ""),
        run.state("running", ""),
        start(block),
    ])
    .await;
    sqlx::raw_sql("create function gate_stop_event() returns trigger language plpgsql as $$ begin perform pg_advisory_xact_lock(20927); return new; end $$;
        create trigger gate_stop_event before update on queue_state for each row execute function gate_stop_event()")
        .execute(&pool).await?;
    // Чередование задано замками и одинаково в каждом круге: гейту хватает короткого
    // числа кругов, полные 50 идут в профиле stress.
    for round in 0..u64::from(crate::stress_rounds(50)) {
        sqlx::query("update queue_state set pause_reasons = '[]' where conversation_id = $1")
            .bind(run.seed.conversation_id)
            .execute(&pool)
            .await?;
        let mut gate = pool.acquire().await?;
        sqlx::query("select pg_advisory_lock(20927)")
            .execute(&mut *gate)
            .await?;
        let stop_pool = pool.clone();
        let owner = run.seed.owner_id;
        let conversation = run.seed.conversation_id;
        // Прерывание хода больше не пишет очередь и не участвует в этом порядке блокировок.
        let stop = tokio::spawn(async move {
            control::request_stop_execution(
                &stop_pool,
                owner,
                conversation,
                false,
                &Uuid::now_v7().to_string(),
                Uuid::now_v7(),
            )
            .await
            .map(|_| ())
        });
        timeout(Duration::from_secs(5), async {
            loop {
                if sqlx::query_scalar::<_, bool>("select exists(select 1 from pg_locks l join pg_stat_activity a using(pid) where a.datname = current_database() and l.locktype = 'advisory' and not l.granted)").fetch_one(&pool).await.unwrap() { break; }
                sleep(Duration::from_millis(2)).await;
            }
        }).await.expect("stop did not reach the queue gate");
        let batch = run.batch(vec![
            delta(block, round + 1, "x".into()),
            Body::PhaseChanged(PhaseChanged {
                execution_id: run.execution.execution_id.to_string(),
                phase: "thinking".into(),
                ..Default::default()
            }),
        ]);
        let ingest = Ingest::new(pool.clone());
        let machine = run.seed.machine_id;
        let credential = run.seed.credential_digest();
        let send = tokio::spawn(async move {
            ingest
                .apply_batch(machine, &credential, JournalKind::Sj, &batch)
                .await
        });
        timeout(Duration::from_secs(5), async {
            loop {
                if sqlx::query_scalar::<_, bool>("select exists(select 1 from pg_stat_activity where datname = current_database() and wait_event_type = 'Lock' and query like '%queue_state%' and query like '%for update%' and query not like '%pg_stat_activity%')").fetch_one(&pool).await.unwrap() { break; }
                sleep(Duration::from_millis(2)).await;
            }
        }).await.expect("SJ did not reach its queue lock");
        sqlx::query("select pg_advisory_unlock(20927)")
            .execute(&mut *gate)
            .await?;
        let (stop, send) =
            timeout(Duration::from_secs(5), async { tokio::join!(stop, send) }).await?;
        let stop = stop?;
        let send = send?;
        let deadlocks: i64 = sqlx::query_scalar(
            "select deadlocks from pg_stat_database where datname = current_database()",
        )
        .fetch_one(&pool)
        .await?;
        assert!(
            stop.is_ok() && send.is_ok(),
            "iteration {round}: stop={stop:?}, SJ={send:?}, PostgreSQL deadlocks={deadlocks}"
        );
        assert_eq!(
            send?,
            IngestOutcome::Committed { up_to_seq: run.seq },
            "iteration {round}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn created_can_lose_owner_before_first_sj() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let run = Run::new(&pool).await;
    executions::set_state(
        &pool,
        run.execution.execution_id,
        State::OwnerLost,
        None,
        Uuid::now_v7(),
    )
    .await?;
    let reasons: Value =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id = $1")
            .bind(run.seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert!(
        reasons
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["reason"] == "owner_lost")
    );
    Ok(())
}

#[tokio::test]
async fn reconcile_waits_for_closed_sj_and_applies_owner_lost() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::new(&pool).await;
    run.send(vec![
        run.opened(),
        run.state("starting", ""),
        run.state("running", ""),
    ])
    .await;
    run.ingest
        .reconcile(run.seed.machine_id, &run.report("stopped", "normal_exit"))
        .await?;
    let rejected: i64 =
        sqlx::query_scalar("select count(*) from events where kind = 'execution_fact_rejected'")
            .fetch_one(&pool)
            .await?;
    assert_eq!(rejected, 0);
    let state: String = sqlx::query_scalar("select state from executions where id = $1")
        .bind(run.execution.execution_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(state, "running");
    run.ingest
        .reconcile(run.seed.machine_id, &run.report("owner_lost", ""))
        .await?;
    let state: String = sqlx::query_scalar("select state from executions where id = $1")
        .bind(run.execution.execution_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(state, "owner_lost");
    let reasons: Value =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id = $1")
            .bind(run.seed.conversation_id)
            .fetch_one(&pool)
            .await?;
    assert!(
        reasons
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["reason"] == "owner_lost")
    );
    Ok(())
}

#[tokio::test]
async fn unsuccessful_start_facts_complete_command_with_outcome() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    for (state, outcome) in [
        ("failed", "start_failed"),
        ("stopped", "start_cancelled"),
        ("owner_lost", ""),
    ] {
        let mut run = Run::new(&pool).await;
        let mut facts = vec![run.opened(), run.state("starting", "")];
        if state != "owner_lost" {
            facts.push(run.state("stopping", ""));
        }
        facts.push(run.state(state, outcome));
        run.send(facts).await;
        let (delivery, result): (String, Value) = sqlx::query_as(
            "select delivery_state, coalesce(result, '{}'::jsonb) from commands where id = $1",
        )
        .bind(run.execution.command_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(delivery, "completed", "{state}");
        assert_eq!(
            result["outcome"],
            if outcome.is_empty() {
                "owner_lost"
            } else {
                outcome
            }
        );
    }
    let run = Run::new(&pool).await;
    run.ingest
        .reconcile(run.seed.machine_id, &run.report("owner_lost", ""))
        .await?;
    let (delivery, result): (String, Value) = sqlx::query_as(
        "select delivery_state, coalesce(result, '{}'::jsonb) from commands where id = $1",
    )
    .bind(run.execution.command_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(delivery, "completed");
    assert_eq!(result["outcome"], "owner_lost");
    Ok(())
}

#[tokio::test]
async fn terminal_execution_clears_phase_and_counts_late_phase() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    for (terminal, outcome) in [("stopped", "normal_exit"), ("failed", "start_failed")] {
        let mut run = Run::new(&pool).await;
        let phase = || {
            Body::PhaseChanged(PhaseChanged {
                execution_id: run.execution.execution_id.to_string(),
                phase: "thinking".into(),
                ..Default::default()
            })
        };
        run.send(vec![
            run.opened(),
            run.state("starting", ""),
            phase(),
            run.state("stopping", ""),
            run.state(terminal, outcome),
        ])
        .await;
        let phase: Option<String> =
            sqlx::query_scalar("select phase from executions where id = $1")
                .bind(run.execution.execution_id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(phase, None);
        run.send(vec![Body::PhaseChanged(PhaseChanged {
            execution_id: run.execution.execution_id.to_string(),
            phase: "thinking".into(),
            ..Default::default()
        })])
        .await;
        let phase: Option<String> =
            sqlx::query_scalar("select phase from executions where id = $1")
                .bind(run.execution.execution_id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(phase, None);
        assert_eq!(run.ingest.ignored_record_count(), 1);
        let events: i64 = sqlx::query_scalar(
            "select count(*) from events where execution_id = $1 and kind = 'phase_changed'",
        )
        .bind(run.execution.execution_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(events, 1);
    }
    Ok(())
}

#[tokio::test]
async fn omitted_final_after_revision_gap_stays_incomplete() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::new(&pool).await;
    for text in ["missing middle", "prefix"] {
        let id = Uuid::now_v7();
        let mut facts = vec![];
        if run.seq == 0 {
            facts.push(run.opened());
        }
        facts.extend([
            start(id),
            delta(id, 1, "prefix".into()),
            delta(id, 3, "gap".into()),
            Body::BlockFinal(BlockFinal {
                block_id: id.to_string(),
                rev: 4,
                checksum: canterlot_hub::blocks::checksum(text),
                text_omitted: true,
                ..Default::default()
            }),
        ]);
        run.send(facts).await;
        let (state, reason, content): (String, Option<String>, String) = sqlx::query_as(
            "select state, incomplete_reason, content from blocks where block_id = $1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(state, "incomplete");
        assert_eq!(reason.as_deref(), Some("revision_gap"));
        assert!(content == "prefix");
        let kinds: Vec<String> =
            sqlx::query_scalar("select kind from events where payload->>'block_id' = $1")
                .bind(id.to_string())
                .fetch_all(&pool)
                .await?;
        assert!(kinds.iter().any(|kind| kind == "block_revision_gap"));
        assert!(!kinds.iter().any(|kind| kind == "block_final"));
        assert_eq!(
            kinds
                .iter()
                .filter(|kind| *kind == "block_checksum_mismatch")
                .count(),
            usize::from(text != "prefix")
        );
    }
    Ok(())
}

#[tokio::test]
async fn sj_batch_uses_one_transaction_and_acks_only_its_prefix() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::new(&pool).await;
    sqlx::query("create table record_transactions (tx bigint not null)")
        .execute(&pool)
        .await?;
    sqlx::query("create function record_transaction() returns trigger language plpgsql as $$ begin insert into record_transactions values (txid_current()); if new.kind = 'block_delta' then raise exception 'rejected delta'; end if; return new; end $$").execute(&pool).await?;
    sqlx::query("create trigger record_transaction after insert on events for each row execute function record_transaction()").execute(&pool).await?;
    let id = Uuid::now_v7();
    let records = run.batch(vec![
        run.opened(),
        start(id),
        delta(id, 1, "rolled back".into()),
        start(Uuid::now_v7()),
    ]);
    let ack = run
        .ingest
        .sj_records(
            run.seed.machine_id,
            &run.seed.credential_digest(),
            records.clone(),
        )
        .await?;
    assert_eq!(ack.up_to_seq, 2);
    let cursor: i64 =
        sqlx::query_scalar("select committed_seq from journal_cursors where journal_id = $1")
            .bind(run.journal)
            .fetch_one(&pool)
            .await?;
    assert_eq!(cursor, 2);
    let rev: i64 = sqlx::query_scalar("select rev from blocks where block_id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(rev, 0);
    let transactions: i64 =
        sqlx::query_scalar("select count(distinct tx) from record_transactions")
            .fetch_one(&pool)
            .await?;
    assert_eq!(transactions, 1);
    let poison = run
        .ingest
        .sj_records(run.seed.machine_id, &run.seed.credential_digest(), records)
        .await
        .unwrap_err();
    assert_eq!(poison.code(), tonic::Code::Internal);
    Ok(())
}

#[tokio::test]
async fn sj_successful_batch_has_one_commit_and_cursor_update() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::new(&pool).await;
    sqlx::query("create table record_transactions (tx bigint not null)")
        .execute(&pool)
        .await?;
    sqlx::query("create function record_transaction() returns trigger language plpgsql as $$ begin insert into record_transactions values (txid_current()); return new; end $$").execute(&pool).await?;
    sqlx::query("create trigger record_transaction after insert on events for each row execute function record_transaction()").execute(&pool).await?;
    sqlx::query("create table cursor_updates (n int)")
        .execute(&pool)
        .await?;
    sqlx::query("create function count_cursor_update() returns trigger language plpgsql as $$ begin if new.committed_seq <> old.committed_seq then insert into cursor_updates values (1); end if; return new; end $$").execute(&pool).await?;
    sqlx::query("create trigger count_cursor_update after update on journal_cursors for each row execute function count_cursor_update()").execute(&pool).await?;
    let id = Uuid::now_v7();
    run.send(vec![
        run.opened(),
        start(id),
        delta(id, 1, "one".into()),
        delta(id, 2, "two".into()),
    ])
    .await;
    let transactions: i64 =
        sqlx::query_scalar("select count(distinct tx) from record_transactions")
            .fetch_one(&pool)
            .await?;
    assert_eq!(transactions, 1);
    let updates: i64 = sqlx::query_scalar("select count(*) from cursor_updates")
        .fetch_one(&pool)
        .await?;
    assert_eq!(updates, 1);
    Ok(())
}

/// Цена дельты меряется строками, которые транзакция пакета прочла и записала в таблицах
/// хаба и их TOAST, а не временем: время под нагрузкой хоста скачет, а счётчики
/// `pg_stat_get_xact_*` от нагрузки не зависят. Индексы не считаются: их счётчики включают
/// мёртвые версии горячих строк (`blocks`, `scope_counters`), а сколько их успела убрать
/// фоновая очистка, зависит от нагрузки. Планы тоже не должны меняться по ходу замера:
/// автоанализ под нагрузкой успевает сработать между пакетами, статистика появляется
/// на пустом месте, index/seq-выбор на маленьких таблицах переворачивается, и цена пакета
/// ступенчато растёт ([1532, 1747, 2297, 2297, ...]) при неизменном продукте. Поэтому
/// замер идёт без статистики: автовакуум (а с ним и автоанализ) выключен на всех таблицах,
/// планы одинаковы во всех пакетах. Перезапись накопленного текста или его чтение на
/// каждую дельту всё равно дали бы рост в разы: строки читаются при любом плане.
#[tokio::test]
async fn sj_ingest_cost_does_not_grow_with_block_size() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![run.opened(), start(id)]).await;
    sqlx::query("create unlogged table ingest_cost (tx bigint not null, phase text not null, tuples bigint not null)")
        .execute(&pool)
        .await?;
    let tables: Vec<String> =
        sqlx::query_scalar("select tablename from pg_tables where schemaname = 'public'")
            .fetch_all(&pool)
            .await?;
    for table in &tables {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "alter table {table} set (autovacuum_enabled = false)"
        )))
        .execute(&pool)
        .await?;
    }
    // Ожидающие счётчики backend'а копят и прошлые, ещё не сброшенные транзакции,
    // поэтому цена пакета считается разностью снимков в начале и в конце его транзакции.
    sqlx::query("create function snapshot_ingest_cost(phase text) returns void language sql as $$ insert into ingest_cost select txid_current(), phase, sum(pg_stat_get_xact_tuples_returned(c.oid) + pg_stat_get_xact_tuples_fetched(c.oid) + pg_stat_get_xact_tuples_inserted(c.oid) + pg_stat_get_xact_tuples_updated(c.oid) + pg_stat_get_xact_tuples_deleted(c.oid)) from pg_class c where c.oid >= 16384 and c.relkind in ('r', 't') and c.oid <> 'ingest_cost'::regclass $$")
        .execute(&pool)
        .await?;
    sqlx::query("create function ingest_cost_start() returns trigger language plpgsql as $$ begin if current_setting('ingest_cost.tx', true) is distinct from txid_current()::text then perform set_config('ingest_cost.tx', txid_current()::text, true); perform snapshot_ingest_cost('start'); end if; return null; end $$")
        .execute(&pool)
        .await?;
    sqlx::query("create trigger ingest_cost_start after insert on events for each row execute function ingest_cost_start()")
        .execute(&pool)
        .await?;
    sqlx::query("create function ingest_cost_end() returns trigger language plpgsql as $$ begin perform snapshot_ingest_cost('end'); return null; end $$")
        .execute(&pool)
        .await?;
    sqlx::query("create constraint trigger ingest_cost_end after update on journal_cursors deferrable initially deferred for each row when (new.committed_seq <> old.committed_seq) execute function ingest_cost_end()")
        .execute(&pool)
        .await?;
    let mut random = 0x9e3779b97f4a7c15_u64;
    let bodies: Vec<_> = (1..=1536)
        .map(|rev| {
            let text: String = (0..1024)
                .map(|_| {
                    random ^= random << 13;
                    random ^= random >> 7;
                    random ^= random << 17;
                    (b'!' + (random % 90) as u8) as char
                })
                .collect();
            delta(id, rev, text)
        })
        .collect();
    for chunk in bodies.chunks(256) {
        let batch = run.batch(chunk.to_vec());
        assert_eq!(
            run.ingest
                .apply_batch(
                    run.seed.machine_id,
                    &run.seed.credential_digest(),
                    JournalKind::Sj,
                    &batch
                )
                .await?,
            IngestOutcome::Committed { up_to_seq: run.seq }
        );
    }
    let costs: Vec<i64> = sqlx::query_scalar("select e.tuples - s.tuples from ingest_cost e join ingest_cost s on s.tx = e.tx and s.phase = 'start' where e.phase = 'end' order by e.tx")
        .fetch_all(&pool)
        .await?;
    println!(
        "sj_ingest_cost_does_not_grow_with_block_size: rows per batch of 256 deltas {costs:?}"
    );
    assert_eq!(costs.len(), 6, "one measurement per batch");
    assert!(
        costs.iter().all(|cost| *cost == costs[0]),
        "per-delta cost grew with block size: {costs:?}"
    );
    Ok(())
}

async fn restrict_block_reads(conn: &mut sqlx::PgConnection) -> TestResult {
    // Идентификатор роли состоит только из префикса и hex UUID.
    let role = format!("block_reader_{}", Uuid::now_v7().simple());
    for query in [
        format!("create role {role}"),
        format!("grant usage on schema public to {role}"),
        format!("grant all on all tables in schema public to {role}"),
        format!("revoke select on blocks from {role}"),
        format!(
            "grant select (block_id, execution_id, conversation_id, kind, rev, state, checksum, revision_gap, line_count) on blocks to {role}"
        ),
        format!("set local role {role}"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(query))
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn delta_and_incomplete_need_no_content_select_privilege() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    use canterlot_hub::blocks::{self, ExecutionRef};
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![run.opened(), start(id), delta(id, 1, "first".into())])
        .await;
    let stored: String = sqlx::query_scalar("select content from blocks where block_id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert!(stored.is_empty());
    let mut tx = pool.begin().await?;
    restrict_block_reads(&mut tx).await?;
    let execution = ExecutionRef {
        execution_id: run.execution.execution_id,
        conversation_id: run.seed.conversation_id,
        machine_id: run.seed.machine_id,
    };
    blocks::apply_delta(
        &mut tx,
        &execution,
        &BlockDelta {
            block_id: id.to_string(),
            base_rev: 1,
            rev: 2,
            append: " second".into(),
        },
        Uuid::now_v7(),
    )
    .await?;
    blocks::mark_incomplete(
        &mut tx,
        &execution,
        &BlockIncomplete {
            block_id: id.to_string(),
            rev: 2,
            reason: "interrupted".into(),
        },
        Uuid::now_v7(),
    )
    .await?;
    sqlx::query("reset role").execute(&mut *tx).await?;
    let text = blocks::read_text(&mut tx, id).await?;
    assert!(text == "first second");
    // Закрытый блок держит текст в content, дельты удалены той же транзакцией.
    let count: i64 = sqlx::query_scalar("select count(*) from block_chunks where block_id = $1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    assert_eq!(count, 0);
    tx.rollback().await?;
    let mut conn = pool.acquire().await?;
    assert!(blocks::read_text(&mut conn, id).await? == "first");
    Ok(())
}

#[tokio::test]
async fn journal_close_needs_no_content_or_summary_select_privilege() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    use canterlot_hub::blocks::{self, ExecutionRef};
    let mut run = Run::new(&pool).await;
    let text = Uuid::now_v7();
    let error = Uuid::now_v7();
    let diagnosis = "codex:v1:badRequest";
    run.send(vec![
        run.opened(),
        start(text),
        delta(text, 1, "prefix".into()),
        Body::BlockStarted(BlockStarted {
            block_id: error.to_string(),
            kind: "error".into(),
            summary: diagnosis.into(),
            ..Default::default()
        }),
        delta(error, 1, "failure".into()),
    ])
    .await;
    let execution = ExecutionRef {
        execution_id: run.execution.execution_id,
        conversation_id: run.seed.conversation_id,
        machine_id: run.seed.machine_id,
    };
    let closed = JournalClosed {
        execution_id: execution.execution_id.to_string(),
        generation: run.execution.generation as u64,
        reason: "interrupted".into(),
    };
    let mut tx = pool.begin().await?;
    restrict_block_reads(&mut tx).await?;
    let count = blocks::close_journal(&mut tx, &execution, &closed, Uuid::now_v7()).await?;
    assert_eq!(count, 2);
    sqlx::query("reset role").execute(&mut *tx).await?;
    for (id, content, summary) in [(text, "prefix", None), (error, "failure", Some(diagnosis))] {
        let row: (String, Option<String>) = sqlx::query_as(
            "select content, summary from blocks b
             where block_id=$1 and state='incomplete' and incomplete_reason='interrupted' and rev=1
               and not exists (select 1 from block_chunks c where c.block_id=b.block_id)",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        assert_eq!(row.0, content);
        assert_eq!(row.1.as_deref(), summary);
    }
    tx.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn error_final_checks_the_initial_diagnosis_before_storage_and_broadcast() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::new(&pool).await;
    run.send(vec![run.opened()]).await;
    let valid = "codex:v1:httpConnectionFailed";
    let other = "codex:v1:other";
    let malformed = "codex:v1:CANARY";
    for (initial, summary, expected) in [
        (valid, valid, valid),
        (valid, "codex:v1:badRequest", other),
        (valid, "", other),
        (valid, malformed, other),
        (malformed, valid, other),
        ("legacy", "updated", "updated"),
    ] {
        let id = Uuid::now_v7();
        let finish = |summary: &str| {
            Body::BlockFinal(BlockFinal {
                block_id: id.to_string(),
                rev: 1,
                text: "failure".into(),
                checksum: canterlot_hub::blocks::checksum("failure"),
                summary: summary.into(),
                ..Default::default()
            })
        };
        run.send(vec![
            Body::BlockStarted(BlockStarted {
                block_id: id.to_string(),
                kind: "error".into(),
                summary: initial.into(),
                ..Default::default()
            }),
            finish(summary),
            finish(malformed),
        ])
        .await;
        let stored: String =
            sqlx::query_scalar("select summary from blocks where block_id=$1 and state='final'")
                .bind(id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(stored, expected);
        let events: Vec<Value> = sqlx::query_scalar(
            "select payload from events where payload->>'block_id'=$1 order by scope_seq",
        )
        .bind(id.to_string())
        .fetch_all(&pool)
        .await?;
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["summary"], expected);
        assert!(events.iter().all(|e| !e.to_string().contains("CANARY")));
    }
    Ok(())
}

#[tokio::test]
async fn reconcile_accepts_terminal_only_after_its_bound_sj_is_closed() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::new(&pool).await;
    run.send(vec![
        run.opened(),
        run.state("starting", ""),
        run.state("stopping", ""),
    ])
    .await;
    run.ingest
        .reconcile(run.seed.machine_id, &run.report("stopped", "normal_exit"))
        .await?;
    let state: String = sqlx::query_scalar("select state from executions where id = $1")
        .bind(run.execution.execution_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(state, "stopping");
    run.send(vec![Body::JournalClosed(JournalClosed {
        execution_id: run.execution.execution_id.to_string(),
        generation: run.execution.generation as u64,
        reason: "normal_exit".into(),
    })])
    .await;
    let mut foreign = run.report("stopped", "normal_exit");
    foreign.executions[0].sj_journal_id = Uuid::now_v7().to_string();
    run.ingest.reconcile(run.seed.machine_id, &foreign).await?;
    let state: String = sqlx::query_scalar("select state from executions where id = $1")
        .bind(run.execution.execution_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(state, "stopping");
    run.ingest
        .reconcile(run.seed.machine_id, &run.report("stopped", "normal_exit"))
        .await?;
    let state: String = sqlx::query_scalar("select state from executions where id = $1")
        .bind(run.execution.execution_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(state, "stopped");
    Ok(())
}

#[sqlx::test(migrator = "canterlot_hub::db::MIGRATOR")]
async fn migration_preserves_existing_streaming_and_materialized_text(pool: PgPool) -> TestResult {
    let run = Run::new(&pool).await;
    sqlx::query("drop table block_chunks")
        .execute(&pool)
        .await?;
    sqlx::query("alter table blocks drop column revision_gap")
        .execute(&pool)
        .await?;
    let mut ids = vec![];
    for state in ["streaming", "final", "incomplete"] {
        let id = Uuid::now_v7();
        sqlx::query("insert into blocks (block_id, execution_id, conversation_id, kind, state, rev, content) values ($1, $2, $3, 'text', $4, 7, 'старый текст')")
            .bind(id).bind(run.execution.execution_id).bind(run.seed.conversation_id).bind(state).execute(&pool).await?;
        ids.push(id);
    }
    canterlot_hub::events::append(
        &mut *pool.acquire().await?,
        canterlot_hub::events::NewEvent {
            scope: canterlot_hub::events::Scope::Conversation {
                id: run.seed.conversation_id,
            },
            kind: "block_revision_gap",
            conversation_id: Some(run.seed.conversation_id),
            execution_id: Some(run.execution.execution_id),
            payload: serde_json::json!({"block_id": ids[0]}),
            correlation_id: Uuid::now_v7(),
        },
    )
    .await?;
    sqlx::raw_sql(include_str!("../../migrations/0007_block_chunks.sql"))
        .execute(&pool)
        .await?;
    let mut conn = pool.acquire().await?;
    for id in &ids {
        assert!(canterlot_hub::blocks::read_text(&mut conn, *id).await? == "старый текст");
    }
    let content: String = sqlx::query_scalar("select content from blocks where block_id = $1")
        .bind(ids[0])
        .fetch_one(&mut *conn)
        .await?;
    assert!(content.is_empty());
    let gap: bool = sqlx::query_scalar("select revision_gap from blocks where block_id = $1")
        .bind(ids[0])
        .fetch_one(&mut *conn)
        .await?;
    assert!(gap);
    let chunks: i64 = sqlx::query_scalar("select count(*) from block_chunks")
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!(chunks, 1);
    Ok(())
}

#[tokio::test]
async fn failed_sj_commit_never_acks_a_prefix() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::new(&pool).await;
    sqlx::query("create function reject_commit() returns trigger language plpgsql as $$ begin raise exception 'rejected commit'; end $$").execute(&pool).await?;
    sqlx::query("create constraint trigger reject_commit after insert on events deferrable initially deferred for each row execute function reject_commit()").execute(&pool).await?;
    let mut records = run.batch(vec![
        run.opened(),
        start(Uuid::now_v7()),
        start(Uuid::now_v7()),
    ]);
    records.records[2].body = None;
    let error = run
        .ingest
        .sj_records(run.seed.machine_id, &run.seed.credential_digest(), records)
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Internal);
    let cursors: i64 = sqlx::query_scalar("select count(*) from journal_cursors")
        .fetch_one(&pool)
        .await?;
    let blocks: i64 = sqlx::query_scalar("select count(*) from blocks")
        .fetch_one(&pool)
        .await?;
    assert_eq!(cursors, 0);
    assert_eq!(blocks, 0);
    assert_eq!(run.ingest.ignored_record_count(), 0);
    Ok(())
}

/// Воркер, у которого повреждение журнала унесло уже подтверждённый хвост, выдаёт те же
/// номера заново. Хаб такую запись не применяет и называет расхождение для каждого
/// переиспользованного номера выше точки обрезки; обычный повтор ниже неё событием не
/// считается.
#[tokio::test]
async fn a_reused_committed_sj_seq_is_never_applied() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::new(&pool).await;
    let opened = run.opened();
    run.send(vec![opened, start(Uuid::now_v7()), start(Uuid::now_v7())])
        .await;
    let boundary: (i64, Vec<u8>) = sqlx::query_as(
        "select committed_seq, last_record_digest from journal_cursors where journal_id = $1",
    )
    .bind(run.journal)
    .fetch_one(&pool)
    .await?;
    let reused = Uuid::now_v7();
    // Хранилище машины потеряло хвост после записи 1: номера 2 и 3 выданы заново.
    sqlx::query(
        "insert into journal_losses (journal_id, machine_id, last_intact_seq, committed_seq)
         values ($1, $2, 1, $3)",
    )
    .bind(run.journal)
    .bind(run.seed.machine_id)
    .bind(boundary.0)
    .execute(&pool)
    .await?;
    for seq in [3, 2] {
        run.seq = seq - 1;
        let batch = run.batch(vec![start(reused)]);
        let outcome = run
            .ingest
            .apply_batch(
                run.seed.machine_id,
                &run.seed.credential_digest(),
                JournalKind::Sj,
                &batch,
            )
            .await?;
        assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: 3 });
    }
    let applied: i64 = sqlx::query_scalar("select count(*) from blocks where block_id = $1")
        .bind(reused)
        .fetch_one(&pool)
        .await?;
    assert_eq!(applied, 0);
    let mismatches: Vec<Value> = sqlx::query_scalar(
        "select payload from events where kind = 'journal_record_mismatch'
         order by (payload->>'seq')::bigint",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        mismatches,
        vec![
            serde_json::json!({"journal_id": run.journal, "seq": 2}),
            serde_json::json!({"journal_id": run.journal, "seq": 3}),
        ]
    );
    let kept: (i64, Vec<u8>) = sqlx::query_as(
        "select committed_seq, last_record_digest from journal_cursors where journal_id = $1",
    )
    .bind(run.journal)
    .fetch_one(&pool)
    .await?;
    assert_eq!(kept, boundary);
    Ok(())
}

#[tokio::test]
async fn a_lone_out_of_order_record_leaves_no_cursor_row() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::new(&pool).await;
    let mut batch = run.batch(vec![start(Uuid::now_v7())]);
    batch.records[0].seq = 5;
    let error = run
        .ingest
        .sj_records(run.seed.machine_id, &run.seed.credential_digest(), batch)
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    let cursors: i64 = sqlx::query_scalar("select count(*) from journal_cursors")
        .fetch_one(&pool)
        .await?;
    assert_eq!(cursors, 0, "a gap committed an empty cursor row");
    Ok(())
}

/// Закрытый запрос снимает удержание очереди: диспетчер должен узнать о
/// разблокированном вводе сразу, не дожидаясь пятисекундного обхода.
#[tokio::test]
async fn a_closed_request_wakes_the_dispatcher() -> TestResult {
    use canterlot_hub::delivery::submit::{ContentBlock, SubmitInput, submit_input};
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::new(&pool).await;
    let block = Uuid::now_v7();
    run.send(vec![run.opened(), run.state("running", ""), start(block)])
        .await;
    let request = Uuid::now_v7();
    run.send(vec![Body::RequestOpened(RequestOpened {
        request_id: request.to_string(),
        execution_id: run.execution.execution_id.to_string(),
        generation: run.execution.generation as u64,
        kind: "permission".into(),
        payload_json: Vec::new(),
    })])
    .await;
    submit_input(
        &pool,
        SubmitInput {
            owner_id: run.seed.owner_id,
            conversation_id: run.seed.conversation_id,
            idempotency_key: Uuid::now_v7().to_string(),
            content: vec![ContentBlock::Text {
                text: "behind the request".into(),
            }],
            received_at: chrono::Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await?;
    let (dispatcher, mut triggers) = canterlot_hub::dispatcher::Dispatcher::channel();
    run.ingest = Ingest::new(pool.clone()).with_dispatcher(dispatcher);
    run.send(vec![Body::RequestClosed(RequestClosed {
        request_id: request.to_string(),
        reason: "answered".into(),
    })])
    .await;
    assert_eq!(triggers.try_recv().ok(), Some(run.seed.conversation_id));
    Ok(())
}

/// Прогресс потокового блока доходит до `executions.last_event_at` той же транзакцией
/// журнала: отдельный `max(updated_at)` по блокам в проекторе больше не нужен.
#[tokio::test]
async fn a_streamed_block_updates_the_execution_progress_mark() -> TestResult {
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::new(&pool).await;
    let id = Uuid::now_v7();
    run.send(vec![run.opened(), start(id), delta(id, 1, "token".into())])
        .await;
    let (streamed, block): (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>) =
        sqlx::query_as(
            "select e.last_event_at, b.updated_at from executions e
             join blocks b on b.execution_id=e.id where b.block_id=$1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert!(
        streamed >= block,
        "ingest left stream progress behind the block: {streamed} < {block}"
    );
    Ok(())
}

/// Считает операторы, которые sqlx отправил базе, по его событиям журнала. Подписчик
/// потоковый: тест идёт в однопоточном рантайме, поэтому `db::begin` в отдельной задаче
/// считается на этом же потоке, а параллельные тесты процесса сюда не пишут.
struct QueryCounter(std::sync::Arc<std::sync::Mutex<Vec<String>>>);
impl tracing::Subscriber for QueryCounter {
    fn register_callsite(
        &self,
        _: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::always()
    }
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if event.metadata().target() != "sqlx::query" {
            return;
        }
        struct Sql(Option<String>);
        impl tracing::field::Visit for Sql {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "summary" {
                    self.0 = Some(value.to_owned());
                }
            }
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "summary" {
                    self.0 = Some(format!("{value:?}"));
                }
            }
        }
        let mut sql = Sql(None);
        event.record(&mut sql);
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(sql.0.unwrap_or_else(|| "<unknown>".into()));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// Один токен не должен стоить двух десятков операторов: число закреплено, чтобы рост
/// числа круговых поездок на запись был виден сразу. Пакет без освобождения очереди
/// (дельта) не будит диспетчер; конец исполнения — будит.
#[tokio::test]
async fn a_delta_batch_costs_few_round_trips_and_does_not_wake_the_dispatcher() -> TestResult {
    use canterlot_hub::delivery::submit::{ContentBlock, SubmitInput, submit_input};
    let pool = canterlot_hub::testkit::db().await;
    let mut run = Run::new(&pool).await;
    let (dispatcher, mut triggers) = canterlot_hub::dispatcher::Dispatcher::channel();
    run.ingest = Ingest::new(pool.clone()).with_dispatcher(dispatcher);
    let id = Uuid::now_v7();
    run.send(vec![run.opened(), start(id)]).await;
    submit_input(
        &pool,
        SubmitInput {
            owner_id: run.seed.owner_id,
            conversation_id: run.seed.conversation_id,
            idempotency_key: Uuid::now_v7().to_string(),
            content: vec![ContentBlock::Text {
                text: "next turn".into(),
            }],
            received_at: chrono::Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await?;
    let queries = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let _guard =
        tracing::dispatcher::set_default(&tracing::Dispatch::new(QueryCounter(queries.clone())));
    queries.lock().unwrap().clear();
    let _ = triggers.try_recv();
    run.send(vec![delta(id, 1, "token".into())]).await;
    let statements = queries.lock().unwrap().clone();
    let sent = statements.len();
    assert!(
        triggers.try_recv().is_err(),
        "a delta woke the dispatcher without freeing the queue"
    );
    assert!(
        sent <= 18,
        "{sent} statements for one delta: {statements:#?}"
    );
    run.send(vec![run.state("stopped", "user_stop")]).await;
    assert_eq!(triggers.try_recv().ok(), Some(run.seed.conversation_id));
    Ok(())
}

// ---------------------------------------------------------------- поздняя привязка точки

const LATE_HARNESS: &str = "opencode";
const LATE_NATIVE: &str = "native-opencode-session";
const LATE_CUT: &str = "cut-a";

struct LateTurn {
    command: Uuid,
    input: Uuid,
}

/// Ввод уже передаётся, но ещё не принят: обычная квитанция `InputAccepted` ниже
/// доказывает принятие и открывает ход так же, как это делает настоящий воркер.
async fn late_pending_turn(run: &Run, pool: &PgPool, number: i64) -> LateTurn {
    let command = Uuid::now_v7();
    let input = Uuid::now_v7();
    sqlx::query(
        "insert into commands
           (id,machine_id,conversation_id,execution_id,execution_generation,kind,payload,
            delivery_state,dispatch_attempt,last_status,last_status_rank)
         values($1,$2,$3,$4,$5,'deliver_input','{}'::jsonb,
                'stored_on_machine',1,'transmission_started',2)",
    )
    .bind(command)
    .bind(run.seed.machine_id)
    .bind(run.seed.conversation_id)
    .bind(run.execution.execution_id)
    .bind(run.execution.generation)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into inputs
           (id,conversation_id,owner_id,input_seq,idempotency_key,content,state,command_id,received_at)
         values($1,$2,$3,$4,$5,'[]'::jsonb,'transmitting',$6,now())",
    )
    .bind(input)
    .bind(run.seed.conversation_id)
    .bind(run.seed.owner_id)
    .bind(number)
    .bind(Uuid::now_v7().to_string())
    .bind(command)
    .execute(pool)
    .await
    .unwrap();
    LateTurn { command, input }
}

async fn late_run(pool: &PgPool) -> Run {
    late_run_with(pool, LATE_HARNESS).await
}

async fn late_run_with(pool: &PgPool, harness: &str) -> Run {
    let run = Run::new(pool).await;
    sqlx::query("update conversations set harness=$2,model='opencode-go/pro' where id=$1")
        .bind(run.seed.conversation_id)
        .bind(harness)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("update executions set native_conversation_id=$2 where id=$1")
        .bind(run.execution.execution_id)
        .bind(LATE_NATIVE)
        .execute(pool)
        .await
        .unwrap();
    run
}

fn late_resolved(cut: &str, attempt: u32, execution: Uuid, native: &str) -> ResolvedForkCut {
    ResolvedForkCut {
        cut: Some(ForkCut {
            harness: LATE_HARNESS.into(),
            execution_id: execution.to_string(),
            native_session_id: native.into(),
            cut: cut.into(),
        }),
        dispatch_attempt: attempt,
    }
}

fn late_finished(run: &Run, command: Uuid, cut: Option<ResolvedForkCut>) -> RunFinished {
    RunFinished {
        adopted: false,
        execution_id: run.execution.execution_id.to_string(),
        input_command_id: command.to_string(),
        duration_ms: 1000,
        machine_time_ms: 0,
        context_tokens: 123,
        context_window_tokens: 200_000,
        usage: vec![ModelUsage {
            model: "opencode-go/pro".into(),
            agent: "main".into(),
            input_tokens: 10,
            output_tokens: 20,
            cache_read_tokens: 3,
            cache_write_tokens: 4,
            ..Default::default()
        }],
        git: None,
        end: RunEnd::Completed as i32,
        error_category: String::new(),
        resolved_fork_cut: cut,
    }
}

fn late_accept(turn: &LateTurn, cut: Option<ForkCut>) -> Body {
    Body::InputAccepted(InputAccepted {
        command_id: turn.command.to_string(),
        dispatch_attempt: 1,
        machine_time_ms: 0,
        fork_cut: cut,
    })
}

async fn stored_cut(pool: &PgPool, input: Uuid) -> Option<(String, bool)> {
    sqlx::query_as("select cut,conflicted from input_fork_cuts where input_id=$1")
        .bind(input)
        .fetch_optional(pool)
        .await
        .unwrap()
}

async fn queue_state(pool: &PgPool, conversation: Uuid) -> (String, Option<Uuid>, Value, Value) {
    sqlx::query_as(
        "select run_slot,run_slot_input_id,pause_reasons,hold_reasons
           from queue_state where conversation_id=$1",
    )
    .bind(conversation)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn finish_state(
    pool: &PgPool,
    command: Uuid,
) -> (Option<chrono::DateTime<chrono::Utc>>, i32, i64) {
    sqlx::query_as(
        "select r.finished_at,r.finish_count,
                (select count(*) from run_model_usage u
                  where u.input_command_id=r.input_command_id)
           from runs r where r.input_command_id=$1",
    )
    .bind(command)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn assert_finished(pool: &PgPool, run: &Run, turn: &LateTurn) {
    let finished: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("select finished_at from runs where input_command_id=$1")
            .bind(turn.command)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(finished.is_some(), "valid finish must be stored");
    let usage: i64 =
        sqlx::query_scalar("select count(*) from run_model_usage where input_command_id=$1")
            .bind(turn.command)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(usage, 1, "usage must survive any optional-cut problem");
    let _ = run;
}

#[tokio::test]
async fn a_late_cut_binds_the_finish_of_a_proven_accepted_turn() -> TestResult {
    let pool = testkit::db().await;
    let mut run = late_run(&pool).await;
    run.send(vec![run.opened(), run.state("running", "")]).await;
    let turn = late_pending_turn(&run, &pool, 1).await;
    run.send(vec![late_accept(&turn, None)]).await;
    assert_eq!(stored_cut(&pool, turn.input).await, None);
    run.send(vec![Body::RunFinished(late_finished(
        &run,
        turn.command,
        Some(late_resolved(
            LATE_CUT,
            1,
            run.execution.execution_id,
            LATE_NATIVE,
        )),
    ))])
    .await;
    assert_eq!(
        stored_cut(&pool, turn.input).await,
        Some((LATE_CUT.into(), false))
    );
    assert_finished(&pool, &run, &turn).await;
    Ok(())
}

#[tokio::test]
async fn a_late_cut_refuses_unproven_turns_without_costing_the_finish() -> TestResult {
    let pool = testkit::db().await;
    let mut run = late_run(&pool).await;
    run.send(vec![run.opened(), run.state("running", "")]).await;
    let execution = run.execution.execution_id;

    // Ввод не принят: ход есть, но точки нет.
    let missing = late_pending_turn(&run, &pool, 1).await;
    sqlx::query(
        "insert into runs(input_command_id,execution_id,conversation_id,provider,started_at,exact,account)
         values($1,$2,$3,'opencode',now()-interval '1 second',true,'owner')",
    )
    .bind(missing.command)
    .bind(execution)
    .bind(run.seed.conversation_id)
    .execute(&pool)
    .await?;
    run.send(vec![Body::RunFinished(late_finished(
        &run,
        missing.command,
        Some(late_resolved(LATE_CUT, 1, execution, LATE_NATIVE)),
    ))])
    .await;
    assert_eq!(stored_cut(&pool, missing.input).await, None);
    assert_finished(&pool, &run, &missing).await;

    // Синтетический ход: строки `runs` до финала не было, её создала длительность.
    let synthetic = late_pending_turn(&run, &pool, 2).await;
    run.send(vec![late_accept(&synthetic, None)]).await;
    sqlx::query("delete from runs where input_command_id=$1")
        .bind(synthetic.command)
        .execute(&pool)
        .await?;
    run.send(vec![Body::RunFinished(late_finished(
        &run,
        synthetic.command,
        Some(late_resolved(LATE_CUT, 1, execution, LATE_NATIVE)),
    ))])
    .await;
    assert_eq!(stored_cut(&pool, synthetic.input).await, None);

    // Влитый в ход ввод: его собственная выдача заменена вливанием.
    let steered = late_pending_turn(&run, &pool, 3).await;
    run.send(vec![late_accept(&steered, None)]).await;
    sqlx::query("update commands set result='{\"superseded\":\"accepted\"}'::jsonb where id=$1")
        .bind(steered.command)
        .execute(&pool)
        .await?;
    run.send(vec![Body::RunFinished(late_finished(
        &run,
        steered.command,
        Some(late_resolved(LATE_CUT, 1, execution, LATE_NATIVE)),
    ))])
    .await;
    assert_eq!(stored_cut(&pool, steered.input).await, None);

    // Другая попытка того же ввода.
    let other_attempt = late_pending_turn(&run, &pool, 4).await;
    run.send(vec![late_accept(&other_attempt, None)]).await;
    run.send(vec![Body::RunFinished(late_finished(
        &run,
        other_attempt.command,
        Some(late_resolved(LATE_CUT, 2, execution, LATE_NATIVE)),
    ))])
    .await;
    assert_eq!(stored_cut(&pool, other_attempt.input).await, None);

    // Чужое поколение: команда принадлежит следующему запуску.
    let stale = late_pending_turn(&run, &pool, 5).await;
    run.send(vec![late_accept(&stale, None)]).await;
    sqlx::query("update commands set execution_generation=execution_generation+1 where id=$1")
        .bind(stale.command)
        .execute(&pool)
        .await?;
    run.send(vec![Body::RunFinished(late_finished(
        &run,
        stale.command,
        Some(late_resolved(LATE_CUT, 1, execution, LATE_NATIVE)),
    ))])
    .await;
    assert_eq!(stored_cut(&pool, stale.input).await, None);

    // Откат отгородил исполнение.
    let rewound = late_pending_turn(&run, &pool, 6).await;
    run.send(vec![late_accept(&rewound, None)]).await;
    sqlx::query(
        "insert into conversation_rewinds
           (id,conversation_id,input_id,cut_input_id,from_seq,fence_generation,excerpt,
            restore_text,state,created_seq)
         values($1,$2,$3,$3,0,$4,'','', 'pending',500)",
    )
    .bind(Uuid::now_v7())
    .bind(run.seed.conversation_id)
    .bind(rewound.input)
    .bind(run.execution.generation)
    .execute(&pool)
    .await?;
    run.send(vec![Body::RunFinished(late_finished(
        &run,
        rewound.command,
        Some(late_resolved(LATE_CUT, 1, execution, LATE_NATIVE)),
    ))])
    .await;
    assert_eq!(stored_cut(&pool, rewound.input).await, None);

    assert_finished(&pool, &run, &steered).await;
    assert_finished(&pool, &run, &other_attempt).await;
    assert_finished(&pool, &run, &stale).await;
    assert_finished(&pool, &run, &rewound).await;
    Ok(())
}

#[tokio::test]
async fn a_late_cut_refuses_illegal_proofs_and_stale_duplicates() -> TestResult {
    let pool = testkit::db().await;
    let mut run = late_run(&pool).await;
    run.send(vec![run.opened(), run.state("running", "")]).await;
    let execution = run.execution.execution_id;

    // Неуспешный финал.
    let failed = late_pending_turn(&run, &pool, 1).await;
    run.send(vec![late_accept(&failed, None)]).await;
    let mut fact = late_finished(
        &run,
        failed.command,
        Some(late_resolved(LATE_CUT, 1, execution, LATE_NATIVE)),
    );
    fact.end = RunEnd::Failed as i32;
    run.send(vec![Body::RunFinished(fact)]).await;
    assert_eq!(stored_cut(&pool, failed.input).await, None);
    assert_finished(&pool, &run, &failed).await;

    // Приписанный ход.
    let adopted = late_pending_turn(&run, &pool, 2).await;
    run.send(vec![late_accept(&adopted, None)]).await;
    let mut fact = late_finished(
        &run,
        adopted.command,
        Some(late_resolved(LATE_CUT, 1, execution, LATE_NATIVE)),
    );
    fact.adopted = true;
    run.send(vec![Body::RunFinished(fact)]).await;
    assert_eq!(stored_cut(&pool, adopted.input).await, None);
    assert_finished(&pool, &run, &adopted).await;

    // Вложенное исполнение не совпало с внешним.
    let nested = late_pending_turn(&run, &pool, 3).await;
    run.send(vec![late_accept(&nested, None)]).await;
    run.send(vec![Body::RunFinished(late_finished(
        &run,
        nested.command,
        Some(late_resolved(LATE_CUT, 1, Uuid::now_v7(), LATE_NATIVE)),
    ))])
    .await;
    assert_eq!(stored_cut(&pool, nested.input).await, None);
    assert_finished(&pool, &run, &nested).await;

    // Запись того же ввода сначала пришла без точки: поздний дубль её не выдумывает.
    let duplicate = late_pending_turn(&run, &pool, 4).await;
    run.send(vec![late_accept(&duplicate, None)]).await;
    run.send(vec![Body::RunFinished(late_finished(
        &run,
        duplicate.command,
        None,
    ))])
    .await;
    run.send(vec![Body::RunFinished(late_finished(
        &run,
        duplicate.command,
        Some(late_resolved(LATE_CUT, 1, execution, LATE_NATIVE)),
    ))])
    .await;
    assert_eq!(stored_cut(&pool, duplicate.input).await, None);
    let finishes: i32 =
        sqlx::query_scalar("select finish_count from runs where input_command_id=$1")
            .bind(duplicate.command)
            .fetch_one(&pool)
            .await?;
    assert_eq!(finishes, 1, "the duplicate must not replay the finish");

    // Чужой SJ той же машины приносит финал своего старого исполнения.
    let other = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,2,'stopped')",
    )
    .bind(other)
    .bind(run.seed.conversation_id)
    .execute(&pool)
    .await?;
    let foreign = late_pending_turn(&run, &pool, 5).await;
    run.send(vec![late_accept(&foreign, None)]).await;
    let batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: vec![
            JournalRecord {
                seq: 1,
                body: Some(RecordBody {
                    body: Some(Body::JournalOpened(JournalOpened {
                        execution_id: other.to_string(),
                        generation: 2,
                        supervisor_protocol_version: 1,
                    })),
                }),
            },
            JournalRecord {
                seq: 2,
                body: Some(RecordBody {
                    body: Some(Body::RunFinished(late_finished(
                        &run,
                        foreign.command,
                        Some(late_resolved(LATE_CUT, 1, execution, LATE_NATIVE)),
                    ))),
                }),
            },
        ],
    };
    assert_eq!(
        run.ingest
            .apply_batch(
                run.seed.machine_id,
                &run.seed.credential_digest(),
                JournalKind::Sj,
                &batch,
            )
            .await
            .unwrap(),
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    assert_eq!(stored_cut(&pool, foreign.input).await, None);
    assert_finished(&pool, &run, &foreign).await;
    Ok(())
}

#[tokio::test]
async fn a_damaged_late_cut_never_cancels_the_finish() -> TestResult {
    let pool = testkit::db().await;
    let mut run = late_run(&pool).await;
    run.send(vec![run.opened(), run.state("running", "")]).await;
    let execution = run.execution.execution_id;

    let mut unknown_harness = late_resolved(LATE_CUT, 1, execution, LATE_NATIVE);
    unknown_harness.cut.as_mut().unwrap().harness = "synthetic".into();
    let mut nul_cut = late_resolved(LATE_CUT, 1, execution, LATE_NATIVE);
    nul_cut.cut.as_mut().unwrap().cut = "cut\0tail".into();
    let mut huge_cut = late_resolved(LATE_CUT, 1, execution, LATE_NATIVE);
    huge_cut.cut.as_mut().unwrap().cut = "x".repeat(64 * 1024);
    let mut empty_native = late_resolved(LATE_CUT, 1, execution, LATE_NATIVE);
    empty_native.cut.as_mut().unwrap().native_session_id.clear();
    let mut broken_execution = late_resolved(LATE_CUT, 1, execution, LATE_NATIVE);
    broken_execution.cut.as_mut().unwrap().execution_id = "not-a-uuid".into();
    let cases = [
        late_resolved(LATE_CUT, 0, execution, LATE_NATIVE),
        late_resolved(LATE_CUT, u32::MAX, execution, LATE_NATIVE),
        unknown_harness,
        nul_cut,
        huge_cut,
        empty_native,
        broken_execution,
    ];
    for (number, cut) in (1i64..).zip(cases) {
        let turn = late_pending_turn(&run, &pool, number).await;
        run.send(vec![late_accept(&turn, None)]).await;
        run.send(vec![Body::RunFinished(late_finished(
            &run,
            turn.command,
            Some(cut),
        ))])
        .await;
        assert_eq!(stored_cut(&pool, turn.input).await, None);
        assert_finished(&pool, &run, &turn).await;
    }
    Ok(())
}

#[tokio::test]
async fn a_second_valid_late_finish_poisons_the_first_cut() -> TestResult {
    let pool = testkit::db().await;
    let mut run = late_run(&pool).await;
    run.send(vec![run.opened(), run.state("running", "")]).await;
    let execution = run.execution.execution_id;
    let turn = late_pending_turn(&run, &pool, 1).await;
    run.send(vec![late_accept(&turn, None)]).await;
    run.send(vec![Body::RunFinished(late_finished(
        &run,
        turn.command,
        Some(late_resolved(LATE_CUT, 1, execution, LATE_NATIVE)),
    ))])
    .await;
    assert_eq!(
        stored_cut(&pool, turn.input).await,
        Some((LATE_CUT.into(), false))
    );
    let before = finish_state(&pool, turn.command).await;
    let queue = queue_state(&pool, run.seed.conversation_id).await;

    // Второй допустимый финал того же ввода с другой точкой, но с новым номером SJ.
    run.send(vec![Body::RunFinished(late_finished(
        &run,
        turn.command,
        Some(late_resolved("cut-b", 1, execution, LATE_NATIVE)),
    ))])
    .await;
    assert_eq!(
        stored_cut(&pool, turn.input).await,
        Some((LATE_CUT.into(), true))
    );
    assert_eq!(
        finish_state(&pool, turn.command).await,
        before,
        "the repeat must not replay the finish or its usage"
    );
    assert_eq!(
        queue_state(&pool, run.seed.conversation_id).await,
        queue,
        "the repeat must not touch the queue"
    );

    // Повтор первой точки после конфликта доверие не возвращает.
    run.send(vec![Body::RunFinished(late_finished(
        &run,
        turn.command,
        Some(late_resolved(LATE_CUT, 1, execution, LATE_NATIVE)),
    ))])
    .await;
    assert_eq!(
        stored_cut(&pool, turn.input).await,
        Some((LATE_CUT.into(), true))
    );
    assert_eq!(finish_state(&pool, turn.command).await, before);
    Ok(())
}

#[tokio::test]
async fn identical_late_replays_do_not_poison() -> TestResult {
    let pool = testkit::db().await;
    let mut run = late_run(&pool).await;
    run.send(vec![run.opened(), run.state("running", "")]).await;
    let execution = run.execution.execution_id;
    let turn = late_pending_turn(&run, &pool, 1).await;
    run.send(vec![late_accept(&turn, None)]).await;
    run.send(vec![Body::RunFinished(late_finished(
        &run,
        turn.command,
        Some(late_resolved(LATE_CUT, 1, execution, LATE_NATIVE)),
    ))])
    .await;
    assert_eq!(
        stored_cut(&pool, turn.input).await,
        Some((LATE_CUT.into(), false))
    );
    let before = finish_state(&pool, turn.command).await;
    for _ in 0..2 {
        run.send(vec![Body::RunFinished(late_finished(
            &run,
            turn.command,
            Some(late_resolved(LATE_CUT, 1, execution, LATE_NATIVE)),
        ))])
        .await;
        assert_eq!(
            stored_cut(&pool, turn.input).await,
            Some((LATE_CUT.into(), false))
        );
        assert_eq!(finish_state(&pool, turn.command).await, before);
    }
    Ok(())
}

#[tokio::test]
async fn invalid_late_replays_cannot_poison_an_existing_cut() -> TestResult {
    let pool = testkit::db().await;
    let mut run = late_run(&pool).await;
    run.send(vec![run.opened(), run.state("running", "")]).await;
    let execution = run.execution.execution_id;
    let turn = late_pending_turn(&run, &pool, 1).await;
    run.send(vec![late_accept(&turn, None)]).await;
    let proof = |run: &Run, cut: &str, attempt: u32, execution: Uuid, native: &str| {
        Body::RunFinished(late_finished(
            run,
            turn.command,
            Some(late_resolved(cut, attempt, execution, native)),
        ))
    };
    run.send(vec![proof(&run, LATE_CUT, 1, execution, LATE_NATIVE)])
        .await;
    let stored = |pool: PgPool, input: Uuid| async move {
        sqlx::query_as::<_, (String, bool)>(
            "select cut,conflicted from input_fork_cuts where input_id=$1",
        )
        .bind(input)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert_eq!(
        stored(pool.clone(), turn.input).await,
        (LATE_CUT.into(), false)
    );

    // Чужой SJ той же машины.
    let other = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,2,'stopped')",
    )
    .bind(other)
    .bind(run.seed.conversation_id)
    .execute(&pool)
    .await?;
    let batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: vec![
            JournalRecord {
                seq: 1,
                body: Some(RecordBody {
                    body: Some(Body::JournalOpened(JournalOpened {
                        execution_id: other.to_string(),
                        generation: 2,
                        supervisor_protocol_version: 1,
                    })),
                }),
            },
            JournalRecord {
                seq: 2,
                body: Some(RecordBody {
                    body: Some(proof(&run, "cut-b", 1, execution, LATE_NATIVE)),
                }),
            },
        ],
    };
    assert_eq!(
        run.ingest
            .apply_batch(
                run.seed.machine_id,
                &run.seed.credential_digest(),
                JournalKind::Sj,
                &batch,
            )
            .await
            .unwrap(),
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    assert_eq!(
        stored(pool.clone(), turn.input).await,
        (LATE_CUT.into(), false)
    );

    // Другая попытка, чужая родная сессия, чужое вложенное исполнение, чужой харнесс и NUL.
    for body in [
        proof(&run, "cut-b", 2, execution, LATE_NATIVE),
        proof(&run, "cut-b", 1, execution, "another-native"),
        proof(&run, "cut-b", 1, Uuid::now_v7(), LATE_NATIVE),
        {
            let mut resolved = late_resolved("cut-b", 1, execution, LATE_NATIVE);
            resolved.cut.as_mut().unwrap().harness = "synthetic".into();
            Body::RunFinished(late_finished(&run, turn.command, Some(resolved)))
        },
        {
            let mut resolved = late_resolved("cut-b", 1, execution, LATE_NATIVE);
            resolved.cut.as_mut().unwrap().cut = "cut\0b".into();
            Body::RunFinished(late_finished(&run, turn.command, Some(resolved)))
        },
    ] {
        run.send(vec![body]).await;
        assert_eq!(
            stored(pool.clone(), turn.input).await,
            (LATE_CUT.into(), false)
        );
    }

    // Отсутствующее поколение не доказывает то же поколение.
    sqlx::query("update commands set execution_generation=null where id=$1")
        .bind(turn.command)
        .execute(&pool)
        .await?;
    run.send(vec![proof(&run, "cut-b", 1, execution, LATE_NATIVE)])
        .await;
    assert_eq!(
        stored(pool.clone(), turn.input).await,
        (LATE_CUT.into(), false)
    );
    sqlx::query("update commands set execution_generation=$2 where id=$1")
        .bind(turn.command)
        .bind(run.execution.generation)
        .execute(&pool)
        .await?;

    // Тот же финал с настоящим поколением и точкой действительно портит первую.
    run.send(vec![proof(&run, "cut-b", 1, execution, LATE_NATIVE)])
        .await;
    assert_eq!(
        stored(pool.clone(), turn.input).await,
        (LATE_CUT.into(), true)
    );
    Ok(())
}

#[tokio::test]
async fn a_first_finish_without_a_cut_never_gets_one_from_a_late_replay() -> TestResult {
    let pool = testkit::db().await;
    let mut run = late_run(&pool).await;
    run.send(vec![run.opened(), run.state("running", "")]).await;
    let execution = run.execution.execution_id;
    let turn = late_pending_turn(&run, &pool, 1).await;
    run.send(vec![late_accept(&turn, None)]).await;
    run.send(vec![Body::RunFinished(late_finished(
        &run,
        turn.command,
        None,
    ))])
    .await;
    assert_eq!(stored_cut(&pool, turn.input).await, None);
    let before = finish_state(&pool, turn.command).await;
    for _ in 0..2 {
        run.send(vec![Body::RunFinished(late_finished(
            &run,
            turn.command,
            Some(late_resolved(LATE_CUT, 1, execution, LATE_NATIVE)),
        ))])
        .await;
        assert_eq!(stored_cut(&pool, turn.input).await, None);
        assert_eq!(finish_state(&pool, turn.command).await, before);
    }
    Ok(())
}

#[tokio::test]
async fn a_null_generation_cannot_open_a_cut() -> TestResult {
    let pool = testkit::db().await;
    let mut run = late_run(&pool).await;
    run.send(vec![run.opened(), run.state("running", "")]).await;
    let execution = run.execution.execution_id;
    let turn = late_pending_turn(&run, &pool, 1).await;
    run.send(vec![late_accept(&turn, None)]).await;
    sqlx::query("update commands set execution_generation=null where id=$1")
        .bind(turn.command)
        .execute(&pool)
        .await?;
    run.send(vec![Body::RunFinished(late_finished(
        &run,
        turn.command,
        Some(late_resolved(LATE_CUT, 1, execution, LATE_NATIVE)),
    ))])
    .await;
    assert_eq!(stored_cut(&pool, turn.input).await, None);
    assert_finished(&pool, &run, &turn).await;
    Ok(())
}

#[tokio::test]
async fn an_early_pi_or_opencode_cut_cannot_open_the_late_channel() -> TestResult {
    let pool = testkit::db().await;
    for harness in ["opencode", "pi"] {
        let mut run = late_run_with(&pool, harness).await;
        run.send(vec![run.opened(), run.state("running", "")]).await;
        let turn = late_pending_turn(&run, &pool, 1).await;
        let early = ForkCut {
            harness: harness.into(),
            execution_id: run.execution.execution_id.to_string(),
            native_session_id: LATE_NATIVE.into(),
            cut: LATE_CUT.into(),
        };
        run.send(vec![late_accept(&turn, Some(early))]).await;
        let state: String = sqlx::query_scalar("select state from inputs where id=$1")
            .bind(turn.input)
            .fetch_one(&pool)
            .await?;
        assert_eq!(state, "accepted");
        assert_eq!(
            stored_cut(&pool, turn.input).await,
            None,
            "{harness} early cut must not open the late channel"
        );
        run.send(vec![Body::RunFinished(late_finished(
            &run,
            turn.command,
            None,
        ))])
        .await;
        assert_eq!(stored_cut(&pool, turn.input).await, None);
        assert_finished(&pool, &run, &turn).await;
    }
    Ok(())
}
