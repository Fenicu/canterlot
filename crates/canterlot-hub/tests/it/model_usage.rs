//! Сводка расхода моделей владельца: живые ходы, архив после удаления,
//! одноразовый перенос старых недатированных свёрток (миграция 0184).

use canterlot_hub::{
    attachments::BlobStore,
    deletion,
    model_usage::{self, ModelUsageReport},
    testkit,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

use crate::support::locks::{pid, waiting_behind};

fn at(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

struct Fx {
    pool: PgPool,
    owner: Uuid,
    other: Uuid,
    machine: Uuid,
    other_machine: Uuid,
    blobs: Arc<dyn BlobStore>,
    _dir: tempfile::TempDir,
}

impl Fx {
    async fn new(pool: PgPool) -> Self {
        let seed = testkit::seed(&pool).await;
        let other = Uuid::now_v7();
        let other_machine = Uuid::now_v7();
        sqlx::query("insert into owners(id) values($1)")
            .bind(other)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'other')")
            .bind(other_machine)
            .bind(other)
            .execute(&pool)
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (_, blobs) = testkit::test_blob_store(dir.path());
        Self {
            pool,
            owner: seed.owner_id,
            other,
            machine: seed.machine_id,
            other_machine,
            blobs,
            _dir: dir,
        }
    }

    async fn conversation(
        &self,
        owner: Uuid,
        machine: Uuid,
        parent: Option<Uuid>,
        side_of: Option<Uuid>,
        depth: i32,
    ) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "insert into conversations(id,owner_id,machine_id,harness,workdir,
                parent_conversation_id,side_of,spawn_depth)
             values($1,$2,$3,'synthetic','/tmp/w',$4,$5,$6)",
        )
        .bind(id)
        .bind(owner)
        .bind(machine)
        .bind(parent)
        .bind(side_of)
        .bind(depth)
        .execute(&self.pool)
        .await
        .unwrap();
        sqlx::query("insert into queue_state(conversation_id,hold_reasons) values($1,'[]')")
            .bind(id)
            .execute(&self.pool)
            .await
            .unwrap();
        id
    }

    async fn own(&self) -> Uuid {
        self.conversation(self.owner, self.machine, None, None, 0)
            .await
    }

    /// Один ход в момент `started` с одной или несколькими строками моделей/ролей.
    async fn run(
        &self,
        conversation: Uuid,
        machine: Uuid,
        started: DateTime<Utc>,
        rows: &[(&str, &str, i64, i64, i64, i64)],
    ) {
        sqlx::query(
            "insert into executions(id,conversation_id,generation,state,outcome)
             values($1,$2,1,'stopped','user_stop') on conflict(conversation_id,generation) do nothing",
        )
        .bind(Uuid::now_v7())
        .bind(conversation)
        .execute(&self.pool)
        .await
        .unwrap();
        let execution: Uuid = sqlx::query_scalar(
            "select id from executions where conversation_id=$1 order by generation desc limit 1",
        )
        .bind(conversation)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        let command = Uuid::now_v7();
        sqlx::query(
            "insert into commands(id,machine_id,conversation_id,execution_id,
                execution_generation,kind,payload,delivery_state)
             values($1,$2,$3,$4,1,'deliver_input','{}','completed')",
        )
        .bind(command)
        .bind(machine)
        .bind(conversation)
        .bind(execution)
        .execute(&self.pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into runs(input_command_id,execution_id,conversation_id,started_at,finished_at)
             values($1,$2,$3,$4,$4)",
        )
        .bind(command)
        .bind(execution)
        .bind(conversation)
        .bind(started)
        .execute(&self.pool)
        .await
        .unwrap();
        for (model, agent, input, output, cache_read, cache_write) in rows {
            sqlx::query(
                "insert into run_model_usage(input_command_id,model,agent,input_tokens,
                    output_tokens,cache_read_tokens,cache_write_tokens)
                 values($1,$2,$3,$4,$5,$6,$7)",
            )
            .bind(command)
            .bind(model)
            .bind(agent)
            .bind(input)
            .bind(output)
            .bind(cache_read)
            .bind(cache_write)
            .execute(&self.pool)
            .await
            .unwrap();
        }
    }

    async fn report(
        &self,
        owner: Uuid,
        range: Option<(DateTime<Utc>, DateTime<Utc>)>,
    ) -> ModelUsageReport {
        model_usage::read(&self.pool, owner, range).await.unwrap()
    }

    async fn delete(&self, id: Uuid) {
        deletion::delete(
            &self.pool,
            &*self.blobs,
            self.owner,
            id,
            &format!("delete-model-usage-{id}"),
            Uuid::now_v7(),
        )
        .await
        .unwrap();
    }
}

fn row<'a>(report: &'a ModelUsageReport, model: &str) -> Option<&'a model_usage::ModelUsageRow> {
    report.models.iter().find(|row| row.model == model)
}

fn assert_row(report: &ModelUsageReport, model: &str, want: (&str, &str, &str, &str)) {
    let row = row(report, model).unwrap_or_else(|| panic!("no model {model} in {report:?}"));
    assert_eq!(
        (
            row.input_tokens.as_str(),
            row.output_tokens.as_str(),
            row.cache_read_tokens.as_str(),
            row.cache_write_tokens.as_str()
        ),
        want,
        "model {model}"
    );
}

#[tokio::test]
async fn live_report_owner_scope_ranges_and_exactness() {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await;
    let conv = f.own().await;
    let foreign = f
        .conversation(f.other, f.other_machine, None, None, 0)
        .await;
    f.run(
        conv,
        f.machine,
        at("2026-01-01T10:00:30Z"),
        &[
            ("prov/model-a", "main", 250, 20, 40, 10),
            ("prov/model-a", "sidekick", 0, 0, 0, 0),
        ],
    )
    .await;
    f.run(
        conv,
        f.machine,
        at("2026-01-01T10:00:59Z"),
        &[("prov/big", "main", 9_007_199_254_740_993, 1, 0, 0)],
    )
    .await;
    f.run(
        conv,
        f.machine,
        at("2026-01-01T10:01:00Z"),
        &[("prov/big", "main", 9_007_199_254_740_993, 2, 0, 0)],
    )
    .await;
    // Пустой id модели и только кэш — настоящая строка; все нули — нет.
    f.run(
        conv,
        f.machine,
        at("2026-01-01T09:59:00Z"),
        &[("", "main", 0, 0, 7, 0), ("prov/zero", "main", 0, 0, 0, 0)],
    )
    .await;
    f.run(
        foreign,
        f.other_machine,
        at("2026-01-01T10:00:30Z"),
        &[("prov/model-a", "main", 999_999, 999, 0, 0)],
    )
    .await;

    let report = f.report(f.owner, None).await;
    assert!(!report.has_undated_usage);
    assert_eq!(report.models.len(), 3, "{report:?}");
    assert_row(&report, "prov/model-a", ("250", "20", "40", "10"));
    assert_row(&report, "prov/big", ("18014398509481986", "3", "0", "0"));
    assert_row(&report, "", ("0", "0", "7", "0"));
    let encoded = serde_json::to_value(&report).unwrap();
    let big = encoded["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["model"] == "prov/big")
        .unwrap();
    assert_eq!(big["input_tokens"], json!("18014398509481986"));

    // Границы: начало включительно, конец исключительно — по started_at живого хода.
    let ranged = f
        .report(
            f.owner,
            Some((at("2026-01-01T10:00:00Z"), at("2026-01-01T10:01:00Z"))),
        )
        .await;
    assert_row(&ranged, "prov/model-a", ("250", "20", "40", "10"));
    assert_row(&ranged, "prov/big", ("9007199254740993", "1", "0", "0"));
    assert!(row(&ranged, "").is_none(), "{ranged:?}");
    assert!(!ranged.has_undated_usage);

    let empty = f
        .report(
            f.owner,
            Some((at("2020-01-01T00:00:00Z"), at("2020-01-02T00:00:00Z"))),
        )
        .await;
    assert!(empty.models.is_empty());
    assert!(!empty.has_undated_usage);

    let foreign_report = f.report(f.other, None).await;
    assert_eq!(foreign_report.models.len(), 1);
    assert_row(&foreign_report, "prov/model-a", ("999999", "999", "0", "0"));
}

async fn deletion_order(bottom_up: bool) {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await;
    let parent = f.own().await;
    let child = f
        .conversation(f.owner, f.machine, Some(parent), None, 1)
        .await;
    let grandchild = f
        .conversation(f.owner, f.machine, Some(child), None, 2)
        .await;
    // Одна минута и одна модель у всех: архив складывается аддитивно в одну бакет-строку.
    for (conv, base) in [(parent, 100), (child, 200), (grandchild, 300)] {
        f.run(
            conv,
            f.machine,
            at("2026-02-01T12:00:10Z"),
            &[("prov/m", "main", base, base / 10, base / 100, 0)],
        )
        .await;
        f.run(
            conv,
            f.machine,
            at("2026-02-01T12:00:50Z"),
            &[("prov/m", "other-role", base, 0, 0, base / 1000)],
        )
        .await;
    }
    let before = f.report(f.owner, None).await;
    assert_row(&before, "prov/m", ("1200", "60", "6", "0"));
    let order = if bottom_up {
        [grandchild, child, parent]
    } else {
        [parent, child, grandchild]
    };
    for id in order {
        f.delete(id).await;
        let after = f.report(f.owner, None).await;
        assert_eq!(after, before, "totals changed after deleting {id}");
        let ranged = f
            .report(
                f.owner,
                Some((at("2026-02-01T12:00:00Z"), at("2026-02-01T12:01:00Z"))),
            )
            .await;
        assert_eq!(ranged.models, before.models);
        let outside = f
            .report(
                f.owner,
                Some((at("2026-02-01T12:01:00Z"), at("2026-02-01T12:02:00Z"))),
            )
            .await;
        assert!(outside.models.is_empty(), "{outside:?}");
    }
    // Повторное удаление не архивирует второй раз.
    let again = deletion::delete(
        &f.pool,
        &*f.blobs,
        f.owner,
        parent,
        "delete-model-usage-repeat",
        Uuid::now_v7(),
    )
    .await;
    assert!(again.is_err(), "{again:?}");
    assert_eq!(f.report(f.owner, None).await, before);
    // В архиве только неидентифицирующие суммы: владелец, минута, модель, четыре счётчика.
    let columns: Vec<String> = sqlx::query_scalar(
        "select column_name from information_schema.columns
          where table_name='model_usage_archive' order by ordinal_position",
    )
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        columns,
        [
            "owner_id",
            "minute",
            "model",
            "input_tokens",
            "output_tokens",
            "cache_read_tokens",
            "cache_write_tokens"
        ]
    );
}

#[tokio::test]
async fn deletion_bottom_up_keeps_totals() {
    deletion_order(true).await;
}

#[tokio::test]
async fn deletion_top_down_keeps_totals() {
    deletion_order(false).await;
}

#[tokio::test]
async fn side_and_accepted_retention_archive_once() {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await;
    let parent = f.own().await;
    let side = f
        .conversation(f.owner, f.machine, None, Some(parent), 0)
        .await;
    let accepted = f
        .conversation(f.owner, f.machine, Some(parent), None, 1)
        .await;
    sqlx::query(
        "update conversations set accepted_at=now()-interval '10 days',
            archived_at=now()-interval '10 days' where id=$1",
    )
    .bind(accepted)
    .execute(&f.pool)
    .await
    .unwrap();
    for (conv, minute, input) in [
        (parent, "08:00", 100),
        (side, "08:01", 200),
        (accepted, "08:02", 400),
    ] {
        f.run(
            conv,
            f.machine,
            at(&format!("2026-03-01T{minute}:15Z")),
            &[("prov/m", "main", input, input / 100, 0, 0)],
        )
        .await;
    }
    let before = f.report(f.owner, None).await;
    assert_row(&before, "prov/m", ("700", "7", "0", "0"));

    deletion::delete_accepted_retained(
        &f.pool,
        None,
        f.owner,
        accepted,
        Utc::now() - chrono::Duration::days(7),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(f.report(f.owner, None).await, before);

    // Корзина родителя уводит копию окончательным удалением; родитель ещё живой для сводки.
    deletion::trash(
        &f.pool,
        f.owner,
        parent,
        "trash-model-usage-parent",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(f.report(f.owner, None).await, before);

    deletion::purge(
        &f.pool,
        &*f.blobs,
        f.owner,
        parent,
        Utc::now() + chrono::Duration::days(1),
        "purge-model-usage-parent",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(f.report(f.owner, None).await, before);
    let ranged = f
        .report(
            f.owner,
            Some((at("2026-03-01T08:01:00Z"), at("2026-03-01T08:02:00Z"))),
        )
        .await;
    assert_row(&ranged, "prov/m", ("200", "2", "0", "0"));
}

#[tokio::test]
async fn archive_rollback_and_foreign_owner_write_nothing() {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await;
    let conv = f.own().await;
    f.run(
        conv,
        f.machine,
        at("2026-04-01T09:00:30Z"),
        &[("prov/m", "main", 10, 1, 0, 0)],
    )
    .await;
    let mut tx = f.pool.begin().await.unwrap();
    model_usage::archive_before_purge_in_tx(&mut tx, f.owner, conv)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    model_usage::archive_before_purge_in_tx(&mut tx, f.other, conv)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let count: i64 = sqlx::query_scalar("select count(*)::bigint from model_usage_archive")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    assert_row(
        &f.report(f.owner, None).await,
        "prov/m",
        ("10", "1", "0", "0"),
    );
    f.delete(conv).await;
    assert_row(
        &f.report(f.owner, None).await,
        "prov/m",
        ("10", "1", "0", "0"),
    );
    let count: i64 = sqlx::query_scalar("select count(*)::bigint from model_usage_archive")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn read_during_blocked_purge_then_after_commit() {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await;
    let conv = f.own().await;
    f.run(
        conv,
        f.machine,
        at("2026-05-01T09:00:30Z"),
        &[("prov/m", "main", 10, 1, 2, 0)],
    )
    .await;
    let before = f.report(f.owner, None).await;
    // Держим строку хода: purge встанет на DELETE FROM runs за этой транзакцией.
    let mut holder = f.pool.begin().await.unwrap();
    sqlx::query("select input_command_id from runs where conversation_id=$1 for update")
        .bind(conv)
        .execute(&mut *holder)
        .await
        .unwrap();
    let holder_pid = pid(&mut holder).await;
    let pool2 = f.pool.clone();
    let blobs = f.blobs.clone();
    let owner = f.owner;
    let task = tokio::spawn(async move {
        deletion::delete(
            &pool2,
            &*blobs,
            owner,
            conv,
            "delete-model-usage-race",
            Uuid::now_v7(),
        )
        .await
    });
    waiting_behind(&f.pool, holder_pid, 1).await;
    // Пока purge заблокирован, читатель видит прежние живые строки и не видит
    // незакоммиченную архивную запись из той же транзакции удаления.
    assert_eq!(f.report(f.owner, None).await, before);
    holder.commit().await.unwrap();
    task.await.unwrap().unwrap();
    assert_eq!(f.report(f.owner, None).await, before);
    let count: i64 = sqlx::query_scalar("select count(*)::bigint from model_usage_archive")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn writer_first_usage_update_archived_once_after_purge_blocks() {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await;
    let conv = f.own().await;
    f.run(
        conv,
        f.machine,
        at("2026-05-02T09:00:30Z"),
        &[("prov/m", "main", 10, 1, 2, 0)],
    )
    .await;
    let before = f.report(f.owner, None).await;
    assert_row(&before, "prov/m", ("10", "1", "2", "0"));
    // Писатель приёма держит курсор журнала, затем очередь — порядок
    // `apply_sj_batch`: удаление берёт их в том же порядке и встанет на курсоре,
    // не успев прочитать расход. Журнальный курсор хода нужен именно для этого замка.
    let execution: Uuid = sqlx::query_scalar(
        "select id from executions where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(conv)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let journal = Uuid::now_v7();
    sqlx::query(
        "insert into journal_cursors(machine_id,journal_id,kind,committed_seq,execution_id)
         values($1,$2,'sj',0,$3)",
    )
    .bind(f.machine)
    .bind(journal)
    .bind(execution)
    .execute(&f.pool)
    .await
    .unwrap();
    let mut writer = f.pool.begin().await.unwrap();
    sqlx::query("select journal_id from journal_cursors where journal_id=$1 for update")
        .bind(journal)
        .execute(&mut *writer)
        .await
        .unwrap();
    sqlx::query(
        "select q.conversation_id from queue_state q where q.conversation_id=$1 for update",
    )
    .bind(conv)
    .execute(&mut *writer)
    .await
    .unwrap();
    // Обновление расхода ещё не закоммичено: удаление обязано увидеть его после коммита.
    sqlx::query(
        "update run_model_usage set input_tokens=70,output_tokens=7,
            cache_read_tokens=5,cache_write_tokens=3
          where input_command_id=(select input_command_id from runs where conversation_id=$1)
            and model='prov/m'",
    )
    .bind(conv)
    .execute(&mut *writer)
    .await
    .unwrap();
    let writer_pid = pid(&mut writer).await;
    let pool2 = f.pool.clone();
    let blobs = f.blobs.clone();
    let owner = f.owner;
    let task = tokio::spawn(async move {
        deletion::delete(
            &pool2,
            &*blobs,
            owner,
            conv,
            "delete-model-usage-writer-first",
            Uuid::now_v7(),
        )
        .await
    });
    // Сигнал — не пауза: реальное удаление встало за курсором писателя.
    waiting_behind(&f.pool, writer_pid, 1).await;
    // Пока писатель не закоммичен, читатель видит прежние живые суммы.
    assert_eq!(f.report(f.owner, None).await, before);
    writer.commit().await.unwrap();
    task.await.unwrap().unwrap();
    // После коммита удаление архивирует именно обновлённые суммы, один раз.
    let after = f.report(f.owner, None).await;
    assert_row(&after, "prov/m", ("70", "7", "5", "3"));
    assert!(!after.has_undated_usage);
    let ranged = f
        .report(
            f.owner,
            Some((at("2026-05-02T09:00:00Z"), at("2026-05-02T09:01:00Z"))),
        )
        .await;
    assert_row(&ranged, "prov/m", ("70", "7", "5", "3"));
    let archived: Vec<(i64, i64, i64, i64)> = sqlx::query_as(
        "select input_tokens::bigint,output_tokens::bigint,
                cache_read_tokens::bigint,cache_write_tokens::bigint
           from model_usage_archive where owner_id=$1",
    )
    .bind(f.owner)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(archived, [(70, 7, 5, 3)]);
}

// ─── Миграция 0184 с частичной схемы ───────────────────────────────────

async fn old_schema(pool: &PgPool) {
    let old = sqlx::migrate::Migrator {
        migrations: canterlot_hub::db::MIGRATOR
            .iter()
            .filter(|migration| migration.version < 184)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    old.run(pool).await.unwrap();
}

async fn tombstone(pool: &PgPool, source: Uuid, owner: Uuid, machine: Uuid) {
    sqlx::query(
        "insert into conversation_tombstones(conversation_id,owner_id,machine_id,
            max_generation,execution_ids) values($1,$2,$3,1,'{}')",
    )
    .bind(source)
    .bind(owner)
    .bind(machine)
    .execute(pool)
    .await
    .unwrap();
}

async fn rollup(pool: &PgPool, parent: Uuid, source: Uuid, models: Value) {
    sqlx::query(
        "insert into conversation_usage_rollup(parent_id,source_id,turns,unknown_cost_turns,models)
         values($1,$2,1,0,$3) on conflict(parent_id,source_id) do nothing",
    )
    .bind(parent)
    .bind(source)
    .bind(sqlx::types::Json(models))
    .execute(pool)
    .await
    .unwrap();
}

fn view(model: &str, input: i64, output: i64, cr: i64, cw: i64) -> Value {
    json!({"model": model, "input_tokens": input, "output_tokens": output,
           "cache_read_tokens": cr, "cache_write_tokens": cw, "cost_micro_usd": 0})
}

/// Историческая строка до поля цены: свёртки писали до 0118, и перенос обязан
/// принять их без выдумывания стоимости.
fn view_no_cost(model: &str, input: i64, output: i64, cr: i64, cw: i64) -> Value {
    json!({"model": model, "input_tokens": input, "output_tokens": output,
           "cache_read_tokens": cr, "cache_write_tokens": cw})
}

#[sqlx::test(migrations = false)]
async fn migration_imports_nested_folds_once(pool: PgPool) {
    old_schema(&pool).await;
    let seed = testkit::seed(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let (_, blobs) = testkit::test_blob_store(dir.path());
    let f = Fx {
        pool: pool.clone(),
        owner: seed.owner_id,
        other: Uuid::now_v7(),
        machine: seed.machine_id,
        other_machine: Uuid::now_v7(),
        blobs,
        _dir: dir,
    };
    // Живой родительский ход и живой потомок с собственными ходами.
    let parent = seed.conversation_id;
    let child = f
        .conversation(f.owner, f.machine, Some(parent), None, 1)
        .await;
    f.run(
        parent,
        f.machine,
        at("2026-01-01T10:00:30Z"),
        &[("prov/m", "main", 1000, 1, 0, 0)],
    )
    .await;
    // Датированная активность живого ребёнка: после его очистки она обязана
    // остаться в архивной минуте, а не исчезнуть вместе с недатированным переносом.
    f.run(
        child,
        f.machine,
        at("2026-01-01T10:02:30Z"),
        &[("prov/m", "main", 200, 20, 2, 0)],
    )
    .await;
    // Удалённый ребёнок (в его сумме уже сидит удалённый внук) свёрнут в родителя,
    // удалённый внук живого ребёнка — в ребёнка. Источники — надгробия тех же владельцев.
    let deleted_child = Uuid::now_v7();
    let deleted_grandchild = Uuid::now_v7();
    tombstone(&pool, deleted_child, f.owner, f.machine).await;
    tombstone(&pool, deleted_grandchild, f.owner, f.machine).await;
    rollup(
        &pool,
        parent,
        deleted_child,
        json!([
            view("prov/m", 100, 10, 5, 1),
            view("", 0, 0, 3, 0),
            view("prov/zero", 0, 0, 0, 0),
            view_no_cost("prov/legacy", 7, 2, 1, 0),
        ]),
    )
    .await;
    rollup(
        &pool,
        child,
        deleted_grandchild,
        json!([view("prov/m", 50, 5, 0, 0)]),
    )
    .await;
    // Чужой владелец со своей свёрткой.
    let other_parent_owner = f.other;
    sqlx::query("insert into owners(id) values($1)")
        .bind(other_parent_owner)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'other')")
        .bind(f.other_machine)
        .bind(other_parent_owner)
        .execute(&pool)
        .await
        .unwrap();
    let other_parent = f
        .conversation(other_parent_owner, f.other_machine, None, None, 0)
        .await;
    let deleted_other = Uuid::now_v7();
    tombstone(&pool, deleted_other, other_parent_owner, f.other_machine).await;
    rollup(
        &pool,
        other_parent,
        deleted_other,
        json!([view("prov/m", 999, 9, 0, 0)]),
    )
    .await;

    let rolls_before: i64 =
        sqlx::query_scalar("select count(*)::bigint from conversation_usage_rollup")
            .fetch_one(&pool)
            .await
            .unwrap();
    canterlot_hub::db::MIGRATOR.run(&pool).await.unwrap();

    let report = f.report(f.owner, None).await;
    assert!(report.has_undated_usage);
    // Датированные 1200/21/2/0 живого родителя и ребёнка плюс недатированный
    // перенос 150/15/5/1, пустой модели и исторической строки без цены.
    assert_row(&report, "prov/m", ("1350", "36", "7", "1"));
    assert_row(&report, "", ("0", "0", "3", "0"));
    assert_row(&report, "prov/legacy", ("7", "2", "1", "0"));
    assert!(row(&report, "prov/zero").is_none(), "{report:?}");
    // Минутно выровненный диапазон видит только датированное: недатированный
    // перенос в него не входит, но флаг его наличия сохраняется.
    let dated_range = Some((at("2026-01-01T10:00:00Z"), at("2026-01-01T10:03:00Z")));
    let dated = f.report(f.owner, dated_range).await;
    assert!(dated.has_undated_usage);
    assert_row(&dated, "prov/m", ("1200", "21", "2", "0"));
    assert!(row(&dated, "prov/legacy").is_none(), "{dated:?}");
    assert!(row(&dated, "").is_none(), "{dated:?}");
    // Пустой диапазон: моделей нет, флаг недатированного расхода остаётся.
    let empty = f
        .report(
            f.owner,
            Some((at("2027-01-01T00:00:00Z"), at("2027-01-02T00:00:00Z"))),
        )
        .await;
    assert!(empty.models.is_empty());
    assert!(empty.has_undated_usage);
    let foreign = f.report(other_parent_owner, None).await;
    assert_row(&foreign, "prov/m", ("999", "9", "0", "0"));
    assert!(foreign.has_undated_usage);

    // Повтор мигранта не импортирует второй раз; старые свёртки не тронуты.
    canterlot_hub::db::MIGRATOR.run(&pool).await.unwrap();
    assert_eq!(f.report(f.owner, None).await, report);
    let rolls_after: i64 =
        sqlx::query_scalar("select count(*)::bigint from conversation_usage_rollup")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rolls_after, rolls_before);

    // Очистка уже перенесённой семьи: сначала живой ребёнок, затем родитель.
    // Архивация их собственных датированных ходов не должна ни потерять
    // недатированный перенос, ни посчитать его второй раз.
    let foreign_before = f.report(other_parent_owner, None).await;
    f.delete(child).await;
    assert_eq!(
        f.report(f.owner, None).await,
        report,
        "all-time totals changed after child purge"
    );
    assert_eq!(
        f.report(f.owner, dated_range).await,
        dated,
        "dated totals changed after child purge"
    );
    assert_eq!(f.report(other_parent_owner, None).await, foreign_before);
    canterlot_hub::db::MIGRATOR.run(&pool).await.unwrap();
    assert_eq!(f.report(f.owner, None).await, report);
    assert_eq!(f.report(other_parent_owner, None).await, foreign_before);

    f.delete(parent).await;
    assert_eq!(
        f.report(f.owner, None).await,
        report,
        "all-time totals changed after parent purge"
    );
    assert_eq!(
        f.report(f.owner, dated_range).await,
        dated,
        "dated totals changed after parent purge"
    );
    assert_eq!(f.report(other_parent_owner, None).await, foreign_before);
    canterlot_hub::db::MIGRATOR.run(&pool).await.unwrap();
    assert_eq!(f.report(f.owner, None).await, report);
    assert_eq!(f.report(other_parent_owner, None).await, foreign_before);

    // В архиве владельца ровно перенесённые недатированные строки трёх моделей
    // и датированные минуты родителя и ребёнка; у чужого владельца — только его перенос.
    let owner_undated: i64 = sqlx::query_scalar(
        "select count(*)::bigint from model_usage_archive
          where owner_id=$1 and minute is null",
    )
    .bind(f.owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(owner_undated, 3);
    let owner_dated: i64 = sqlx::query_scalar(
        "select count(*)::bigint from model_usage_archive
          where owner_id=$1 and minute is not null",
    )
    .bind(f.owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(owner_dated, 2);
    let foreign_rows: (i64, i64) = sqlx::query_as(
        "select count(*) filter (where minute is null)::bigint,
                count(*) filter (where minute is not null)::bigint
           from model_usage_archive where owner_id=$1",
    )
    .bind(other_parent_owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(foreign_rows, (1, 0));
}

async fn assert_bad_migration(pool: PgPool, source: Uuid, _fix: &str) {
    let failed = canterlot_hub::db::MIGRATOR.run(&pool).await;
    let error = failed.expect_err("inconsistent rollup must fail the migration");
    let text = error.to_string();
    assert!(
        !text.contains(&source.to_string()),
        "diagnostic leaks source id: {text}"
    );
    assert!(
        !text.contains("prov/m"),
        "diagnostic leaks model data: {text}"
    );
    let table: Option<String> =
        sqlx::query_scalar("select to_regclass('model_usage_archive')::text")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        table, None,
        "failed migration left the archive table behind"
    );
}

#[sqlx::test(migrations = false)]
async fn migration_rejects_source_still_live(pool: PgPool) {
    old_schema(&pool).await;
    let seed = testkit::seed(&pool).await;
    let live_child = Uuid::now_v7();
    sqlx::query("insert into conversations(id,owner_id,machine_id,harness,workdir,parent_conversation_id) values($1,$2,$3,'synthetic','/tmp/w',$4)")
        .bind(live_child).bind(seed.owner_id).bind(seed.machine_id).bind(seed.conversation_id)
        .execute(&pool).await.unwrap();
    rollup(
        &pool,
        seed.conversation_id,
        live_child,
        json!([view("prov/m", 1, 1, 0, 0)]),
    )
    .await;
    assert_bad_migration(pool.clone(), live_child, "").await;
    // После исправления данных миграция проходит (rollback/retry).
    sqlx::query("delete from conversation_usage_rollup where source_id=$1")
        .bind(live_child)
        .execute(&pool)
        .await
        .unwrap();
    canterlot_hub::db::MIGRATOR.run(&pool).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn migration_rejects_source_under_two_parents(pool: PgPool) {
    old_schema(&pool).await;
    let seed = testkit::seed(&pool).await;
    let second_parent = Uuid::now_v7();
    sqlx::query("insert into conversations(id,owner_id,machine_id,harness,workdir) values($1,$2,$3,'synthetic','/tmp/w')")
        .bind(second_parent).bind(seed.owner_id).bind(seed.machine_id).execute(&pool).await.unwrap();
    let source = Uuid::now_v7();
    tombstone(&pool, source, seed.owner_id, seed.machine_id).await;
    rollup(
        &pool,
        seed.conversation_id,
        source,
        json!([view("prov/m", 1, 1, 0, 0)]),
    )
    .await;
    rollup(
        &pool,
        second_parent,
        source,
        json!([view("prov/m", 2, 2, 0, 0)]),
    )
    .await;
    assert_bad_migration(pool.clone(), source, "").await;
    sqlx::query("delete from conversation_usage_rollup where parent_id=$1")
        .bind(second_parent)
        .execute(&pool)
        .await
        .unwrap();
    canterlot_hub::db::MIGRATOR.run(&pool).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn migration_rejects_foreign_tombstone(pool: PgPool) {
    old_schema(&pool).await;
    let seed = testkit::seed(&pool).await;
    let other = Uuid::now_v7();
    sqlx::query("insert into owners(id) values($1)")
        .bind(other)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'x')")
        .bind(Uuid::now_v7())
        .bind(other)
        .execute(&pool)
        .await
        .unwrap();
    let other_machine: Uuid = sqlx::query_scalar("select id from machines where owner_id=$1")
        .bind(other)
        .fetch_one(&pool)
        .await
        .unwrap();
    let source = Uuid::now_v7();
    tombstone(&pool, source, other, other_machine).await;
    rollup(
        &pool,
        seed.conversation_id,
        source,
        json!([view("prov/m", 1, 1, 0, 0)]),
    )
    .await;
    assert_bad_migration(pool.clone(), source, "").await;
    sqlx::query("update conversation_tombstones set owner_id=$2 where conversation_id=$1")
        .bind(source)
        .bind(seed.owner_id)
        .execute(&pool)
        .await
        .unwrap();
    canterlot_hub::db::MIGRATOR.run(&pool).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn migration_rejects_negative_counter(pool: PgPool) {
    old_schema(&pool).await;
    let seed = testkit::seed(&pool).await;
    let source = Uuid::now_v7();
    tombstone(&pool, source, seed.owner_id, seed.machine_id).await;
    rollup(
        &pool,
        seed.conversation_id,
        source,
        json!([view("prov/m", -1, 0, 0, 0)]),
    )
    .await;
    assert_bad_migration(pool.clone(), source, "").await;
    sqlx::query("delete from conversation_usage_rollup")
        .execute(&pool)
        .await
        .unwrap();
    canterlot_hub::db::MIGRATOR.run(&pool).await.unwrap();
}
