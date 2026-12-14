//! Происхождение обычного корневого разговора владельца для Codex
//! multiple-choice. Запись не переносится на копии, ветки, детей, расписания и
//! откаты; без неё и без прямого ввода владельца инструмент не разрешён.

use sqlx::PgConnection;
use uuid::Uuid;

/// Записать происхождение нового обычного корневого разговора. Вызывается
/// только интерактивным созданием сессии владельцем без импорта, ветки,
/// родителя и рабочей копии агента.
pub(crate) async fn record_root_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    owner_id: Uuid,
    machine_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into codex_multiple_choice_roots(conversation_id, owner_id, machine_id)
         values ($1, $2, $3) on conflict (conversation_id) do nothing",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .bind(machine_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Положительный ответ хаба: разговор — доказанный обычный корень владельца
/// Codex без откатов, веток, защищённых копий и признаков импорта/копии.
pub(crate) async fn eligible_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists (
           select 1
             from codex_multiple_choice_roots r
             join conversations c on c.id = r.conversation_id
            where r.conversation_id = $1
              and c.owner_id = r.owner_id
              and c.machine_id = r.machine_id
              and c.harness = 'codex'
              and c.parent_conversation_id is null
              and c.spawn_depth = 0
              and c.side_of is null
              and c.continued_from_at is null
              and not exists (
                  select 1 from conversation_rewinds w
                   where w.conversation_id = c.id
              )
              and not exists (
                  select 1 from conversation_branches b
                   where b.conversation_id = c.id
              )
              and not exists (
                  select 1 from guarded_copy_bindings g
                   where g.child_conversation_id = c.id
              )
         )",
    )
    .bind(conversation_id)
    .fetch_one(conn)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit;
    use sqlx::PgPool;

    async fn root(pool: &PgPool) -> (testkit::Seed, uuid::Uuid) {
        let seed = testkit::seed(pool).await;
        sqlx::query("update conversations set harness='codex' where id=$1")
            .bind(seed.conversation_id)
            .execute(pool)
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        record_root_in_tx(
            &mut conn,
            seed.conversation_id,
            seed.owner_id,
            seed.machine_id,
        )
        .await
        .unwrap();
        let conversation_id = seed.conversation_id;
        (seed, conversation_id)
    }

    #[tokio::test]
    async fn only_an_ordinary_recorded_codex_root_is_eligible() {
        let pool = testkit::db().await;
        let (seed, conversation) = root(&pool).await;
        let mut conn = pool.acquire().await.unwrap();
        assert!(eligible_in_tx(&mut conn, conversation).await.unwrap());
        // Старый разговор без записи не допускается.
        assert!(
            !eligible_in_tx(&mut conn, testkit::seed(&pool).await.conversation_id)
                .await
                .unwrap()
        );
        let other = testkit::seed(&pool).await;
        // Чужая машина/владелец, другой харнесс, ребёнок, боковая копия и
        // продолжение чужой истории исключаются.
        for (sql, second) in [
            (
                "update conversations set machine_id=$2 where id=$1",
                other.machine_id,
            ),
            (
                "update conversations set harness='claude_code' where id=$1 and $2::uuid is not null",
                other.machine_id,
            ),
            (
                "update conversations set parent_conversation_id=$2, spawn_depth=1 where id=$1",
                other.conversation_id,
            ),
            (
                "update conversations set parent_conversation_id=null, spawn_depth=0, side_of=$2 where id=$1",
                other.conversation_id,
            ),
            (
                "update conversations set side_of=null, continued_from_at=now() where id=$1 and $2::uuid is not null",
                other.machine_id,
            ),
            (
                "update conversations set continued_from_at=null, owner_id=$2 where id=$1",
                other.owner_id,
            ),
        ] {
            sqlx::query(
                "update conversations set harness='codex', owner_id=$2, machine_id=$3,
                        parent_conversation_id=null, spawn_depth=0, side_of=null,
                        continued_from_at=null where id=$1",
            )
            .bind(conversation)
            .bind(seed.owner_id)
            .bind(seed.machine_id)
            .execute(&mut *conn)
            .await
            .unwrap();
            sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
                .bind(conversation)
                .bind(second)
                .execute(&mut *conn)
                .await
                .unwrap();
            assert!(
                !eligible_in_tx(&mut conn, conversation).await.unwrap(),
                "{sql} must not stay eligible"
            );
        }
        sqlx::query(
            "update conversations set harness='codex', owner_id=$2, machine_id=$3,
                    parent_conversation_id=null, spawn_depth=0, side_of=null,
                    continued_from_at=null where id=$1",
        )
        .bind(conversation)
        .bind(seed.owner_id)
        .bind(seed.machine_id)
        .execute(&mut *conn)
        .await
        .unwrap();
        assert!(eligible_in_tx(&mut conn, conversation).await.unwrap());
        // Откат и строка ветки в этом же разговоре тоже закрывают допуск.
        let rewind = uuid::Uuid::now_v7();
        sqlx::query(
            "insert into conversation_rewinds(id, conversation_id, input_id, cut_input_id,
                from_seq, fence_generation, excerpt, restore_text, state, created_seq)
             values ($1, $2, $3, $3, 1, 1, '', '', 'seeded', 1)",
        )
        .bind(rewind)
        .bind(conversation)
        .bind(uuid::Uuid::now_v7())
        .execute(&mut *conn)
        .await
        .unwrap();
        assert!(!eligible_in_tx(&mut conn, conversation).await.unwrap());
        sqlx::query("delete from conversation_rewinds where id=$1")
            .bind(rewind)
            .execute(&mut *conn)
            .await
            .unwrap();
        assert!(eligible_in_tx(&mut conn, conversation).await.unwrap());
        let branch = uuid::Uuid::now_v7();
        sqlx::query(
            "insert into conversation_branches(conversation_id, id, source_title, input_id,
                base_source, excerpt, created_seq, created_at)
             values ($1, $2, '', $3, 'current_head', '', 1, now())",
        )
        .bind(conversation)
        .bind(branch)
        .bind(uuid::Uuid::now_v7())
        .execute(&mut *conn)
        .await
        .unwrap();
        assert!(!eligible_in_tx(&mut conn, conversation).await.unwrap());
        sqlx::query("delete from conversation_branches where id=$1")
            .bind(branch)
            .execute(&mut *conn)
            .await
            .unwrap();
        assert!(eligible_in_tx(&mut conn, conversation).await.unwrap());
    }
}
