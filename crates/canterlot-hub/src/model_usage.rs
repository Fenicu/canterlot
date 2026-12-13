//! Сводка расхода моделей владельца: живые ходы из `run_model_usage` плюс архив
//! (`model_usage_archive`) уже удалённых разговоров и недатированный перенос старых
//! свёрток миграции 0184. Всё читается одним оператором, поэтому ответ — один снимок
//! базы; свёртки `conversation_usage_rollup` после миграции здесь не читаются, иначе
//! свёрнутые потомки посчитались бы второй раз.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use utoipa::ToSchema;
use uuid::Uuid;

/// Строка модели: счётчики — точные неотрицательные целые десятичными строками,
/// чтобы не терять точность за пределами `Number.MAX_SAFE_INTEGER` у клиента.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ModelUsageRow {
    pub model: String,
    pub input_tokens: String,
    pub output_tokens: String,
    pub cache_read_tokens: String,
    pub cache_write_tokens: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, Default)]
pub struct ModelUsageReport {
    pub models: Vec<ModelUsageRow>,
    /// У владельца есть недатированный расход из старых свёрток — независимо
    /// от выбранного диапазона; сам он входит только в итог без диапазона.
    pub has_undated_usage: bool,
}

/// Одна строка снимка чтения: модель и счётчики пустые только у якорной строки без моделей.
type ReportRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    bool,
);

/// Архивирует собственные ходы удаляемого разговора в той же транзакции, непосредственно
/// перед очисткой его строк. Потомки и свёртки не трогаются: потомок архивировался при
/// собственном удалении. Группировка по минуте начала хода и модели идёт до аддитивного
/// upsert, поэтому одна бакет-строка не обновляется дважды за оператор.
pub async fn archive_before_purge_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    conversation: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into model_usage_archive(owner_id,minute,model,input_tokens,output_tokens,
                                          cache_read_tokens,cache_write_tokens)
         select $1,
                date_trunc('minute', r.started_at at time zone 'UTC') at time zone 'UTC',
                u.model,
                sum(u.input_tokens)::numeric(78,0),
                sum(u.output_tokens)::numeric(78,0),
                sum(u.cache_read_tokens)::numeric(78,0),
                sum(u.cache_write_tokens)::numeric(78,0)
           from runs r
           join conversations c on c.id=r.conversation_id and c.owner_id=$1
           join run_model_usage u using(input_command_id)
          where r.conversation_id=$2
          group by date_trunc('minute', r.started_at at time zone 'UTC') at time zone 'UTC',
                   u.model
         having sum(u.input_tokens)>0 or sum(u.output_tokens)>0
             or sum(u.cache_read_tokens)>0 or sum(u.cache_write_tokens)>0
         on conflict on constraint model_usage_archive_key do update set
                input_tokens=model_usage_archive.input_tokens+excluded.input_tokens,
                output_tokens=model_usage_archive.output_tokens+excluded.output_tokens,
                cache_read_tokens=model_usage_archive.cache_read_tokens+excluded.cache_read_tokens,
                cache_write_tokens=model_usage_archive.cache_write_tokens+excluded.cache_write_tokens",
    )
    .bind(owner)
    .bind(conversation)
    .execute(conn)
    .await?;
    Ok(())
}

/// Сводка владельца одним снимком: живые строки и архив складываются по полному
/// записанному id модели. Диапазон `[from,to)` одинаково фильтрует `started_at`
/// ходов и минуты архива; недатированный архив входит только без диапазона.
/// Флаг недатированного расхода возвращается и при пустом диапазоне: строки
/// сводки примыкают слева к нему, а не наоборот.
pub async fn read(
    pool: &PgPool,
    owner: Uuid,
    range: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> Result<ModelUsageReport, sqlx::Error> {
    let (from, to) = match range {
        Some((from, to)) => (Some(from), Some(to)),
        None => (None, None),
    };
    let rows: Vec<ReportRow> = sqlx::query_as(
        "with combined as (
           select model,
                  sum(input_tokens)::numeric(78,0) as input_tokens,
                  sum(output_tokens)::numeric(78,0) as output_tokens,
                  sum(cache_read_tokens)::numeric(78,0) as cache_read_tokens,
                  sum(cache_write_tokens)::numeric(78,0) as cache_write_tokens
             from (
               select u.model as model,
                      u.input_tokens::numeric as input_tokens,
                      u.output_tokens::numeric as output_tokens,
                      u.cache_read_tokens::numeric as cache_read_tokens,
                      u.cache_write_tokens::numeric as cache_write_tokens
                 from runs r
                 join conversations c on c.id=r.conversation_id
                 join run_model_usage u using(input_command_id)
                where c.owner_id=$1
                  and ($2::timestamptz is null
                       or (r.started_at>=$2 and r.started_at<$3))
               union all
               select a.model,
                      a.input_tokens,
                      a.output_tokens,
                      a.cache_read_tokens,
                      a.cache_write_tokens
                 from model_usage_archive a
                where a.owner_id=$1
                  and (case when $2::timestamptz is null then true
                            when a.minute is not null
                              then a.minute>=$2 and a.minute<$3
                            else false end)
             ) all_rows
            group by model
           having sum(input_tokens)>0 or sum(output_tokens)>0
               or sum(cache_read_tokens)>0 or sum(cache_write_tokens)>0
         ),
         undated as (
           select exists(select 1 from model_usage_archive a
                          where a.owner_id=$1 and a.minute is null
                            and (a.input_tokens>0 or a.output_tokens>0
                                 or a.cache_read_tokens>0 or a.cache_write_tokens>0)) as has
         )
         select c.model,
                c.input_tokens::text,
                c.output_tokens::text,
                c.cache_read_tokens::text,
                c.cache_write_tokens::text,
                u.has
           from undated u
           left join combined c on true
          order by c.model",
    )
    .bind(owner)
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;
    let mut models = Vec::new();
    let mut has_undated_usage = false;
    for (model, input, output, cache_read, cache_write, has) in rows {
        has_undated_usage = has;
        if let Some(model) = model {
            models.push(ModelUsageRow {
                model,
                input_tokens: input.unwrap_or_default(),
                output_tokens: output.unwrap_or_default(),
                cache_read_tokens: cache_read.unwrap_or_default(),
                cache_write_tokens: cache_write.unwrap_or_default(),
            });
        }
    }
    Ok(ModelUsageReport {
        models,
        has_undated_usage,
    })
}
