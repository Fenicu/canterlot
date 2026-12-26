use sqlx::PgConnection;
use uuid::Uuid;

/// Уборка уже владеет очередью: новый захват outbox не может пройти. Строки
/// назначений дополнительно сериализуют перенос с завершением хода, которое
/// может прийти без очереди. Замки пары и опроса здесь брать поздно.
pub(crate) async fn archive_purged_workload_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
) -> Result<(), sqlx::Error> {
    // Только первая выдача сохраняет значение отсутствующего захвата: при
    // повторной выдаче текущие отметки очищаются, а префикс proven_unsent
    // у именованной команды не обязательно отступает при повторном захвате.
    // Резерв нативного хода до включения нативной доставки сам по себе не
    // выдаётся. После включения для него потребуется отдельное доказательство.
    sqlx::query(
        "with unresolved as (
            select a.subscription, a.account, b.profile_id as source_profile_id
              from quota_turn_assignments a
              join commands c on c.id=a.turn_id
              join queue_state q on q.conversation_id=a.conversation_id
              left join inputs i on i.command_id=c.id
              left join go_command_bindings b on b.command_id=c.id
                and b.kind='go_input' and b.account=a.account
             where a.conversation_id=$1 and a.owner_id=$2 and a.billing='paid'
               and a.state in ('assigned','active','uncertain')
               and not (
                 a.state='assigned' and a.transmission_started_at is null
                 and c.dispatch_claimed_at is null and c.last_status is null
                 and c.last_status_rank=0 and c.stored_at is null
                 and c.machine_stored_at_ms is null and c.completed_at is null
                 and c.result is null
                 and (
                   ($3 and c.delivery_state='native_reserved')
                   or (c.kind='go_input' and c.delivery_state='pending'
                       and c.dispatch_attempt=1 and i.state is not distinct from 'dispatched'
                       and i.transmitted_machine_ms is null and i.agent_confirmed_machine_ms is null
                       and q.run_slot='dispatching'
                       and q.run_slot_input_id is not distinct from i.id
                       and q.run_slot_attempt is not distinct from c.dispatch_attempt)
                 )
               )
             order by a.turn_id for update of a
         )
         insert into go_purged_paid_workload
            (owner_id, subscription, account, source_profile_id, unresolved_paid)
         select $2, subscription, account, source_profile_id, count(*)
           from unresolved group by subscription, account, source_profile_id
         on conflict (owner_id, subscription, account, source_profile_id)
         do update set unresolved_paid=go_purged_paid_workload.unresolved_paid
                                      + excluded.unresolved_paid",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .bind(!canterlot_proto::release::GO_NATIVE_EXECUTION_RELEASED)
    .execute(conn)
    .await?;
    Ok(())
}
